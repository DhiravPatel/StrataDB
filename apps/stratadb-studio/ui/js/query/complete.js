// Auto-completion in the editor, and the StrataQL reference of the help button.
//
//   const c = createCompletion(editor, { tables: () => [{ name, columns, attribute_keys }] });
//   c.open()   c.close()   c.dispose()
//   suggest(text, pos, tables)   { from, items }: what fits at a position (no UI)
//   showReference()              the help dialog
//
// The list opens with Ctrl+Space, or while typing (preference). Arrows move,
// Enter or Tab takes an entry, Escape closes it.

import { h, replace, uid } from '../dom.js';
import { icon } from '../icons.js';
import { KEYWORDS } from '../schema.js';
import { sqlString } from '../util.js';
import { tokenize, statementAt } from '../sql.js';
import { infoDialog } from '../ui/dialog.js';
import { placeNear } from '../ui/layers.js';
import { table } from '../ui/table.js';
import { commands } from '../shell/commands.js';
import { prefs } from '../shell/prefs.js';

prefs.define([
  { key: 'query.completeUpper', default: true, type: 'switch', section: 'Query Tool', category: 'Auto completion', label: 'Keywords in uppercase', help: 'Suggests keywords in upper case.' },
  { key: 'query.completeOnType', default: false, type: 'switch', section: 'Query Tool', category: 'Auto completion', label: 'Autocomplete on key press', help: 'Opens the suggestions while typing. When off, they open with Ctrl+Space.' },
]);

const MAX_SHOWN = 200;
const SEVERITIES = ['UNSPECIFIED', 'TRACE', 'DEBUG', 'INFO', 'WARN', 'ERROR', 'FATAL'];
const INTERVALS = ['1 second', '10 seconds', '1 minute', '5 minutes', '15 minutes', '1 hour', '1 day'];
const PHRASES = ['GROUP BY', 'ORDER BY', 'IS NULL', 'IS NOT NULL', 'IS MISSING', 'IS NOT MISSING', 'NOT IN', 'NOT LIKE', 'NOT BETWEEN'];

/** name, arguments, text put between the brackets, what it does. */
const FUNCTIONS = [
  ['count', '* | [DISTINCT] expr', '', 'Rows, or values that are neither null nor missing; with DISTINCT, the different ones, exactly'],
  ['min', 'expr', '', 'Smallest value'],
  ['max', 'expr', '', 'Largest value'],
  ['sum', 'expr', '', 'Sum of numbers; exact for integers'],
  ['avg', 'expr', '', 'Mean of numbers'],
  ['approx_count_distinct', 'expr', '', 'Distinct values: exact up to 256, then within about 1.6%'],
  ['approx_quantile', 'expr, 0..1', '', 'Quantile of numbers: exact up to 256 values, then within 1%'],
  ['approx_top_k', 'expr, 1..1000', '', 'Most frequent values with their counts: exact up to 1024 different values, then within 0.2%'],
  ['time_bucket', "INTERVAL '…', time", "INTERVAL '1 minute', event_time", 'Rounds a time down to a multiple of the interval'],
];

const keyword = k => ({ kind: 'keyword', icon: 'case', label: prefs.get('query.completeUpper') ? k : k.toLowerCase(), insert: `${prefs.get('query.completeUpper') ? k : k.toLowerCase()} ` });
const tableItem = t => ({ kind: 'table', icon: t.name.startsWith('system.') ? 'table-system' : 'table', label: t.name, insert: t.name });
const scopeOf = k => (k.scope === 'attributes' ? 'attributes' : 'resource_attributes');

function columnItems(t) {
  return (t ? t.columns || [] : []).map(c => (c.type === 'map'
    ? { kind: 'column', icon: 'column', label: c.name, note: c.type, insert: `${c.name}['']`, back: 2 }
    : { kind: 'column', icon: 'column', label: c.name, note: c.type, insert: c.name }));
}

const keyItems = t => (t ? t.attribute_keys || [] : []).map(k => ({ kind: 'key', icon: 'key', label: `${scopeOf(k)}[${sqlString(k.key)}]`, insert: `${scopeOf(k)}[${sqlString(k.key)}]` }));
const functionItems = () => FUNCTIONS.map(([name, , inside]) => ({ kind: 'function', icon: 'function', label: `${name}()`, insert: `${name}(${inside})`, back: inside ? 0 : 1 }));
const values = list => list.map(v => ({ kind: 'value', icon: 'tag', label: v, insert: sqlString(v) }));

