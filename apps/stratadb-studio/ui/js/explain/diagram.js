// The Graphical tab: the plan as a diagram, read from left to right.
//
//   const d = createDiagram(plan, { summary: [[name, value]] });
//   parent.append(d.el);  d.dispose()
//
// Each step is a picture with its name; the arrow to the next step is wider
// the more rows it carries. Hover a step for its numbers, click it for all
// its properties. The button at the top right shows those of the whole plan.

import { h, svg, replace } from '../dom.js';
import { clamp, stamp } from '../util.js';
import { download } from '../export.js';
import { iconButton } from '../ui/button.js';
import { createToolbar } from '../ui/toolbar.js';
import { millis } from './plan.js';

// Distances between the centres of the pictures, and from the edges. BAR is
// the space for the buttons above the drawing (padding of .explain-canvas).
const COL = 266, ROW = 142, LEFT = 70, TOP = 34, BAR = 34;
const ZOOM_STEP = 1.2, ZOOM_MIN = 0.3, ZOOM_MAX = 3;
const LINE_CHARS = 18;

// ---------------------------------------------------------------------------
// Pictures, on a 40×40 grid: [class in css/explain.css: pic-…, path]

/** A table: cells, a header row, and the lines between them. */
function sheet(x, y, w, height, cols, rows) {
  const dx = w / cols, dy = height / rows;
  let lines = '';
  for (let c = 1; c < cols; c++) lines += `M${x + c * dx} ${y}v${height}`;
  for (let r = 2; r < rows; r++) lines += `M${x} ${y + r * dy}h${w}`;
  return [['cell', `M${x} ${y}h${w}v${height}h${-w}z`], ['head', `M${x} ${y}h${w}v${dy}h${-w}z`], ['rule', lines]];
}

const PICTURES = {
  scan: [...sheet(12, 3, 24, 34, 4, 6), ['mark', 'M5 6v24M1.5 26 5 31l3.5-5']],
  segments: [2.5, 15, 27.5].flatMap(y => [['cell', `M5 ${y}h30v10H5z`], ['head', `M5 ${y}h7.5v10H5z`], ['rule', `M20 ${y}v10M27.5 ${y}v10`]]),
  index: [...sheet(20, 4, 17, 32, 3, 6), ['alt', 'M2.5 3h8v7h-8zM2.5 30h8v7h-8z'], ['go', 'M6.5 10v20M6.5 14.5h13M6.5 20.5h13M6.5 26h13']],
  memtable: [['pin', 'M13 3v6M20 3v6M27 3v6M13 31v6M20 31v6M27 31v6M3 13h6M3 20h6M3 27h6M31 13h6M31 20h6M31 27h6'], ['alt', 'M8 8h24v24H8z'], ...sheet(12.5, 12.5, 15, 15, 3, 3)],
  metadata: [['cell', 'M7 3h20l6 6v28H7z'], ['head', 'M27 3l6 6h-6z'], ['mark', 'M12.5 31v-6M17.5 31V19M22.5 31v-9M27.5 31V15.5']],
  filter: [['alt', 'M4 5h32L23.5 20.5V35l-7-4.5v-10z'], ['mark', 'M9.5 9.5h21']],
  project: [...sheet(7, 3, 26, 34, 3, 6), ['pick', 'M15.7 3h8.6v34h-8.6z']],
  aggregate: [['head', 'M3 4h11v8H3z'], ['cell', 'M3 16h11v8H3zM3 28h11v8H3z'], ['alt', 'M27 14h11v12H27z'], ['go', 'M14 8h4.5v24H14M14 20h12M22 16l4.5 4-4.5 4']],
  sort: [['cell', 'M13 4h7v7h-7zM13 12.5h13v7H13zM13 21h18v7H13zM13 29.5h24v7H13z'], ['mark', 'M6 6v27M2.5 28.5 6 33.5l3.5-5']],
  limit: [...sheet(7, 3, 26, 16, 4, 3), ['stop', 'M2.5 23.5h35'], ['faint', 'M7 28h26v9H7zM13.5 28v9M20 28v9M26.5 28v9']],
  step: [['alt', 'M9 5h22a4 4 0 0 1 4 4v22a4 4 0 0 1-4 4H9a4 4 0 0 1-4-4V9a4 4 0 0 1 4-4z'], ['mark', 'M13 20h.1M20 20h.1M27 20h.1']],
};

