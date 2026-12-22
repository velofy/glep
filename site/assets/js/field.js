// Every file in the Linux 6.12 source, one dot each, in folder order along a space-filling curve.
// The searches are recorded: which files glep opened, and which of those held the text.
const hero = document.querySelector('.hero'), cv = document.getElementById('field'), g = cv.getContext('2d');
const still = matchMedia('(prefers-reduced-motion: reduce)');
const data = await (await fetch('/assets/kernel.json')).json();
const N = data.n, size = Uint8Array.from(data.size, c => +c);
const B = '0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ-_', D = {};
[...B].forEach((c, i) => { D[c] = i });
const unpack = s => { const out = []; let at = -1, gap = 0, shift = 0; for (const c of s) { const v = D[c]; gap += (v & 31) << shift; if (v > 31) shift += 5; else { at += gap + 1; out.push(at); gap = shift = 0 } } return out };
const runs = data.runs.map(r => { const state = new Uint8Array(N); for (const i of unpack(r.o)) state[i] = 1; const m = unpack(r.m); for (const i of m) state[i] = 2; return { ...r, state, m } });

// A curve through any rectangle that keeps neighbours together (generalised Hilbert).
function curve(w, h) {
  const out = new Int32Array(w * h); let n = 0; const sg = Math.sign, half = v => Math.floor(v / 2);
  (function go(x, y, ax, ay, bx, by) {
    const W = Math.abs(ax + ay), H = Math.abs(bx + by), dax = sg(ax), day = sg(ay), dbx = sg(bx), dby = sg(by);
    if (H === 1) { for (let i = 0; i < W; i++) { out[n++] = y * w + x; x += dax; y += day } return }
    if (W === 1) { for (let i = 0; i < H; i++) { out[n++] = y * w + x; x += dbx; y += dby } return }
    let ax2 = half(ax), ay2 = half(ay), bx2 = half(bx), by2 = half(by); const w2 = Math.abs(ax2 + ay2), h2 = Math.abs(bx2 + by2);
    if (2 * W > 3 * H) {
      if (w2 % 2 && W > 2) { ax2 += dax; ay2 += day }
      go(x, y, ax2, ay2, bx, by); go(x + ax2, y + ay2, ax - ax2, ay - ay2, bx, by);
    } else {
      if (h2 % 2 && H > 2) { bx2 += dbx; by2 += dby }
      go(x, y, bx2, by2, ax2, ay2); go(x + bx2, y + by2, ax, ay, bx - bx2, by - by2);
      go(x + (ax - dax) + (bx2 - dbx), y + (ay - day) + (by2 - dby), -bx2, -by2, -(ax - ax2), -(ay - ay2));
    }
  })(0, 0, ...(w >= h ? [w, 0, 0, h] : [0, h, w, 0]));
  return out;
}

