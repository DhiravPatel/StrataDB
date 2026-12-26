// The Query Tool's toolbar: the groups of buttons in order, their menus, and
// the Sort/Filter dialog of View Data tabs.
//
//   toolbarGroups(tool)           for createToolbar
//   openOptions(tool, 'Edit')     opens the menu of the button with that name
//   parseView(sql)  viewSql(view) { table, where, order: [{ column, desc }], limit }
//
// A View Data tab shows SELECT * FROM a table. Its filter, order and limit
// are read from the text of the query and written back to it.

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { createEditor } from '../editor.js';
import { button, iconButton } from '../ui/button.js';
import { openDialog } from '../ui/dialog.js';
import { nativeSelect } from '../ui/select.js';
import { sqlString } from '../util.js';
import { isNumber } from '../json.js';
import { commands } from '../shell/commands.js';
import { prefs } from '../shell/prefs.js';
import { servers } from '../shell/servers.js';
import { macroMenu } from './macros.js';
import { showReference } from './complete.js';

const LIMITS = [1000, 500, 100];
const TIMEOUTS = [10, 30, 60, 120, 300];
const MAX_CONDITIONS = 50; // of "Filter by Selection"
const CLASSES = [['', 'Automatic'], ['normal', 'Normal'], ['batch', 'Batch']];

// ---------------------------------------------------------------------------
// The query of a View Data tab

const VIEW = /^\s*SELECT\s+\*\s+FROM\s+([\w.]+)(?:\s+WHERE\s+([^]+?))?(?:\s+ORDER\s+BY\s+(\w+(?:\s+(?:ASC|DESC))?(?:\s*,\s*\w+(?:\s+(?:ASC|DESC))?)*))?(?:\s+LIMIT\s+(\d+))?\s*;?\s*$/i;

/** The parts of a View Data query, or null for any other query. */
export function parseView(sql) {
  const m = VIEW.exec(sql);
  if (!m) return null;
  const order = (m[3] ? m[3].split(',') : []).map(s => { const [column, dir = ''] = s.trim().split(/\s+/); return { column, desc: dir.toUpperCase() === 'DESC' }; });
  return { table: m[1], where: (m[2] || '').trim(), order, limit: m[4] ? Number(m[4]) : 0 };
}

export function viewSql({ table, where, order, limit }) {
  return [
    'SELECT *', `FROM ${table}`, where ? `WHERE ${where}` : null,
    order.length ? `ORDER BY ${order.map(o => o.column + (o.desc ? ' DESC' : '')).join(', ')}` : null,
    limit ? `LIMIT ${limit}` : null,
  ].filter(Boolean).join('\n');
}

const columnsOf = (server, name) => {
  const { schema } = servers.data(server);
  const t = schema && schema.ok ? (schema.v.tables || []).find(x => x.name === name) : null;
  return t ? t.columns : [];
};

/** The condition that one cell of the result meets, or that all other values meet; null for a map or a list. */
function cellCondition({ column, value }, type, exclude) {
  const not = exclude ? ' NOT' : '';
  if (value === undefined) return `${column} IS${not} MISSING`;
  if (value === null) return `${column} IS${not} NULL`;
  if (typeof value === 'object' && !isNumber(value)) return null;
  const literal = typeof value === 'string' ? `${type === 'timestamp' ? 'TIMESTAMP ' : ''}${sqlString(value)}` : String(value).toUpperCase();
  // What is missing or null compares neither equal nor unequal.
  return exclude ? `(${column} != ${literal} OR ${column} IS MISSING OR ${column} IS NULL)` : `${column} = ${literal}`;
}

const joined = (parts, word) => (parts.length > 1 ? `(${parts.join(` ${word} `)})` : parts[0]);

/** { sql } for the rows that look like one of the selected rows in the selected columns, or { why } there is none. */
function selectionCondition(tool, exclude) {
  const types = new Map(columnsOf(tool.server, tool.view().table).map(c => [c.name, c.type]));
  const conditions = new Set();
  let some = false;
  for (const cells of tool.results.selection()) {
    some = true;
    const parts = cells.map(c => cellCondition(c, types.get(c.column), exclude)).filter(Boolean);
    if (parts.length) conditions.add(joined(parts, exclude ? 'OR' : 'AND'));
    if (conditions.size > MAX_CONDITIONS) return { why: `Select at most ${MAX_CONDITIONS} different values.` };
  }
  if (!some) return { why: 'Select a cell in Data Output first.' };
  return conditions.size ? { sql: joined([...conditions], exclude ? 'AND' : 'OR') } : { why: 'Maps and lists cannot be compared. Select a cell of another column.' };
}

