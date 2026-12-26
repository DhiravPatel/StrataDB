// The query history of a server, kept in this browser, and its panel: the
// queries by day on the left, the details of the selected one on the right.
//
//   addHistory(conn, { sql, at, ok, rows, ms, message, mode, internal })   loadHistory(conn)
//   createHistory({ conn: () => name, onPick: sql => {} })  → view with refresh()
//
// mode: 'run', 'explain' or 'analyze'. internal: made by StrataStudio (View Data).

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { highlight } from '../sql.js';
import { fmt, randomId, storageGet, storageSet } from '../util.js';
import { button } from '../ui/button.js';
import { confirmDialog } from '../ui/dialog.js';
import { switchControl } from '../ui/field.js';
import { createSplit } from '../ui/split.js';
import { emptyState } from '../ui/state.js';
import { copyText } from '../ui/toast.js';
import { prefs } from '../shell/prefs.js';

const MAX = 100;
const SQL_MAX = 16 * 1024;
const MESSAGE_MAX = 2000;
const ICONS = { run: 'execute', explain: 'explain', analyze: 'analyze', view: 'view-data' };
const key = conn => `strata-studio:history:${conn}`;

prefs.define([{ key: 'query.historyInternal', default: true, type: 'hidden' }]);

function loadHistory(conn) {
  const list = storageGet(key(conn), []);
  return Array.isArray(list) ? list.filter(e => e && typeof e.sql === 'string').slice(0, MAX) : [];
}

export function addHistory(conn, entry) {
  const e = { ...entry, id: randomId(), sql: entry.sql.slice(0, SQL_MAX), message: String(entry.message || '').slice(0, MESSAGE_MAX) };
  storageSet(key(conn), [e, ...loadHistory(conn)].slice(0, MAX));
}

const idOf = e => e.id || String(e.at);
const dayOf = at => new Date(at).toLocaleDateString();

/** "Today - 24/05/2024", "Yesterday - …", or only the date. */
function dayTitle(day) {
  const now = Date.now();
  const name = day === dayOf(now) ? 'Today - ' : day === dayOf(now - 86400000) ? 'Yesterday - ' : '';
  return name + day;
}

/** The queries of each day, newest first. */
function byDay(list) {
  const days = new Map();
  for (const e of list) {
    const day = dayOf(e.at);
    if (!days.has(day)) days.set(day, []);
    days.get(day).push(e);
  }
  return [...days];
}

export function createHistory({ conn, onPick }) {
  const list = h('ul', { class: 'history-list', role: 'listbox', 'aria-label': 'Queries', tabindex: 0 });
  const details = h('div', { class: 'history-details' });
  let shown = [];
  let selected = null;  // id

  const showInternal = switchControl({ checked: prefs.get('query.historyInternal'), label: 'Show queries generated internally by StrataStudio?', onChange: on => { prefs.set('query.historyInternal', on); draw(); } });
  const removeOne = button({ label: 'Remove', onClick: () => { store(loadHistory(conn()).filter(e => idOf(e) !== selected)); draw(); } });
  const removeAll = button({ label: 'Remove All', onClick: clear });
  const left = h('div', { class: 'history-left' },
    h('div', { class: 'history-bar' }, h('label', { class: 'history-switch' }, 'Show queries generated internally by StrataStudio?', showInternal.el), h('div', { class: 'history-buttons' }, removeOne, removeAll)), list);
  const split = createSplit({ first: left, second: details, size: 0.5, min: 220, key: 'history', label: 'Resize the list of queries' });
  const el = h('div', { class: 'history' });

  const store = entries => storageSet(key(conn()), entries);

  async function clear() {
    if (!(await confirmDialog({ title: 'Clear history', message: 'Clear the query history?\nEvery saved query for this server is removed from this browser, also those from earlier sessions.' }))) return;
    store([]);
    draw();
  }

  function row(e) {
    const on = idOf(e) === selected;
    const li = h('li', { class: ['history-entry', e.ok ? '' : 'failed'], role: 'option', id: `history-${idOf(e)}`, 'aria-selected': String(on) },
      h('div', { class: 'history-line' }, icon(ICONS[e.internal ? 'view' : e.mode] || ICONS.run, { size: 16 }), h('code', {}, e.sql.replace(/\s+/g, ' ').slice(0, 300))),
      h('div', { class: 'history-time' }, new Date(e.at).toLocaleTimeString()));
    li.addEventListener('click', () => select(idOf(e)));
    li.addEventListener('dblclick', () => onPick(e.sql));
    return li;
  }

  function select(id) {
    selected = id;
    for (const li of list.querySelectorAll('.history-entry')) {
      const on = li.id === `history-${id}`;
      li.setAttribute('aria-selected', String(on));
      if (on) { li.scrollIntoView({ block: 'nearest' }); list.setAttribute('aria-activedescendant', li.id); }
    }
    drawDetails();
  }

  function drawDetails() {
    const e = shown.find(x => idOf(x) === selected);
    if (!e) { replace(details); return; }
    const fact = (value, name) => h('div', {}, h('div', {}, value), h('div', {}, name));
    const text = e.message || (e.ok ? '' : e.error);
    replace(details,
      h('div', { class: 'history-facts' }, fact(new Date(e.at).toLocaleString().replace(',', ''), 'Date'), fact(e.rows === undefined || e.rows === null ? '-' : fmt.num(e.rows), 'Rows affected'), fact(fmt.runtime(e.ms), 'Duration')),
      h('div', { class: 'history-sql' },
        h('div', { class: 'history-copy' }, h('button', { type: 'button', onclick: () => copyText(e.sql) }, 'Copy'), h('button', { type: 'button', onclick: () => onPick(e.sql) }, 'Copy to Query Editor')),
        h('pre', { tabindex: 0, 'aria-label': 'Query' }, h('code', {}, highlight(e.sql)))),
      text ? [h('div', { class: 'history-label' }, 'Messages'), h('pre', { class: ['history-message', e.ok ? '' : 'bad'] }, text)] : null);
  }

  function draw() {
    const all = loadHistory(conn());
    shown = all.filter(e => prefs.get('query.historyInternal') || !e.internal);
    if (!all.length) { replace(el, emptyState('No history found')); return; }
    if (!shown.some(e => idOf(e) === selected)) selected = shown.length ? idOf(shown[0]) : null;
    replace(list, byDay(shown).map(([day, entries]) => [h('li', { class: 'history-day', role: 'presentation' }, dayTitle(day)), entries.map(row)]));
    if (split.el.parentElement !== el) replace(el, split.el);
    select(selected);
  }

  list.addEventListener('keydown', e => {
    const i = shown.findIndex(x => idOf(x) === selected);
    const to = { ArrowDown: i + 1, ArrowUp: i - 1, Home: 0, End: shown.length - 1 }[e.key];
    if (to !== undefined && shown[to]) select(idOf(shown[to]));
    else if (e.key === 'Enter' && shown[i]) onPick(shown[i].sql);
    else if (e.key === 'Delete' && shown[i]) removeOne.click();
    else return;
    e.preventDefault();
  });

  return { el, shown: draw, refresh: draw, focus: () => list.focus() };
}