const picture = (name, x, y) => svg('g', { transform: `translate(${x - 20} ${y - 20})` },
  ...PICTURES[name].map(([kind, d]) => svg('path', { d, class: `pic-${kind}` })));

// ---------------------------------------------------------------------------
// Layout and arrows

/** The first input of a step stays in its row, the others go below. */
function place(node, depth, row, spots) {
  spots.set(node, { depth, row });
  let next = row;
  for (const c of node.children) next = place(c, depth + 1, next, spots);
  return Math.max(next, row + 1);
}

/** The rows that leave a step, as far as the server reports them. */
function rowsOut(node) {
  const { actual, plan, held } = node.rows;
  if (actual !== undefined) return { n: Number(actual), text: `${actual} rows` };
  if (held !== undefined) return { n: Number(held), text: `${held} rows in memory` };
  if (plan !== undefined) return { n: Number(plan), text: `${plan} rows estimated` };
  if (node.type === 'Project') return rowsOut(node.children[0]);
  const next = node.parent;
  if (next && next.type === 'Limit') return { n: Number(next.props[0][1]), text: `at most ${next.props[0][1]} rows` };
  const all = next && next.type === 'Scan' && rowsOut(next);
  return all ? { n: all.n, text: `part of the ${all.text} of the scan` } : null;
}

const lineWidth = rows => (rows && rows.n > 0 ? clamp(1 + Math.log10(rows.n), 1, 9) : 1);

function arrow(node, from, to) {
  const rows = rowsOut(node);
  const w = lineWidth(rows);
  const x0 = from.x + 41, tip = to.x - 30;
  const head = Math.round(11 + 2.6 * w), half = Math.round(6 + 1.3 * w) / 2;
  const straight = from.y === to.y;
  const path = straight ? `M${x0} ${from.y}H${tip - head + 1}` : `M${x0} ${from.y}h55L${x0 + 112} ${to.y}`;
  const line = svg('path', { d: path, class: 'explain-line' });
  line.setAttribute('stroke-width', w.toFixed(1));
  return svg('g', { 'data-tip': rows ? rows.text : 'rows not reported by the server' }, line,
    straight ? svg('path', { d: `M${tip - head} ${from.y - half}L${tip} ${from.y}l${-head} ${half}z`, class: 'explain-head' }) : null,
    svg('path', { d: path, class: 'explain-touch' }));
}

/** At most two lines of a name. */
function wrap(label) {
  if (label.length <= LINE_CHARS) return [label];
  const space = label.lastIndexOf(' ', LINE_CHARS);
  const at = space > 0 ? space : LINE_CHARS - 1;
  const rest = label.slice(at).trim();
  return [space > 0 ? label.slice(0, at) : `${label.slice(0, at)}-`, rest.length > LINE_CHARS ? `${rest.slice(0, LINE_CHARS - 1)}…` : rest];
}

const short = (s, max = 240) => (s.length > max ? `${s.slice(0, max)}…` : s);

/** "Filter (rows=1031) (actual rows=1031)" */
export function describe(node, elapsed) {
  const { plan, actual } = node.rows;
  const ran = [elapsed && `time=${millis(elapsed)}`, actual !== undefined && `rows=${actual}`].filter(Boolean).join(' ');
  return [node.type === 'Scan' ? `Scan on ${node.label}` : node.type, node.note && `(${node.note})`,
    plan !== undefined && `(rows=${plan})`, ran && `(actual ${ran})`].filter(Boolean).join(' ');
}

