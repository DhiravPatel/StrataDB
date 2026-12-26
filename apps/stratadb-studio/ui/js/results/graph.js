// The Graph Visualiser panel: line, stacked line, bar, stacked bar and pie
// charts of the rows in Data Output.
//
//   const view = createGraph({ output, isRunning, onDispose });
//   view.newResult()     another statement ran: its columns replace the old ones
//
// The chart is drawn on a canvas, which copes with 10 000 rows of 10 columns.
// Colours come from css classes (graph-s0 … graph-s9), so that they follow
// the theme. The legend and the tooltip are ordinary elements.

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { button, buttonGroup, iconButton, setEnabled } from '../ui/button.js';
import { createSelect } from '../ui/select.js';
import { overlay } from '../ui/state.js';
import { clamp, markOrder, stamp } from '../util.js';
import { isNumber, valueAt } from '../json.js';
import { download } from '../export.js';
import { on } from '../shell/events.js';
import { prefs } from '../shell/prefs.js';
import { columnType, isNumeric, valueText } from './cells.js';

prefs.define([{
  key: 'results.graphRowLimit', default: 10000, type: 'number', min: 1, max: 50000, section: 'Query Tool', category: 'Graph Visualiser', label: 'Row Limit',
  help: 'This setting specifies the maximum number of rows that will be plotted on a chart. Increasing this limit may impact performance if charts are plotted with very high numbers of rows.',
}]);

const TYPES = [['line', 'Line Chart'], ['stacked-line', 'Stacked Line Chart'], ['bar', 'Bar Chart'], ['stacked-bar', 'Stacked Bar Chart'], ['pie', 'Pie Chart']];
const ROW_NUMBER = '<Row Number>';
const SELECT_ALL = '<Select All>';
const NO_CHART = 'Generate a graph first.';
const COLOURS = 10;
const FONT = '12px Roboto, sans-serif';
const MAX_KEYS = 60;      // entries of the legend
const MAX_TIP = 12;       // lines of the tooltip
const MAX_LABEL = 26;     // characters of a label below the axis

// -----------------------------------------------------------------------------
// Scales and text

/** Round values from `low` to `high`, about `count` of them. */
function niceTicks(low, high, count) {
  if (low === high) high = low + 1;
  const raw = (high - low) / Math.max(1, count);
  const power = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map(m => m * power).find(s => s >= raw * 0.999) || 10 * power;
  const out = [];
  for (let i = Math.floor(low / step + 1e-9); i * step < high + step * 0.999; i++) out.push(Number((i * step).toPrecision(12)));
  return out;
}

/** 2026-12-24 18:05:22 instead of 2026-12-24T18:05:22.000000000Z. */
function shortLabel(s) {
  const m = /^(\d{4}-\d\d-\d\d)T(\d\d:\d\d:\d\d)(\.\d{1,3})?\d*Z?$/.exec(s);
  const text = m ? `${m[1]} ${m[2]}${m[3] && Number(m[3]) ? m[3] : ''}` : s;
  return text.length > MAX_LABEL ? `${text.slice(0, MAX_LABEL)}…` : text;
}

/** The lowest and highest value of the shown series between two rows. */
function extent(data, from, to, stacked) {
  let low = 0, high = 0;
  for (let i = from; i <= to; i++) {
    let up = 0, down = 0;
    for (const s of data.series) {
      const v = s.off ? null : s.values[i];
      if (v === null) continue;
      if (stacked && v < 0) down += v; else if (stacked) up += v; else { up = Math.max(up, v); down = Math.min(down, v); }
    }
    low = Math.min(low, down);
    high = Math.max(high, up);
  }
  return [low, high];
}

// -----------------------------------------------------------------------------
// Drawing. ink: { text, line, back, series: [colour] }.

