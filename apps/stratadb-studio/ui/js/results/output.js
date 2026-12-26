// The Data Output panel: toolbar, rows and pages, grid.
//
// StrataDB pages with cursors: rows come in order, and how many there are is
// known only once the last page was fetched. The rows that were fetched are
// kept (up to MAX_ROWS), and a page is a window over them: { from, size }.
// Going past the end fetches the next page of the query first. A range set by
// hand may start anywhere: the pages after it then follow it, and page 1 holds
// the rows before it.

import { h, replace } from '../dom.js';
import { iconButton, setEnabled } from '../ui/button.js';
import { textInput } from '../ui/field.js';
import { floatHost, placeNear } from '../ui/layers.js';
import { emptyState, overlay } from '../ui/state.js';
import { copyText, toast } from '../ui/toast.js';
import { createToolbar } from '../ui/toolbar.js';
import { highlight } from '../sql.js';
import { commands } from '../shell/commands.js';
import { prefs } from '../shell/prefs.js';
import { copyMarkdown, copyMenu, copySelection } from './copy.js';
import { createGrid } from './grid.js';
import { openViewer } from './viewer.js';

const NOTHING = 'No data output. Execute a query to get output.';
const FIRST = 'This is the first page.';
const SELECT_FIRST = 'Select cells, rows or columns first.';
const RUNNING = 'A query is running.';
const REPLACED = 'Another statement ran since. Execute the query again to fetch more rows.';
const MAX_ROWS = 50000; // kept in the browser for one result
const FULL = `The grid holds at most ${MAX_ROWS} rows of a result. Add a filter or a LIMIT to the query.`;
const GRID_PREFS = ['results.sizedBy', 'results.maxColumnWidth', 'results.maxLength', 'results.striped'];

