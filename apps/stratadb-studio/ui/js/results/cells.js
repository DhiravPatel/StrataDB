// Values of a result: how a cell looks, its type, order and width.

import { isNumber, stringify, valueAt } from '../json.js';
import { markOrder } from '../util.js';

function cut(s, max) {
  return s.length > max ? `${s.slice(0, max)}…` : s;
}

/** { text, cls }: cls is missing, null, obj, num, bool or ''. max: characters shown. */
export function cellView(v, max = 200) {
  if (v === undefined) return { text: '[missing]', cls: 'missing' };
  if (v === null) return { text: '[null]', cls: 'null' };
  if (isNumber(v)) return { text: String(v), cls: 'num' };
  if (typeof v === 'object') return { text: markOrder(cut(stringify(v), max)), cls: 'obj' };
  return typeof v === 'boolean' ? { text: String(v), cls: 'bool' } : { text: markOrder(cut(String(v), max)), cls: '' };
}

/** The whole value as text; missing and null are empty. */
export function valueText(v) {
  if (v === undefined || v === null) return '';
  return typeof v === 'object' ? stringify(v) : String(v);
}

const isWhole = v => /^-?\d+$/.test(String(v));

function typeOf(v) {
  if (isNumber(v)) return isWhole(v) ? 'integer' : 'double';
  if (typeof v === 'boolean') return 'boolean';
  if (typeof v === 'object') return Array.isArray(v) ? 'list' : 'map';
  return /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d/.test(v) ? 'timestamp' : 'string';
}

const SHOWN = { int: 'integer', float: 'double', bool: 'boolean', bytes: 'bytes' };
const TEXTUAL = new Set(['string', 'enum', 'timestamp', 'bytes']);

/**
 * The type below a column's name. The declared one, unless the column is an
 * alias that hides a declared column of the same name (count(*) AS service).
 */
export function columnType(rows, column, declared) {
  const seen = new Set();
  for (const r of rows) {
    const v = valueAt(r, column);
    if (v !== undefined && v !== null) seen.add(typeOf(v));
    if (seen.size > 2) break;
  }
  const first = [...seen][0];
  if (declared && !['any', 'value'].includes(declared)) {
    const text = TEXTUAL.has(declared);
    if (!first || text === TEXTUAL.has(first)) return SHOWN[declared] || declared;
  }
  if (!first) return SHOWN[declared] || declared || 'unknown';
  if (seen.size === 1) return first;
  return [...seen].every(t => t === 'integer' || t === 'double') ? 'double' : 'any';
}

export const isNumeric = type => type === 'integer' || type === 'double';

const RANK = { number: 0, boolean: 1, string: 2, object: 3 };
const kindOf = v => (isNumber(v) ? 'number' : typeof v);

/** By value; integers that a double cannot tell apart by all their digits. */
function compareNumbers(a, b) {
  const d = Number(a) - Number(b);
  if (d || !isWhole(a) || !isWhole(b)) return d;
  const x = BigInt(String(a)), y = BigInt(String(b));
  return x < y ? -1 : x > y ? 1 : 0;
}

/** Order by type: numbers by value, text by code point; null, then missing, last. */
export function compareValues(a, b, dir = 1) {
  const none = v => (v === undefined ? 2 : v === null ? 1 : 0);
  if (none(a) || none(b)) return none(a) - none(b);
  const kind = kindOf(a);
  if (kind !== kindOf(b)) return (RANK[kind] - RANK[kindOf(b)]) * dir;
  if (kind === 'number') return compareNumbers(a, b) * dir;
  const x = kind === 'object' ? stringify(a) : a, y = kind === 'object' ? stringify(b) : b;
  return (x < y ? -1 : x > y ? 1 : 0) * dir;
}

const pen = document.createElement('canvas').getContext('2d');
const TRACK = 0.15; // letter-spacing of the grid's text

/** Width in pixels of the widest text. Only the longest ones are measured. */
export function textWidth(texts, font) {
  pen.font = font;
  const longest = texts.length > 24 ? [...texts].sort((a, b) => b.length - a.length).slice(0, 24) : texts;
  return Math.ceil(longest.reduce((w, t) => Math.max(w, pen.measureText(t).width + t.length * TRACK), 0));
}
