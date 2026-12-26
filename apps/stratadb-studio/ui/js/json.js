// JSON whose numbers keep the digits the server sent. JavaScript has only
// doubles: JSON.parse turns 9007199254740993 into 9007199254740992, and 1.0
// into 1. Query answers are read with this instead.
//
//   parse(text)       like JSON.parse, but a number that JavaScript would
//                     write differently becomes an Exact, which keeps its text
//   stringify(value, indent)   like JSON.stringify; an Exact is written as it came
//   isNumber(value)   a number or an Exact; String(value) is its text
//   plain(value)      the same data with ordinary numbers, for arithmetic
//   valueAt(row, column)   undefined when the row lacks the column, also for
//                     names that every object has, such as "constructor"

export class Exact {
  constructor(text) { this.text = text; }
  valueOf() { return Number(this.text); }
  toString() { return this.text; }
}

export const isNumber = v => typeof v === 'number' || v instanceof Exact;
export const valueAt = (row, column) => (Object.hasOwn(row, column) ? row[column] : undefined);

const TOKEN = /"[^"\\]*(?:\\.[^"\\]*)*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g;
const isWrittenTheSame = text => String(Number(text)) === text;

export function parse(text) {
  // Such a number becomes an object with one key that the text does not contain.
  let key = '#';
  while (text.includes(`"${key}"`)) key += '#';
  let found = false;
  const marked = text.replace(TOKEN, t => {
    if (t[0] === '"' || isWrittenTheSame(t)) return t;
    found = true;
    return `{"${key}":"${t}"}`;
  });
  return found ? JSON.parse(marked, (_, v) => (v !== null && typeof v === 'object' && Object.hasOwn(v, key) ? new Exact(v[key]) : v)) : JSON.parse(text);
}

export function stringify(value, indent = 0, margin = '') {
  if (value instanceof Exact) return value.text;
  if (value === null || typeof value !== 'object') return JSON.stringify(value);
  const inner = margin + ' '.repeat(indent);
  const list = Array.isArray(value);
  const parts = list ? value.map(v => stringify(v, indent, inner) ?? 'null')
    : Object.entries(value).filter(([, v]) => v !== undefined).map(([k, v]) => `${JSON.stringify(k)}:${indent ? ' ' : ''}${stringify(v, indent, inner)}`);
  const [open, close] = list ? '[]' : '{}';
  if (!parts.length) return open + close;
  return indent ? `${open}\n${inner}${parts.join(`,\n${inner}`)}\n${margin}${close}` : open + parts.join(',') + close;
}

export function plain(value) {
  if (value instanceof Exact) return Number(value.text);
  if (Array.isArray(value)) return value.map(plain);
  return value !== null && typeof value === 'object' ? Object.fromEntries(Object.entries(value).map(([k, v]) => [k, plain(v)])) : value;
}
