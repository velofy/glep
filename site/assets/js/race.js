// The published times, played back at the speed they were measured.
const lanes = [...document.querySelectorAll('.lanes li')], go = document.getElementById('go'), clock = document.getElementById('clock');
const still = matchMedia('(prefers-reduced-motion: reduce)');
let id = 0;
go.addEventListener('click', () => {
  cancelAnimationFrame(id);
  if (still.matches) return;
  const t0 = performance.now(), end = Math.max(...lanes.map(l => +l.dataset.slow));
  (function tick(now) {
    const t = Math.max(0, (now - t0) / 1000), on = t < end;
    for (const l of lanes) {
      l.style.setProperty('--gt', Math.min(1, t / l.dataset.glep)); l.style.setProperty('--rt', Math.min(1, t / l.dataset.slow));
      l.classList.toggle('g-done', t >= +l.dataset.glep); l.classList.toggle('r-done', t >= +l.dataset.slow);
    }
    document.querySelector('.lanes').classList.toggle('live', on);
    clock.textContent = on ? `${t.toFixed(2)} s` : ''; go.textContent = on ? 'Start again' : 'Run it at real speed';
    if (on) id = requestAnimationFrame(tick);
  })(t0);
});
