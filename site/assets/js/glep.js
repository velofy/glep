// glep's first step, in the browser, over glep's own source: which files hold every three-byte piece of the text?
// Only those files are then searched, the way glep does it. The file counts match `glep -F --stats` (glep 2.0.0).
const el = id => document.getElementById(id);
const input = el('q'), cells = [...document.querySelectorAll('.map li')];
const bytes = new TextEncoder();
let files, index;
const pieces = b => { const s = new Set(); for (let i = 2; i < b.length; i++) s.add(b[i - 2] << 16 | b[i - 1] << 8 | b[i]); return s };
const load = () => files ??= fetch('/assets/glep-source.json').then(r => { if (!r.ok) throw r; return r.json() })
  .then(list => { index = list.map(([, text]) => pieces(bytes.encode(text))); return list });
const esc = s => s.replace(/[&<>]/g, c => ({'&': '&amp;', '<': '&lt;', '>': '&gt;'}[c]));
let turn = 0;
async function search() {
  const q = input.value, me = ++turn;
  if (!q) { say('Type something to search for.', ''); for (const c of cells) c.className = ''; el('hits').textContent = ''; el('pieces').textContent = ''; return }
  let list;
  try { list = await load() } catch { files = undefined; say('The source didn’t load.', 'Check your connection and try again.'); return }
  if (me !== turn) return;
  const need = [...pieces(bytes.encode(q))];
  const open = index.map(have => need.every(n => have.has(n)));
  const out = []; let total = 0, matched = 0;
  list.forEach(([name, text], i) => {
    let hit = false;
    if (open[i]) text.split('\n').forEach((line, n) => {
      const at = line.indexOf(q);
      if (at < 0) return;
      hit = true; total++;
      if (out.length < 7) {
        const from = Math.max(0, at - 24), lead = from ? '…' : '';
        out.push(`<span class="p">${esc(name)}:${n + 1}:</span>${lead}${esc(line.slice(from, at).trimStart())}<mark>${esc(q)}</mark>${esc(line.slice(at + q.length, at + q.length + 60))}`);
      }
    });
    if (hit) matched++;
    cells[i].className = hit ? 'hit' : open[i] ? 'open' : '';
  });
  const opened = open.filter(Boolean).length;
  say(`Opened ${opened} of ${list.length} files`, !need.length ? 'Under three letters there is no piece to look up, so glep reads everything.'
    : opened === list.length ? 'Every file holds these pieces, so glep reads them all.' : `Skipped ${list.length - opened} without reading them.`);
  el('pieces').innerHTML = need.slice(0, 14).map(n => `<li>${esc(String.fromCharCode(n >> 16, n >> 8 & 255, n & 255)).replace(/ /g, '␣')}</li>`).join('') + (need.length > 14 ? `<li class="more">and ${need.length - 14} more</li>` : '');
  el('hits').innerHTML = out.join('\n') || 'No line matches.';
  el('more').textContent = total > out.length ? `And ${total - out.length} more lines in ${matched} files.` : '';
}
function say(a, b) { el('said').textContent = a; el('why').textContent = b }
input.addEventListener('input', search);
input.addEventListener('focus', () => load().catch(() => { files = undefined }), {once: true});
el('search').addEventListener('submit', e => { e.preventDefault(); search() });
for (const b of document.querySelectorAll('.try button')) b.addEventListener('click', () => { input.value = b.textContent; search() });