/** The place of the plot and its scales, for the rows data.from to data.to. */
function plan(g, w, ht, data) {
  g.font = FONT;
  const bars = data.type.endsWith('bar');
  const n = data.to - data.from + 1;
  const ticks = niceTicks(...extent(data, data.from, data.to, data.type.startsWith('stacked')), clamp(Math.floor(ht / 45), 2, 11));
  const labels = data.labels.slice(data.from, data.to + 1).map(shortLabel);
  const width = l => g.measureText(l).width;
  const widest = labels.reduce((m, l, i) => (i % Math.ceil(n / 500) ? m : Math.max(m, width(l))), 0);
  const turned = widest > 44 && widest + 10 > (w - 80) / n;
  // The first and the last label must fit: they stand below, or left of, their point.
  const scale = Math.max(...ticks.map(t => width(String(t)))) + 14;
  const left = Math.max(scale, bars ? 0 : turned ? widest * 0.71 + 6 : width(labels[0]) / 2 + 4);
  const right = w - Math.max(14, bars || turned ? 0 : width(labels[n - 1]) / 2 + 4);
  const slot = (right - left) / (bars ? n : Math.max(1, n - 1));
  const every = Math.max(1, Math.ceil((turned ? 24 : widest + 10) / slot));
  const bottom = ht - (turned ? Math.ceil(widest * 0.71) + 18 : 26);
  const low = ticks[0], high = ticks[ticks.length - 1];
  return {
    bars, ticks, left, right, top: 8, bottom, slot, labels, turned, every,
    x: i => left + (i - data.from + (bars ? 0.5 : 0)) * slot + (n === 1 && !bars ? (right - left) / 2 : 0),
    y: v => bottom - (v - low) / (high - low) * (bottom - 8),
  };
}

function drawAxes(g, p, data, ink) {
  g.lineWidth = 1;
  g.strokeStyle = ink.line;
  g.fillStyle = ink.text;
  g.textAlign = 'right';
  g.textBaseline = 'middle';
  for (const t of p.ticks) {
    const y = Math.round(p.y(t)) + 0.5;
    g.beginPath();
    g.moveTo(p.left - 6, y);
    g.lineTo(p.right, y);
    g.stroke();
    g.fillText(String(t), p.left - 9, y);
  }
  g.textAlign = p.turned ? 'right' : 'center';
  for (let i = 0; i < p.labels.length; i += p.every) {
    g.save();
    g.translate(p.x(data.from + i), p.bottom + 14);
    if (p.turned) g.rotate(-Math.PI / 4);
    g.fillText(p.labels[i], 0, 0);
    g.restore();
  }
}

function drawLines(g, p, data, ink) {
  const stacked = data.type === 'stacked-line';
  const dots = p.slot >= 14;
  let floor = new Float64Array(data.labels.length);
  const area = (top, base) => {
    g.beginPath();
    for (let i = data.from; i <= data.to; i++) g.lineTo(p.x(i), p.y(top[i]));
    for (let i = data.to; i >= data.from; i--) g.lineTo(p.x(i), p.y(base[i]));
    g.globalAlpha = 0.35;
    g.fill();
    g.globalAlpha = 1;
  };
  data.series.forEach((s, k) => {
    if (s.off) return;
    g.strokeStyle = g.fillStyle = ink.series[k % COLOURS];
    g.lineWidth = 1.5;
    const at = stacked ? floor.map((v, i) => v + (s.values[i] || 0)) : s.values;
    if (stacked) { area(at, floor); floor = at; }
    g.beginPath();
    let open = false;
    const alone = [];
    for (let i = data.from; i <= data.to; i++) {
      if (at[i] === null) { open = false; continue; }
      if (open) g.lineTo(p.x(i), p.y(at[i])); else { g.moveTo(p.x(i), p.y(at[i])); if (i === data.to || at[i + 1] === null) alone.push(i); }
      open = true;
    }
    g.stroke();
    // A value between two gaps has no line: it is always a dot.
    const marks = dots ? data.labels.keys() : alone;
    for (const i of marks) {
      if (i < data.from || i > data.to || at[i] === null) continue;
      g.beginPath();
      g.arc(p.x(i), p.y(at[i]), 3, 0, 2 * Math.PI);
      g.fill();
    }
  });
}

