// Graph cards of the dashboard, drawn as SVG at their real size (no library).
//
//   const g = lineChart({ title: 'Server queries', series: ['Total', 'Running'], unit: 'count', tip: '…',
//     about: ['What is counted as Total.', '…'] });       about: one line per series, for the legend
//   parent.append(g.el);  g.push([3, 1]);  g.push(null);   // null: a gap
//   g.draw();  g.dispose();
//   const p = pieChart({ label: 'Disk space' });      p.set([['Free', 10], ['Used', 5]]);
//   const b = barChart({ label: 'Disk usage', series: ['Used', 'Free'] });  b.set([['logs', [5, 10]]]);
//
// unit: 'count' | 'bytes' | 'ms' | 'percent'. The newest sample is at the
// right edge. Hovering, or the arrow keys, show the values of one sample.
// Series colours are the css classes s0 to s7.

import { h, replace, svg } from './dom.js';
import { fmt } from './util.js';
import { prefs } from './shell/prefs.js';

const SAMPLES = 75;
const PAD = { top: 14, right: 8, bottom: 12, left: 8 };
const TICK = 10;          // length of the mark beside an axis label
const GRID_GAP = 34;      // smallest distance between two grid lines
const CHAR_W = 6.9;       // widest digit of the axis font
const BYTE_UNITS = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];

const trim = (v, digits) => v.toLocaleString(undefined, { maximumFractionDigits: digits });

/** The smallest of 1, 2, 2.5, 5 or 10 × 10^k that is at least `v`; bytes count in 1024s. */
function niceStep(v, unit = 'count') {
  const base = unit === 'bytes' ? 1024 ** Math.max(0, Math.floor(Math.log(v) / Math.log(1024))) : 1;
  const x = v / base;
  const p = 10 ** Math.floor(Math.log10(x));
  const step = [1, 2, 2.5, 5, 10].find(m => x <= m * p * 1.000001) * p;
  return unit === 'bytes' && step > 500 ? 1024 * base : step * base;
}

/** An axis label: short, without trailing zeros. */
function axisLabel(v, unit, step = 1) {
  if (unit === 'bytes') {
    const i = v > 0 ? Math.min(BYTE_UNITS.length - 1, Math.max(0, Math.floor(Math.log(v) / Math.log(1024) + 1e-9))) : 0;
    return `${trim(v / 1024 ** i, 2)} ${BYTE_UNITS[i]}`;
  }
  if (unit === 'ms' && v > 0) return v < 1 ? `${trim(v * 1000, 1)} µs` : v < 1000 ? `${trim(v, 2)} ms` : `${trim(v / 1000, 2)} s`;
  return trim(v, Math.max(0, 1 - Math.floor(Math.log10(step))));
}

function valueLabel(v, unit) {
  if (v === null) return '–';
  return { bytes: fmt.bytes, ms: fmt.ms, percent: x => `${trim(x, 1)}%` }[unit]?.(v) ?? trim(v, 2);
}

/** Without data, or with zeros only, the axis goes to 100. */
function axisOf(peak, unit, height) {
  if (unit === 'percent') return { top: 100, step: 25 };
  const top = peak > 0 ? peak * 1.1 : 100;
  return { top, step: niceStep((top * GRID_GAP) / Math.max(GRID_GAP, height), unit) };
}

const swatch = i => h('span', { class: `swatch s${i % 8}`, 'aria-hidden': 'true' });

function legend(names, about) {
  return h('div', { class: 'chart-legend' }, names.map((n, i) => h('span', { class: ['legend-item', about && 'explained'], 'data-tip': about && about[i] }, swatch(i), n)));
}

const MARKS = [
  (x, y) => `M${x - 2.5} ${y}a2.5 2.5 0 1 0 5 0a2.5 2.5 0 1 0-5 0z`,
  (x, y) => `M${x - 2.5} ${y - 2.5}h5v5h-5z`,
  (x, y) => `M${x} ${y - 3.2}l3 5.4h-6z`,
  (x, y) => `M${x} ${y - 3.5}l3.5 3.5-3.5 3.5-3.5-3.5z`,
];