/** Adds the condition of the selected cells to the filter. */
function filterBySelection(tool, exclude) {
  const view = tool.view();
  const { sql } = selectionCondition(tool, exclude);
  const wrap = s => (/\bOR\b/i.test(s) && !/^\([^()]*\)$/.test(s) ? `(${s})` : s);
  tool.setView({ ...view, where: [view.where && wrap(view.where), sql].filter(Boolean).join(' AND ') });
}

function filterMenu(tool) {
  const view = tool.view();
  const can = selectionCondition(tool, false).why || true;
  return [
    { label: 'Filter by Selection', enabled: can, onClick: () => filterBySelection(tool, false) },
    { label: 'Exclude by Selection', enabled: can, onClick: () => filterBySelection(tool, true) },
    { label: 'Remove Sort/Filter', enabled: isFiltered(tool, view) || 'The data has no filter and its original order.', onClick: () => tool.setView({ ...view, where: '', order: tool.baseOrder }) },
  ];
}

/** Does the view differ from how it was opened? */
const isFiltered = (tool, view) => Boolean(view && (view.where || JSON.stringify(view.order) !== JSON.stringify(tool.baseOrder)));

/** The Sort/Filter options dialog. */
export function openFilter(tool) {
  const view = tool.view();
  const names = columnsOf(tool.server, view.table).filter(c => c.type !== 'map').map(c => c.name);
  const editor = createEditor({ value: view.where, label: 'SQL Filter' });
  const body = h('tbody');
  let rows = [];

  function addRow({ column, desc } = { column: names[0], desc: false }) {
    const row = { column, desc };
    const cell = (label, options, value, set) => h('td', {}, nativeSelect({ label, options, value, onChange: set }));
    const tr = h('tr', {}, h('td', { class: 'filter-delete' }, iconButton({ icon: 'trash', label: 'Delete row', size: 'small', ghost: true, onClick: () => { rows = rows.filter(r => r !== row); tr.remove(); } })),
      cell('Column', names.includes(column) ? names : [column, ...names], column, v => { row.column = v; }),
      cell('Order', [['ASC', 'ASC'], ['DESC', 'DESC']], desc ? 'DESC' : 'ASC', v => { row.desc = v === 'DESC'; }));
    rows.push(row);
    body.append(tr);
  }

  function fill() {
    editor.value = view.where;
    rows = [];
    replace(body);
    view.order.forEach(o => addRow(o));
  }

  const save = () => {
    const where = editor.value.trim().replace(/;$/, '');
    dlg.close();
    tool.setView({ ...view, where, order: rows.map(({ column, desc }) => ({ column, desc })) });
  };
  fill();
  const dlg = openDialog({
    title: 'Sort/Filter options', modal: true, maximise: true, width: 700, height: 400, onClosed: editor.dispose,
    body: h('div', { class: 'filter-page' },
      h('div', { class: 'filter-row' }, h('span', { 'aria-hidden': 'true' }, 'SQL Filter'), h('div', { class: 'filter-sql' }, editor.el)),
      h('div', { class: 'filter-sort' }, h('div', { class: 'filter-head' }, 'Data Sorting', h('span', { class: 'grow' }), iconButton({ icon: 'add', label: 'Add row', size: 'small', ghost: true, onClick: () => addRow() })),
        h('table', { class: 'macro-table' }, h('thead', {}, h('tr', {}, h('th', { class: 'filter-delete' }, h('span', { class: 'visually-hidden' }, 'Delete')), h('th', {}, 'Column'), h('th', {}, 'Order'))), body))),
    right: [button({ label: 'Close', icon: 'close', onClick: () => dlg.close() }), button({ label: 'Reset', icon: 'reset', onClick: fill }), button({ label: 'Save', icon: 'save', kind: 'primary', onClick: save })],
  });
  editor.focus();
}

/** Why the filter button is off, or true. */
export function canFilter(tool) {
  if (!tool.object) return 'Sorting and filtering work in View Data tabs. Use WHERE and ORDER BY here.';
  if (!tool.view()) return 'The query was edited. Use WHERE and ORDER BY.';
  return !tool.running || 'A query is running.';
}

// ---------------------------------------------------------------------------
// Menus

