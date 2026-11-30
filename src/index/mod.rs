pub mod manifest;
pub mod postings;

use crate::plan::{Case, Plan};
use crate::timing::Timings;
use crate::trigram;
use crate::walk::{self, FileMeta};
use fs2::FileExt;
use manifest::{
    Manifest, FLAG_DEAD, FLAG_HIDDEN, FLAG_NUL_LATE, FLAG_SKIP_BINARY, FLAG_SKIP_TOO_LARGE,
    FLAG_TRANSCODE,
};
use postings::Postings;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct Index {
    pub root: PathBuf,
    pub dir: PathBuf,
    pub manifest: Manifest,
    main: Option<Postings>,
    delta: Option<Postings>,
    pub read_only: bool,
    lock: Option<std::fs::File>,
    /// True once this process has made the manifest authoritative for the
    /// WHOLE tree: a fresh build, or a full (unscoped, not ttl-skipped)
    /// sweep whose results were written. Only then may derived state that
    /// certifies the full listing (the macOS dir-mtime listing cache) be
    /// rebuilt from the manifest.
    swept_full: bool,
    /// After a scoped sweep: each scope prefix and whether the sweep found
    /// any file under it (see `has_files_under`).
    scope_presence: Vec<(PathBuf, bool)>,
}

/// Another glep holds the index lock and there is no index to read yet:
/// it is building (or rebuilding) it right now. A query answers with a
/// live scan instead of waiting for that build (see `cli::run`); `glep
/// index` and `glep status` report it.
#[derive(Debug)]
pub struct IndexBusy;

impl std::fmt::Display for IndexBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another glep holds the index lock")
    }
}

impl std::error::Error for IndexBusy {}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A path keyed by its bytes for the freshness diff, hashed once: the
/// shard pick and the shard map's lookup share that hash, so Path's
/// component-wise Hash and Eq never run. Manifest and sweep paths both
/// come from the sweep walkers (`strip_prefix` of the root off a joined
/// path), so the same file is the same bytes on both sides. The hash is
/// never persisted.
#[derive(Clone, Copy)]
struct PathKey<'a> {
    hash: u64,
    bytes: &'a [u8],
}

impl<'a> PathKey<'a> {
    fn new(p: &'a Path) -> Self {
        use std::hash::Hasher;
        let bytes = p.as_os_str().as_encoded_bytes();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        h.write(bytes);
        PathKey {
            hash: h.finish(),
            bytes,
        }
    }

    /// Shard index from bits the map's probing leaves alone: it takes the
    /// low bits for the slot and the top seven as the tag.
    fn shard(&self, mask: usize) -> usize {
        (self.hash >> 32) as usize & mask
    }
}

impl std::hash::Hash for PathKey<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl PartialEq for PathKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.bytes == other.bytes
    }
}

impl Eq for PathKey<'_> {}

/// Hands a `PathKey`'s precomputed hash to the map untouched.
#[derive(Default)]
struct PrehashedHasher(u64);

impl std::hash::Hasher for PrehashedHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        // Only `write_u64` is ever called (see `PathKey`'s Hash).
        for &b in bytes {
            self.0 = self.0.rotate_left(8) ^ b as u64;
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

type PathMap<'a> = std::collections::HashMap<
    PathKey<'a>,
    &'a manifest::FileEntry,
    std::hash::BuildHasherDefault<PrehashedHasher>,
>;

fn new_generation() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
}