export function lineChart({ title, series, unit = 'count', tip, about, every = () => 0 }) {
  const samples = [];       // { at, values } or, for a gap, { at, values: null }
  // The name is there before the first drawing: the plot can have the focus already.
  const plot = h('div', { class: 'chart-plot', tabindex: 0, role: 'img', 'aria-label': `${title}: no data yet`, 'aria-description': about && series.map((n, k) => `${n}: ${about[k]}`).join(' ') });
  const said = h('div', { class: 'visually-hidden', 'aria-live': 'polite' });
  let picked = null;        // the sample under the pointer or the arrow keys
  let area = null;          // { left, right, top, bottom } of the last drawing
  let bubble = null;

  const xOf = i => area.right - ((samples.length - 1 - i) * (area.right - area.left)) / (SAMPLES - 1);

  function linePath(k, y) {
    let d = '';
    let pen = false;
    samples.forEach((s, i) => {
      const v = s.values && s.values[k];
      if (typeof v !== 'number') { pen = false; return; }
      d += `${pen ? 'L' : 'M'}${xOf(i).toFixed(1)} ${y(v).toFixed(1)}${pen ? '' : 'h.01'}`;
      pen = true;
    });
    return d;
  }

  function points(k, y) {
    const mark = MARKS[prefs.get('dashboard.pointStyles') ? k % MARKS.length : 0];
    return samples.map((s, i) => (s.values && typeof s.values[k] === 'number' ? mark(+xOf(i).toFixed(1), +y(s.values[k]).toFixed(1)) : '')).join('');
  }

  function draw() {
    const w = plot.clientWidth, height = plot.clientHeight;
    if (!w || !height) return;
    const values = samples.flatMap(s => s.values || []).filter(v => typeof v === 'number');
    const inner = height - PAD.top - PAD.bottom;
    const { top, step } = axisOf(Math.max(0, ...values), unit, inner);
    const ticks = Array.from({ length: Math.floor(top / step + 1e-9) + 1 }, (_, i) => i * step);
    const labels = ticks.map(v => axisLabel(v, unit, step));
    const labelW = Math.max(...labels.map(l => l.length)) * CHAR_W;
    area = { left: Math.ceil(PAD.left + labelW + 5 + TICK), right: w - PAD.right, top: PAD.top, bottom: height - PAD.bottom };
    const y = v => area.bottom - (v / top) * inner;
    const el = svg('svg', { class: 'chart', width: w, height, 'aria-hidden': 'true' });
    ticks.forEach((v, i) => {
      const at = Math.round(y(v)) + 0.5;
      const text = svg('text', { class: 'axis', x: area.left - TICK - 5, y: at + 4, 'text-anchor': 'end' });
      text.textContent = labels[i];
      el.append(text, svg('path', { class: 'tick', d: `M${area.left - TICK} ${at}H${area.left}` }), svg('path', { class: 'grid', d: `M${area.left} ${at}H${area.right}` }));
    });
    series.forEach((_, k) => {
      const d = linePath(k, y);
      if (d) el.append(svg('path', { class: `series s${k % 8}`, d, 'stroke-width': prefs.get('dashboard.lineWidth') }));
      if (d && prefs.get('dashboard.dataPoints')) el.append(svg('path', { class: `points s${k % 8}`, d: points(k, y) }));
    });
    if (picked !== null && samples[picked]) {
      const x = Math.round(xOf(picked)) + 0.5;
      el.append(svg('path', { class: 'cursor', d: `M${x} ${area.top}V${area.bottom}` }));
    }
    replace(plot, el, bubble);
    const last = samples[samples.length - 1];
    plot.setAttribute('aria-label', `${title}: ${last && last.values ? series.map((n, k) => `${n} ${valueLabel(last.values[k], unit)}`).join(', ') : 'no data yet'}`);
  }

  /** Shows the values of sample `i`, or hides them (null). */
  function pick(i, aloud = false) {
    picked = i;
    const s = i === null ? null : samples[i];
    bubble = null;
    if (s && s.values) {
      const age = `${fmt.num((Date.now() - s.at) / 1000)} seconds ago`;
      const lines = series.map((n, k) => `${n}: ${valueLabel(s.values[k], unit)}`);
      bubble = h('div', { class: 'chart-tip' }, h('div', {}, age), lines.map((t, k) => h('div', { class: 'legend-item' }, swatch(k), t)));
      if (aloud) said.textContent = [age, ...lines].join(', ');
    }
    draw();
    if (bubble) placeBubble();
  }

  function placeBubble() {
    const x = xOf(picked);
    const w = bubble.offsetWidth;
    bubble.style.left = `${x + 12 + w > plot.clientWidth ? Math.max(0, x - 12 - w) : x + 12}px`;
    bubble.style.top = `${Math.max(0, (plot.clientHeight - bubble.offsetHeight) / 2)}px`;
  }

  plot.addEventListener('pointermove', e => {
    if (!area || !samples.length || !prefs.get('dashboard.hover')) return;
    const x = e.clientX - plot.getBoundingClientRect().left;
    const i = Math.round(samples.length - 1 - ((area.right - x) * (SAMPLES - 1)) / (area.right - area.left));
    const next = i >= 0 && i < samples.length ? i : null;
    if (next !== picked) pick(next);
  });
  plot.addEventListener('pointerleave', () => pick(null));
  plot.addEventListener('blur', () => pick(null));
  plot.addEventListener('keydown', e => {
    const step = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
    if (!step || !samples.length) return;
    e.preventDefault();
    pick(Math.min(samples.length - 1, Math.max(0, (picked ?? samples.length) + step)), true);
  });

  const watch = new ResizeObserver(draw);
  watch.observe(plot);
  return {
    el: h('section', { class: 'dash-card chart-card', 'aria-label': title },
      h('div', { class: 'dash-card-head' }, h('h3', { 'data-tip': tip }, title), legend(series, about)), plot, said),
    draw,
    push(values) {
      const at = Date.now();
      const last = samples[samples.length - 1];
      const rate = every();
      if (last && last.values && rate > 0 && at - last.at > 2500 * rate) samples.push({ at, values: null });
      samples.push({ at, values: values && values.map(v => (typeof v === 'number' && isFinite(v) ? v : null)) });
      const extra = Math.max(0, samples.length - SAMPLES);
      samples.splice(0, extra);
      if (picked !== null) pick(picked >= extra ? picked - extra : null); else draw();
    },
    dispose() { watch.disconnect(); },
  };
}

