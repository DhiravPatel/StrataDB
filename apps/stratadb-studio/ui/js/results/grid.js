// The results grid. Only the rows on screen are in the page, so 100 000 rows
// scroll as smoothly as 100.
//
//   const g = createGrid({ columns, declared, onOpen, onSelect, menu });
//   g.setRows(rows, offset)     another page: row numbers start at offset + 1
//   g.selection()               { columns, rows, kind } or null
//   g.selectedRows()            number of whole rows that are selected
//   g.sortBy(column, 1 | -1 | 0)   g.fit(column)   g.refresh()   g.focus()   g.dispose()
//
// declared: Map of column → type. onOpen(column, value, rect): a cell was
// opened (Enter, double-click). menu(column) → items of the context menu.
//
// Mouse: a cell, a drag or Shift+click for a range, a row number, a column
// header (Ctrl or Cmd adds, Shift extends), the corner for everything.
// Keyboard: arrows, Page Up/Down, Home, End, with Ctrl to the edges and with
// Shift to extend; Ctrl+A; Ctrl+Space a column, Shift+Space a row; Shift+F10
// or the menu key for the context menu of the current cell.
// The grid keeps the focus and names the current cell (aria-activedescendant).

import { h, replace, uid } from '../dom.js';
import { icon } from '../icons.js';
import { clamp, IS_MAC } from '../util.js';
import { valueAt } from '../json.js';
import { prefs } from '../shell/prefs.js';
import { contextMenu, openMenu } from '../ui/menu.js';
import { cellView, columnType, compareValues, isNumeric, textWidth } from './cells.js';

const GRID = { section: 'Query Tool', category: 'Results grid' };
prefs.define([
  { key: 'results.sizedBy', default: 'data', type: 'select', options: [['data', 'Column data'], ['name', 'Column name']], ...GRID, label: 'Columns sized by', help: "If set to 'Column data', columns are as wide as the widest value of the page. If set to 'Column name', as wide as the name or the data type." },
  { key: 'results.maxColumnWidth', default: 0, type: 'number', min: 0, max: 5000, ...GRID, label: 'Maximum column width', help: "In pixels, when 'Columns sized by' is set to 'Column data'. 0 stands for 420 pixels. A double-click on the edge of a header shows the whole column." },
  { key: 'results.maxLength', default: 200, type: 'number', min: 10, max: 5000, ...GRID, label: 'Max column data display length', help: 'Maximum number of characters to display in a data cell.' },
  { key: 'results.striped', default: true, type: 'switch', ...GRID, label: 'Striped rows?', help: 'If on, the rows of the grid have alternating background colours.' },
]);

const OVERSCAN = 12;          // rows drawn above and below the visible ones
const MIN_WIDTH = 40;
const MAX_WIDTH = 420;        // of a column sized by its data, unless the preference says otherwise
const MAX_FIT = 2000;
const NUMBER_WIDTH = 44;
const PADDING = 17;           // of a cell, with its border
const HEAD_EXTRA = 38;        // of a header: padding and icon
const MEASURED = 2000;        // rows read to size a column
const READ_ONLY = 'Read-only column. Right-click the header to sort this page.';

const range = (a, b) => Array.from({ length: Math.abs(b - a) + 1 }, (_, i) => Math.min(a, b) + i);

