// Client-side export of query results (nothing is sent anywhere).
//
//   toCSV(columns, rows)              RFC 4180, for spreadsheets
//   toDelimited(columns, rows, { headers, quoting, quote, separator, nulls, eol, safe })
//   toJSON(columns, rows)
//   download(filename, text or Blob, type)

import { isNumber, stringify, valueAt } from './json.js';

function cellText(v, nulls) {
  if (v === undefined) return '';
  if (v === null) return nulls;
  return typeof v === 'object' ? stringify(v) : String(v);
}

/**
 * quoting: 'none', 'all' or 'strings'. A value that holds the separator, a
 * quote or a line break is always quoted, else the file could not be read.
 * nulls: the text for null, never quoted; a missing value is always empty.
 * safe, for files: puts a ' before text that a spreadsheet would run as a
 * formula, and quotes text that reads like the one for null.
 */
export function toDelimited(columns, rows, { headers = true, quoting = 'none', quote = '"', separator = ',', nulls = '', eol = '\r\n', safe = false } = {}) {
  const field = v => {
    const text = typeof v === 'string' || (typeof v === 'object' && v !== null && !isNumber(v));
    let s = cellText(v, nulls);
    if (safe && typeof v === 'string' && /^[=+\-@\t\r]/.test(s)) s = `'${s}`;
    const plain = v === undefined || v === null;
    const must = !plain && (s.includes(separator) || s.includes(quote) || /[\r\n]/.test(s) || (safe && s === nulls));
    const want = !plain && (quoting === 'all' || (quoting === 'strings' && text));
    return must || want ? quote + s.replaceAll(quote, quote + quote) + quote : s;
  };
  const lines = rows.map(r => columns.map(c => field(valueAt(r, c))).join(separator));
  if (headers) lines.unshift(columns.map(field).join(separator));
  return lines.join(eol);
}

/** String cells that a spreadsheet would treat as a formula are prefixed
 * with a quote (CSV injection). options: see toDelimited. */
export function toCSV(columns, rows, options = {}) {
  return `${toDelimited(columns, rows, { ...options, safe: true })}\r\n`;
}

export function toJSON(columns, rows) {
  return stringify({ columns, rows }, 2);
}

export function download(filename, content, type) {
  const url = URL.createObjectURL(content instanceof Blob ? content : new Blob([content], { type }));
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}