function drawBars(g, p, data, ink) {
  const stacked = data.type === 'stacked-bar';
  const shown = data.series.map((s, k) => ({ s, colour: ink.series[k % COLOURS] })).filter(x => !x.s.off);
  const group = p.slot * 0.8;
  const place = stacked ? group : group / Math.max(1, shown.length);
  const width = Math.max(place * 0.9, 0.5);
  const up = new Float64Array(data.labels.length), down = new Float64Array(data.labels.length);
  shown.forEach(({ s, colour }, k) => {
    g.fillStyle = colour;
    for (let i = data.from; i <= data.to; i++) {
      const v = s.values[i];
      if (v === null) continue;
      const pile = v < 0 ? down : up;
      const base = stacked ? pile[i] : 0;
      pile[i] += v;
      const x = p.x(i) - group / 2 + (stacked ? 0 : k * place) + (place - width) / 2;
      const a = p.y(base), b = p.y(base + v);
      g.fillRect(x, Math.min(a, b), width, Math.abs(a - b));
    }
  });
}

/** The slices of a pie: [{ i, from, to }] in turns, starting at the top. */
function slices(data) {
  const s = data.series[0];
  const size = i => (data.hidden.has(i) ? 0 : Math.max(0, s.values[i] || 0));
  const total = s.values.reduce((n, _, i) => n + size(i), 0);
  let at = 0;
  return total ? s.values.map((_, i) => { const from = at; at += size(i) / total; return { i, from, to: at }; }).filter(x => x.to > x.from) : [];
}

const pieAt = (w, ht) => ({ x: w / 2, y: ht / 2, r: Math.max(10, Math.min(w, ht) / 2 - 8) });
const turn = t => (t - 0.25) * 2 * Math.PI;

function drawPie(g, w, ht, data, ink) {
  const { x, y, r } = pieAt(w, ht);
  const list = slices(data);
  g.strokeStyle = ink.back;
  g.lineWidth = list.length > 1 ? 2 : 0.1;
  for (const s of list) {
    g.fillStyle = ink.series[s.i % COLOURS];
    g.beginPath();
    g.moveTo(x, y);
    g.arc(x, y, r, turn(s.from), turn(s.to));
    g.closePath();
    g.fill();
    if (s.to - s.from > 0.001) g.stroke();
  }
}

function drawChart(g, w, ht, data, ink) {
  g.fillStyle = ink.back;
  g.fillRect(0, 0, w, ht);
  if (data.type === 'pie') { drawPie(g, w, ht, data, ink); return null; }
  const p = plan(g, w, ht, data);
  drawAxes(g, p, data, ink);
  (p.bars ? drawBars : drawLines)(g, p, data, ink);
  return p;
}

// -----------------------------------------------------------------------------
// The chart with its legend, tooltip and zoom