/// Nanosecond cutoff for racy-clean distrust: any file whose mtime is at or
/// after `sweep_started - RACY_SLACK` (or 0) may receive a same-size edit in
/// the same filesystem clock tick without its `(mtime_ns, size)` changing.
fn racy_cutoff_ns(sweep_started: std::time::SystemTime) -> u128 {
    sweep_started
        .checked_sub(crate::dircache::RACY_SLACK)
        .unwrap_or(std::time::UNIX_EPOCH)
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

fn is_racy(mtime_ns: u128, cutoff_ns: u128) -> bool {
    mtime_ns == 0 || mtime_ns >= cutoff_ns
}

/// Deterministic 128-bit FNV-1a content hash for verifying racy entries.
fn content_hash(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= b as u128;
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// grep-searcher's first buffer (`DEFAULT_BUFFER_CAPACITY`): rg checks it
/// for binary data before searching a single line, so a NUL in this
/// window means the file can never produce output under the default
/// quit detection.
pub const BINARY_SNIFF: usize = 64 * 1024;

struct IndexedFile {
    flags: u8,
    racy_hash: Option<u128>,
    /// True when the file could not be read or its length differed from
    /// `meta.size`: the entry is flagged live-scan-only for this query and
    /// its stored size is invalidated so the next sweep re-indexes it.
    untrusted: bool,
}

/// Read content and record trigrams unless the file is skip-flagged.
/// Returns the flags, optional racy content hash, and trust status to store
/// for this entry.
fn index_file(
    root: &Path,
    meta: &FileMeta,
    id: u32,
    max_filesize: u64,
    racy: bool,
    map: &mut BTreeMap<u32, Vec<u32>>,
) -> IndexedFile {
    if meta.size > max_filesize {
        return IndexedFile {
            flags: FLAG_SKIP_TOO_LARGE,
            racy_hash: None,
            untrusted: false,
        };
    }
    let content = match std::fs::read(root.join(&meta.path)) {
        Ok(c) => c,
        Err(_) => {
            return IndexedFile {
                flags: FLAG_SKIP_TOO_LARGE,
                racy_hash: None,
                untrusted: true, // unreadable: treat as live-scan-only, retry next sweep
            };
        }
    };
    // Verify the read byte count matches the swept metadata: if the file was
    // resized between sweep stat and read, do not trust potentially torn
    // trigrams; live-scan this run and force a re-index on the next sweep.
    if content.len() as u64 != meta.size {
        return IndexedFile {
            flags: FLAG_SKIP_TOO_LARGE,
            racy_hash: None,
            untrusted: true,
        };
    }
    let racy_hash = racy.then(|| content_hash(&content));
    // A UTF-16 BOM precedes any NUL, so this check comes before the
    // binary sniff: raw UTF-16 bytes are NUL-heavy but rg transcodes the
    // file and searches it as text.
    if content.starts_with(&[0xFF, 0xFE]) || content.starts_with(&[0xFE, 0xFF]) {
        return IndexedFile {
            flags: FLAG_TRANSCODE,
            racy_hash,
            untrusted: false,
        };
    }
    let sniff = &content[..content.len().min(BINARY_SNIFF)];
    if memchr::memchr(0, sniff).is_some() {
        return IndexedFile {
            flags: FLAG_SKIP_BINARY,
            racy_hash,
            untrusted: false,
        };
    }
    let mut flags = 0;
    if content.len() > BINARY_SNIFF && memchr::memchr(0, &content[BINARY_SNIFF..]).is_some() {
        flags |= FLAG_NUL_LATE;
    }
    for tri in trigram::extract(&content) {
        map.entry(tri).or_default().push(id);
    }
    IndexedFile {
        flags,
        racy_hash,
        untrusted: false,
    }
}

impl Index {
    fn acquire_lock(dir: &Path) -> (Option<std::fs::File>, bool) {
        let lock_path = dir.join("lock");
        // Lock file: create-or-open, never truncated (contents unused;
        // the flock on the descriptor is the lock).
        match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
        {
            Ok(f) => match f.try_lock_exclusive() {
                Ok(()) => (Some(f), false),
                Err(_) => (None, true),
            },
            Err(_) => (None, true),
        }
    }

    /// Create the index dir with its self-ignore file: git never tracks
    /// the index, and the user's .gitignore is never touched.
    fn prepare_dir(dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let self_ignore = dir.join(".gitignore");
        if !self_ignore.exists() {
            std::fs::write(&self_ignore, "*\n")?;
        }
        Ok(())
    }

    pub fn build(root: &Path, max_filesize: u64) -> anyhow::Result<Index> {
        Self::build_swept(root, max_filesize, None)
    }

    /// `build`, indexing `swept` (an unsorted full sweep of `root` this
    /// process already ran, paired with when that sweep started) instead of
    /// sweeping again when given.
    fn build_swept(
        root: &Path,
        max_filesize: u64,
        swept: Option<(Vec<FileMeta>, std::time::SystemTime)>,
    ) -> anyhow::Result<Index> {
        let dir = root.join(".glep");
        Self::prepare_dir(&dir)?;
        let (lock, busy) = Self::acquire_lock(&dir);
        if busy {
            return Err(IndexBusy.into());
        }
        Self::build_locked(root, max_filesize, lock, swept)
    }

    /// The detached first build (`glep index` with GLEP_BG set, spawned by
    /// a query that answered from a sweep): build only while no index
    /// exists, under the lock. False, without building, when another glep
    /// holds the lock (a second spawner lost the race, or a query is busy
    /// with an index that appeared meanwhile) or the manifest is already
    /// there: what a later query finds then is the open path's business.
    pub fn build_if_missing(root: &Path, max_filesize: u64) -> anyhow::Result<bool> {
        let dir = root.join(".glep");
        Self::prepare_dir(&dir)?;
        let (lock, busy) = Self::acquire_lock(&dir);
        if busy || dir.join("manifest.bin").exists() {
            return Ok(false);
        }
        Self::build_locked(root, max_filesize, lock, None)?;
        Ok(true)
    }

    /// Whether a detached build could start now: the index dir, its
    /// self-ignore and its lock file can be created, and no other glep
    /// holds the lock. The probe's lock is released before this returns,
    /// so no child spawned afterwards ever shares it.
    #[cfg(unix)]
    pub fn can_build(root: &Path) -> bool {
        let dir = root.join(".glep");
        if Self::prepare_dir(&dir).is_err() {
            return false;
        }
        let (lock, busy) = Self::acquire_lock(&dir);
        drop(lock);
        !busy
    }

    /// The full build, under a lock this process already holds. Compaction
    /// rebuilds through here without ever letting go of its lock: dropping
    /// and re-taking it raced with any child process forked in between (the
    /// child shares the lock's open file until it execs), which then
    /// failed the rebuild with "another glep holds the index lock".
    fn build_locked(
        root: &Path,
        max_filesize: u64,
        lock: Option<std::fs::File>,
        swept: Option<(Vec<FileMeta>, std::time::SystemTime)>,
    ) -> anyhow::Result<Index> {
        let dir = root.join(".glep");
        let generation = new_generation();
        let (metas, sweep_started) = match swept {
            // `walk::sweep`'s order: ids follow path order.
            Some((mut v, started)) => {
                v.sort_by(|a, b| a.path.cmp(&b.path));
                (v, started)
            }
            None => {
                let started = std::time::SystemTime::now();
                (walk::sweep(root)?, started)
            }
        };
        let cutoff_ns = racy_cutoff_ns(sweep_started);
        let mut man = Manifest::default();
        let mut map: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (n, meta) in metas.iter().enumerate() {
            if n > 0 && n % 5000 == 0 {
                crate::messages::stderr_line(format_args!("glep: indexed {n} files..."));
            }
            let id = man.add(meta);
            let res = index_file(
                root,
                meta,
                id,
                max_filesize,
                is_racy(meta.mtime_ns, cutoff_ns),
                &mut map,
            );
            let mut flags = res.flags;
            if meta.hidden {
                flags |= FLAG_HIDDEN;
            }
            let entry = &mut man.entries[id as usize];
            entry.flags = flags;
            entry.racy_hash = res.racy_hash;
            if res.untrusted {
                entry.size = u64::MAX;
            }
        }
        man.last_sweep_epoch = now_epoch();
        man.generation = generation;
        postings::write(&dir.join("postings.bin"), &map, generation)?;
        let _ = std::fs::remove_file(dir.join("delta.bin"));
        man.save(&dir.join("manifest.bin"))?;
        let main = Postings::open(&dir.join("postings.bin"))?;
        Ok(Index {
            root: root.to_path_buf(),
            dir,
            manifest: man,
            main: Some(main),
            delta: None,
            read_only: false,
            lock,
            swept_full: true,
            scope_presence: Vec::new(),
        })
    }

    pub fn open_or_build(root: &Path, max_filesize: u64) -> anyhow::Result<Index> {
        Self::open_or_build_swept(root, max_filesize, None)
    }

    /// `open_or_build`; a build indexes `swept` (an unsorted full sweep of
    /// `root` this process already ran, paired with when it started) when
    /// given, instead of sweeping the tree a second time. An existing index
    /// ignores it.
    pub fn open_or_build_swept(
        root: &Path,
        max_filesize: u64,
        swept: Option<(Vec<FileMeta>, std::time::SystemTime)>,
    ) -> anyhow::Result<Index> {
        let dir = root.join(".glep");
        let try_open = || -> anyhow::Result<(Manifest, Postings, Option<Postings>)> {
            let man = Manifest::load(&dir.join("manifest.bin"))?;
            let main = Postings::open(&dir.join("postings.bin"))?;
            anyhow::ensure!(
                main.generation() == man.generation,
                "index generation mismatch (torn write)"
            );
            let delta = match Postings::open(&dir.join("delta.bin")) {
                // A delta from another generation is a leftover; drop it.
                Ok(d) if d.generation() == man.generation => Some(d),
                _ => None,
            };
            Ok((man, main, delta))
        };
        if dir.join("manifest.bin").exists() {
            // Acquire the lock BEFORE reading manifest/postings/delta when we
            // may become a writer: otherwise a concurrent writer could commit
            // a newer manifest or generation between our read and our lock,
            // leaving us with a writable lock over a stale snapshot.
            let (lock, read_only) = Self::acquire_lock(&dir);
            if !read_only {
                if !dir.join("manifest.bin").exists() {
                    return Self::build_locked(root, max_filesize, lock, swept);
                }
                return match try_open() {
                    Ok((man, main, delta)) => Ok(Index {
                        root: root.to_path_buf(),
                        dir,
                        manifest: man,
                        main: Some(main),
                        delta,
                        read_only: false,
                        lock,
                        swept_full: false,
                        scope_presence: Vec::new(),
                    }),
                    Err(e) => {
                        crate::messages::stderr_line(format_args!(
                            "glep: index unreadable ({e}); rebuilding"
                        ));
                        Self::build_locked(root, max_filesize, lock, swept)
                    }
                };
            }
            // Lock is held by another glep (or index dir is read-only): open
            // a consistent read-only snapshot, retrying once in case we hit
            // the writer's atomic-rename window.
            return match try_open().or_else(|_| try_open()) {
                Ok((man, main, delta)) => Ok(Index {
                    root: root.to_path_buf(),
                    dir,
                    manifest: man,
                    main: Some(main),
                    delta,
                    read_only: true,
                    lock: None,
                    swept_full: false,
                    scope_presence: Vec::new(),
                }),
                Err(_) => Err(IndexBusy.into()),
            };
        }
        Self::prepare_dir(&dir)?;
        let (lock, busy) = Self::acquire_lock(&dir);
        if busy {
            if dir.join("manifest.bin").exists() {
                if let Ok((man, main, delta)) = try_open().or_else(|_| try_open()) {
                    return Ok(Index {
                        root: root.to_path_buf(),
                        dir,
                        manifest: man,
                        main: Some(main),
                        delta,
                        read_only: true,
                        lock: None,
                        swept_full: false,
                        scope_presence: Vec::new(),
                    });
                }
            }
            return Err(IndexBusy.into());
        }
        // Re-check under the lock in case another glep finished building
        // before we acquired it.
        if dir.join("manifest.bin").exists() {
            if let Ok((man, main, delta)) = try_open() {
                return Ok(Index {
                    root: root.to_path_buf(),
                    dir,
                    manifest: man,
                    main: Some(main),
                    delta,
                    read_only: false,
                    lock,
                    swept_full: false,
                    scope_presence: Vec::new(),
                });
            }
        }
        Self::build_locked(root, max_filesize, lock, swept)
    }

    /// `include_hidden = false` (the default, matching rg) drops entries
    /// flagged `FLAG_HIDDEN`: files/dirs with a dot-prefixed path
    /// component. `.git`/`.glep` never reach the manifest at all (hard
    /// sweep-time exclusion, see walk.rs), so there is no flag for those to
    /// check here.
    /// Full FileMeta view of live entries (mtimes/sizes as of the last
    /// sweep), for cache building. `hidden` is reconstructed from
    /// FLAG_HIDDEN.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn live_file_metas(&self, include_hidden: bool) -> Vec<crate::walk::FileMeta> {
        self.manifest
            .live_entries()
            .filter(|e| include_hidden || e.flags & FLAG_HIDDEN == 0)
            .map(|e| crate::walk::FileMeta {
                path: e.path.clone(),
                mtime_ns: e.mtime_ns,
                size: e.size,
                hidden: e.flags & FLAG_HIDDEN != 0,
            })
            .collect()
    }

    #[cfg(test)]
    pub fn live_files(&self, include_hidden: bool) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self
            .manifest
            .live_entries()
            .filter(|e| include_hidden || e.flags & FLAG_HIDDEN == 0)
            .map(|e| e.path.clone())
            .collect();
        v.sort();
        v
    }

    /// Whether the tree holds any indexable file under `prefix` (hidden
    /// files included). A directory operand without one is something the
    /// index cannot serve: an ignored or symlinked directory, or a
    /// spelling that differs from the one on disk. Answered from the last
    /// scoped sweep when it covered `prefix`, else from the manifest.
    pub fn has_files_under(&self, prefix: &Path) -> bool {
        if let Some((_, has)) = self.scope_presence.iter().find(|(p, _)| p == prefix) {
            return *has;
        }
        self.manifest
            .live_entries()
            .any(|e| e.path.starts_with(prefix))
    }

    /// Every live file, split by `FLAG_HIDDEN` into (plain, hidden), both
    /// path-sorted: rg may still show a hidden-flagged file (below a
    /// hidden operand, or whitelisted by -g/-t), so the query layer
    /// decides per file. With `include_hidden` every file is plain.
    /// `under` keeps only the files below one of those directories (None
    /// keeps every file), so a scoped listing never clones and sorts the
    /// whole tree's paths.
    pub fn live_files_split(
        &self,
        include_hidden: bool,
        under: Option<&[PathBuf]>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let ids: Vec<u32> = self
            .manifest
            .live_entries()
            .filter(|e| under.is_none_or(|dirs| dirs.iter().any(|d| e.path.starts_with(d))))
            .map(|e| e.id)
            .collect();
        self.split_hidden(ids, include_hidden)
    }

    /// Sorted, deduplicated paths for `ids`, split into (plain, hidden)
    /// unless `include_hidden`.
    fn split_hidden(
        &self,
        mut ids: Vec<u32>,
        include_hidden: bool,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        ids.retain(|&id| self.is_live(id));
        let mut plain = Vec::with_capacity(ids.len());
        let mut hidden = Vec::new();
        for id in ids {
            let e = &self.manifest.entries[id as usize];
            if !include_hidden && e.flags & FLAG_HIDDEN != 0 {
                hidden.push(e.path.clone());
            } else {
                plain.push(e.path.clone());
            }
        }
        for v in [&mut plain, &mut hidden] {
            v.sort();
            v.dedup();
        }
        (plain, hidden)
    }

    /// Every spelling `case` looks `tri` up as.
    fn lookup_variants(tri: u32, case: Case) -> Vec<u32> {
        match case {
            Case::Sensitive => vec![tri],
            Case::Ascii => trigram::case_variants(tri),
            Case::Unicode => trigram::fold_variants(tri),
        }
    }

    fn segments(&self) -> impl Iterator<Item = &Postings> {
        [self.main.as_ref(), self.delta.as_ref()]
            .into_iter()
            .flatten()
    }

    fn postings_for(&self, tri: u32, case: Case) -> Vec<u32> {
        let mut ids = Vec::new();
        for t in Self::lookup_variants(tri, case) {
            for seg in self.segments() {
                if let Some(v) = seg.lookup(t) {
                    ids.extend(v);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Total stored blob bytes of `tri`'s postings, every spelling `case`
    /// looks it up as, main and delta, without decoding any of them: 0
    /// when no indexed file holds the trigram.
    fn postings_len(&self, tri: u32, case: Case) -> usize {
        Self::lookup_variants(tri, case)
            .into_iter()
            .map(|t| self.segments().map(|seg| seg.blob_len(t)).sum::<usize>())
            .sum()
    }

    /// Narrow `acc` (ascending, unique) to the ids `tri`'s postings hold,
    /// under any spelling `case` looks it up as, main and delta. Each
    /// stored blob is merged against `acc` as it decodes, so no list is
    /// materialized and none decodes past `acc`'s last id. A blob that
    /// fails to decode before then counts as empty, as `Postings::lookup`
    /// treats it.
    fn retain_postings(&self, acc: &mut Vec<u32>, tri: u32, case: Case) {
        let mut hits = Vec::with_capacity(acc.len());
        let mut sources = 0;
        for t in Self::lookup_variants(tri, case) {
            for seg in self.segments() {
                let Some(blob) = seg.blob(t) else {
                    continue;
                };
                sources += 1;
                let before = hits.len();
                if postings::intersect_blob(acc, blob, &mut hits).is_err() {
                    hits.truncate(before);
                    postings::report_corrupt();
                }
            }
        }
        if sources > 1 {
            // Several spellings or segments: their hits interleave.
            hits.sort_unstable();
            hits.dedup();
        }
        *acc = hits;
    }

    fn is_live(&self, id: u32) -> bool {
        self.manifest
            .entries
            .get(id as usize)
            .is_some_and(|e| e.flags & FLAG_DEAD == 0)
    }

    /// `include_hidden = false` (the default, matching rg) drops candidates
    /// flagged `FLAG_HIDDEN` after narrowing by plan, so both the `All` and
    /// `Groups` arms (trigram postings carry no hidden bit of their own)
    /// are covered by one filter rather than two.
    ///
    /// Oversized files carry no trigram postings, so they can never be
    /// narrowed by a plan; they are unconditional live-scan candidates in
    /// both arms. `FLAG_SKIP_BINARY` files join them only when
    /// `search_binary` is set (-a/--binary, --null-data, a non-UTF-8
    /// -E): under the default quit detection a binary file can never emit
    /// output, so excluding it is a pure win (rg walks the file and quits
    /// at the first NUL instead; observably identical).
    #[cfg(test)]
    pub fn candidates(
        &self,
        plan: &Plan,
        case: Case,
        include_hidden: bool,
        search_binary: bool,
    ) -> Vec<PathBuf> {
        let mut ids = self.candidate_ids(plan, case, search_binary);
        ids.retain(|&id| self.is_live(id));
        if !include_hidden {
            ids.retain(|&id| self.manifest.entries[id as usize].flags & FLAG_HIDDEN == 0);
        }
        let mut paths: Vec<PathBuf> = ids
            .iter()
            .map(|&id| self.manifest.entries[id as usize].path.clone())
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    /// `candidates`, split by `FLAG_HIDDEN` like `live_files_split`.
    pub fn candidates_split(
        &self,
        plan: &Plan,
        case: Case,
        include_hidden: bool,
        search_binary: bool,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let ids = self.candidate_ids(plan, case, search_binary);
        self.split_hidden(ids, include_hidden)
    }

    fn candidate_ids(&self, plan: &Plan, case: Case, search_binary: bool) -> Vec<u32> {
        match plan {
            Plan::All => self
                .manifest
                .live_entries()
                .filter(|e| search_binary || e.flags & FLAG_SKIP_BINARY == 0)
                .map(|e| e.id)
                .collect(),
            Plan::Groups(groups) => {
                let mut union: Vec<u32> = Vec::new();
                for group in groups {
                    // Rarest first, by stored blob size (nothing decoded):
                    // the narrowest list starts the intersection, and a
                    // group holding an absent trigram matches no indexed
                    // file, so it is skipped before decoding anything.
                    let mut by_size: Vec<(usize, u32)> = group
                        .iter()
                        .map(|&t| (self.postings_len(t, case), t))
                        .collect();
                    by_size.sort_unstable();
                    let Some(&(smallest, rarest)) = by_size.first() else {
                        continue;
                    };
                    if smallest == 0 {
                        continue;
                    }
                    let mut acc = self.postings_for(rarest, case);
                    for &(_, t) in &by_size[1..] {
                        if acc.is_empty() {
                            break;
                        }
                        self.retain_postings(&mut acc, t, case);
                    }
                    union.extend(acc);
                }
                // Skip-flagged text files (oversized, UTF-16 BOM) were
                // never indexed; always scan them. Binary files too, when
                // the caller can surface them.
                union.extend(
                    self.manifest
                        .live_entries()
                        .filter(|e| {
                            e.flags & (FLAG_SKIP_TOO_LARGE | FLAG_TRANSCODE) != 0
                                || (search_binary && e.flags & FLAG_SKIP_BINARY != 0)
                        })
                        .map(|e| e.id),
                );
                union.sort_unstable();
                union.dedup();
                union
            }
        }
    }

    /// Live files rg would detect as binary under quit detection without
    /// finding a match first when it reads them whole: a NUL in the first
    /// buffer (`FLAG_SKIP_BINARY`) or later (`FLAG_NUL_LATE`). Hidden
    /// files are included; callers intersect with their own file sets.
    pub fn binary_files(&self) -> std::collections::HashSet<PathBuf> {
        self.manifest
            .live_entries()
            .filter(|e| e.flags & (FLAG_SKIP_BINARY | FLAG_NUL_LATE) != 0)
            .map(|e| e.path.clone())
            .collect()
    }

    /// Live entries whose names carry a compressed extension (`-z`).
    /// Compressed files are always candidate-side (their indexed
    /// trigrams are compressed bytes, useless for narrowing decoded
    /// content), so all of them join the scan set when -z is active.
    /// Currently only gzip is supported; other extensions get scanned
    /// raw (binary-quit finds nothing, same as -z off).
    /// Split by `FLAG_HIDDEN` like `live_files_split`.
    pub fn zip_candidates_split(&self, include_hidden: bool) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let ids: Vec<u32> = self
            .manifest
            .live_entries()
            .filter(|e| e.path.extension().is_some_and(|x| x == "gz"))
            .map(|e| e.id)
            .collect();
        self.split_hidden(ids, include_hidden)
    }

    /// See the `swept_full` field. Before any update this holds only for
    /// an index this process just built, whose freshness sweep would
    /// repeat the build's own sweep: queries skip it.
    pub fn swept_full(&self) -> bool {
        self.swept_full
    }

    pub fn update(&mut self, max_filesize: u64, ttl_secs: u64) -> anyhow::Result<Vec<PathBuf>> {
        self.update_impl(max_filesize, ttl_secs, None, None)
    }

    /// Same as `update`, but records sweep_walk/sweep_diff/index_write
    /// stages on the given Timings. Kept as a sibling method (rather than
    /// growing `update`'s signature) so existing callers and tests are
    /// untouched.
    pub fn update_timed(
        &mut self,
        max_filesize: u64,
        ttl_secs: u64,
        timings: &mut Timings,
    ) -> anyhow::Result<Vec<PathBuf>> {
        self.update_impl(max_filesize, ttl_secs, None, Some(timings))
    }

    /// Scoped update: like `update_timed` but sweeps only `scope`
    /// subtrees (index-relative path filters). Manifest entries outside
    /// the scope keep their existing data untouched: they can be stale,
    /// but they are also never consulted by the scoped query. A full
    /// sweep within the ttl already verified the scope, so the scoped
    /// sweep is skipped too; but the global sweep epoch is only bumped for
    /// unscoped (full) sweeps: a scoped sweep must not suppress the
    /// freshness sweep a later unscoped query needs (ttl correctness).
    pub fn update_scoped(
        &mut self,
        max_filesize: u64,
        ttl_secs: u64,
        scope: &[PathBuf],
        timings: &mut Timings,
    ) -> anyhow::Result<Vec<PathBuf>> {
        self.update_impl(max_filesize, ttl_secs, Some(scope), Some(timings))
    }

    fn update_impl(
        &mut self,
        max_filesize: u64,
        ttl_secs: u64,
        scope: Option<&[PathBuf]>,
        mut timings: Option<&mut Timings>,
    ) -> anyhow::Result<Vec<PathBuf>> {
        // The epoch marks "the whole tree was verified as of epoch", which
        // covers every scope too: within the ttl no sweep runs, scoped or
        // not. Only a full sweep sets it (below), since a scoped sweep
        // leaves the other subtrees unverified.
        let scope: Option<&[PathBuf]> =
            scope.filter(|s| !s.is_empty() && !s.iter().any(|p| p.as_os_str().is_empty()));
        let scoped = scope.is_some();
        if ttl_secs > 0 && now_epoch().saturating_sub(self.manifest.last_sweep_epoch) <= ttl_secs {
            return Ok(Vec::new());
        }
        let sweep_started = std::time::SystemTime::now();
        let cutoff_ns = racy_cutoff_ns(sweep_started);
        let swept = match scope {
            Some(s) => walk::sweep_scoped_unsorted(&self.root, s)?,
            None => walk::sweep_unsorted(&self.root)?,
        };
        if let Some(s) = scope {
            self.scope_presence = s
                .iter()
                .map(|p| (p.clone(), swept.iter().any(|m| m.path.starts_with(p))))
                .collect();
        }
        if let Some(t) = &mut timings {
            t.stage("sweep_walk");
        }
        // For a scoped sweep only manifest entries inside the scope are
        // candidates for tombstoning or refresh; everything outside is
        // untouched (it simply wasn't looked at).
        let in_scope =
            |p: &Path| -> bool { scope.is_none_or(|s| s.iter().any(|pre| p.starts_with(pre))) };
        // Parallel sharded diff (replaces the old two-HashMap serial pass,
        // ~28ms on a kernel-scale tree). Three phases:
        //   0. build live-id maps sharded by path hash, in parallel;
        //   1. classify every swept file against its shard, in parallel,
        //      marking seen manifest entries atomically;
        //   2. dead = live entries never marked seen.
        // Unchanged files touch nothing but an atomic store; fresh and
        // changed ids come out of phase 1 per shard. Every path is hashed
        // exactly once, as bytes (see `PathKey`).
        let n_shards = rayon::current_num_threads().max(1).next_power_of_two();
        let shard_mask = n_shards - 1;
        // Phase 0a: key every live in-scope entry, in parallel.
        let keyed: Vec<(PathKey, &manifest::FileEntry)> = self
            .manifest
            .entries
            .par_iter()
            .filter(|e| e.flags & manifest::FLAG_DEAD == 0 && in_scope(&e.path))
            .map(|e| (PathKey::new(&e.path), e))
            .collect();
        // Phase 0b: build each shard's lookup map in parallel, each from
        // its own keys only, so no HashMap is ever shared or mutated
        // concurrently.
        // An even share plus headroom, so no shard map rehashes.
        let per_shard = keyed.len() / n_shards;
        let shard_maps: Vec<PathMap> = (0..n_shards)
            .into_par_iter()
            .map(|shard| {
                let mut map = PathMap::with_capacity_and_hasher(
                    per_shard + per_shard / 4 + 16,
                    Default::default(),
                );
                map.extend(
                    keyed
                        .iter()
                        .filter(|(k, _)| k.shard(shard_mask) == shard)
                        .copied(),
                );
                map
            })
            .collect();
        // seen flags for dead detection: 1 = present on disk unchanged or
        // changed-in-place (either way, not deleted)
        let seen: Vec<std::sync::atomic::AtomicU8> = self
            .manifest
            .entries
            .iter()
            .map(|_| std::sync::atomic::AtomicU8::new(0))
            .collect();
        use rayon::prelude::*;
        let mut fresh: Vec<FileMeta> = Vec::new(); // new or changed (order irrelevant)
        let mut changed_old_ids: Vec<u32> = Vec::new();
        // Unchanged files whose hidden flag the sweep now computes
        // differently: an ignore file gained or lost the `!` rule that
        // rescues them, which touches neither the file nor its mtime.
        let mut hidden_flips: Vec<(u32, bool)> = Vec::new();
        // Previously racy entries whose content verified unchanged and whose
        // mtime is now strictly older than the racy window: clear `racy_hash`
        // so future sweeps need no content read.
        let mut racy_clears: Vec<u32> = Vec::new();
        {
            let root = &self.root;
            let chunk = (swept.len() / n_shards / 2).max(1024);
            type Diff = (Vec<FileMeta>, Vec<u32>, Vec<(u32, bool)>, Vec<u32>);
            let results: Vec<Diff> = swept
                .par_chunks(chunk)
                .map(|metas| {
                    let mut my_fresh = Vec::new();
                    let mut my_changed = Vec::new();
                    let mut my_flips = Vec::new();
                    let mut my_clears = Vec::new();
                    for meta in metas {
                        let key = PathKey::new(&meta.path);
                        match shard_maps[key.shard(shard_mask)].get(&key) {
                            Some(e) => {
                                seen[e.id as usize].store(1, std::sync::atomic::Ordering::Relaxed);
                                let mut changed =
                                    e.mtime_ns != meta.mtime_ns || e.size != meta.size;
                                if !changed {
                                    if let Some(expected_hash) = e.racy_hash {
                                        match std::fs::read(root.join(&meta.path)) {
                                            Ok(bytes)
                                                if bytes.len() as u64 == meta.size
                                                    && content_hash(&bytes) == expected_hash =>
                                            {
                                                if !is_racy(meta.mtime_ns, cutoff_ns) {
                                                    my_clears.push(e.id);
                                                }
                                            }
                                            _ => changed = true,
                                        }
                                    }
                                }
                                if changed {
                                    my_fresh.push(meta.clone());
                                    my_changed.push(e.id);
                                } else if (e.flags & FLAG_HIDDEN != 0) != meta.hidden {
                                    my_flips.push((e.id, meta.hidden));
                                }
                            }
                            None => my_fresh.push(meta.clone()), // brand new
                        }
                    }
                    (my_fresh, my_changed, my_flips, my_clears)
                })
                .collect();
            for (f, c, h, r) in results {
                fresh.extend(f);
                changed_old_ids.extend(c);
                hidden_flips.extend(h);
                racy_clears.extend(r);
            }
        }
        let dead_ids: Vec<u32> = self
            .manifest
            .entries
            .iter()
            .filter(|e| {
                e.flags & manifest::FLAG_DEAD == 0
                    && seen[e.id as usize].load(std::sync::atomic::Ordering::Relaxed) == 0
                    && in_scope(&e.path)
            })
            .map(|e| e.id)
            .collect();
        if let Some(t) = &mut timings {
            t.stage("sweep_diff");
        }
        // The flags are what queries read, so they flip in memory even
        // when the manifest cannot be written (read-only mode).
        for &(id, hidden) in &hidden_flips {
            let flags = &mut self.manifest.entries[id as usize].flags;
            if hidden {
                *flags |= FLAG_HIDDEN;
            } else {
                *flags &= !FLAG_HIDDEN;
            }
        }
        for &id in &racy_clears {
            self.manifest.entries[id as usize].racy_hash = None;
        }

        if self.read_only {
            // Nothing is written, but this query must not see what the
            // sweep found gone: a deleted file's entry and a changed
            // file's old one die in memory, as the hidden flips above
            // change there. Changed files come back as `fresh` paths,
            // which the caller searches live.
            for &id in dead_ids.iter().chain(&changed_old_ids) {
                self.manifest.entries[id as usize].flags |= manifest::FLAG_DEAD;
            }
            if let Some(t) = &mut timings {
                t.stage("index_write");
            }
            return Ok(fresh.into_iter().map(|m| m.path).collect());
        }
        if fresh.is_empty() && dead_ids.is_empty() {
            // Flipped hidden flags and cleared racy flags must persist: later
            // queries trust them.
            let mut save = !hidden_flips.is_empty() || !racy_clears.is_empty();
            // Only a full sweep may advance the freshness epoch.
            if !scoped {
                self.manifest.last_sweep_epoch = now_epoch();
                self.swept_full = true;
                // The persisted epoch is consumed solely by ttl checks; skip
                // the write when ttl is unused so a no-op query stays
                // write-free. A later process may then see a slightly stale
                // epoch, which can only cause an extra sweep, never a
                // missed one.
                save |= ttl_secs > 0;
            }
            if save {
                self.manifest.save(&self.dir.join("manifest.bin"))?;
            }
            if let Some(t) = &mut timings {
                t.stage("index_write");
            }
            return Ok(Vec::new());
        }

        for id in dead_ids.into_iter().chain(changed_old_ids) {
            self.manifest.entries[id as usize].flags |= manifest::FLAG_DEAD;
        }
        let mut map: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        if let Some(delta) = &self.delta {
            for (tri, ids) in delta.iter_all() {
                map.insert(tri, ids);
            }
        }
        for meta in &fresh {
            let id = self.manifest.add(meta);
            let res = index_file(
                &self.root,
                meta,
                id,
                max_filesize,
                is_racy(meta.mtime_ns, cutoff_ns),
                &mut map,
            );
            let mut flags = res.flags;
            if meta.hidden {
                flags |= FLAG_HIDDEN;
            }
            let entry = &mut self.manifest.entries[id as usize];
            entry.flags = flags;
            entry.racy_hash = res.racy_hash;
            if res.untrusted {
                entry.size = u64::MAX;
            }
        }
        for ids in map.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        postings::write(&self.dir.join("delta.bin"), &map, self.manifest.generation)?;
        if !scoped {
            self.manifest.last_sweep_epoch = now_epoch();
            self.swept_full = true;
        }
        self.manifest.save(&self.dir.join("manifest.bin"))?;
        self.delta = Some(Postings::open(&self.dir.join("delta.bin"))?);

        // Compaction: delta grew past a tenth of main. Full rebuild is the
        // simple, correct v1 compaction strategy. Scoped updates skip the
        // trigger: their delta contribution is bounded by the scope, and a
        // rebuild would sweep the whole tree, defeating the point. The
        // next full sweep still compacts.
        let main_size = std::fs::metadata(self.dir.join("postings.bin"))
            .map(|m| m.len())
            .unwrap_or(0);
        let delta_size = std::fs::metadata(self.dir.join("delta.bin"))
            .map(|m| m.len())
            .unwrap_or(0);
        if !scoped && main_size > 0 && delta_size > main_size / 10 {
            // Rebuild under the lock this update already holds.
            let lock = self.lock.take();
            *self = Index::build_locked(&self.root.clone(), max_filesize, lock, None)?;
        }
        if let Some(t) = &mut timings {
            t.stage("index_write");
        }
        Ok(Vec::new())
    }

    #[cfg(test)]
    fn has_delta(&self) -> bool {
        self.delta.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello world").unwrap();
        std::fs::write(dir.path().join("b.txt"), "goodbye world").unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"\x00\x01binary").unwrap();
        std::fs::write(dir.path().join("big.txt"), "x".repeat(100)).unwrap();
        dir
    }

    #[test]
    fn build_indexes_text_flags_binary_and_oversized() {
        let dir = corpus();
        let idx = Index::build(dir.path(), 50).unwrap(); // 50-byte cap: big.txt skipped
        assert!(dir.path().join(".glep/manifest.bin").exists());
        assert!(dir.path().join(".glep/postings.bin").exists());
        // index dir self-ignores so git never tracks it
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".glep/.gitignore")).unwrap(),
            "*\n"
        );
        let by_path = |p: &str| {
            idx.manifest
                .entries
                .iter()
                .find(|e| e.path.to_string_lossy() == p)
                .unwrap()
                .clone()
        };
        assert_eq!(by_path("a.txt").flags, 0);
        assert_eq!(by_path("bin.dat").flags, manifest::FLAG_SKIP_BINARY);
        assert_eq!(by_path("big.txt").flags, manifest::FLAG_SKIP_TOO_LARGE);
        let files = idx.live_files(false);
        assert_eq!(files.len(), 4);
    }

    /// The binary sniff covers the searcher's whole first buffer: a NUL
    /// anywhere in the first 64 KB marks the file binary, a later NUL
    /// only sets FLAG_NUL_LATE (the file stays indexed: rg prints its
    /// matches before the NUL). UTF-16 BOM files are never indexed and
    /// always scanned (FLAG_TRANSCODE): rg transcodes them as text.
    #[test]
    fn binary_flags_follow_the_searchers_first_buffer() {
        let dir = corpus();
        let mut u16le = vec![0xFF, 0xFE];
        for b in "needle utf16\n".bytes() {
            u16le.extend_from_slice(&[b, 0]);
        }
        std::fs::write(dir.path().join("u16.txt"), &u16le).unwrap();
        let mut u16be = vec![0xFE, 0xFF];
        for b in "needle utf16\n".bytes() {
            u16be.extend_from_slice(&[0, b]);
        }
        std::fs::write(dir.path().join("u16be.txt"), &u16be).unwrap();
        let mut mid = b"needle mid\n".to_vec();
        mid.extend(std::iter::repeat_n(b'x', 20_000));
        mid.extend_from_slice(b"\n\x00\n");
        std::fs::write(dir.path().join("mid.txt"), &mid).unwrap();
        let mut late = b"needle late\n".to_vec();
        late.extend(std::iter::repeat_n(b'y', 70_000));
        late.extend_from_slice(b"\n\x00\n");
        std::fs::write(dir.path().join("late.txt"), &late).unwrap();
        let idx = Index::build(dir.path(), 1_048_576).unwrap();
        let flags = |p: &str| {
            idx.manifest
                .entries
                .iter()
                .find(|e| e.path.to_string_lossy() == p)
                .unwrap()
                .flags
        };
        assert_eq!(flags("u16.txt"), manifest::FLAG_TRANSCODE);
        assert_eq!(flags("u16be.txt"), manifest::FLAG_TRANSCODE);
        assert_eq!(flags("mid.txt"), manifest::FLAG_SKIP_BINARY);
        assert_eq!(flags("late.txt"), manifest::FLAG_NUL_LATE);
        let plan = crate::plan::build("needle", true, Case::Sensitive);
        let c = idx.candidates(&plan, Case::Sensitive, false, false);
        for p in ["u16.txt", "u16be.txt", "late.txt"] {
            assert!(c.contains(&PathBuf::from(p)), "{p} must be a candidate");
        }
        assert!(!c.contains(&PathBuf::from("mid.txt")));
        let bin = idx.binary_files();
        for p in ["bin.dat", "mid.txt", "late.txt"] {
            assert!(bin.contains(Path::new(p)), "{p} is binary to rg");
        }
        assert!(!bin.contains(Path::new("u16.txt")));
        assert!(!bin.contains(Path::new("a.txt")));
    }

    #[test]
    fn open_or_build_reopens_existing() {
        let dir = corpus();
        Index::build(dir.path(), 1_048_576).unwrap();
        let idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(!idx.read_only);
        assert_eq!(idx.live_files(false).len(), 4);
    }

    #[test]
    fn corrupt_index_rebuilds() {
        let dir = corpus();
        Index::build(dir.path(), 1_048_576).unwrap();
        std::fs::write(dir.path().join(".glep/postings.bin"), b"garbage").unwrap();
        let idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert_eq!(idx.live_files(false).len(), 4);
    }

    #[test]
    fn generation_mismatch_triggers_rebuild() {
        let dir = corpus();
        Index::build(dir.path(), 1_048_576).unwrap();
        // Tear the pair: stamp the manifest with a different generation.
        let mpath = dir.path().join(".glep/manifest.bin");
        let mut man = manifest::Manifest::load(&mpath).unwrap();
        man.generation ^= 0xdead_beef;
        man.save(&mpath).unwrap();
        let idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert_eq!(idx.live_files(false).len(), 4);
        let man2 = manifest::Manifest::load(&mpath).unwrap();
        let post = postings::Postings::open(&dir.path().join(".glep/postings.bin")).unwrap();
        assert_eq!(man2.generation, post.generation());
    }

    #[test]
    fn stale_delta_is_ignored_matching_delta_attaches() {
        let dir = corpus();
        Index::build(dir.path(), 1_048_576).unwrap();
        let mut map = std::collections::BTreeMap::new();
        map.insert(0x0061_6263u32, vec![0u32]);

        // Stale generation: delta must be dropped.
        postings::write(&dir.path().join(".glep/delta.bin"), &map, 12345).unwrap();
        let idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(!idx.has_delta());
        assert_eq!(idx.live_files(false).len(), 4);
        drop(idx);

        // Matching generation: delta must attach.
        let man = manifest::Manifest::load(&dir.path().join(".glep/manifest.bin")).unwrap();
        postings::write(&dir.path().join(".glep/delta.bin"), &map, man.generation).unwrap();
        let idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(idx.has_delta());
    }

    #[test]
    fn update_scoped_only_sweeps_in_scope() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let other_dir = dir.path().join("other");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(src_dir.join("a.txt"), "scopedneedle a").unwrap();
        std::fs::write(other_dir.join("b.txt"), "scopedneedle b").unwrap();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();

        // Change a file inside scope and outside scope.
        std::fs::write(src_dir.join("a.txt"), "scopedneedle v2x a").unwrap();
        std::fs::write(other_dir.join("b.txt"), "scopedneedle b v2x").unwrap();
        std::fs::write(other_dir.join("c.txt"), "scopedneedle c new").unwrap();

        let mut timings = Timings::new();
        let scope = vec![std::path::PathBuf::from("src")];
        idx.update_scoped(1_048_576, 0, &scope, &mut timings)
            .unwrap();
        // The in-scope change is now indexed (fresh files join the delta).
        let plan = crate::plan::build("v2x a", true, Case::Sensitive);
        let c = idx.candidates(&plan, Case::Sensitive, false, false);
        assert_eq!(c, vec![std::path::PathBuf::from("src/a.txt")]);
        // Out-of-scope changes were never looked at: b.txt's new
        // contents are NOT a candidate (still stale, which is sound,
        // since a scoped query never returns it anyway).
        let plan2 = crate::plan::build("b v2x", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan2, Case::Sensitive, false, false)
            .is_empty());
        // A scoped sweep never certifies the whole tree.
        drop(idx);
        let mut reopened = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        reopened
            .update_scoped(1_048_576, 0, &scope, &mut timings)
            .unwrap();
        assert!(!reopened.swept_full());
    }

    #[test]
    fn update_scoped_tombstones_only_in_scope() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("other")).unwrap();
        std::fs::write(dir.path().join("src/gone.txt"), "tombneedle").unwrap();
        std::fs::write(dir.path().join("other/gone.txt"), "tombneedle").unwrap();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        std::fs::remove_file(dir.path().join("src/gone.txt")).unwrap();
        std::fs::remove_file(dir.path().join("other/gone.txt")).unwrap();
        let mut timings = Timings::new();
        idx.update_scoped(
            1_048_576,
            0,
            &[std::path::PathBuf::from("src")],
            &mut timings,
        )
        .unwrap();
        let live = idx.live_files(false);
        assert!(!live.contains(&std::path::PathBuf::from("src/gone.txt")));
        // outside the scope: untouched (stale until the next full sweep)
        assert!(live.contains(&std::path::PathBuf::from("other/gone.txt")));
        idx.update(1_048_576, 0).unwrap();
        assert!(!idx
            .live_files(false)
            .contains(&std::path::PathBuf::from("other/gone.txt")));
    }

    #[test]
    fn update_scoped_respects_parent_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "*.ign\nignored_dir/\n").unwrap();
        std::fs::write(src_dir.join("x.ign"), "no").unwrap();
        std::fs::write(src_dir.join("x.txt"), "yes").unwrap();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        let mut timings = Timings::new();
        // A new ignored file inside scope must NOT appear (parent
        // .gitignore still applies to the scoped subtree).
        std::fs::write(src_dir.join("y.ign"), "new ignored").unwrap();
        std::fs::write(src_dir.join("y.txt"), "new visible").unwrap();
        idx.update_scoped(
            1_048_576,
            0,
            &[std::path::PathBuf::from("src")],
            &mut timings,
        )
        .unwrap();
        // y.txt is indexed; the ignored y.ign was never swept.
        let plan = crate::plan::build("new visible", true, Case::Sensitive);
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, false, false),
            vec![std::path::PathBuf::from("src/y.txt")]
        );
        let plan2 = crate::plan::build("new ignored", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan2, Case::Sensitive, false, false)
            .is_empty());
        // An ignored directory named as the scope stays out of the index
        // entirely: the scoped sweep is the full sweep restricted to the
        // scope, never a walk rooted inside an ignored tree.
        std::fs::create_dir_all(dir.path().join("ignored_dir")).unwrap();
        std::fs::write(dir.path().join("ignored_dir/z.txt"), "inside ignored").unwrap();
        idx.update_scoped(
            1_048_576,
            0,
            &[std::path::PathBuf::from("ignored_dir")],
            &mut timings,
        )
        .unwrap();
        assert!(!idx
            .live_files(true)
            .iter()
            .any(|p| p.starts_with("ignored_dir")));
    }

    /// Adding or removing the `!` rule that rescues a dotfile flips its
    /// hidden flag on the next sweep, in place: the file keeps its entry
    /// and postings (no rebuild, no reindex), and a read-only pass flips
    /// it for its own queries too.
    #[test]
    fn hidden_flag_follows_whitelist_edits() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..200 {
            let words: String = (0..30).map(|k| format!("w{i}x{k}y ")).collect();
            std::fs::write(dir.path().join(format!("f{i:03}.txt")), words).unwrap();
        }
        std::fs::write(dir.path().join(".env"), "token").unwrap();
        std::fs::write(dir.path().join(".gitignore"), "!.env\n").unwrap();
        Index::build(dir.path(), 1_048_576).unwrap();
        let mut idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        let env = |idx: &Index| {
            let e = idx
                .manifest
                .live_entries()
                .find(|e| e.path == Path::new(".env"))
                .unwrap();
            (e.id, e.flags & FLAG_HIDDEN != 0)
        };
        let (id, hidden) = env(&idx);
        assert!(!hidden, "whitelisted at build time");
        // A different size from "!.env\n": the sweep detects changes by
        // (mtime, size), and a same-size rewrite inside one filesystem
        // clock tick would look unchanged (see the racy-mtime issue).
        std::fs::write(dir.path().join(".gitignore"), "*.log\n*.tmp\n").unwrap();
        idx.update(1_048_576, 0).unwrap();
        assert!(idx.has_delta(), "one edited file must not compact");
        assert_eq!(env(&idx), (id, true), "rule removed: hidden, same entry");
        let reopened = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert_eq!(env(&reopened), (id, true), "the flip was saved");
        std::fs::write(dir.path().join(".gitignore"), "!.env\n").unwrap();
        let mut ro = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        ro.read_only = true;
        ro.update(1_048_576, 0).unwrap();
        assert_eq!(env(&ro), (id, false), "read-only pass flips in memory");
        idx.update(1_048_576, 0).unwrap();
        assert_eq!(env(&idx), (id, false), "rule restored: visible again");
    }

    /// A build from a sweep the caller already ran is the build that
    /// sweeps for itself: the same entries, ids, flags and postings. A
    /// fresh build is authoritative (swept_full, so queries skip the
    /// freshness sweep it would repeat); an opened index is not.
    #[test]
    fn a_build_from_a_presweep_matches_a_plain_build() {
        let a = corpus();
        let b = corpus();
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
            std::fs::write(dir.path().join("sub/deep/z.txt"), "hello deep").unwrap();
            std::fs::write(dir.path().join("sub/.dot"), "hello dot").unwrap();
        }
        let plain = Index::build(a.path(), 1_048_576).unwrap();
        let sweep_started = std::time::SystemTime::now();
        let mut swept = walk::sweep_unsorted(b.path()).unwrap();
        swept.reverse();
        let pre =
            Index::open_or_build_swept(b.path(), 1_048_576, Some((swept, sweep_started))).unwrap();
        assert!(plain.swept_full() && pre.swept_full());
        let entries = |idx: &Index| -> Vec<(u32, PathBuf, u64, u8)> {
            idx.manifest
                .entries
                .iter()
                .map(|e| (e.id, e.path.clone(), e.size, e.flags))
                .collect()
        };
        assert_eq!(entries(&plain), entries(&pre));
        for pat in ["hello", "world", "deep"] {
            let plan = crate::plan::build(pat, true, Case::Sensitive);
            assert_eq!(
                plain.candidates(&plan, Case::Sensitive, true, false),
                pre.candidates(&plan, Case::Sensitive, true, false),
                "{pat}"
            );
        }
        // An existing index ignores the presweep.
        drop(pre);
        let reopened = Index::open_or_build_swept(
            b.path(),
            1_048_576,
            Some((Vec::new(), std::time::SystemTime::now())),
        )
        .unwrap();
        assert!(!reopened.swept_full());
        assert_eq!(entries(&reopened), entries(&plain));
    }

    /// The detached build fills in a missing index only: once the
    /// manifest exists, or while another glep holds the lock, it builds
    /// nothing.
    #[test]
    fn build_if_missing_builds_a_missing_index_only() {
        let dir = corpus();
        assert!(Index::build_if_missing(dir.path(), 1_048_576).unwrap());
        let mpath = dir.path().join(".glep/manifest.bin");
        let before = std::fs::read(&mpath).unwrap();
        std::fs::write(dir.path().join("c.txt"), "new file").unwrap();
        assert!(!Index::build_if_missing(dir.path(), 1_048_576).unwrap());
        assert_eq!(std::fs::read(&mpath).unwrap(), before);

        let dir = corpus();
        let held = Index::build(dir.path(), 1_048_576).unwrap();
        std::fs::remove_file(dir.path().join(".glep/manifest.bin")).unwrap();
        assert!(!Index::build_if_missing(dir.path(), 1_048_576).unwrap());
        assert!(!dir.path().join(".glep/manifest.bin").exists());
        drop(held);
        assert!(Index::build_if_missing(dir.path(), 1_048_576).unwrap());
        assert_eq!(
            Index::open_or_build(dir.path(), 1_048_576)
                .unwrap()
                .live_files(false)
                .len(),
            4
        );
    }

    /// A query spawns a background build only when one could start: the
    /// index dir (with its self-ignore) and lock file can be created, and
    /// no other glep holds the lock. The probe never keeps the lock.
    #[cfg(unix)]
    #[test]
    fn can_build_needs_a_writable_index_dir_and_a_free_lock() {
        let dir = corpus();
        assert!(Index::can_build(dir.path()));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".glep/.gitignore")).unwrap(),
            "*\n"
        );
        assert!(Index::can_build(dir.path()), "the probe kept the lock");
        let held = Index::build(dir.path(), 1_048_576).unwrap();
        assert!(!Index::can_build(dir.path()));
        drop(held);
        assert!(Index::can_build(dir.path()));

        let blocked = corpus();
        std::fs::write(blocked.path().join(".glep"), "not a directory").unwrap();
        assert!(!Index::can_build(blocked.path()));
    }

    #[test]
    fn swept_full_tracks_authoritative_sweeps() {
        let dir = corpus();
        Index::build(dir.path(), 1_048_576).unwrap();
        let mut idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(!idx.swept_full(), "an opened index is not yet verified");
        idx.update(1_048_576, 3600).unwrap(); // within ttl: skipped
        assert!(!idx.swept_full(), "a ttl-skipped sweep certifies nothing");
        idx.update(1_048_576, 0).unwrap();
        assert!(idx.swept_full());
    }

    #[test]
    fn candidates_narrow_by_trigram() {
        let dir = corpus();
        let idx = Index::build(dir.path(), 1_048_576).unwrap();
        let plan = crate::plan::build("hello", true, Case::Sensitive);
        let c = idx.candidates(&plan, Case::Sensitive, false, false);
        assert_eq!(c, vec![std::path::PathBuf::from("a.txt")]);
    }

    #[test]
    fn candidates_case_insensitive_uses_variants() {
        let dir = corpus();
        let idx = Index::build(dir.path(), 1_048_576).unwrap();
        let plan = crate::plan::build("HELLO", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan, Case::Sensitive, false, false)
            .is_empty());
        let c = idx.candidates(&plan, Case::Unicode, false, false);
        assert_eq!(c, vec![std::path::PathBuf::from("a.txt")]);
    }

    #[test]
    fn candidates_include_oversized_files_always() {
        let dir = corpus();
        let idx = Index::build(dir.path(), 50).unwrap(); // big.txt skip-flagged
        let plan = crate::plan::build("hello", true, Case::Sensitive);
        let c = idx.candidates(&plan, Case::Sensitive, false, false);
        assert!(c.contains(&std::path::PathBuf::from("a.txt")));
        assert!(c.contains(&std::path::PathBuf::from("big.txt")));
        // Binary files join only when the caller can surface them
        // (-a/--binary); under quit detection they can never emit output.
        assert!(!c.contains(&std::path::PathBuf::from("bin.dat")));
        let c = idx.candidates(&plan, Case::Sensitive, false, true);
        assert!(c.contains(&std::path::PathBuf::from("bin.dat")));
    }

    #[test]
    fn candidates_all_returns_live_non_binary() {
        let dir = corpus();
        let idx = Index::build(dir.path(), 1_048_576).unwrap();
        let c = idx.candidates(&crate::plan::Plan::All, Case::Sensitive, false, false);
        assert_eq!(c.len(), 3); // a.txt, b.txt, big.txt; bin.dat excluded
        let c = idx.candidates(&crate::plan::Plan::All, Case::Sensitive, false, true);
        assert_eq!(c.len(), 4);
    }

    #[test]
    fn update_sees_new_and_changed_files() {
        let dir = corpus();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        std::fs::write(dir.path().join("new.txt"), "freshneedle here").unwrap();
        // ensure mtime moves even on coarse filesystems
        std::fs::write(dir.path().join("a.txt"), "hello changedneedle").unwrap();
        idx.update(1_048_576, 0).unwrap();
        let plan = crate::plan::build("freshneedle", true, Case::Sensitive);
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, false, false),
            vec![std::path::PathBuf::from("new.txt")]
        );
        let plan2 = crate::plan::build("changedneedle", true, Case::Sensitive);
        assert_eq!(
            idx.candidates(&plan2, Case::Sensitive, false, false),
            vec![std::path::PathBuf::from("a.txt")]
        );
    }

    #[test]
    fn update_tombstones_deleted_files() {
        let dir = corpus();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        std::fs::remove_file(dir.path().join("a.txt")).unwrap();
        idx.update(1_048_576, 0).unwrap();
        let plan = crate::plan::build("hello", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan, Case::Sensitive, false, false)
            .is_empty());
    }

    #[test]
    fn update_respects_ttl() {
        let dir = corpus();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        std::fs::write(dir.path().join("late.txt"), "ttlneedle").unwrap();
        idx.update(1_048_576, 3600).unwrap(); // within ttl: sweep skipped
        let plan = crate::plan::build("ttlneedle", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan, Case::Sensitive, false, false)
            .is_empty());
        idx.update(1_048_576, 0).unwrap(); // ttl 0: always sweeps
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, false, false).len(),
            1
        );
    }

    /// A scoped query honors a fresh ttl epoch like a full one (the full
    /// sweep that set it covered the scope), yet never sets the epoch
    /// itself.
    #[test]
    fn scoped_update_respects_ttl_but_never_sets_the_epoch() {
        let dir = corpus();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        Index::build(dir.path(), 1_048_576).unwrap();
        let mut idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        std::fs::write(dir.path().join("src/late.txt"), "ttlneedle").unwrap();
        let scope = [PathBuf::from("src")];
        let mut timings = Timings::new();
        idx.update_scoped(1_048_576, 3600, &scope, &mut timings)
            .unwrap(); // within ttl: sweep skipped
        let plan = crate::plan::build("ttlneedle", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan, Case::Sensitive, false, false)
            .is_empty());
        // An expired epoch: the scoped sweep runs, without renewing it.
        idx.manifest.last_sweep_epoch = 1;
        idx.update_scoped(1_048_576, 3600, &scope, &mut timings)
            .unwrap();
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, false, false).len(),
            1
        );
        assert_eq!(idx.manifest.last_sweep_epoch, 1);
        assert!(!idx.swept_full());
    }

    #[test]
    fn update_persists_across_reopen() {
        let dir = corpus();
        {
            let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
            std::fs::write(dir.path().join("persist.txt"), "persistneedle").unwrap();
            idx.update(1_048_576, 0).unwrap();
        }
        let idx = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        let plan = crate::plan::build("persistneedle", true, Case::Sensitive);
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, false, false).len(),
            1
        );
    }

    #[test]
    fn compaction_folds_delta_into_main() {
        let dir = corpus();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        let gen_before = idx.manifest.generation;
        // A change set with far more trigrams than the tiny main index
        // pushes delta.bin past main/10 and must trigger compaction.
        let big: String = (0..2000).map(|i| format!("uniqtoken{i} ")).collect();
        std::fs::write(dir.path().join("bulk.txt"), &big).unwrap();
        idx.update(1_048_576, 0).unwrap();
        assert!(!idx.has_delta(), "delta should be folded into main");
        assert!(!dir.path().join(".glep/delta.bin").exists());
        assert_ne!(
            idx.manifest.generation, gen_before,
            "compaction rebuilds with a fresh generation"
        );
        let plan = crate::plan::build("uniqtoken1999", true, Case::Sensitive);
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, false, false),
            vec![std::path::PathBuf::from("bulk.txt")]
        );
    }

    #[test]
    fn noop_update_without_ttl_writes_nothing() {
        let dir = corpus();
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        let mpath = dir.path().join(".glep/manifest.bin");
        let before = std::fs::metadata(&mpath).unwrap().modified().unwrap();
        idx.update(1_048_576, 0).unwrap();
        let after = std::fs::metadata(&mpath).unwrap().modified().unwrap();
        assert_eq!(
            before, after,
            "no-op update with ttl 0 must not rewrite the manifest"
        );
    }

    /// With no index to read and the lock held by another glep (a build
    /// in progress), building or opening is `IndexBusy`, which queries
    /// answer with a live scan.
    #[test]
    fn build_under_a_held_lock_is_busy() {
        use fs2::FileExt;
        let dir = corpus();
        std::fs::create_dir_all(dir.path().join(".glep")).unwrap();
        let held = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.path().join(".glep/lock"))
            .unwrap();
        held.lock_exclusive().unwrap();
        let busy = |r: anyhow::Result<Index>| r.err().is_some_and(|e| e.is::<IndexBusy>());
        assert!(busy(Index::build(dir.path(), 1_048_576)));
        assert!(busy(Index::open_or_build(dir.path(), 1_048_576)));
        // A torn manifest under a held lock is the writer's work in
        // progress: busy too, never a rebuild.
        std::fs::write(dir.path().join(".glep/manifest.bin"), b"torn").unwrap();
        assert!(busy(Index::open_or_build(dir.path(), 1_048_576)));
        FileExt::unlock(&held).unwrap();
        assert!(Index::open_or_build(dir.path(), 1_048_576).is_ok());
    }

    /// Under another glep's lock an update writes nothing, yet the query
    /// running it must not see what the sweep found gone: a deleted file
    /// leaves the live set and the candidates, and a changed file's old
    /// entry (with its old postings) dies too, its path coming back as a
    /// fresh one for a live search.
    #[test]
    fn read_only_update_writes_nothing_and_returns_fresh_paths() {
        let dir = corpus();
        let _writer = Index::build(dir.path(), 1_048_576).unwrap(); // holds the lock
        let mut reader = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(reader.read_only);
        let id_of = |idx: &Index, p: &str| {
            idx.manifest
                .entries
                .iter()
                .find(|e| e.path == Path::new(p))
                .unwrap()
                .id
        };
        let (old_a, old_b) = (id_of(&reader, "a.txt"), id_of(&reader, "b.txt"));
        std::fs::write(dir.path().join("hot.txt"), "hotneedle").unwrap();
        std::fs::remove_file(dir.path().join("b.txt")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello there, longer now").unwrap();
        let manifest_before = std::fs::read(dir.path().join(".glep/manifest.bin")).unwrap();
        let mut extra = reader.update(1_048_576, 0).unwrap();
        extra.sort();
        assert_eq!(
            extra,
            vec![PathBuf::from("a.txt"), PathBuf::from("hot.txt")]
        );
        let manifest_after = std::fs::read(dir.path().join(".glep/manifest.bin")).unwrap();
        assert_eq!(
            manifest_before, manifest_after,
            "read-only update must not write"
        );
        assert!(!dir.path().join(".glep/delta.bin").exists());
        // The deleted file and the changed file's stale entry are gone
        // from this query's view; the untouched files stay.
        assert!(!reader.is_live(old_a) && !reader.is_live(old_b));
        assert_eq!(
            reader.live_files(true),
            vec![PathBuf::from("big.txt"), PathBuf::from("bin.dat")]
        );
        let plan = crate::plan::build("world", true, Case::Sensitive);
        assert!(
            reader
                .candidates(&plan, Case::Sensitive, true, false)
                .is_empty(),
            "no live entry still holds `world`"
        );
        assert!(!reader.has_files_under(Path::new("b.txt")));
        // A second read-only pass over the same tree finds the same.
        let mut again = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(again.read_only);
        let mut extra = again.update(1_048_576, 0).unwrap();
        extra.sort();
        assert_eq!(
            extra,
            vec![PathBuf::from("a.txt"), PathBuf::from("hot.txt")]
        );
        assert_eq!(again.live_files(true), reader.live_files(true));
    }

    #[test]
    fn hidden_files_flagged_and_filtered_by_default() {
        let dir = corpus();
        std::fs::write(dir.path().join(".secret.txt"), "hiddenneedle here").unwrap();
        let idx = Index::build(dir.path(), 1_048_576).unwrap();

        let by_path = |p: &str| {
            idx.manifest
                .entries
                .iter()
                .find(|e| e.path.to_string_lossy() == p)
                .unwrap()
                .clone()
        };
        assert_eq!(
            by_path(".secret.txt").flags & manifest::FLAG_HIDDEN,
            manifest::FLAG_HIDDEN
        );
        assert_eq!(by_path("a.txt").flags & manifest::FLAG_HIDDEN, 0);

        let plan = crate::plan::build("hiddenneedle", true, Case::Sensitive);
        assert!(
            idx.candidates(&plan, Case::Sensitive, false, false)
                .is_empty(),
            "hidden file must not surface by default"
        );
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, true, false),
            vec![std::path::PathBuf::from(".secret.txt")]
        );

        assert!(!idx
            .live_files(false)
            .contains(&std::path::PathBuf::from(".secret.txt")));
        assert!(idx
            .live_files(true)
            .contains(&std::path::PathBuf::from(".secret.txt")));
    }

    #[test]
    fn update_self_heals_hidden_files_into_index() {
        let dir = corpus();
        // Built before the hidden file exists: exercises the same
        // add-new-file path a pre-FLAG_HIDDEN index takes on its first
        // sweep after upgrade, since a hidden file it had never seen
        // before looks identical to any other brand new file.
        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        std::fs::write(dir.path().join(".newhidden.txt"), "healneedle appears").unwrap();
        idx.update(1_048_576, 0).unwrap();

        let plan = crate::plan::build("healneedle", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan, Case::Sensitive, false, false)
            .is_empty());
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, true, false),
            vec![std::path::PathBuf::from(".newhidden.txt")]
        );
    }

    /// xorshift64*: deterministic randomness for the model tests.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
        }

        fn text(&mut self, letters: &[u8], len: u64) -> Vec<u8> {
            (0..len)
                .map(|_| letters[self.below(letters.len() as u64) as usize])
                .collect()
        }
    }

    /// A group holding a trigram no file has narrows to nothing (it is
    /// skipped before any list decodes); other alternatives still count.
    #[test]
    fn candidates_skip_a_group_with_an_absent_trigram() {
        let dir = corpus();
        let idx = Index::build(dir.path(), 1_048_576).unwrap();
        let plan = crate::plan::build("hello|zqzqz", false, Case::Sensitive);
        assert!(matches!(&plan, Plan::Groups(g) if g.len() == 2));
        assert_eq!(
            idx.candidates(&plan, Case::Sensitive, false, false),
            vec![PathBuf::from("a.txt")]
        );
        // `zqz` is absent, though `wor` and `orl` sit in two files.
        let plan = crate::plan::build("worlzqz", true, Case::Sensitive);
        assert!(idx
            .candidates(&plan, Case::Sensitive, false, false)
            .is_empty());
    }

    /// Rarest-first, streaming candidate narrowing agrees with a naive
    /// model (a file is a candidate when, for some group, it holds every
    /// trigram under some spelling the case mode looks it up as), with
    /// trigrams ranging from every file to none, postings split across
    /// main and delta, in every case mode.
    #[test]
    fn candidates_match_a_naive_model() {
        // Skewed letters: `a` is in every file, `K` and `k` in few.
        const LETTERS: &[u8] = b"aaaaaaaaaabbbbbccdKk";
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let dir = tempfile::tempdir().unwrap();
        let name = |i: usize| PathBuf::from(format!("f{i:03}.txt"));
        for i in 0..400 {
            let len = 100 + rng.below(200);
            std::fs::write(dir.path().join(name(i)), rng.text(LETTERS, len)).unwrap();
        }
        let mut idx = Index::build(dir.path(), 1 << 20).unwrap();
        // A changed file and a new one: their postings land in the delta,
        // so lookups merge main and delta blobs.
        for i in [7, 400] {
            let len = 400 + rng.below(100); // never a built file's size
            std::fs::write(dir.path().join(name(i)), rng.text(LETTERS, len)).unwrap();
        }
        idx.update(1 << 20, 0).unwrap();
        assert!(idx.has_delta(), "two edits must not compact");
        // Each file's trigrams, straight from its bytes.
        let files: Vec<(PathBuf, std::collections::HashSet<u32>)> = (0..=400)
            .map(|i| {
                let text = std::fs::read(dir.path().join(name(i))).unwrap();
                (name(i), text.windows(3).map(trigram::pack).collect())
            })
            .collect();
        for _ in 0..80 {
            let (la, lb) = (3 + rng.below(4), 3 + rng.below(4));
            let a = String::from_utf8(rng.text(LETTERS, la)).unwrap();
            let b = String::from_utf8(rng.text(LETTERS, lb)).unwrap();
            for (pattern, fixed) in [(a.clone(), true), (format!("{a}|{b}"), false)] {
                for case in [Case::Sensitive, Case::Ascii, Case::Unicode] {
                    let plan = crate::plan::build(&pattern, fixed, case);
                    let Plan::Groups(groups) = &plan else {
                        panic!("{pattern}: a literal plan narrows");
                    };
                    let want: Vec<PathBuf> = files
                        .iter()
                        .filter(|(_, tris)| {
                            groups.iter().any(|g| {
                                g.iter().all(|&t| {
                                    Index::lookup_variants(t, case)
                                        .iter()
                                        .any(|v| tris.contains(v))
                                })
                            })
                        })
                        .map(|(p, _)| p.clone())
                        .collect();
                    assert_eq!(
                        idx.candidates(&plan, case, false, false),
                        want,
                        "{pattern:?} {case:?}"
                    );
                }
            }
        }
    }

    /// The sharded freshness diff on a tree that fills every shard:
    /// unchanged files keep their entries, changed and new files get new
    /// ones, deleted files are tombstoned, and nothing else moves.
    #[test]
    fn update_diff_classifies_files_in_every_shard() {
        let dir = tempfile::tempdir().unwrap();
        let name = |i: usize| PathBuf::from(format!("d{}/f{i:04}.txt", i % 7));
        for d in 0..7 {
            std::fs::create_dir_all(dir.path().join(format!("d{d}"))).unwrap();
        }
        for i in 0..1200 {
            std::fs::write(dir.path().join(name(i)), "ab".repeat(20 + i % 13)).unwrap();
        }
        let mut idx = Index::build(dir.path(), 1 << 20).unwrap();
        let before: std::collections::HashMap<PathBuf, u32> = idx
            .manifest
            .live_entries()
            .map(|e| (e.path.clone(), e.id))
            .collect();
        let changed: Vec<usize> = (0..1200).step_by(101).collect();
        let deleted: Vec<usize> = (50..1200).step_by(97).collect();
        for &i in &changed {
            // A size no built file has, so coarse mtimes cannot hide it.
            std::fs::write(dir.path().join(name(i)), "ab".repeat(60)).unwrap();
        }
        for &i in &deleted {
            std::fs::remove_file(dir.path().join(name(i))).unwrap();
        }
        for i in 1200..1210 {
            std::fs::write(dir.path().join(name(i)), "ab".repeat(5)).unwrap();
        }
        idx.update(1 << 20, 0).unwrap();
        assert!(idx.has_delta(), "a few edits must not compact");
        let mut want: Vec<PathBuf> = (0..1210)
            .filter(|i| !deleted.contains(i))
            .map(name)
            .collect();
        want.sort();
        assert_eq!(idx.live_files(true), want);
        assert_eq!(idx.manifest.live_entries().count(), want.len());
        for e in idx.manifest.live_entries() {
            let i: usize = e.path.file_stem().unwrap().to_str().unwrap()[1..]
                .parse()
                .unwrap();
            if changed.contains(&i) || i >= 1200 {
                assert!(e.id as usize >= before.len(), "{:?} re-added", e.path);
            } else {
                assert_eq!(before[&e.path], e.id, "{:?} kept its entry", e.path);
            }
        }
    }

    #[test]
    fn path_keys_compare_bytes_and_share_one_hash() {
        let owned = PathBuf::from("src/a.rs");
        let (a, b) = (PathKey::new(Path::new("src/a.rs")), PathKey::new(&owned));
        assert!(a == b);
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.shard(15), b.shard(15));
        assert!(PathKey::new(Path::new("src/b.rs")) != a);
        // Bytes, not components: the sweep walkers never spell one file
        // two ways, so the diff needs no component-wise equality.
        assert!(PathKey::new(Path::new("src//a.rs")) != a);
    }

    /// Issue #54: a same-size rewrite landing inside the same filesystem
    /// clock tick keeps both `(mtime_ns, size)`. Because the entry was
    /// modified within `RACY_SLACK` of the sweep that indexed it, the index
    /// re-verifies it by content and sees the new trigrams (both in normal
    /// writable updates and in read-only updates).
    #[test]
    fn racy_same_size_edit_with_pinned_mtime_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("racy.txt");
        std::fs::write(&path, "alpha_needle\n").unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        let entry = idx
            .manifest
            .live_entries()
            .find(|e| e.path == Path::new("racy.txt"))
            .unwrap();
        assert!(
            entry.racy_hash.is_some(),
            "freshly written file must carry racy_hash"
        );

        // Rewrite with the exact same byte length and pin mtime back.
        std::fs::write(&path, "omega_needle\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            "alpha_needle\n".len() as u64
        );

        // Read-only update while writer holds the lock must also flag it as
        // fresh for live scanning and tombstone the stale entry in memory.
        let mut ro = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(ro.read_only);
        let extra = ro.update(1_048_576, 0).unwrap();
        assert_eq!(extra, vec![PathBuf::from("racy.txt")]);
        let old_plan = crate::plan::build("alpha_needle", true, Case::Sensitive);
        assert!(ro
            .candidates(&old_plan, Case::Sensitive, false, false)
            .is_empty());

        // Writable update re-indexes the new content.
        idx.update(1_048_576, 0).unwrap();
        let new_plan = crate::plan::build("omega_needle", true, Case::Sensitive);
        assert_eq!(
            idx.candidates(&new_plan, Case::Sensitive, false, false),
            vec![PathBuf::from("racy.txt")]
        );
        assert!(idx
            .candidates(&old_plan, Case::Sensitive, false, false)
            .is_empty());
    }

    /// Files older than `RACY_SLACK` at build time need no `racy_hash`, and
    /// a previously racy entry clears its `racy_hash` once a later sweep
    /// verifies its content after the racy window has passed.
    #[test]
    fn racy_entry_graduates_to_clean_once_past_slack() {
        let dir = tempfile::tempdir().unwrap();
        let old_path = dir.path().join("old.txt");
        let fresh_path = dir.path().join("fresh.txt");
        std::fs::write(&old_path, "old_content\n").unwrap();
        std::fs::write(&fresh_path, "fresh_content\n").unwrap();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();

        let mut idx = Index::build(dir.path(), 1_048_576).unwrap();
        let racy_of = |idx: &Index, name: &str| {
            idx.manifest
                .live_entries()
                .find(|e| e.path == Path::new(name))
                .unwrap()
                .racy_hash
        };
        assert!(racy_of(&idx, "old.txt").is_none());
        assert!(racy_of(&idx, "fresh.txt").is_some());

        // Simulate `fresh.txt` aging past RACY_SLACK while staying unchanged.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fresh_path)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        let aged_ns = std::fs::metadata(&fresh_path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        for e in &mut idx.manifest.entries {
            if e.path == Path::new("fresh.txt") {
                e.mtime_ns = aged_ns;
            }
        }
        idx.update(1_048_576, 0).unwrap();
        assert!(
            racy_of(&idx, "fresh.txt").is_none(),
            "unchanged file past RACY_SLACK must clear racy_hash"
        );
        drop(idx);
        let reopened = Index::open_or_build(dir.path(), 1_048_576).unwrap();
        assert!(
            racy_of(&reopened, "fresh.txt").is_none(),
            "cleared racy_hash must persist"
        );
    }

    /// If a file's size changed between sweep stat and `index_file`'s read,
    /// `index_file` refuses to trust potentially torn trigrams: it marks the
    /// entry live-scan-only (`FLAG_SKIP_TOO_LARGE`) and `untrusted` so the
    /// next sweep re-indexes it cleanly.
    #[test]
    fn index_file_distrusts_size_mismatch_during_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("grow.txt"), "hello_world_resized\n").unwrap();
        let meta = FileMeta {
            path: PathBuf::from("grow.txt"),
            mtime_ns: 100,
            size: 5, // stale swept size
            hidden: false,
        };
        let mut map = BTreeMap::new();
        let res = index_file(dir.path(), &meta, 0, 1_048_576, false, &mut map);
        assert_eq!(res.flags, FLAG_SKIP_TOO_LARGE);
        assert!(res.untrusted);
        assert!(res.racy_hash.is_none());
        assert!(map.is_empty(), "torn read must not record trigrams");
    }

    /// `open_or_build` acquires the writer lock BEFORE reading the manifest
    /// and postings: concurrent writers racing updates and compaction never
    /// open a stale manifest under a writer lock, never clobber each other
    /// with a mismatched generation, and never lose updates once settled.
    #[test]
    fn open_or_build_acquires_lock_before_reading_manifest() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            std::fs::write(dir.path().join(format!("base_{i:02}.txt")), "base_needle\n").unwrap();
        }
        Index::build(dir.path(), 1_048_576).unwrap();

        let root = dir.path().to_path_buf();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
        let mut handles = Vec::new();
        for t in 0..6usize {
            let root = root.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for round in 0..8usize {
                    let fname = format!("t{t}_r{round}.txt");
                    // Large enough on some rounds to trigger compaction.
                    let body = if round % 3 == 0 {
                        (0..200)
                            .map(|k| format!("tok_{t}_{round}_{k} "))
                            .collect::<String>()
                    } else {
                        format!("tok_{t}_{round}_needle\n")
                    };
                    std::fs::write(root.join(&fname), body).unwrap();
                    match Index::open_or_build(&root, 1_048_576) {
                        Ok(mut idx) => {
                            let _ = idx.update(1_048_576, 0).unwrap();
                        }
                        Err(e) if e.is::<IndexBusy>() => {}
                        Err(e) => panic!("unexpected open_or_build error: {e}"),
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        // On-disk manifest and postings must have matching generations (never
        // corrupted by a stale writer overwriting a newer compaction).
        let man = manifest::Manifest::load(&root.join(".glep/manifest.bin")).unwrap();
        let post = postings::Postings::open(&root.join(".glep/postings.bin")).unwrap();
        assert_eq!(man.generation, post.generation());

        // Final update catches any file written during a read-only turn.
        let mut idx = Index::open_or_build(&root, 1_048_576).unwrap();
        assert!(!idx.read_only);
        idx.update(1_048_576, 0).unwrap();
        for t in 0..6usize {
            for round in 0..8usize {
                let needle = if round % 3 == 0 {
                    format!("tok_{t}_{round}_199")
                } else {
                    format!("tok_{t}_{round}_needle")
                };
                let plan = crate::plan::build(&needle, true, Case::Sensitive);
                assert_eq!(
                    idx.candidates(&plan, Case::Sensitive, false, false),
                    vec![PathBuf::from(format!("t{t}_r{round}.txt"))],
                    "missing {needle}"
                );
            }
        }
    }
}