function step(node, at, elapsed, onOpen) {
  const main = node.type === 'Scan' ? '' : (node.props.find(p => p[1] !== '0') || ['', ''])[1];
  const g = svg('g', { class: 'explain-node', role: 'button', tabindex: 0, 'aria-label': describe(node, elapsed), 'data-tip': describe(node, elapsed), 'data-tip-note': short(main) || null },
    svg('rect', { x: at.x - 34, y: at.y - 26, width: 68, height: 52, rx: 4, class: 'explain-spot' }),
    picture(node.icon, at.x, at.y),
    ...wrap(node.label).map((line, i) => { const t = svg('text', { x: at.x, y: at.y + 38 + i * 16, 'text-anchor': 'middle' }); t.textContent = line; return t; }));
  g.addEventListener('click', () => onOpen(node, g));
  return g;
}

// ---------------------------------------------------------------------------
// Properties of a step or of the plan

function properties(node, elapsed) {
  const { plan, actual, x } = node.rows;
  return [
    ['Node Type', node.type],
    plan !== undefined && ['Plan Rows', plan], actual !== undefined && ['Actual Rows', actual], x !== undefined && ['Rows X', x],
    elapsed && ['Actual Total Time', millis(elapsed)],
    ...node.props,
  ].filter(Boolean);
}

function createDetails(onClose) {
  const title = h('div', { class: 'explain-details-title' });
  const body = h('tbody');
  const close = iconButton({ icon: 'close', label: 'Close', size: 'small', ghost: true, onClick: () => onClose() });
  const el = h('section', { class: 'explain-details', 'aria-label': 'Details', hidden: true },
    h('header', {}, title, close), h('div', { class: 'explain-details-body', tabindex: 0, role: 'group', 'aria-label': 'Properties' }, h('table', { 'aria-label': 'Properties' }, body)));
  return {
    el,
    show(name, rows) {
      title.textContent = name;
      replace(body, rows.map(([k, v]) => h('tr', {}, h('th', { scope: 'row' }, k), h('td', {}, v))));
      el.setAttribute('aria-label', `Details of ${name}`);
      el.hidden = false;
      el.lastChild.scrollTop = 0;
    },
    hide() { el.hidden = true; },
  };
}

// ---------------------------------------------------------------------------
// Download

const LOOK = {
  path: ['fill', 'stroke', 'stroke-width', 'stroke-linejoin', 'stroke-linecap', 'stroke-dasharray'],
  text: ['fill', 'font-family', 'font-size', 'letter-spacing'],
};

/** The drawing as a file of its own: the styles become attributes. */
function standalone(drawing, width, height) {
  const copy = drawing.cloneNode(true);
  const styled = [...drawing.querySelectorAll('path, text')];
  [...copy.querySelectorAll('path, text')].forEach((el, i) => {
    const css = getComputedStyle(styled[i]);
    for (const name of LOOK[el.localName]) el.setAttribute(name, css.getPropertyValue(name));
  });
  for (const el of copy.querySelectorAll('.explain-touch, .explain-spot')) el.remove();
  for (const el of copy.querySelectorAll('[data-tip]')) {
    const t = svg('title');
    t.textContent = el.dataset.tip;
    el.prepend(t);
  }
  for (const el of copy.querySelectorAll('*')) for (const a of ['class', 'tabindex', 'role', 'data-tip', 'data-tip-note', 'aria-label']) el.removeAttribute(a);
  copy.removeAttribute('class');
  copy.setAttribute('width', width);
  copy.setAttribute('height', height);
  copy.prepend(svg('rect', { width, height, fill: getComputedStyle(drawing.parentElement).backgroundColor }));
  return `<?xml version="1.0" encoding="UTF-8"?>\n${new XMLSerializer().serializeToString(copy)}\n`;
}

// ---------------------------------------------------------------------------