function createChart() {
  const canvas = h('canvas', { class: 'graph-canvas', tabindex: 0, role: 'img' });
  const legend = h('div', { class: 'graph-legend', role: 'group', 'aria-label': 'Legend' });
  const cursor = h('div', { class: 'graph-cursor', hidden: true });
  const band = h('div', { class: 'graph-band', hidden: true });
  const tip = h('div', { class: 'graph-tip', role: 'status', hidden: true });
  const probes = h('div', { hidden: true }, h('i', { class: 'graph-text' }), h('i', { class: 'graph-line' }), h('i', { class: 'graph-back' }), Array.from({ length: COLOURS }, (_, i) => h('i', { class: `graph-s${i}` })));
  const plot = h('div', { class: 'graph-plot' }, canvas, cursor, band, tip);
  const el = h('div', { class: 'graph-chart', hidden: true }, legend, plot, probes);
  let data = null;
  let axes = null;      // what plan() returned for the last drawing
  let at = -1;          // the row under the pointer or the keyboard

  function ink() {
    const [text, line, back, ...series] = [...probes.children].map(p => getComputedStyle(p).color);
    return { text, line, back, series };
  }

  function draw() {
    const w = plot.clientWidth, ht = plot.clientHeight;
    if (!data || !w || !ht) return;
    const scale = window.devicePixelRatio || 1;
    canvas.width = Math.round(w * scale);
    canvas.height = Math.round(ht * scale);
    const g = canvas.getContext('2d');
    g.scale(scale, scale);
    axes = drawChart(g, w, ht, data, ink());
    hideTip();
  }

  // The legend switches series, or slices of a pie, off and on.
  const keys = () => (data.type === 'pie' ? data.labels.map((name, i) => ({ name: shortLabel(name) || '(empty)', i, off: data.hidden.has(i) })) : data.series.map((s, i) => ({ name: s.name, i, off: s.off })));

  function drawLegend() {
    const all = keys();
    replace(legend, all.slice(0, MAX_KEYS).map(k => h('button', { class: 'graph-key', type: 'button', 'aria-pressed': String(!k.off), onclick: () => toggle(k.i) }, h('span', { class: `graph-swatch graph-s${k.i % COLOURS}` }), h('span', { class: 'graph-name' }, k.name))),
      all.length > MAX_KEYS ? h('span', { class: 'graph-more' }, `and ${all.length - MAX_KEYS} more`) : null);
  }

  function toggle(i) {
    if (data.type === 'pie') { if (!data.hidden.delete(i)) data.hidden.add(i); } else data.series[i].off = !data.series[i].off;
    drawLegend();
    draw();
    legend.children[i].focus();
  }

  // Tooltip ---------------------------------------------------------------------

  function hideTip() {
    at = -1;
    tip.hidden = cursor.hidden = true;
  }

  function rowAt(x, y) {
    if (data.type !== 'pie') return clamp(axes.bars ? Math.floor((x - axes.left) / axes.slot) + data.from : Math.round((x - axes.left) / axes.slot) + data.from, data.from, data.to);
    const c = pieAt(plot.clientWidth, plot.clientHeight);
    const dx = x - c.x, dy = y - c.y;
    if (Math.hypot(dx, dy) > c.r) return -1;
    const t = (Math.atan2(dy, dx) / (2 * Math.PI) + 1.25) % 1;
    const s = slices(data).find(q => t >= q.from && t < q.to);
    return s ? s.i : -1;
  }

  function showTip(i, x, y) {
    if (i < 0) { hideTip(); return; }
    if (i !== at) {
      at = i;
      const pie = data.type === 'pie';
      const list = pie ? [{ s: data.series[0], c: i }]
        : data.series.map((s, c) => ({ s, c })).filter(x => !x.s.off);
      const share = pie && slices(data).find(s => s.i === i);
      replace(tip, h('div', { class: 'graph-tip-head' }, data.labels[i] || '(empty)'),
        list.slice(0, MAX_TIP).map(({ s, c }) => h('div', { class: 'graph-tip-row' }, h('span', { class: `graph-swatch graph-s${c % COLOURS}` }), `${s.name}: ${s.text(i)}${share ? ` (${((share.to - share.from) * 100).toFixed(1)}%)` : ''}`)),
        list.length > MAX_TIP ? h('div', {}, `and ${list.length - MAX_TIP} more`) : null);
      if (!pie) {
        cursor.classList.toggle('wide', axes.bars);
        cursor.style.left = `${axes.x(i) - (axes.bars ? axes.slot / 2 : 0.5)}px`;
        cursor.style.width = `${axes.bars ? axes.slot : 1}px`;
        cursor.style.top = `${axes.top}px`;
        cursor.style.height = `${axes.bottom - axes.top}px`;
        cursor.hidden = false;
      }
    }
    tip.hidden = false;
    tip.style.left = `${x + 16 + tip.offsetWidth > plot.clientWidth ? Math.max(0, x - 12 - tip.offsetWidth) : x + 16}px`;
    tip.style.top = `${clamp(y - tip.offsetHeight / 2, 0, Math.max(0, plot.clientHeight - tip.offsetHeight))}px`;
  }

  const point = e => { const r = plot.getBoundingClientRect(); return { x: e.clientX - r.left, y: e.clientY - r.top }; };

  // Zoom: drag over the chart ----------------------------------------------------

  canvas.addEventListener('pointerdown', e => {
    if (e.button !== 0 || !axes) return;
    canvas.setPointerCapture(e.pointerId);
    hideTip();
    const start = clamp(point(e).x, axes.left, axes.right);
    let end = start;
    const move = ev => {
      end = clamp(point(ev).x, axes.left, axes.right);
      band.hidden = Math.abs(end - start) < 4;
      if (!band.hidden) hideTip();
      band.style.left = `${Math.min(start, end)}px`;
      band.style.width = `${Math.abs(end - start)}px`;
      band.style.top = `${axes.top}px`;
      band.style.height = `${axes.bottom - axes.top}px`;
    };
    const up = () => {
      canvas.removeEventListener('pointermove', move);
      canvas.removeEventListener('pointerup', up);
      canvas.removeEventListener('pointercancel', up);
      const wide = !band.hidden;
      band.hidden = true;
      if (wide) zoomTo(rowAt(Math.min(start, end)), rowAt(Math.max(start, end)));
    };
    canvas.addEventListener('pointermove', move);
    canvas.addEventListener('pointerup', up);
    canvas.addEventListener('pointercancel', up);
  });

  function zoomTo(from, to) {
    if (to <= from) return;
    Object.assign(data, { from, to });
    draw();
  }

  canvas.addEventListener('pointermove', e => { if (data && (axes || data.type === 'pie') && band.hidden) { const p = point(e); showTip(rowAt(p.x, p.y), p.x, p.y); } });
  canvas.addEventListener('pointerleave', hideTip);
  canvas.addEventListener('blur', hideTip);
  canvas.addEventListener('keydown', e => {
    const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key];
    if (e.key === 'Escape' && !tip.hidden) { hideTip(); e.preventDefault(); return; }
    if (!step || !data) return;
    e.preventDefault();
    const i = at < 0 ? (step > 0 ? data.from : data.to) : clamp(at + step, data.from, data.to);
    showTip(i, axes ? axes.x(i) : plot.clientWidth / 2, plot.clientHeight / 3);
  });

  const watch = new ResizeObserver(draw);
  watch.observe(plot);
  const dark = matchMedia('(prefers-color-scheme: dark)');
  dark.addEventListener('change', draw);
  const offTheme = on('theme', draw);

  /** The legend and the chart as one PNG, in the colours on screen. */
  function toBlob() {
    const scale = Math.max(2, window.devicePixelRatio || 1);
    const w = plot.clientWidth, ht = plot.clientHeight, top = legend.offsetHeight + 8;
    const out = document.createElement('canvas');
    out.width = w * scale;
    out.height = (ht + top) * scale;
    const g = out.getContext('2d');
    const colours = ink();
    g.scale(scale, scale);
    g.fillStyle = colours.back;
    g.fillRect(0, 0, w, ht + top);
    g.font = FONT;
    g.textBaseline = 'middle';
    const origin = legend.getBoundingClientRect();
    for (const key of legend.querySelectorAll('.graph-key[aria-pressed="true"]')) {
      const r = key.firstChild.getBoundingClientRect(), t = key.lastChild.getBoundingClientRect();
      g.fillStyle = getComputedStyle(key.firstChild).color;
      g.fillRect(r.left - origin.left, r.top - origin.top + 4, r.width, r.height);
      g.fillStyle = colours.text;
      g.fillText(key.textContent, t.left - origin.left, t.top - origin.top + 4 + t.height / 2);
    }
    g.translate(0, top);
    drawChart(g, w, ht, data, colours);
    return new Promise(resolve => { out.toBlob(resolve, 'image/png'); });
  }

  return {
    el, toBlob,
    set(next) {
      data = next;
      el.hidden = !data;
      if (!data) return;
      canvas.setAttribute('aria-label', `${TYPES.find(t => t[0] === data.type)[1]} of ${data.series.map(s => s.name).join(', ')}, ${data.labels.length} rows. The left and right arrow keys read the values.`);
      drawLegend();
      draw();
    },
    resetZoom() { if (data) zoomTo(0, data.labels.length - 1); },
    dispose() { watch.disconnect(); dark.removeEventListener('change', draw); offTheme(); },
  };
}

