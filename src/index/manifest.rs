use crate::walk::FileMeta;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const FLAG_SKIP_BINARY: u8 = 1;
pub const FLAG_SKIP_TOO_LARGE: u8 = 2;
pub const FLAG_DEAD: u8 = 4;
/// Set on entries whose `path` has any component starting with '.'
/// (`FileMeta::hidden`, see walk.rs). Existing indexes self-heal: a hidden
/// file that predates this flag was never swept before (the old default
/// skipped dot-prefixed entries), so it appears as a brand new file on the
/// next sweep after upgrade and picks up the flag through the normal
/// add-new-file path, no format bump required.
pub const FLAG_HIDDEN: u8 = 8;
/// UTF-16 BOM file: NUL-heavy raw bytes, but the searcher transcodes it
/// on scan (rg's default BOM sniffing), so it is never indexed (raw bytes
/// cannot narrow decoded text) and always a live-scan candidate.
pub const FLAG_TRANSCODE: u8 = 16;
/// Indexed text whose first NUL byte sits past the searcher's first
/// 64 KB buffer. rg's reader still detects it (binary quit), so such a
/// file is never listed by --files-without-match, searched or not.
pub const FLAG_NUL_LATE: u8 = 32;

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FileEntry {
    pub id: u32,
    pub path: PathBuf,
    pub mtime_ns: u128,
    pub size: u64,
    pub flags: u8,
    /// Content hash recorded when the entry's mtime fell within `RACY_SLACK`
    /// of the sweep that indexed it (or was 0). While `Some`, the next sweep
    /// re-verifies the file by content instead of trusting `(mtime_ns, size)`,
    /// catching same-size edits made within one filesystem clock tick. Cleared
    /// once a later sweep verifies the content after the racy window has passed.
    pub racy_hash: Option<u128>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Manifest {
    pub entries: Vec<FileEntry>,
    pub last_sweep_epoch: u64,
    pub generation: u64,
}

impl Manifest {
    /// Ids are positional: entry with id N lives at entries[N]. Never reused.
    pub fn add(&mut self, meta: &FileMeta) -> u32 {
        let id = self.entries.len() as u32;
        self.entries.push(FileEntry {
            id,
            path: meta.path.clone(),
            mtime_ns: meta.mtime_ns,
            size: meta.size,
            flags: 0,
            racy_hash: None,
        });
        id
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        Ok(bincode::deserialize(&std::fs::read(path)?)?)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, bincode::serialize(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn live_entries(&self) -> impl Iterator<Item = &FileEntry> {
        self.entries.iter().filter(|e| e.flags & FLAG_DEAD == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::walk::FileMeta;
    use std::path::PathBuf;

    fn meta(p: &str) -> FileMeta {
        FileMeta {
            path: PathBuf::from(p),
            mtime_ns: 42,
            size: 7,
            hidden: false,
        }
    }

    #[test]
    fn add_assigns_sequential_ids() {
        let mut m = Manifest::default();
        assert_eq!(m.add(&meta("a")), 0);
        assert_eq!(m.add(&meta("b")), 1);
        assert_eq!(m.entries[1].path, PathBuf::from("b"));
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("manifest.bin");
        let mut m = Manifest::default();
        m.add(&meta("x/y.rs"));
        m.entries[0].flags = FLAG_SKIP_BINARY;
        m.last_sweep_epoch = 123;
        m.save(&p).unwrap();
        let loaded = Manifest::load(&p).unwrap();
        assert_eq!(loaded.entries[0].path, PathBuf::from("x/y.rs"));
        assert_eq!(loaded.entries[0].flags, FLAG_SKIP_BINARY);
        assert_eq!(loaded.last_sweep_epoch, 123);
    }

    #[test]
    fn live_entries_filters_dead() {
        let mut m = Manifest::default();
        m.add(&meta("a"));
        m.add(&meta("b"));
        m.entries[0].flags |= FLAG_DEAD;
        let live: Vec<u32> = m.live_entries().map(|e| e.id).collect();
        assert_eq!(live, vec![1]);
    }
}
