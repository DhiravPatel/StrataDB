// Copying cells, rows and columns of Data Output, with the copy options.
//
//   copySelection(columns, rows)              with the options of the menu
//   copySelection(columns, rows, { headers: true })
//   copyMarkdown(columns, rows)
//   copyMenu({ selection })                   the options below the Copy button
//
// The options are preferences, so that a choice in the menu stays.

import { toast } from '../ui/toast.js';
import { plural } from '../util.js';
import { prefs } from '../shell/prefs.js';
import { toDelimited } from '../export.js';
import { valueAt } from '../json.js';
import { valueText } from './cells.js';

const GRID = { section: 'Query Tool', category: 'Results grid' };
const QUOTING = [['none', 'None'], ['all', 'All'], ['strings', 'Strings']];
const QUOTES = [['"', '"'], ["'", "'"]];
const SEPARATORS = [[';', ';'], [',', ','], ['|', '|'], ['\t', 'Tab']];

prefs.define([
  { key: 'results.copyHeaders', default: false, type: 'switch', ...GRID, label: 'Copy with headers?', help: 'If on, the column headers are included when copying data from the results grid. The copy menu of the grid changes the same setting.' },
  { key: 'results.copyQuoting', default: 'strings', type: 'select', options: QUOTING, ...GRID, label: 'Result copy quoting' },
  { key: 'results.copyQuote', default: '"', type: 'select', options: QUOTES, ...GRID, label: 'Result copy quote character', help: 'Not applied when copying a single cell.' },
  { key: 'results.copySeparator', default: '\t', type: 'select', options: SEPARATORS, ...GRID, label: 'Result copy field separator' },
]);

let dismiss = () => {};

/** One notification at a time, however often something is copied. */
async function toClipboard(text, what) {
  dismiss();
  try {
    await navigator.clipboard.writeText(text);
    dismiss = toast(`Copied ${what}.`, 'ok');
  } catch {
    dismiss = toast('Copy failed: the browser refused access to the clipboard.', 'bad');
  }
}

const sizeText = (columns, rows) => (columns.length * rows.length === 1 ? 'the value' : `${plural(rows.length, 'row')}, ${plural(columns.length, 'column')}`);

export function copySelection(columns, rows, { headers = prefs.get('results.copyHeaders') } = {}) {
  const single = !headers && columns.length === 1 && rows.length === 1;
  return toClipboard(single ? valueText(valueAt(rows[0], columns[0])) : toDelimited(columns, rows, {
    headers, quoting: prefs.get('results.copyQuoting'), quote: prefs.get('results.copyQuote'), separator: prefs.get('results.copySeparator'), eol: '\n',
  }), sizeText(columns, rows));
}

/** Escapes what Markdown would format, so that a value looks as it is. */
const markdownCell = s => s.replace(/[\\|`*_~<[\]]/g, m => `\\${m}`).replace(/\r?\n/g, '<br>');

function toMarkdown(columns, rows) {
  const line = cells => `| ${cells.join(' | ')} |`;
  return [line(columns.map(markdownCell)), line(columns.map(() => '---')), ...rows.map(r => line(columns.map(c => markdownCell(valueText(valueAt(r, c))))))].join('\n');
}

export const copyMarkdown = (columns, rows) => toClipboard(toMarkdown(columns, rows), sizeText(columns, rows));

const choices = (key, options) => options.map(([v, label]) => ({ label, checked: prefs.get(key) === v, onClick: () => prefs.set(key, v) }));

/** selection() → { columns, rows } or null. */
export function copyMenu(selection) {
  const s = selection();
  const enabled = Boolean(s) || 'Select cells, rows or columns first.';
  return [
    { label: 'Copy with headers', checked: prefs.get('results.copyHeaders'), onClick: () => prefs.set('results.copyHeaders', !prefs.get('results.copyHeaders')) },
    { separator: true },
    { label: 'Copy as Markdown', enabled, onClick: () => copyMarkdown(s.columns, s.rows) },
    { separator: true },
    { label: 'Quoting', children: choices('results.copyQuoting', QUOTING) },
    { label: 'Quote character', children: choices('results.copyQuote', QUOTES) },
    { label: 'Field separator', children: choices('results.copySeparator', SEPARATORS) },
  ];
}