export function createDiagram(plan, { summary }) {
  const spots = new Map();
  const rows = place(plan.root, 0, 0, spots);
  const depth = Math.max(...[...spots.values()].map(s => s.depth));
  const width = LEFT * 2 + depth * COL, height = TOP + (rows - 1) * ROW + 74;
  for (const s of spots.values()) Object.assign(s, { x: LEFT + (depth - s.depth) * COL, y: TOP + s.row * ROW });

  let scale = 1;
  let open = null; // what the details are about: a node, or 'summary'
  const elapsedOf = node => (node === plan.root ? plan.elapsed : undefined);
  const details = createDetails(() => show(null));
  const steps = new Map();
  const arrows = plan.nodes.filter(n => n.parent).map(n => arrow(n, spots.get(n), spots.get(n.parent)));
  for (const n of plan.nodes) steps.set(n, step(n, spots.get(n), elapsedOf(n), node => show(open === node ? null : node)));
  const drawing = svg('svg', { class: 'explain-drawing', viewBox: `0 0 ${width} ${height}`, role: 'group', 'aria-label': 'Plan' }, ...arrows, ...steps.values());
  const canvas = h('div', { class: 'explain-canvas' }, drawing);

  function show(what) {
    const from = open;
    open = what;
    info.hidden = Boolean(what);
    for (const [n, g] of steps) g.classList.toggle('selected', n === what);
    if (what === 'summary') details.show('Summary', summary);
    else if (what) details.show(what.label, properties(what, elapsedOf(what)));
    else {
      const back = details.el.contains(document.activeElement);
      details.hide();
      if (back) (from === 'summary' ? info : steps.get(from)).focus();
    }
    canvas.classList.toggle('beside', Boolean(what));
    if (steps.has(what)) steps.get(what).scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }

  function zoom(next) {
    scale = clamp(next, ZOOM_MIN, ZOOM_MAX);
    drawing.setAttribute('width', Math.round(width * scale));
    drawing.setAttribute('height', Math.round(height * scale));
    bar.update();
  }

  /** The whole plan in view, but never larger than its real size. */
  function fit() {
    zoom(Math.min(1, (canvas.clientWidth - 2) / width, (canvas.clientHeight - BAR - 2) / height));
    canvas.scrollTo(0, 0);
  }

  const info = iconButton({ icon: 'info', label: 'Summary', size: 'small', cls: 'explain-info', onClick: () => show('summary') });
  const bar = createToolbar({ label: 'Plan diagram', small: true, groups: [
    [
      { icon: 'zoom-in', label: 'Zoom in', onClick: () => zoom(scale * ZOOM_STEP), enabled: () => scale < ZOOM_MAX || 'This is the largest size.' },
      { icon: 'zoom-fit', label: 'Zoom to fit', onClick: fit },
      { icon: 'zoom-out', label: 'Zoom out', onClick: () => zoom(scale / ZOOM_STEP), enabled: () => scale > ZOOM_MIN || 'This is the smallest size.' },
    ],
    [{ icon: 'download', label: 'Download as SVG', onClick: () => download(`strata-explain-${stamp()}.svg`, standalone(drawing, width, height), 'image/svg+xml') }],
  ] });
  const el = h('div', { class: 'explain-graph' }, canvas, bar.el, info, details.el);

  /** Left and right follow the arrows; up and down go through the inputs. */
  function neighbour(node, key) {
    const inputs = node.parent ? node.parent.children : [node];
    return { ArrowRight: node.parent, ArrowLeft: node.children[0], ArrowDown: inputs[inputs.indexOf(node) + 1], ArrowUp: inputs[inputs.indexOf(node) - 1] }[key];
  }
  el.addEventListener('keydown', e => {
    if (e.key === 'Escape' && open) { e.preventDefault(); show(null); return; }
    const node = plan.nodes.find(n => steps.get(n) === e.target);
    if (!node) return;
    const next = neighbour(node, e.key);
    if (next) { e.preventDefault(); steps.get(next).focus(); }
    if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); show(open === node ? null : node); }
  });
  canvas.addEventListener('wheel', e => {
    if (!e.ctrlKey && !e.metaKey) return;
    e.preventDefault();
    zoom(scale * (e.deltaY < 0 ? ZOOM_STEP : 1 / ZOOM_STEP));
  }, { passive: false });
  zoom(1);
  return { el, dispose: bar.dispose };
}
