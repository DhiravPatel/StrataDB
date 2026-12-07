// Line charts for the dashboard: several series over the last N samples,
// with a y axis, a light grid and a legend, drawn as SVG (no library, no
// inline styles). Series colours come from CSS classes s0..s5.

import { h, svg, fmt } from './dom.js';

const W = 480, H = 160, PAD_L = 44, PAD_R = 8, PAD_T = 8, PAD_B = 18;

/** A "nice" upper bound for the y axis (1, 2, 2.5 or 5 × 10^k). */
export function niceMax(v) {
  if (!(v > 0) || !isFinite(v)) return 1;
  const p = Math.pow(10, Math.floor(Math.log10(v)));
  for (const m of [1, 2, 2.5, 5, 10]) if (v <= m * p) return m * p;
  return 10 * p;
}

/**
 * A chart card: {title, series: [{label, values}], unit: 'rate'|'bytes'|'ms'|'count'}.
 * `values` is the sample history (oldest first; null = gap).
 */
export function lineChart({ title, series, unit = 'count', samples = 60, intervalLabel }) {
  const yfmt = unit === 'bytes' ? v => fmt.bytes(v) : unit === 'ms' ? v => fmt.ms(v) : v => fmt.rate(v);
  const finite = series.flatMap(s => s.values).filter(v => typeof v === 'number' && isFinite(v));
  // Idle graphs keep a readable scale (1 KiB, 1 ms, 1).
  const floor = unit === 'bytes' ? 1024 : 1;
  const max = niceMax(Math.max(floor, ...finite));
  const plotW = W - PAD_L - PAD_R, plotH = H - PAD_T - PAD_B;
  const x = i => PAD_L + (i / Math.max(samples - 1, 1)) * plotW;
  const y = v => PAD_T + plotH - (v / max) * plotH;

  const el = svg('svg', { class: 'chart', viewBox: `0 0 ${W} ${H}`, preserveAspectRatio: 'none', role: 'img', 'aria-label': `${title}: ${series.map(s => `${s.label} ${yfmt(lastOf(s.values))}`).join(', ')}` });
  // Grid and y labels (0, ½, max).
  for (const f of [0, 0.25, 0.5, 0.75, 1]) {
    const yy = PAD_T + plotH - f * plotH;
    el.append(svg('line', { class: 'grid', x1: PAD_L, x2: W - PAD_R, y1: yy, y2: yy }));
    if (f === 0 || f === 0.5 || f === 1) {
      const t = svg('text', { class: 'axis', x: PAD_L - 4, y: yy + 3, 'text-anchor': 'end' });
      t.textContent = yfmt(f * max);
      el.append(t);
    }
  }
  const xl = svg('text', { class: 'axis', x: W - PAD_R, y: H - 4, 'text-anchor': 'end' });
  xl.textContent = intervalLabel || 'now';
  el.append(xl);
  series.forEach((s, si) => {
    // Right-align the history: the newest sample is at the right edge.
    const off = samples - s.values.length;
    let d = '';
    let pen = false;
    s.values.forEach((v, i) => {
      if (typeof v !== 'number' || !isFinite(v)) { pen = false; return; }
      d += `${pen ? 'L' : 'M'}${x(i + off).toFixed(1)} ${y(v).toFixed(1)} `;
      pen = true;
    });
    if (d) el.append(svg('path', { class: `series s${si % 6}`, d }));
  });
  const legend = h('div', { class: 'chart-legend' }, series.map((s, si) =>
    h('span', { class: 'legend-item' }, h('span', { class: `swatch s${si % 6}`, 'aria-hidden': 'true' }), `${s.label} `, h('b', {}, yfmt(lastOf(s.values))))));
  return h('section', { class: 'chart-card' },
    h('header', { class: 'chart-head' }, h('h3', {}, title)),
    h('div', { class: 'chart-body' }, el),
    legend);
}

function lastOf(values) {
  for (let i = values.length - 1; i >= 0; i--) {
    if (typeof values[i] === 'number' && isFinite(values[i])) return values[i];
  }
  return null;
}