/** The tokens before a position, without blanks, and whether it is in a comment or a string. */
function before(text) {
  const all = tokenize(text);
  const [cls, last] = all[all.length - 1] || ['', ''];
  const open = cls === 'tok-str' && last[0] === "'" && !/^'[^']*(?:''[^']*)*'$/.test(last);
  const list = all.filter(([c, s]) => s.trim() && c !== 'tok-com').flatMap(([c, s]) => (c === 'tok-op' ? [...s] : [s]));
  return { list, open, comment: cls === 'tok-com' };
}

/** Values for a string: attribute keys, severities or intervals. */
function inString(words, t) {
  const last = words[words.length - 1];
  if (last === '[') {
    const scope = words[words.length - 2];
    return (t ? t.attribute_keys || [] : []).filter(k => scopeOf(k).toUpperCase() === scope).map(k => ({ kind: 'key', icon: 'key', label: k.key, insert: sqlString(k.key) }));
  }
  if (last === 'INTERVAL') return values(INTERVALS);
  const at = words.lastIndexOf('SEVERITY');
  return at >= 0 && at < words.length - 1 && words.slice(at + 1).every(w => /^([=!<>(,]|IN|NOT|'.*')$/.test(w)) ? values(SEVERITIES) : [];
}

function afterWord(last, list, t, tables) {
  if (!last) return ['SELECT', 'EXPLAIN'].map(keyword);
  if (last === 'EXPLAIN') return ['SELECT', 'ANALYZE'].map(keyword);
  if (last === 'ANALYZE') return [keyword('SELECT')];
  if (last === 'FROM') return tables.map(tableItem);
  if (last === 'GROUP' || last === 'ORDER') return [keyword('BY')];
  if (last === 'IS') return ['NULL', 'MISSING', 'NOT NULL', 'NOT MISSING'].map(keyword);
  if (last === '.') return [];
  const literals = /^([=!<>(,[]|INTERVAL)$/.test(last) ? inString(list, t) : [];
  if (literals.length) return literals;
  if (list[list.length - 2] === 'FROM' || (list[list.length - 2] === '.' && list[list.length - 4] === 'FROM')) return ['WHERE', 'GROUP BY', 'ORDER BY', 'LIMIT'].map(keyword);
  const names = [...PHRASES, ...KEYWORDS.filter(k => !['GROUP', 'ORDER', 'BY'].includes(k))].sort();
  return [...columnItems(t), ...keyItems(t), ...functionItems(), ...names.map(keyword)];
}

/** Entries that start with the typed text come first, then those that contain it. */
function ranked(items, typed) {
  const q = typed.toLowerCase();
  const bare = s => s.toLowerCase().replace(/^'/, '');
  const starts = items.filter(i => bare(i.label).startsWith(q));
  return [...starts, ...items.filter(i => !starts.includes(i) && bare(i.label).includes(q))].slice(0, MAX_SHOWN);
}

function suggest(text, pos, tables) {
  const s = statementAt(text, pos);
  const from = s && s.from <= pos && !text.slice(s.to, pos).includes(';') ? s.from : text.lastIndexOf(';', pos - 1) + 1;
  const head = text.slice(from, pos);
  const { list, open, comment } = before(head);
  const upper = l => l.map(w => w.toUpperCase());
  if (comment) return null;
  const named = /\bFROM\s+([\w.]+)/i.exec(s ? text.slice(s.from, s.to) : '');
  const t = tables.find(x => named && x.name.toLowerCase() === named[1].toLowerCase()) || tables[0];
  if (open) {
    const typed = list.pop();
    return { from: pos - typed.length, to: text[pos] === "'" ? pos + 1 : pos, items: ranked(inString(upper(list), t), typed.slice(1)) };
  }
  const typed = /(?:[A-Za-z_][\w.]*)?$/.exec(head)[0];
  const words = upper(before(head.slice(0, head.length - typed.length)).list);
  return { from: pos - typed.length, to: pos, items: ranked(afterWord(words[words.length - 1], words, t, tables), typed) };
}

export function createCompletion(editor, { tables }) {
  const id = uid('complete');
  const popup = h('ul', { class: 'complete', role: 'listbox', id, 'aria-label': 'Suggestions', hidden: true });
  let found = null;
  let at = 0;
  editor.input.setAttribute('aria-autocomplete', 'list');

  function close() {
    if (!found) return;
    found = null;
    popup.hidden = true;
    popup.remove();
    editor.input.removeAttribute('aria-controls');
    editor.input.removeAttribute('aria-activedescendant');
  }

  function mark(i) {
    at = (i + found.items.length) % found.items.length;
    [...popup.children].forEach((li, k) => li.setAttribute('aria-selected', String(k === at)));
    popup.children[at].scrollIntoView({ block: 'nearest' });
    editor.input.setAttribute('aria-activedescendant', popup.children[at].id);
  }

  function take(i) {
    const { from, to } = found;
    const item = found.items[i];
    const closes = item.kind === 'key' && editor.slice(from - 1, from) === '[' && editor.slice(to, to + 1) !== ']';
    const text = item.insert + (closes ? ']' : '');
    close();
    const end = from + text.length - (item.back || 0);
    editor.replaceRange(from, to, text, { select: { from: end, to: end } });
    editor.focus();
  }

  function entry(item, i) {
    const li = h('li', { class: ['complete-item', item.kind], role: 'option', id: `${id}-${i}`, 'aria-selected': 'false' }, icon(item.icon, { size: 16 }), h('span', { class: 'complete-label' }, item.label), item.note ? h('span', { class: 'complete-note' }, item.note) : null);
    li.addEventListener('pointerdown', e => { e.preventDefault(); take(i); });
    return li;
  }

  /** asked: opened with the shortcut, so an empty word is fine. */
  function open(asked = true) {
    const { from, to } = editor.selection;
    const next = from === to ? suggest(editor.value, from, tables()) : null;
    const typed = next ? editor.slice(next.from, from) : '';
    const done = next && next.items.length === 1 && next.items[0].insert.trim() === typed;
    if (!next || !next.items.length || (!asked && (!typed || done))) { close(); return; }
    found = next;
    replace(popup, next.items.map(entry));
    popup.hidden = false;
    document.body.append(popup);
    editor.input.setAttribute('aria-controls', id);
    place();
    if (found) mark(0);
  }

  /** Keeps the list below its word; closes it when the word is not visible. */
  function place() {
    if (!found) return;
    const word = editor.coords(found.from);
    const box = editor.input.getBoundingClientRect();
    if (word && word.top >= box.top - 2 && word.bottom <= box.bottom + word.height && word.left >= box.left && word.left <= box.right) placeNear(popup, word, { gap: 1 });
    else close();
  }

  editor.onKey(e => {
    if (!found || e.ctrlKey || e.metaKey || e.altKey) return false;
    const move = { ArrowDown: at + 1, ArrowUp: at - 1, PageDown: Math.min(at + 8, found.items.length - 1), PageUp: Math.max(at - 8, 0) }[e.key];
    if (move !== undefined) mark(move);
    else if (e.key === 'Enter' || (e.key === 'Tab' && !e.shiftKey)) take(at);
    else if (e.key === 'Escape') close();
    else return false;
    return true;
  });
  let changed = false;
  editor.onChange(() => { changed = true; });
  // onMove comes after onChange: typing narrows the list, moving away closes it.
  editor.onMove(() => {
    const typing = changed;
    changed = false;
    if (typing && (found || prefs.get('query.completeOnType')) && document.activeElement === editor.input) open(false); else close();
  });
  editor.input.addEventListener('blur', close);
  editor.input.addEventListener('scroll', place);
  window.addEventListener('resize', close);
  return { open, close, dispose() { close(); window.removeEventListener('resize', close); } };
}

// ---------------------------------------------------------------------------
// The help of the Query Tool

const SYNTAX = `[EXPLAIN [ANALYZE]]
SELECT [DISTINCT] * | expression [AS name], …
FROM logs | system.query_log | system.…
[WHERE condition]
[GROUP BY expression | position | name, …]
[HAVING condition on groups]
[ORDER BY expression | position | name [ASC | DESC], …]
[LIMIT number]`;

const OPERATORS = [
  ['=  !=  <>  <  <=  >  >=', 'Comparison. A null or missing value is never equal to anything.'],
  ['IS [NOT] NULL, IS [NOT] MISSING', 'A null that is there, or a field that is not there'],
  ['[NOT] BETWEEN a AND b', 'From a to b, both included'],
  ['[NOT] IN (…)', 'One of up to 10,000 literals'],
  ['[NOT] LIKE, ILIKE', '% is any text, _ is one character, \\ escapes; ILIKE ignores the case'],
  ['AND, OR, NOT', 'Conditions'],
  ["attributes['key']", 'An attribute of the event; resource_attributes[…] for those of its resource'],
  ["TIMESTAMP '2026-01-31T12:00:00Z'", 'A time; without a zone it is UTC'],
  ["INTERVAL '5 minutes'", 'ns, us, ms, seconds, minutes, hours or days'],
];

export function showReference() {
  const part = (title, node) => h('section', { class: 'query-help' }, h('h3', {}, title), node);
  const two = (rows, label) => table([{ key: 0, label, width: 250, sort: false, render: r => h('code', {}, r[0]) }, { key: 1, label: 'Meaning', sort: false }], rows, { label });
  return infoDialog({
    title: 'Query Tool', width: 780,
    message: 'StrataQL reads events; it does not change them. Text in single quotes is a value, -- starts a comment, and a semicolon separates the statements of a script.',
    details: h('div', {}, part('Statement', h('pre', { class: 'dialog-details' }, SYNTAX)),
      part('Functions', two(FUNCTIONS.map(([name, args, , doc]) => [`${name}(${args})`, doc]), 'Function')),
      part('Operators and values', two(OPERATORS, 'Written as'))),
    actions: [{ label: 'Keyboard Shortcuts', icon: 'keyboard', onClick: () => commands.run('help.shortcuts') }],
  });
}
