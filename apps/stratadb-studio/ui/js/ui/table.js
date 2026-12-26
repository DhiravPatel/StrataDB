// Data tables of panels, the dashboard and dialogs (not the Query Tool's
// result grid).
//
//   const t = createTable({
//     label: 'Sessions', rowKey: r => r.id, sort: { key: 'name', dir: 'asc' },
//     columns: [
//       { key: 'x', fixed: 35, render: r => iconButton(…) },
//       { details: r => element },                        a caret that opens this below the row
//       { key: 'name', label: 'Name', width: 200 },
//       { key: 'bytes', label: 'Size', num: true, render: r => fmt.bytes(r.bytes) },
//     ],
//     rows, emptyText: 'No sessions.', onRowClick: r => {}, onRowOpen: r => {}, current: true,
//     select: { enabled: r => true, onChange: rows => {} }, rowClass: r => 'warning', wrap: true,
//   });
//   el.append(t.el);  t.setRows(rows);  t.filter('text');  t.selected()
//
// Columns: width is the least width in pixels and the share of the space that
// is left (150 if not given); fixed is a width that never changes. Drag the
// right edge of a header to resize. A cell that is cut off shows its text in
// a tooltip; wrap: long text takes more lines instead.
// Click a header to sort (values from sortValue(row), else row[key]).
// select adds check boxes; current marks the row that was clicked last.
// setRows keeps the sort, filter, selection, open details, focus and scroll
// position of rows with the same rowKey.
// table(columns, rows, options) returns only the element.

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { clamp, markOrder } from '../util.js';
import { iconButton } from './button.js';
import { makeSplitter } from './split.js';

const WIDTH = 150;
const ICON_COLUMN = 35;
const MIN_WIDTH = 40;

function compare(a, b) {
  const none = v => v === undefined || v === null || v === '';
  if (none(a) || none(b)) return none(a) - none(b);
  return typeof a === 'number' && typeof b === 'number' ? a - b : String(a).localeCompare(String(b), undefined, { numeric: true });
}

/** Lets the user drag the right edge of the headers. */
function makeResizable(table, heads, columns) {
  const freeze = () => {
    const widths = heads.map(th => th.offsetWidth);
    heads.forEach((th, i) => { th.style.width = `${widths[i]}px`; });
    table.style.minWidth = '0';
    table.style.width = `${widths.reduce((a, b) => a + b, 0)}px`;
  };
  heads.forEach((th, i) => {
    if (columns[i].fixed) return;
    const grip = makeSplitter({
      dir: 'row', label: 'Resize the column',
      onStart() { freeze(); return { th: th.offsetWidth, table: table.offsetWidth }; },
      onDrag(delta, from) {
        const width = clamp(from.th + delta, MIN_WIDTH, 2000);
        th.style.width = `${width}px`;
        table.style.width = `${from.table + width - from.th}px`;
      },
    });
    grip.tabIndex = -1;
    th.append(grip);
  });
}