export function createGrid({ columns, declared, onOpen, onSelect, menu }) {
  const id = uid('grid');
  let rows = [], order = [], offset = 0;
  let types = [], widths = [], numberWidth = NUMBER_WIDTH;
  const sized = new Set();    // columns whose width the user chose
  let cursor = null;          // { r, c }
  let picked = null;          // { kind: 'cells' | 'rows' | 'cols' | 'all', from, to, set }
  let sort = null;            // { c, dir }
  let first = 0, last = 0;    // rows in the page
  let told = '';
  const drawn = new Map();    // row → <tr>

  const cols = columns.map(() => h('col'));
  const numberCol = h('col');
  const heads = columns.map(headCell);
  const corner = h('th', { class: 'row-number', role: 'columnheader', 'aria-label': 'Select all' });
  const headRow = h('tr', { role: 'row', 'aria-rowindex': 1 }, corner, heads);
  const body = h('tbody', { role: 'rowgroup' });
  const table = h('table', { class: 'grid', role: 'none' }, h('colgroup', {}, numberCol, cols), h('thead', { role: 'rowgroup' }, headRow), body);
  const canvas = h('div', { class: 'grid-canvas' }, table);
  const el = h('div', { class: 'grid-wrap', role: 'grid', tabindex: 0, 'aria-label': 'Data Output', 'aria-multiselectable': 'true', 'aria-readonly': 'true', 'aria-colcount': columns.length + 1 }, canvas);

  function headCell(name, c) {
    const grip = h('span', { class: 'col-grip', 'data-col': c });
    return h('th', { class: 'col-head', role: 'columnheader', 'aria-colindex': c + 2, 'data-col': c },
      h('div', { class: 'col-text' }, h('div', { class: 'col-name' }, name), h('div', { class: 'col-type' })),
      h('span', { class: 'col-sort' }), h('span', { class: 'col-lock', 'data-tip': READ_ONLY }, icon('lock', { size: 14 })), grip);
  }

  const metric = name => parseFloat(getComputedStyle(el).getPropertyValue(name));
  let rowHeight = 25, headHeight = 40;
  const value = (r, c) => valueAt(rows[order[r]], columns[c]);

  // ---------------------------------------------------------------------------
  // Widths

  const gridFont = weight => `${weight} ${getComputedStyle(el).getPropertyValue('--fs-grid') || '12px'} Roboto`;

  function headWidth(c) {
    return textWidth([columns[c], types[c]], gridFont(400)) + HEAD_EXTRA;
  }

  function dataWidth(c) {
    const max = prefs.get('results.maxLength');
    return textWidth(rows.slice(0, MEASURED).map(r => cellView(valueAt(r, columns[c]), max).text), gridFont(400)) + PADDING;
  }

  function autoWidth(c) {
    const head = headWidth(c);
    if (prefs.get('results.sizedBy') === 'name') return head;
    return Math.max(head, Math.min(dataWidth(c), prefs.get('results.maxColumnWidth') || MAX_WIDTH));
  }

  function applyWidths() {
    numberCol.style.width = `${numberWidth}px`;
    cols.forEach((col, c) => { col.style.width = `${widths[c]}px`; });
    const total = widths.reduce((n, w) => n + w, numberWidth);
    table.style.width = canvas.style.width = `${total}px`;
  }

  const setWidth = (c, w) => { sized.add(c); widths[c] = Math.round(clamp(w, MIN_WIDTH, MAX_FIT)); applyWidths(); };

  // ---------------------------------------------------------------------------
  // Rows

  function draw(force = false) {
    const a = Math.max(0, Math.floor(el.scrollTop / rowHeight) - OVERSCAN);
    const b = Math.min(order.length, Math.ceil((el.scrollTop + el.clientHeight) / rowHeight) + OVERSCAN);
    if (!force && a === first && b === last) return;
    if (force) { drawn.clear(); body.replaceChildren(); }
    for (const [r, tr] of drawn) if (r < a || r >= b) { tr.remove(); drawn.delete(r); }
    // What is left is one block of neighbours: rows go before or after it.
    const block = body.firstChild;
    const before = document.createDocumentFragment(), after = document.createDocumentFragment();
    const kept = Math.min(...drawn.keys());
    for (let r = a; r < b; r++) if (!drawn.has(r)) (r < kept && block ? before : after).append(row(r));
    body.prepend(before);
    body.append(after);
    first = a;
    last = b;
    table.style.marginTop = `${a * rowHeight}px`;
    markCursor();
  }

  function row(r) {
    const max = prefs.get('results.maxLength');
    const n = document.createElement('th');
    n.className = 'row-number';
    n.setAttribute('role', 'rowheader');
    n.textContent = String(offset + order[r] + 1);
    const tr = h('tr', { role: 'row', 'aria-rowindex': r + 2, class: r % 2 ? '' : 'odd' }, n);
    for (let c = 0; c < columns.length; c++) {
      const v = cellView(value(r, c), max);
      const td = document.createElement('td');
      td.setAttribute('role', 'gridcell');
      td.setAttribute('aria-colindex', c + 2);
      td.className = isNumeric(types[c]) ? `${v.cls} num` : v.cls;
      td.textContent = v.text;
      tr.append(td);
    }
    drawn.set(r, tr);
    paint(tr, r);
    return tr;
  }

  // ---------------------------------------------------------------------------
  // Selection

  const inside = (x, a, b) => x >= Math.min(a, b) && x <= Math.max(a, b);

  function isPicked(r, c) {
    if (!picked) return false;
    if (picked.kind === 'all') return true;
    if (picked.kind === 'cells') return inside(r, picked.from.r, picked.to.r) && inside(c, picked.from.c, picked.to.c);
    return picked.set.has(picked.kind === 'rows' ? r : c);
  }
  const rowPicked = r => Boolean(picked) && (picked.kind === 'all' || (picked.kind === 'rows' && picked.set.has(r)));
  const colPicked = c => Boolean(picked) && (picked.kind === 'all' || (picked.kind === 'cols' && picked.set.has(c)));

  function mark(cell, on) {
    if (cell.classList.contains('selected') === on) return;
    cell.classList.toggle('selected', on);
    cell.setAttribute('aria-selected', String(on));
  }

  function paint(tr, r) {
    mark(tr.cells[0], rowPicked(r));
    for (let c = 0; c < columns.length; c++) mark(tr.cells[c + 1], isPicked(r, c));
  }

  /** The current cell has an id, for screen readers, and an outline. */
  function markCursor() {
    const old = body.querySelector('.cursor');
    if (old) { old.classList.remove('cursor'); old.removeAttribute('id'); }
    const tr = cursor && drawn.get(cursor.r);
    if (!tr) { el.removeAttribute('aria-activedescendant'); return; }
    const td = tr.cells[cursor.c + 1];
    td.classList.add('cursor');
    td.id = `${id}-cell`;
    el.setAttribute('aria-activedescendant', td.id);
  }

  function changed() {
    for (const [r, tr] of drawn) paint(tr, r);
    heads.forEach((th, c) => mark(th, colPicked(c)));
    mark(corner, Boolean(picked) && picked.kind === 'all');
    markCursor();
    // A drag changes the range often, but not what the toolbar offers.
    const now = picked ? `${picked.kind}${picked.set ? picked.set.size : ''}` : '';
    if (now !== told) { told = now; onSelect(); }
  }

  const sameKind = kind => picked && picked.kind === kind;

  function pickCells(r, c, extend) {
    const from = extend && cursor ? (sameKind('cells') ? picked.from : cursor) : { r, c };
    cursor = { r, c };
    picked = { kind: 'cells', from, to: { r, c } };
    changed();
  }

  /** Whole rows or columns; add: Ctrl or Cmd, extend: Shift. */
  function pickLines(kind, i, { add = false, extend = false } = {}) {
    const from = extend && sameKind(kind) ? picked.from : i;
    const base = add && sameKind(kind) ? picked.set : new Set();
    const set = new Set(base);
    if (add && !extend && base.has(i)) set.delete(i); else for (const x of range(from, i)) set.add(x);
    picked = set.size ? { kind, from, set, base } : null;
    if (!cursor) cursor = { r: 0, c: 0 };
    cursor = kind === 'rows' ? { r: i, c: cursor.c } : { r: cursor.r, c: i };
    changed();
  }

  /** While dragging over row numbers or headers. */
  function extendLines(kind, i) {
    if (!sameKind(kind)) return;
    picked.set = new Set([...picked.base, ...range(picked.from, i)]);
    changed();
  }

  function pickAll() {
    if (!order.length) return;
    cursor = cursor || { r: 0, c: 0 };
    picked = { kind: 'all' };
    changed();
  }

  function selection() {
    if (!picked || !order.length) return null;
    const { kind, from, to, set } = picked;
    const sorted = [...(set || [])].sort((a, b) => a - b);
    const rs = kind === 'cells' ? range(from.r, to.r) : kind === 'rows' ? sorted : order.map((_, r) => r);
    const cs = kind === 'cells' ? range(from.c, to.c) : kind === 'cols' ? sorted : columns.map((_, c) => c);
    return { kind, columns: cs.map(c => columns[c]), rows: rs.map(r => rows[order[r]]) };
  }

  // ---------------------------------------------------------------------------
  // Mouse

  /** The cell at a point, or the nearest one. */
  function cellAt(x, y) {
    const box = el.getBoundingClientRect();
    let left = x - box.left + el.scrollLeft - numberWidth, c = 0;
    while (c < columns.length - 1 && left >= widths[c]) { left -= widths[c]; c += 1; }
    return { r: clamp(Math.floor((y - box.top - headHeight + el.scrollTop) / rowHeight), 0, order.length - 1), c };
  }

  /** Follows the pointer until it is released; scrolls when it leaves the grid. */
  function drag(e, onMove) {
    let point = { x: e.clientX, y: e.clientY };
    let frame = 0;
    const beyond = (v, low, high) => (v < low ? v - low : v > high ? v - high : 0);
    const step = () => {
      const box = el.getBoundingClientRect();
      const dx = beyond(point.x, box.left + numberWidth, box.left + el.clientWidth), dy = beyond(point.y, box.top + headHeight, box.top + el.clientHeight);
      frame = dx || dy ? requestAnimationFrame(step) : 0;
      el.scrollBy(clamp(dx, -40, 40), clamp(dy, -40, 40));
      onMove(point);
    };
    const move = ev => { point = { x: ev.clientX, y: ev.clientY }; if (!frame) step(); };
    const stop = () => {
      cancelAnimationFrame(frame);
      document.removeEventListener('pointermove', move);
      document.removeEventListener('pointerup', stop);
      document.removeEventListener('pointercancel', stop);
    };
    document.addEventListener('pointermove', move);
    document.addEventListener('pointerup', stop);
    document.addEventListener('pointercancel', stop);
  }

  function dragCells(e) {
    drag(e, p => { const at = cellAt(p.x, p.y); if (at.r !== cursor.r || at.c !== cursor.c) pickCells(at.r, at.c, true); });
  }

  function dragLines(e, kind) {
    let was = picked && picked.from;
    drag(e, p => { const at = cellAt(p.x, p.y); const i = kind === 'rows' ? at.r : at.c; if (i !== was) { was = i; extendLines(kind, i); } });
  }

  function resize(e, c) {
    const start = widths[c] - e.clientX;
    drag(e, p => setWidth(c, start + p.x));
  }

  el.addEventListener('pointerdown', e => {
    const cell = e.target.closest('th, td');
    const menuClick = IS_MAC && e.ctrlKey; // the right click of a Mac
    if (e.button !== 0 || !cell || menuClick) return;
    if (e.target.classList.contains('col-grip')) { resize(e, Number(e.target.dataset.col)); return; }
    const how = { add: e.ctrlKey || e.metaKey, extend: e.shiftKey };
    if (cell === corner) pickAll();
    else if (cell.dataset.col !== undefined) { pickLines('cols', Number(cell.dataset.col), how); dragLines(e, 'cols'); }
    else if (cell.classList.contains('row-number')) { pickLines('rows', rowOf(cell), how); dragLines(e, 'rows'); }
    else { pickCells(rowOf(cell), cell.cellIndex - 1, e.shiftKey); dragCells(e); }
  });
  // Shift+click would select the text of the page.
  el.addEventListener('mousedown', e => { if (e.shiftKey) { e.preventDefault(); el.focus({ preventScroll: true }); } });
  const rowOf = cell => first + cell.parentElement.sectionRowIndex;

  el.addEventListener('dblclick', e => {
    if (e.target.classList.contains('col-grip')) fit(Number(e.target.dataset.col));
    else if (e.target.closest('td')) open();
  });

  const itemsFor = c => menu(c, sort && sort.c === c ? sort.dir : 0);

  /** The menu is that of the column under the pointer; the selection stays when the pointer is on it. */
  contextMenu(el, e => {
    if (!order.length) return null;
    const cell = e.target.closest('th, td');
    if (cell && cell.dataset.col !== undefined) {
      const c = Number(cell.dataset.col);
      if (!colPicked(c)) pickLines('cols', c);
      return itemsFor(c);
    }
    if (cell && cell !== corner) {
      const r = rowOf(cell), c = cell.cellIndex - 1;
      if (c < 0) { if (!rowPicked(r)) pickLines('rows', r); } else {
        if (!isPicked(r, c)) pickCells(r, c);
        return itemsFor(c);
      }
    }
    return cursor ? itemsFor(cursor.c) : null;
  });

  function showMenu() {
    reveal();
    if (!isPicked(cursor.r, cursor.c)) pickCells(cursor.r, cursor.c);
    const box = drawn.get(cursor.r).cells[cursor.c + 1].getBoundingClientRect();
    openMenu(itemsFor(cursor.c), { x: box.left + 12, y: box.bottom, returnFocus: el });
  }

  // ---------------------------------------------------------------------------
  // Keyboard

  function reveal() {
    const { r, c } = cursor;
    const top = r * rowHeight, left = widths.slice(0, c).reduce((n, w) => n + w, 0);
    const height = el.clientHeight - headHeight, width = el.clientWidth - numberWidth;
    if (top < el.scrollTop) el.scrollTop = top; else if (top + rowHeight > el.scrollTop + height) el.scrollTop = top + rowHeight - height;
    if (left < el.scrollLeft || widths[c] > width) el.scrollLeft = left; else if (left + widths[c] > el.scrollLeft + width) el.scrollLeft = left + widths[c] - width;
    draw();
  }

  /** Where a key leads from the current cell, or null. */
  function target(e) {
    const { r, c } = cursor;
    const edge = e.ctrlKey || e.metaKey;
    const end = order.length - 1, right = columns.length - 1;
    const page = Math.max(1, Math.floor((el.clientHeight - headHeight) / rowHeight) - 1);
    switch (e.key) {
      case 'ArrowRight': return { r, c: edge ? right : c + 1 };
      case 'ArrowLeft': return { r, c: edge ? 0 : c - 1 };
      case 'ArrowDown': return { r: edge ? end : r + 1, c };
      case 'ArrowUp': return { r: edge ? 0 : r - 1, c };
      case 'PageDown': return { r: r + page, c };
      case 'PageUp': return { r: r - page, c };
      case 'Home': return { r: edge ? 0 : r, c: 0 };
      case 'End': return { r: edge ? end : r, c: right };
      default: return null;
    }
  }

  el.addEventListener('keydown', e => {
    if (!order.length || e.altKey) return;
    if (!cursor) cursor = { r: 0, c: 0 };
    const to = target(e);
    const mod = e.ctrlKey || e.metaKey;
    if (to) {
      pickCells(clamp(to.r, 0, order.length - 1), clamp(to.c, 0, columns.length - 1), e.shiftKey);
      reveal();
    } else if (mod && !e.shiftKey && e.key.toLowerCase() === 'a') pickAll();
    else if (e.key === ' ' && e.shiftKey) pickLines('rows', cursor.r);
    else if (e.key === ' ' && e.ctrlKey) pickLines('cols', cursor.c);
    else if (e.key === 'Enter' && !mod) open();
    else if (e.key === 'ContextMenu' || (e.key === 'F10' && e.shiftKey)) showMenu();
    else return;
    e.preventDefault();
  });

  el.addEventListener('focus', () => { if (!cursor && order.length) pickCells(0, 0); });

  function open() {
    if (!cursor) return;
    reveal();
    onOpen(columns[cursor.c], value(cursor.r, cursor.c), drawn.get(cursor.r).cells[cursor.c + 1].getBoundingClientRect());
  }

  // ---------------------------------------------------------------------------

  /** As wide as its data, also beyond the usual maximum. */
  function fit(c) { setWidth(c, Math.max(headWidth(c), dataWidth(c))); }

  function drawHeads() {
    heads.forEach((th, c) => {
      const on = sort && sort.c === c;
      th.querySelector('.col-type').textContent = types[c];
      replace(th.querySelector('.col-sort'), on ? icon(sort.dir > 0 ? 'sort-asc' : 'sort-desc', { size: 14 }) : null);
      if (on) th.setAttribute('aria-sort', sort.dir > 0 ? 'ascending' : 'descending'); else th.removeAttribute('aria-sort');
    });
  }

  function sortBy(c, dir) {
    sort = dir ? { c, dir } : null;
    order = rows.map((_, i) => i);
    if (sort) order.sort((a, b) => compareValues(valueAt(rows[a], columns[c]), valueAt(rows[b], columns[c]), dir) || a - b);
    drawHeads();
    el.scrollTop = 0;
    draw(true);
    changed();
  }

  /** Reads sizes and preferences again. keep: columns grow, but never shrink. */
  function refresh({ keep = true } = {}) {
    rowHeight = metric('--grid-row-h') || rowHeight;
    headHeight = metric('--grid-head-h') || headHeight;
    table.classList.toggle('striped', prefs.get('results.striped'));
    if (!keep) sized.clear();
    widths = columns.map((_, c) => (sized.has(c) ? widths[c] : clamp(Math.max(autoWidth(c), keep && widths[c] || 0), MIN_WIDTH, MAX_FIT)));
    numberWidth = Math.max(NUMBER_WIDTH, textWidth([String(offset + rows.length)], gridFont(400)) + PADDING);
    canvas.style.height = `${headHeight + order.length * rowHeight}px`;
    applyWidths();
    drawHeads();
    draw(true);
  }

  el.addEventListener('scroll', () => draw(), { passive: true });
  const watch = new ResizeObserver(() => draw());
  watch.observe(el);

  return {
    el, selection, sortBy, fit, refresh,
    setRows(list, from) {
      rows = list;
      offset = from;
      order = rows.map((_, i) => i);
      types = columns.map(c => columnType(rows, c, declared.get(c)));
      cursor = picked = sort = null;
      el.setAttribute('aria-rowcount', rows.length + 1);
      el.scrollTop = 0;
      refresh();
      changed();
    },
    types: () => types,
    selectedRows: () => (!picked ? 0 : picked.kind === 'all' ? order.length : picked.kind === 'rows' ? picked.set.size : 0),
    fitAll: () => columns.forEach((_, c) => fit(c)),
    focus: () => el.focus({ preventScroll: true }),
    dispose: () => watch.disconnect(),
  };
}