// -----------------------------------------------------------------------------
// The choice of several columns: chips over a select box

function createMultiSelect({ label, onChange }) {
  let options = [], chosen = [];
  const list = createSelect({ options: [], label, searchable: true, onChange: add });
  const chips = h('div', { class: 'graph-chips' });
  const clear = h('button', { class: 'select-clear', type: 'button', 'aria-label': `Clear ${label}`, onclick: () => set([]) }, icon('close', { size: 16 }));
  const el = h('div', { class: 'graph-multi' }, list.el, chips, clear);

  function draw() {
    const rest = options.filter(o => !chosen.includes(o));
    list.value = null;
    list.setOptions(rest.length > 1 ? [SELECT_ALL, ...rest] : rest);
    replace(chips, chosen.map(o => h('span', { class: 'graph-chip' }, o, h('button', { type: 'button', 'aria-label': `Remove ${o}`, onclick: () => set(chosen.filter(x => x !== o)) }, icon('close', { size: 14 })))));
    el.classList.toggle('filled', chosen.length > 0);
    clear.hidden = !chosen.length;
  }
  function set(next) {
    chosen = next;
    draw();
    onChange();
  }
  function add(v) {
    set(v === SELECT_ALL ? [...options] : [...chosen, v]);
    // The list stays open for the next column.
    if (options.length > chosen.length) list.input.click();
  }
  draw();
  return {
    el,
    get value() { return chosen; },
    setOptions(o) { options = o; chosen = chosen.filter(x => options.includes(x)); draw(); },
  };
}