export function createTable({ columns, rows = [], label, rowKey, sort = null, emptyText = 'No rows found', onRowClick, onRowOpen, current = false, select, rowClass, wrap = false }) {
  let data = rows;
  let order = sort;
  let query = '';
  let currentKey = null;
  const chosen = new Set();
  const open = new Set(); // rows with their details
  const keyOf = (r, i) => (rowKey ? rowKey(r) : i);
  const valueOf = (c, r) => (c.sortValue ? c.sortValue(r) : r[c.key]);
  const active = Boolean(onRowClick || onRowOpen);

  // -- Columns

  const selectable = r => !select.enabled || select.enabled(r);
  const box = (name, onchange) => h('input', { type: 'checkbox', 'aria-label': name, onchange });
  const allBox = select ? box('Select all rows', () => {
    chosen.clear();
    if (allBox.checked) data.forEach((r, i) => { if (selectable(r)) chosen.add(keyOf(r, i)); });
    paint();
    picked();
  }) : null;
  const selectColumn = {
    label: allBox, fixed: ICON_COLUMN, cls: 'check', render(r, key) {
      const one = box('Select row', () => { if (one.checked) chosen.add(key); else chosen.delete(key); markAll(); picked(); });
      one.checked = chosen.has(key);
      one.disabled = !selectable(r);
      return one;
    },
  };
  const detailsColumn = c => ({
    ...c, fixed: ICON_COLUMN, cls: 'action', render(r, key) {
      const on = open.has(key);
      const b = iconButton({ icon: on ? 'caret-down' : 'caret-right', label: 'View details', size: 'small', ghost: true, onClick: () => { if (!open.delete(key)) open.add(key); paint(); } });
      b.setAttribute('aria-expanded', String(on));
      return b;
    },
  });
  const cols = [select ? selectColumn : null, ...columns.map(c => (c.details ? detailsColumn(c) : c.fixed ? { cls: 'action', ...c } : c))].filter(Boolean);
  const details = columns.find(c => c.details);
  const shares = cols.reduce((n, c) => n + (c.fixed ? 0 : c.width || WIDTH), 0);

  const heads = cols.map(c => {
    const th = h('th', { class: [c.num ? 'num' : '', c.cls], scope: 'col' });
    th.style.width = c.fixed ? `${c.fixed}px` : `${(100 * (c.width || WIDTH)) / shares}%`;
    if (c.sort === false || !c.key || !c.label) { th.append(c.label || ''); return th; }
    th.sortKey = c.key;
    th.sortMark = h('span', { class: 'sort-mark' });
    th.append(h('button', { class: 'th-sort', type: 'button', title: c.label, onclick: () => { order = { key: c.key, dir: order && order.key === c.key && order.dir === 'asc' ? 'desc' : 'asc' }; paint(); } }, h('span', {}, c.label), th.sortMark));
    return th;
  });
  const tbody = h('tbody');
  const table = h('table', { class: ['table', wrap ? 'wrap' : ''], role: active ? 'grid' : null, 'aria-label': label }, h('thead', {}, h('tr', {}, heads)), tbody);
  table.style.minWidth = `${shares + cols.reduce((n, c) => n + (c.fixed || 0), 0)}px`;
  makeResizable(table, heads, cols);
  const el = h('div', { class: 'table-wrap' }, table);
  el.addEventListener('pointerover', e => {
    const td = e.target.closest('td');
    if (td && !td.title && !td.matches('.action, .check') && td.scrollWidth > td.clientWidth) td.title = td.textContent;
  });

  // -- Rows

  function visible() {
    let list = data.map((r, i) => [r, keyOf(r, i)]);
    if (query) list = list.filter(([r]) => cols.some(c => c.key && String(valueOf(c, r) ?? '').toLowerCase().includes(query)));
    const c = order && cols.find(x => x.key === order.key);
    if (c) list.sort((a, b) => compare(valueOf(c, a[0]), valueOf(c, b[0])) * (order.dir === 'asc' ? 1 : -1));
    return list;
  }

  function pick(tr, r, key) {
    if (current) {
      currentKey = key;
      for (const x of tbody.children) x.classList.toggle('current', x === tr);
    }
    if (onRowClick) onRowClick(r);
  }

  function bodyRow([r, key]) {
    const tr = h('tr', { class: [active ? 'clickable' : '', current && key === currentKey ? 'current' : '', rowClass && rowClass(r)], tabindex: active ? 0 : null });
    tr.rowKey = key;
    for (const c of cols) {
      const v = c.render ? c.render(r, key) : r[c.key];
      tr.append(h('td', { class: [c.num ? 'num' : '', c.cls] }, v === undefined || v === null ? '' : typeof v === 'string' ? markOrder(v) : v));
    }
    if (active) listen(tr, r, key);
    return details && open.has(key) ? [tr, h('tr', { class: 'details' }, h('td', { colspan: cols.length }, details.details(r)))] : tr;
  }

  function listen(tr, r, key) {
    const inControl = e => e.target.closest('button, input, a, select');
    if (onRowClick) tr.addEventListener('click', e => { if (!inControl(e)) pick(tr, r, key); });
    if (onRowOpen) tr.addEventListener('dblclick', e => { if (!inControl(e)) onRowOpen(r); });
    tr.addEventListener('keydown', e => {
      if (e.target !== tr) return;
      if (e.key === 'Enter') { e.preventDefault(); if (onRowOpen) onRowOpen(r); else pick(tr, r, key); }
      const next = e.key === 'ArrowDown' ? tr.nextElementSibling : e.key === 'ArrowUp' ? tr.previousElementSibling : null;
      if (!next || next.tabIndex !== 0) return;
      e.preventDefault();
      next.focus();
      if (current) next.click();
    });
  }

  function markAll() {
    if (!allBox) return;
    const possible = data.map((r, i) => [r, keyOf(r, i)]).filter(([r]) => selectable(r));
    allBox.disabled = data.length > 0 && !possible.length;
    allBox.checked = possible.length > 0 && possible.every(([, key]) => chosen.has(key));
    allBox.indeterminate = chosen.size > 0 && !allBox.checked;
  }

  const selected = () => data.filter((r, i) => chosen.has(keyOf(r, i)));
  const picked = () => { if (select.onChange) select.onChange(selected()); };

  /** The focus goes back to the same control of the same row. */
  function keepFocus(work) {
    const at = document.activeElement;
    const tr = at && tbody.contains(at) ? at.closest('tr') : null;
    const place = tr && tr !== at ? [...tr.querySelectorAll('button, input')].indexOf(at) : -1;
    work();
    const again = tr && [...tbody.children].find(x => x.rowKey !== undefined && x.rowKey === tr.rowKey);
    const target = again && (tr === at ? again : again.querySelectorAll('button, input')[place]);
    if (target) target.focus({ preventScroll: true });
  }

  function paint() {
    for (const th of heads) {
      if (!th.sortKey) continue;
      const on = order && order.key === th.sortKey;
      th.setAttribute('aria-sort', on ? (order.dir === 'asc' ? 'ascending' : 'descending') : 'none');
      replace(th.sortMark, on ? icon(order.dir === 'asc' ? 'sort-asc' : 'sort-desc', { size: 15 }) : null);
    }
    const list = visible();
    const none = () => h('tr', { class: 'empty' }, h('td', { colspan: cols.length }, h('span', { class: 'table-none' }, icon('info', { size: 18 }), emptyText)));
    keepFocus(() => replace(tbody, list.length ? list.map(bodyRow) : none()));
    markAll();
  }

  paint();
  return {
    el, selected,
    setRows(next) {
      data = next;
      const keys = new Set(next.map(keyOf));
      for (const set of [chosen, open]) for (const k of set) if (!keys.has(k)) set.delete(k);
      paint();
    },
    filter(text) { query = text.trim().toLowerCase(); paint(); },
  };
}

export function table(columns, rows, options = {}) {
  return createTable({ columns, rows, ...options }).el;
}