let W, H, key, near, dpr, cell, cols, X, Y, fileAt, img, buf, ground, dot, ink, sprites;
const rgb = v => { const c = document.createElement('canvas').getContext('2d', { willReadFrequently: true }); c.fillStyle = v; c.fillRect(0, 0, 1, 1); return c.getImageData(0, 0, 1, 1).data };
function colours() {
  const s = getComputedStyle(hero), a = rgb(s.getPropertyValue('--ground')), b = rgb(s.getPropertyValue('--dot'));
  ground = s.getPropertyValue('--ground'); ink = s.getPropertyValue('--hit');
  dot = new Uint32Array(256); for (let i = 0; i < 256; i++) { const t = i / 255, m = k => Math.round(a[k] + (b[k] - a[k]) * t); dot[i] = 255 << 24 | m(2) << 16 | m(1) << 8 | m(0) }
}
// Text keeps its own space: the dots flow around each line of it, and fade as they come close.
function blocked() {
  const o = hero.getBoundingClientRect(), out = [];
  for (const el of document.querySelectorAll('[data-clear]')) {
    const r = document.createRange(), k = +el.dataset.trim || 0, fs = parseFloat(getComputedStyle(el).fontSize); r.selectNodeContents(el);
    for (const q of r.getClientRects()) if (q.width > 1) out.push([q.left - o.left, q.top - o.top + fs * k, q.right - o.left, q.bottom - o.top - fs * k]);
  }
  return out;
}
const away = (boxes, x, y) => { let m = 1e9; for (const [l, t, r, b] of boxes) { const dx = Math.max(l - x, 0, x - r), dy = Math.max(t - y, 0, y - b); m = Math.min(m, dx * dx + dy * dy) } return Math.sqrt(m) };
function layout() {
  W = hero.clientWidth; H = hero.clientHeight; dpr = Math.min(3, devicePixelRatio || 1);
  cv.width = Math.round(W * dpr); cv.height = Math.round(H * dpr);
  const boxes = blocked(), pad = innerWidth < 700 ? 7 : 12, soft = innerWidth < 700 ? 12 : 26; key = String(boxes.map(b => b.map(Math.round)));
  let c = Math.sqrt(W * H / N), order, rows;
  for (;;) {
    cols = Math.ceil(W / c); rows = Math.ceil(H / c);
    const shut = new Uint8Array(cols * rows); let free = cols * rows;
    for (const [l, t, r, b] of boxes) for (let y = Math.max(0, Math.floor((t - pad) / c)); y < rows && y * c < b + pad; y++) for (let x = Math.max(0, Math.floor((l - pad) / c)); x < cols && x * c < r + pad; x++) {
      const X = (x + .5) * c, Y = (y + .5) * c, dx = Math.max(l - X, 0, X - r), dy = Math.max(t - Y, 0, Y - b);
      if (dx * dx + dy * dy < pad * pad && !shut[y * cols + x]) { shut[y * cols + x] = 1; free-- }
    }
    if (free >= N) { order = curve(cols, rows).filter(i => !shut[i]); break }
    c *= Math.min(.997, Math.sqrt(free / N));
  }
  cell = c * dpr; X = new Float32Array(N); Y = new Float32Array(N); fileAt = new Int32Array(cols * rows).fill(-1); near = new Float32Array(N);
  const k = order.length / N;
  for (let i = 0; i < N; i++) { const at = order[Math.floor(i * k)]; X[i] = (at % cols + .5) * cell; Y[i] = (Math.floor(at / cols) + .5) * cell; fileAt[at] = i; near[i] = Math.min(1, .3 + .7 * Math.max(0, away(boxes, X[i] / dpr, Y[i] / dpr) - pad) / soft) }
  // Round dots at three sizes, drawn ahead of time at sixteen sub-pixel offsets so the grid never shimmers.
  sprites = [.27, .33, .4].map(r => { const R = r * cell, k = Math.ceil(R * 2 + 2), set = []; for (let p = 0; p < 16; p++) { const ox = (p % 4 + .5) / 4, oy = ((p >> 2) + .5) / 4, m = new Float32Array(k * k), c0 = Math.floor(k / 2); for (let y = 0; y < k; y++) for (let x = 0; x < k; x++) m[y * k + x] = Math.max(0, Math.min(1, R + .5 - Math.hypot(x + .5 - c0 - ox, y + .5 - c0 - oy))); set.push(m) } return { k, c0: Math.floor(k / 2), set } });
  img = g.createImageData(cv.width, cv.height); buf = new Uint32Array(img.data.buffer);
}

let now = 0, was = 0, t0 = -1, over = null, seen = false;
const rest = i => (.17 + size[i] * .04) * near[i];             // ruled out: bigger files are a touch darker
const FULL = 1500;
function paint(time) {
  const p = t0 < 0 ? 1 : Math.min(1, (time - t0) / FULL), run = runs[now], front = p * 1.25, w = cv.width, h = cv.height;
  buf.fill(dot[0]);
  const many = run.nm > 3000, st = run.state;
  for (let i = 0; i < N; i++) {
    // The search passes along the folders: every file wakes, then most are ruled out.
    const d = front - i / N; let a = rest(i);
    if (p < 1) { const wake = d < 0 ? 0 : d < .05 ? d / .05 : Math.max(0, 1 - (d - .05) / .2); a += (1 - a) * wake; if (!seen && d < 0) a = 0 }
    if (st[i] && d >= 0) a = many ? (st[i] === 2 ? 1 : .55) : Math.max(a, .9);
    if (over && i >= over[0] && i < over[1]) a = Math.max(a, .72);
    if (a <= 0) continue;
    const s = sprites[size[i] < 3 ? 0 : size[i] < 5 ? 1 : 2], x = X[i], y = Y[i], ix = Math.floor(x), iy = Math.floor(y), m = s.set[((x - ix) * 4 | 0) + ((y - iy) * 4 | 0) * 4], k = s.k, lx = ix - s.c0, ly = iy - s.c0, A = a * 255;
    for (let yy = 0; yy < k; yy++) { const py = ly + yy; if (py < 0 || py >= h) continue; for (let xx = 0; xx < k; xx++) { const v = m[yy * k + xx]; if (v > 0) { const px = lx + xx; if (px >= 0 && px < w) buf[py * w + px] = dot[v * A | 0] } } }
  }
  g.putImageData(img, 0, 0);
  if (!many) {
    const big = Math.max(cell * .62, Math.min(7.5, 46 / Math.sqrt(run.nm)) * dpr), mid = Math.max(cell * .5, Math.min(2.6, 30 / Math.sqrt(run.no)) * dpr);
    for (const [pass, ring] of [[1, 1.4 * dpr], [1, 0], [2, 2.4 * dpr], [2, 0]]) {
      g.fillStyle = ring ? ground : ink;
      for (let i = 0; i < N; i++) if (st[i] === pass) {
        const d = front - i / N; if (d < 0) continue; const e = p < 1 ? 1 - Math.pow(1 - Math.min(1, d / .16), 4) : 1;
        g.beginPath(); g.arc(X[i], Y[i], (pass === 2 ? big : mid) * e + ring, 0, 7); g.fill();
      }
    }
  }
  if (p < 1) requestAnimationFrame(paint); else { seen = true; t0 = -1 }
}
const redraw = () => { if (t0 < 0) paint(0) };