/** A card whose legend carries the names, for charts without a history. */
function stillChart(label, cls) {
  const names = h('div', { class: 'chart-legend' });
  const plot = h('div', { class: 'chart-plot', role: 'img', 'aria-label': label });
  const el = h('section', { class: ['dash-card', 'chart-card', cls], 'aria-label': label }, h('div', { class: 'dash-card-head' }, names), plot);
  return { el, plot, legend: list => replace(names, list.map((n, i) => h('span', { class: 'legend-item' }, swatch(i), n))) };
}

export function pieChart({ label, format = fmt.bytes }) {
  const c = stillChart(label, 'pie-card');
  const point = a => `${(50 + 48 * Math.sin(a)).toFixed(3)} ${(50 - 48 * Math.cos(a)).toFixed(3)}`;
  return {
    el: c.el,
    set(slices) {
      const total = slices.reduce((n, [, v]) => n + v, 0);
      let from = 0;
      const parts = slices.map(([, v], i) => {
        const to = from + (total ? (v / total) * 2 * Math.PI : 0);
        const whole = to - from > 2 * Math.PI - 1e-6;
        const d = whole ? 'M50 2a48 48 0 1 0 .01 0z' : `M50 50L${point(from)}A48 48 0 ${to - from > Math.PI ? 1 : 0} 1 ${point(to)}z`;
        from = to;
        return v > 0 ? svg('path', { class: `slice s${i % 8}`, d }) : null;
      });
      c.legend(slices.map(([n]) => n));
      const text = slices.map(([n, v]) => `${n}: ${format(v)}`);
      replace(c.plot, svg('svg', { class: 'pie', viewBox: '0 0 100 100', 'aria-hidden': 'true' }, ...parts), h('ul', { class: 'pie-values' }, text.map(t => h('li', {}, t))));
      c.plot.setAttribute('aria-label', `${label}: ${text.join(', ')}`);
    },
  };
}

/** Stacked bars, one per row: [name, [value of each series]]. */
export function barChart({ label, series, unit = 'bytes' }) {
  const c = stillChart(label, 'bar-card');
  c.legend(series);
  let rows = [];
  function draw() {
    const w = c.plot.clientWidth, height = c.plot.clientHeight;
    if (!w || !height || !rows.length) return;
    const inner = height - PAD.top - 26;
    const { top, step } = axisOf(Math.max(...rows.map(([, v]) => v.reduce((a, b) => a + b, 0))) / 1.1, unit, inner);
    const ticks = Array.from({ length: Math.floor(top / step + 1e-9) + 1 }, (_, i) => i * step);
    const labels = ticks.map(v => axisLabel(v, unit, step));
    const left = PAD.left + Math.max(...labels.map(l => l.length)) * CHAR_W + 5 + TICK;
    const bottom = PAD.top + inner;
    const y = v => bottom - (v / top) * inner;
    const el = svg('svg', { class: 'chart', width: w, height, 'aria-hidden': 'true' });
    ticks.forEach((v, i) => {
      const at = Math.round(y(v)) + 0.5;
      const text = svg('text', { class: 'axis', x: left - TICK - 5, y: at + 4, 'text-anchor': 'end' });
      text.textContent = labels[i];
      el.append(text, svg('path', { class: 'grid', d: `M${left - TICK} ${at}H${w - PAD.right}` }));
    });
    const slot = (w - PAD.right - left) / rows.length;
    const bar = Math.min(90, slot * 0.6);
    rows.forEach(([name, values], i) => {
      const x = left + slot * i + (slot - bar) / 2;
      let sum = 0;
      values.forEach((v, k) => {
        el.append(svg('rect', { class: `slice s${k % 8}`, x, width: bar, y: y(sum + v), height: Math.max(0, y(sum) - y(sum + v)) }));
        sum += v;
      });
      const text = svg('text', { class: 'axis', x: x + bar / 2, y: height - 8, 'text-anchor': 'middle' });
      text.textContent = name;
      el.append(text);
    });
    replace(c.plot, el);
  }
  const watch = new ResizeObserver(draw);
  watch.observe(c.plot);
  return {
    el: c.el,
    set(next) {
      rows = next;
      c.plot.setAttribute('aria-label', `${label}: ${rows.map(([n, v]) => `${n} ${v.map((x, k) => `${series[k]} ${valueLabel(x, unit)}`).join(', ')}`).join('; ')}`);
      draw();
    },
    dispose() { watch.disconnect(); },
  };
}