/** Options of this tool; their defaults are preferences. */
function executeMenu(tool) {
  const { options } = tool;
  const choose = (key, list) => list.map(([v, label]) => ({ label, checked: options[key] === v, onClick: () => { options[key] = v; } }));
  const seconds = [...new Set([...TIMEOUTS, options.timeout])].sort((a, b) => a - b);
  const sizes = prefs.definitions().find(d => d.key === 'query.pageSize').options;
  return [
    { label: 'Rows per page', children: choose('pageSize', sizes) },
    { label: 'Query timeout', children: choose('timeout', seconds.map(s => [s, `${s} seconds`])) },
    { label: 'Work class', children: choose('workloadClass', CLASSES) },
  ];
}

/** What a plan contains is fixed in StrataDB, so these are facts, not switches. */
const IN_PLANS = [['Buffers', 'the bytes and segments that were read'], ['Costs', 'the estimated rows'], ['Memory', 'the peak memory'], ['Summary', 'rows scanned and matched'], ['Timing', 'the time it took']];

const explainMenu = () => IN_PLANS.map(([label, what]) => ({ label, checked: true, enabled: `Always on: Explain Analyze reports ${what}.` }));

function editMenu(tool) {
  const { editor } = tool;
  const item = (label, shortcut, onClick) => ({ label, shortcut, onClick });
  const command = id => commands.item(id, undefined, { tool });
  return [
    command('query.find'), command('query.replace'), command('query.goto'), { separator: true },
    item('Indent Selection', 'Tab', editor.indent), item('Unindent Selection', 'Shift+Tab', editor.outdent),
    command('query.comment'), command('query.toggleCase'), command('query.clear'), { separator: true },
    command('query.format'),
  ];
}

const openMenuItems = () => [
  { label: 'Open in a new tab?', checked: prefs.get('query.openInNewTab'), onClick: () => prefs.set('query.openInNewTab', !prefs.get('query.openInNewTab')) },
];

const saveMenu = tool => ['query.saveFile', 'query.saveFileAs'].map(id => commands.item(id, undefined, { tool }));

/** Opens a menu of the toolbar, for its keyboard shortcut. */
export function openOptions(tool, label) {
  const b = [...tool.el.querySelectorAll('.toolbar .icon-btn')].find(x => x.getAttribute('aria-label') === label);
  if (b) b.click();
}

// ---------------------------------------------------------------------------

/** The row limit: LIMIT is added to queries that have none of their own. */
function limitSelect(tool) {
  const box = h('span', { class: 'limit-box' });
  const el = nativeSelect({ label: 'Rows limit', cls: 'limit-select', options: [], onChange: v => tool.setLimit(Number(v)) });
  const draw = () => {
    const now = tool.limit;
    const list = [...new Set([...LIMITS, now])].filter(Boolean).sort((a, b) => b - a);
    replace(el, h('option', { value: 0 }, 'No limit'), list.map(n => h('option', { value: n }, `${n} rows`)));
    el.value = String(now);
    el.disabled = tool.running;
  };
  el.dataset.tipNote = 'Adds LIMIT to queries that have none.';
  box.append(el, icon('select-arrow', { size: 18 }));
  return { el: box, draw };
}

/** Groups for createToolbar, and update() for what it does not know. */
export function toolbarGroups(tool) {
  const limit = limitSelect(tool);
  return {
    update: limit.draw,
    groups: [
      [{ command: 'query.openFile', split: { label: 'Open file options', menu: openMenuItems } }],
      [{ command: 'query.saveFile', split: { label: 'Save file options', menu: () => saveMenu(tool) } }],
      [{ icon: 'edit', label: 'Edit', shortcut: commands.shortcut('query.editOptions'), menu: () => editMenu(tool) }],
      [{ command: 'query.filter', pressed: () => isFiltered(tool, tool.object ? tool.view() : null), split: { label: 'Filter options', menu: () => filterMenu(tool), enabled: () => canFilter(tool) } }],
      [limit.el],
      ['query.cancel', 'query.execute', { command: 'query.executeCursor', split: { label: 'Execute options', menu: () => executeMenu(tool) } }],
      ['query.explain', { command: 'query.analyze', split: { label: 'Explain options', menu: explainMenu } }],
      ['query.commit', 'query.rollback'],
      [{ icon: 'macros', label: 'Macros', menu: () => macroMenu(tool) }],
      [{ icon: 'help', label: 'Help', onClick: showReference }],
    ],
  };
}