// Names beside a few of the matches, where there is room for them.
const tags = document.getElementById('tags');
function label() {
  tags.replaceChildren(); const run = runs[now]; if (run.nm > 60) return;
  const o = hero.getBoundingClientRect(), taken = blocked(), narrow = innerWidth < 700; let left = narrow ? 3 : 6;
  for (const [i, path] of run.show) {
    if (!left) break;
    const t = document.createElement('li'); t.textContent = path; tags.append(t);
    if (narrow || t.offsetWidth > 380) t.textContent = path.split('/').slice(-2).join('/');
    const x = X[i] / dpr, y = Y[i] / dpr, w = t.offsetWidth, h = t.offsetHeight;
    const ok = [[x + 15, y - h / 2], [x - 15 - w, y - h / 2], [x - w / 2, y + 13], [x - w / 2, y - 13 - h]].find(([l, u]) => l > 6 && u > 6 && l + w < o.width - 6 && u + h < o.height - 6 && !taken.some(b => l < b[2] && l + w > b[0] && u < b[3] && u + h > b[1]) && !run.show.some(([j]) => j !== i && X[j] / dpr > l - 9 && X[j] / dpr < l + w + 9 && Y[j] / dpr > u - 9 && Y[j] / dpr < u + h + 9));
    if (!ok) { t.remove(); continue }
    t.style.transform = `translate(${ok[0]}px,${ok[1]}px)`; taken.push([ok[0] - 4, ok[1] - 4, ok[0] + w + 4, ok[1] + h + 4]); left--;
  }
}
const nf = n => n.toLocaleString('en');
const buttons = [...document.querySelectorAll('.asks button')];
function choose(k, animate) {
  was = now; now = k; const r = runs[k];
  buttons.forEach((b, i) => b.setAttribute('aria-pressed', i === k));
  document.getElementById('opened').textContent = nf(r.no); document.getElementById('held').textContent = nf(r.nm); document.getElementById('needle').textContent = r.q;
  tags.replaceChildren();
  if (animate && !still.matches) { t0 = performance.now(); requestAnimationFrame(paint); clearTimeout(choose.t); choose.t = setTimeout(label, FULL * .92) } else { t0 = -1; seen = true; paint(0); label() }
}
buttons.forEach((b, i) => b.addEventListener('click', () => choose(i, true)));

// Point at the field to read which folder you are in.
const where = document.getElementById('where'); let wait = 0;
hero.addEventListener('pointermove', e => {
  if (e.pointerType === 'touch' || t0 >= 0) return;
  const o = hero.getBoundingClientRect(), x = e.clientX - o.left, y = e.clientY - o.top, i = fileAt[Math.floor(y * dpr / cell) * cols + Math.floor(x * dpr / cell)];
  const free = e.target === cv && i >= 0; let hit = null;
  if (free) { let a = 0, b = data.dirs.length - 1; while (a < b) { const m = (a + b + 1) >> 1; if (data.dirs[m][0] <= i) a = m; else b = m - 1 } hit = [data.dirs[a][0], data.dirs[a + 1]?.[0] ?? N, data.dirs[a][1]] }
  where.hidden = !hit;
  if (hit) { where.textContent = `${hit[2] || 'top folder'}, ${nf(hit[1] - hit[0])} ${hit[1] - hit[0] === 1 ? 'file' : 'files'}`; const w = where.offsetWidth; where.style.transform = `translate(${Math.min(x + 16, W - w - 8)}px,${y + 18}px)` }
  if ((hit?.[0] ?? -1) !== (over?.[0] ?? -1)) { over = hit; if (!wait) wait = requestAnimationFrame(() => { wait = 0; redraw() }) }
});
hero.addEventListener('pointerleave', () => { where.hidden = true; if (over) { over = null; redraw() } });

function fit() { layout(); colours(); if (t0 < 0) { paint(0); if (seen) label() } }
await Promise.all(['650 100px "Special Gothic"', '400 18px "Special Gothic"', '400 15px "Commit Mono"'].map(f => document.fonts.load(f))).catch(() => {});
layout(); colours(); choose(0, true);
let sz = 0; const watch = new ResizeObserver(() => { if (hero.clientWidth === W && hero.clientHeight === H && String(blocked().map(b => b.map(Math.round))) === key) return; clearTimeout(sz); sz = setTimeout(fit, 120) });
for (const el of [hero, ...document.querySelectorAll('[data-clear]')]) watch.observe(el);
const repaint = () => { colours(); redraw() };
new MutationObserver(repaint).observe(document.documentElement, { attributes: true, attributeFilter: ['data-theme'] });
matchMedia('(prefers-color-scheme: dark)').addEventListener('change', repaint);
hero.dataset.ready = '';