// -----------------------------------------------------------------------------

/** A series: numbers for the drawing, and text(i) with all their digits. */
function seriesOf(rows, name) {
  const values = rows.map(r => { const v = valueAt(r, name); return isNumber(v) ? Number(v) : null; });
  return { name, off: false, values, text: i => (values[i] === null ? 'no value' : String(valueAt(rows[i], name))) };
}

export function createGraph({ output, isRunning, onDispose }) {
  const chart = createChart();
  const type = createSelect({ options: TYPES, value: 'line', label: 'Graph Type', onChange: () => { drawForm(); draw(null); } });
  const x = createSelect({ options: [], label: 'X Axis', searchable: true, clearable: true, onChange: () => update() });
  const y = createMultiSelect({ label: 'Y Axis', onChange: () => update() });
  const slice = createSelect({ options: [], label: 'Value', searchable: true, clearable: true, onChange: () => update() });
  const xLabel = h('span', { class: 'graph-label' }), yLabel = h('span', { class: 'graph-label' });
  const run = button({ label: 'Generate', icon: 'graph', onClick: () => generate() });
  const fold = iconButton({ icon: 'caret-up', label: 'Collapse', onClick: () => toggleForm() });
  const zoom = iconButton({ icon: 'zoom-fit', label: 'Zoom to original', onClick: () => { chart.resetZoom(); } });
  const save = iconButton({ icon: 'download', label: 'Download', onClick: async () => download(`graph_visualiser-${stamp()}.png`, await chart.toBlob())  });
  const note = h('span', { class: 'graph-note', role: 'status' });
  const form = h('div', { class: 'graph-form' }, h('span', { class: 'graph-label' }, 'Graph Type'), type.el, xLabel, x.el, yLabel, y.el, slice.el);
  const area = h('div', { class: 'graph-area' }, h('div', { class: 'graph-bar' }, buttonGroup([zoom, save], 'Graph'), note), chart.el);
  const el = h('div', { class: 'graph' }, h('div', { class: 'graph-head' }, form, h('span', { class: 'grow' }), h('div', { class: 'btn-group' }, run, fold)), area);
  let drawn = false;

  const values = () => (type.value === 'pie' ? [slice.value].filter(Boolean) : y.value);

  function update() {
    const ready = Boolean(x.value) && values().length > 0;
    setEnabled(run, isRunning() ? 'A query is running.' : ready || `Select the ${type.value === 'pie' ? 'Label and the Value' : 'X Axis and the Y Axis'} first.`);
    setEnabled(zoom, !drawn ? NO_CHART : type.value !== 'pie' || 'A pie chart has no zoom.');
    setEnabled(save, drawn || NO_CHART);
  }

  function draw(data) {
    drawn = Boolean(data);
    chart.set(data);
    if (!data) note.textContent = '';
    update();
  }

  function drawForm() {
    const pie = type.value === 'pie';
    xLabel.textContent = pie ? 'Label' : 'X Axis';
    yLabel.textContent = pie ? 'Value' : 'Y Axis';
    y.el.hidden = pie;
    slice.el.hidden = !pie;
    update();
  }

  /** The columns of the result; the choices that still exist stay. */
  function readColumns() {
    const columns = output.columns(), rows = output.rows();
    const numeric = columns.filter(c => isNumeric(columnType(rows, c)));
    x.setOptions([ROW_NUMBER, ...columns]);
    if (x.value && ![ROW_NUMBER, ...columns].includes(x.value)) x.value = null;
    y.setOptions(numeric);
    slice.setOptions(numeric);
    if (slice.value && !numeric.includes(slice.value)) slice.value = null;
    update();
  }

  function toggleForm() {
    form.hidden = !form.hidden;
    fold.replaceChildren(icon(form.hidden ? 'caret-down' : 'caret-up'));
    fold.dataset.tip = form.hidden ? 'Expand' : 'Collapse';
    fold.setAttribute('aria-label', fold.dataset.tip);
  }

  async function generate() {
    const limit = prefs.get('results.graphRowLimit');
    const kind = type.value;
    const done = overlay(area, 'Fetching all the records...');
    const ok = await output.ensure(limit);
    done();
    if (!ok) return;
    const all = output.rows(), rows = all.slice(0, limit);
    if (!rows.length) return;
    const labels = x.value === ROW_NUMBER ? rows.map((_, i) => String(i + 1)) : rows.map(r => markOrder(valueText(valueAt(r, x.value))));
    draw({ type: kind, labels, from: 0, to: rows.length - 1, hidden: new Set(), series: values().map(name => seriesOf(rows, name)) });
    const notes = [];
    if (all.length > rows.length || output.more()) notes.push(`Only the first ${rows.length} rows are plotted (Preferences, Query Tool, Graph Visualiser: Row Limit).`);
    if (kind === 'pie' && rows.some(r => valueAt(r, slice.value) < 0)) notes.push('Negative values have no slice.');
    note.textContent = notes.join(' ');
  }

  const off = on('commands', update);
  drawForm();
  readColumns();
  return {
    el,
    newResult() { draw(null); readColumns(); },
    focus: () => type.input.focus(),
    dispose() { off(); chart.dispose(); onDispose(); },
  };
}
