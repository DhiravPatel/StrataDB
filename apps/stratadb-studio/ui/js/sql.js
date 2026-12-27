// StrataQL as text: what the editor, the read-only views and the runner share.
//
//   tokenize(src, open)  [class, text] pairs; the classes are in css/base.css
//   highlight(src)       the same as nodes, for read-only views
//   statements(src)      [{ from, to }] what stands between the semicolons
//   statementAt(src, pos)
//   formatSql(src, o)    one clause per line; o: the "editor." preferences

import { h } from './dom.js';
import { KEYWORDS, FUNCTIONS } from './schema.js';
import { markOrder } from './util.js';

const KW = new Set(KEYWORDS);
const FN = new Set(FUNCTIONS);

// Groups: comment, text in quotes, number, word, operators, anything else.
const TOKEN = /(--[^\n]*)|('[^']*(?:''[^']*)*'?|"[^"]*(?:""[^"]*)*"?)|(\.?\d[\w.]*(?:(?<=[eE])[+-]\d+)?)|([A-Za-z_]\w*)|([=<>!*,;()[\].]+)|-|[^-'"\w=<>!*,;()[\].]+/g;
const REST_OF_STRING = { "'": /^[^']*(?:''[^']*)*'?/, '"': /^[^"]*(?:""[^"]*)*"?/ };

function wordClass(word) {
  const up = word.toUpperCase();
  return KW.has(up) ? 'tok-kw' : FN.has(up) ? 'tok-fn' : '';
}

/** Splits SQL into [class, text]. open: the quote that an earlier line left open. */
export function tokenize(src, open = '') {
  const out = [];
  let rest = src;
  if (open) {
    const text = REST_OF_STRING[open].exec(src)[0];
    if (text) out.push(['tok-str', text]);
    rest = src.slice(text.length);
  }
  for (const [text, comment, string, number, word, operator] of rest.matchAll(TOKEN)) {
    out.push([comment ? 'tok-com' : string ? 'tok-str' : number ? 'tok-num' : word ? wordClass(word) : operator ? 'tok-op' : '', text]);
  }
  return out;
}

export const tokenNode = (cls, text) => (cls ? h('span', { class: cls }, text) : document.createTextNode(text));

/** Highlighted SQL as nodes (for read-only views such as the SQL panel). */
export function highlight(src) {
  return tokenize(src).map(([cls, s]) => tokenNode(cls, markOrder(s)));
}

let lastSplit = { src: null, list: [] };

/** The statements of a text, without the comments before them and the semicolon. */
export function statements(src) {
  if (lastSplit.src !== src) lastSplit = { src, list: split(src) };
  return lastSplit.list;
}

// A comment, text in quotes, a semicolon, or anything else up to one of those.
const PIECE = /--[^\n]*|'[^']*'?|"[^"]*"?|;|[^\s;'"-][^;'"\n-]*|-/g;

function split(src) {
  const out = [];
  let from = -1, to = 0;
  const end = () => { if (from >= 0) out.push({ from, to }); from = -1; };
  PIECE.lastIndex = 0;
  for (let m = PIECE.exec(src); m; m = PIECE.exec(src)) {
    if (m[0] === ';') end();
    else if (!m[0].startsWith('--')) { if (from < 0) from = m.index; to = m.index + m[0].trimEnd().length; }
  }
  end();
  return out;
}

/** The statement at a position; between two, the one that ended on the same line, else the next. */
export function statementAt(src, pos) {
  const list = statements(src);
  const i = list.findIndex(s => pos <= s.to);
  if (i < 0) return list[list.length - 1] || null;
  const before = list[i - 1];
  return before && pos < list[i].from && !src.slice(before.to, pos).includes('\n') ? before : list[i];
}

const CLAUSES = new Set(['SELECT', 'FROM', 'WHERE', 'GROUP', 'HAVING', 'ORDER', 'LIMIT']);
const cased = (text, how) => (how === 'upper' ? text.toUpperCase() : how === 'lower' ? text.toLowerCase() : text);

/** Tokens for the formatter: { kind, text }, operators one by one, no blanks. own: a comment on a line of its own. */
function atoms(src, o) {
  const out = [];
  let fresh = true; // nothing yet on this line
  for (const [cls, text] of tokenize(src)) {
    if (cls === 'tok-op') for (const op of text.match(/[<>=!]=|<>|[^]/g)) out.push({ kind: 'op', text: op });
    else if (cls === 'tok-kw') out.push({ kind: 'keyword', up: text.toUpperCase(), text: cased(text, o.keywordCase) });
    else if (cls === 'tok-fn') out.push({ kind: 'function', text: cased(text, o.functionCase) });
    else if (text.trim()) out.push({ kind: cls === 'tok-com' ? 'comment' : text === '-' ? 'minus' : 'text', text: text.trim(), own: fresh });
    fresh = text.trim() ? text.includes('\n') && !text.split('\n').pop().trim() : fresh || text.includes('\n');
  }
  return out;
}

/** How long the tokens after an opening bracket are, up to the closing one. */
function bracketLength(list, i) {
  let depth = 0, size = 0;
  for (let k = i; k < list.length; k += 1) {
    if (list[k].kind === 'comment') return Infinity;
    if (list[k].text === '(') depth += 1;
    if (list[k].text === ')') { depth -= 1; if (!depth) return size; }
    size += list[k].text.length + 1;
  }
  return size;
}

export function formatSql(src, o) {
  const list = atoms(src, o);
  const tab = o.useSpaces ? ' '.repeat(o.tabSize) : '\t';
  const open = [];  // the brackets around this place: { inline, indent }
  const between = [];  // for each BETWEEN whose AND is still to come, the brackets around it
  const rows = [];
  let row = '', indent = 0, glue = true;
  const inline = () => open.length > 0 && open[open.length - 1].inline;
  const newline = () => { if (row.trim()) rows.push(row.trimEnd()); row = tab.repeat(indent); glue = true; };
  const put = (text, { before = true, after = true } = {}) => { row += (before && !glue ? ' ' : '') + text; glue = !after; };

  const gap = next => { if (next) rows.push(...Array(o.linesBetween).fill('')); };

  list.forEach((t, i) => {
    const next = list[i + 1];
    if (t.kind === 'comment') {
      put(t.text);
      newline();
      if (!t.own && i > 0 && list[i - 1].text === ';') gap(next);
      return;
    }
    if (t.kind === 'keyword' && CLAUSES.has(t.up) && !open.length) {
      indent = 0;
      newline();
      put(t.text);
      if (!next || (next.up !== 'BY' && next.up !== 'DISTINCT')) { indent = 1; newline(); }
      return;
    }
    if ((t.up === 'BY' || (t.up === 'DISTINCT' && i > 0 && list[i - 1].up === 'SELECT')) && !open.length) { put(t.text); indent = 1; newline(); return; }
    if (t.up === 'BETWEEN') { between.push(open.length); put(t.text); return; }
    if (t.up === 'AND' && between[between.length - 1] === open.length) { between.pop(); put(t.text); return; }
    if ((t.up === 'AND' || t.up === 'OR') && !inline()) {
      if (o.logicalNewline === 'before') { newline(); put(t.text); } else { put(t.text); newline(); }
      return;
    }
    switch (t.text) {
      case ',': put(',', { before: false }); if (!inline()) newline(); return;
      case ';':
        indent = 0;
        put(';', { before: false });
        // A comment on the same line belongs to the statement that ends here.
        if (next && next.kind === 'comment' && !next.own) return;
        newline();
        gap(next);
        return;
      case '(': {
        const call = i > 0 && list[i - 1].kind === 'function';
        const small = inline() || bracketLength(list, i) <= o.expressionWidth;
        open.push({ inline: small, indent });
        put('(', { before: !call, after: false });
        if (!small) { indent += 1; newline(); }
        return;
      }
      case ')': {
        const b = open.pop();
        if (b && !b.inline) { indent = b.indent; newline(); }
        put(')', { before: false });
        return;
      }
      case '[': case '.': put(t.text, { before: false, after: false }); return;
      case ']': put(']', { before: false }); return;
      case '*': put('*'); return;
      default:
    }
    if (t.kind === 'minus') put('-', { after: false });
    else put(t.text, t.kind === 'op' ? { before: o.operatorSpaces, after: o.operatorSpaces } : {});
  });
  newline();
  return rows.join('\n');
}