export function createDataOutput(host) {
  let run = null;
  let view = { from: 0, size: 1000 };
  let shown = 0;       // rows on screen
  let busy = null;     // removes the overlay of a running query
  let grid = null;
  let closeViewer = null;
  let closeSql = null;
  let told = 0;        // selected rows, as last told to the Query Tool
  let refocus = false; // the grid had the keyboard when the query was sent

  // ---------------------------------------------------------------------------
  // Rows and pages

  const rows = () => (run ? run.pages.flatMap(p => p.rows) : []);
  const total = () => (run ? run.pages.reduce((n, p) => n + p.rows.length, 0) : 0);
  const unfetched = () => Boolean(run && run.pages.length && run.pages[run.pages.length - 1].next);
  const current = () => Boolean(run) && host.tool.run === run;
  const canFetch = () => unfetched() && current() && total() < MAX_ROWS;
  const lead = () => view.from % view.size; // rows before the first whole page
  const pageNo = () => Math.ceil(view.from / view.size) + 1;
  const pageCount = () => Math.max(1, Math.ceil((total() - lead()) / view.size) + (lead() ? 1 : 0));
  const startOf = n => (lead() && n > 1 ? lead() + (n - 2) * view.size : (n - 1) * view.size);

  /** Fetches pages until `count` rows are here. False: something went wrong. */
  async function ensure(count) {
    const mine = run;
    while (canFetch() && total() < Math.min(count, MAX_ROWS)) {
      const before = run.pages.length;
      await host.loadPage();
      if (run !== mine || run.pages.length === before) return false;
    }
    return run === mine;
  }

  /** Shows the rows from `from` on, or the nearest page that exists. */
  async function show(from, size = view.size) {
    if (!(await ensure(from + size))) { drawBar(); return; }
    view = { from, size };
    if (from >= total() && from > 0) {
      if (unfetched() && total() >= MAX_ROWS) toast(FULL, 'warn');
      view = { from: startOf(pageCount()), size };
    }
    draw();
  }

  const toPage = n => show(startOf(n));

  async function showAll() {
    if (!(await ensure(MAX_ROWS))) { drawBar(); return; }
    if (unfetched()) toast(`Showing the first ${total()} rows: the grid holds at most ${MAX_ROWS}, and the query has more.`, 'warn');
    view = { from: 0, size: Math.max(1, total()) };
    draw();
  }

  // ---------------------------------------------------------------------------
  // The toolbar

  const idle = check => () => (host.isRunning() ? RUNNING : check());
  const nav = (name, label, to, enabled) => ({ icon: name, label, onClick: () => toPage(to()), enabled: idle(enabled) });
  const next = () => pageNo() < pageCount() || canFetch() || (!unfetched() ? 'This is the last page.' : current() ? FULL : REPLACED);

  const pager = createToolbar({ label: 'Pages', groups: [[
    nav('first-page', 'First Page', () => 1, () => view.from > 0 || FIRST),
    nav('prev-page', 'Previous Page', () => pageNo() - 1, () => view.from > 0 || FIRST),
    nav('next-page', 'Next Page', () => pageNo() + 1, next),
    // How many pages there are is not known before the last one was fetched.
    nav('last-page', 'Last Page', pageCount, () => pageNo() < pageCount() || (unfetched() ? 'This is the last page fetched so far. The number of pages is known when all rows were fetched.' : 'This is the last page.')),
  ]] });

  const selection = () => (grid ? grid.selection() : null);
  const readOnly = () => commands.enabled('results.paste');
  const copy = options => { const s = selection(); if (s) copySelection(s.columns, s.rows, options); };
  const sqlSpec = { icon: 'sql', label: 'SQL query of data', onClick: e => showSql(e.currentTarget), enabled: () => Boolean(run) || 'Execute a query first.' };

  const tools = createToolbar({ label: 'Data Output', args: host.args, groups: [
    ['results.addRow',
      { icon: 'copy', label: 'Copy', shortcut: 'Mod+C', onClick: () => copy(), enabled: () => Boolean(selection()) || SELECT_FIRST, split: { label: 'Copy options', menu: () => copyMenu(selection) } },
      { command: 'results.paste', split: { label: 'Paste options', menu: () => [], enabled: readOnly } },
      'results.deleteRow'],
    ['results.save'],
    [{ command: 'results.download.csv', split: { label: 'Save results options', menu: () => ['results.download.csv', 'results.download.json'].map(id => ({ ...commands.item(id, undefined, host.args), label: id.endsWith('csv') ? 'Save as CSV' : 'Save as JSON' })) } }],
    ['results.graph'],
    [sqlSpec],
  ] });

  const rangeText = h('span', { class: 'output-rows' });
  const editRange = iconButton({ icon: 'edit', label: 'Edit range', onClick: () => setEditing(true) });
  const allRows = iconButton({ icon: 'zoom-fit', label: 'Show entire range', onClick: showAll });
  const rangeBox = h('div', { class: 'output-range' }, rangeText, editRange, allRows);

  const from = textInput({ type: 'number', label: 'From row', min: 1, onInput: () => checkRange() });
  const to = textInput({ type: 'number', label: 'To row', min: 1, onInput: () => checkRange() });
  const apply = iconButton({ icon: 'check', label: 'Apply (also sets the rows per page)', onClick: () => applyRange() });
  const cancel = iconButton({ icon: 'close', label: 'Cancel edit', onClick: () => setEditing(false) });
  const editBox = h('div', { class: 'output-range editing', hidden: true }, 'Showing rows:', from, 'to', to, h('div', { class: 'btn-group' }, apply, cancel));

  const number = textInput({ label: 'Page number', value: '1', inputmode: 'numeric' });
  const of = h('span');
  const pageBox = h('div', { class: 'output-pages' }, 'Page No:', number, of);
  const bar = h('div', { class: 'output-bar' }, tools.el, h('span', { class: 'grow' }), rangeBox, editBox, pageBox, pager.el);

  /** The highest row number the range may end with. */
  const maxTo = () => (canFetch() ? MAX_ROWS : total());

  function rangeError() {
    const a = Number(from.value), b = Number(to.value);
    if (!Number.isInteger(a) || a < 1 || a > maxTo()) return [from, a];
    return !Number.isInteger(b) || b < a || b > maxTo() ? [to, b] : null;
  }

  function checkRange() {
    const bad = rangeError();
    from.setAttribute('aria-invalid', String(Boolean(bad) && bad[0] === from));
    to.setAttribute('aria-invalid', String(Boolean(bad) && bad[0] === to));
    setEnabled(apply, !bad || `From and to must be between 1 and ${maxTo()}.`);
    return !bad;
  }

  function setEditing(on) {
    rangeBox.hidden = on;
    editBox.hidden = !on;
    if (!on) { editRange.focus(); return; }
    from.value = String(view.from + 1);
    to.value = String(view.from + shown);
    checkRange();
    from.select();
  }

  function applyRange() {
    if (!checkRange()) return;
    const a = Number(from.value) - 1, b = Number(to.value);
    setEditing(false);
    show(a, b - a);
  }

  editBox.addEventListener('keydown', e => {
    if (e.key !== 'Enter' && e.key !== 'Escape') return;
    if (e.key === 'Enter' && e.target.closest('button')) return;
    e.preventDefault();
    if (e.key === 'Enter') applyRange(); else setEditing(false);
  });

  number.addEventListener('change', () => {
    const n = Number(number.value);
    if (Number.isInteger(n) && n >= 1 && (n <= pageCount() || canFetch()) && !host.isRunning()) toPage(n); else number.value = String(pageNo());
  });
  number.addEventListener('focus', () => number.select());

  function drawBar() {
    const some = Boolean(run && run.pages.length);
    bar.hidden = !run;
    rangeText.textContent = `Showing rows: ${shown ? view.from + 1 : 0} to ${view.from + shown}`;
    of.textContent = `of ${pageCount()}${unfetched() ? '+' : ''}`;
    of.dataset.tip = unfetched() ? 'Pages fetched so far. The query has more rows.' : '';
    number.value = String(pageNo());
    number.disabled = !some;
    for (const el of [rangeBox, pageBox, pager.el]) el.hidden = !some;
    if (!some || host.isRunning()) editBox.hidden = true;
    rangeBox.hidden = !some || !editBox.hidden;
    setEnabled(editRange, host.isRunning() ? RUNNING : total() > 0 || 'There are no rows.');
    setEnabled(allRows, host.isRunning() ? RUNNING : shown < total() || canFetch() || (unfetched() && current() ? FULL : unfetched() ? REPLACED : 'All rows are shown.'));
    allRows.hidden = !unfetched() && shown >= total() && pageCount() < 2;
    pager.update();
    tools.update();
  }

  // ---------------------------------------------------------------------------
  // The statement behind the rows

  function showSql(anchor) {
    if (closeSql) { closeSql(); return; }
    const copyBtn = iconButton({ icon: 'copy', label: 'Copy SQL', size: 'small', onClick: () => copyText(run.sql) });
    const el = h('div', { class: 'output-sql', role: 'dialog', 'aria-label': 'SQL query of data' }, h('pre', { tabindex: 0 }, highlight(run.sql)), copyBtn);
    closeSql = () => {
      closeSql = null;
      document.removeEventListener('pointerdown', outside, true);
      el.remove();
    };
    const outside = e => { if (!el.contains(e.target) && !anchor.contains(e.target)) closeSql(); };
    el.addEventListener('keydown', e => { if (e.key === 'Escape') { e.preventDefault(); closeSql(); anchor.focus(); } });
    document.addEventListener('pointerdown', outside, true);
    floatHost(anchor).append(el);
    placeNear(el, anchor.getBoundingClientRect(), { gap: 4 });
    copyBtn.focus();
  }

  // ---------------------------------------------------------------------------
  // The grid

  const area = h('div', { class: 'output-area' }, emptyState(NOTHING));

  function onSelect() {
    tools.update();
    const n = grid ? grid.selectedRows() : 0;
    if (n === told) return;
    told = n;
    host.rowsSelected(n);
  }

  function gridMenu(c, sorted) {
    const page = pageCount() > 1 || unfetched() ? ' (this page)' : '';
    return [
      { label: 'Copy', shortcut: 'Mod+C', onClick: () => copy() },
      { label: 'Copy with headers', onClick: () => copy({ headers: true }) },
      { label: 'Copy as Markdown', onClick: () => { const s = selection(); copyMarkdown(s.columns, s.rows); } },
      { separator: true },
      { label: `Sort Ascending${page}`, checked: sorted > 0, onClick: () => grid.sortBy(c, 1) },
      { label: `Sort Descending${page}`, checked: sorted < 0, onClick: () => grid.sortBy(c, -1) },
      { label: 'Original Order', checked: sorted === 0, onClick: () => grid.sortBy(c, 0) },
      { separator: true },
      { label: 'Fit Column to Its Data', onClick: () => grid.fit(c) },
      { label: 'Fit All Columns', onClick: () => grid.fitAll() },
    ];
  }

  function makeGrid() {
    return createGrid({
      columns: run.columns, declared: host.columnTypes(), onSelect, menu: gridMenu,
      onOpen: (column, value, rect) => { closeViewer = openViewer({ column, value, rect, onClosed: () => { if (grid) grid.focus(); } }); },
    });
  }

  /** The current window of rows; the columns keep the widths they have. */
  function draw() {
    const list = rows().slice(view.from, view.from + view.size);
    shown = list.length;
    if (!grid) {
      grid = makeGrid();
      replace(area, grid.el);
    }
    grid.setRows(list, view.from);
    drawBar();
  }

  function drop() {
    if (grid) grid.dispose();
    grid = null;
    shown = 0;
    onSelect();
  }

  const stop = () => { if (busy) busy(); busy = null; area.inert = false; };
  const closePopups = () => { if (closeViewer) closeViewer({ focus: false }); if (closeSql) closeSql(); closeViewer = null; };
  const offPrefs = prefs.subscribe('results.', key => { const i = GRID_PREFS.indexOf(key); if (grid && i >= 0) grid.refresh({ keep: i > 1 }); });

  drawBar();

  const el = h('div', { class: 'output' }, bar, h('div', { class: 'output-body' }, area));
  // Also from the toolbar, whose menu has the copy options.
  el.addEventListener('keydown', e => {
    if (!(e.ctrlKey || e.metaKey) || e.altKey || e.shiftKey || e.key.toLowerCase() !== 'c' || e.target.matches('input') || !selection()) return;
    e.preventDefault();
    copy();
  });

  return {
    el,
    rows, total, more: unfetched, ensure,
    columns: () => (run ? run.columns : []),
    server: () => (run ? run.server : null),
    selection,
    focus: () => { if (grid) grid.focus(); },
    started(r) {
      stop();
      if (r.explain) { drawBar(); return; }
      closePopups();
      busy = overlay(area.parentElement, r.pages.length ? 'Fetching rows...' : 'Waiting for the query to complete...');
      refocus = area.contains(document.activeElement);
      area.inert = true; // the old rows stay in sight, but not in reach
      if (!grid) replace(area);
      if (!r.pages.length) { run = r; view = { from: 0, size: host.tool.options.pageSize }; drop(); }
      drawBar();
    },
    received(r) {
      stop();
      if (r.explain) { drawBar(); return; }
      // A page that was not full gets the rows that now belong to it.
      if (r.pages.length === 1 || view.from + shown < Math.min(total(), view.from + view.size)) draw(); else drawBar();
      if (refocus && grid) grid.focus();
    },
    failed(r) {
      stop();
      if (!r.explain && !r.pages.length) { run = null; replace(area, emptyState(NOTHING)); }
      drawBar();
    },
    dispose() {
      closePopups();
      drop();
      offPrefs();
      tools.dispose();
      pager.dispose();
    },
  };
}
