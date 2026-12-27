// The Export Data dialog of a table. The rows are read page by page in the
// background, as an entry of the Processes panel, and saved as one file.

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { server as api } from '../api.js';
import { download, toCSV } from '../export.js';
import { stringify, valueAt } from '../json.js';
import { fmt, plural, randomId, stamp } from '../util.js';
import { iconButton } from '../ui/button.js';
import { openMenu } from '../ui/menu.js';
import { objectDialog } from '../ui/object-dialog.js';
import { toast } from '../ui/toast.js';
import { createToggles } from '../ui/toggles.js';
import { servers } from '../shell/servers.js';
import { hasEvents, whyClosed } from '../schema.js';
import { checkFilter } from '../explorer/filter.js';
import { showHelp } from './help.js';
import { place, runProcess } from './servers.js';

const EXPORT_MAX_ROWS = 100000;
const EXPORT_PAGE = 2000;
const EXPORT_TRIES = 5;
const EXPORT_TIMEOUT_MS = 300000; // for one page; the studio and the server may allow less
const MIME = { csv: 'text/csv;charset=utf-8', json: 'application/x-ndjson' };

/** The lines of a page; head: with the names of the columns. */
function pageText({ format, columns, delimiter, quote, nulls }, rows, head) {
  if (format === 'json') return rows.map(r => `${stringify(Object.fromEntries(columns.map(c => [c, valueAt(r, c)])))}\n`).join('');
  return rows.length || head ? toCSV(columns, rows, { headers: head, separator: delimiter, quote, nulls }) : '';
}

const pause = ms => new Promise(resolve => { setTimeout(resolve, ms); });

/** Sends one page. A refusal of a busy server is repeated, a query that took too long is not. */
async function exportPage(srv, body, stopped) {
  for (let i = 1; ; i += 1) {
    try {
      return await srv.queryExact(body);
    } catch (e) {
      const wait = e.body && e.body.retry_after_ms;
      if (![429, 503].includes(e.status) || typeof wait !== 'number' || i >= EXPORT_TRIES || stopped()) throw e;
      await pause(Math.min(wait, 10000));
    }
  }
}

/** Reads the pages of `sql`, as work that yields to other queries, and downloads them as one file. */
function startExport(name, table, sql, o) {
  const srv = api(name);
  let inflight = null;
  let stopped = false;
  return runProcess({
    type: 'Export', server: name, object: table, title: 'Copying table data', text: `Copying table data '${table}' on database 'default' and ${place(name)} to '${o.file}'`, command: sql,
    cancel: () => { stopped = true; if (inflight) srv.cancel(inflight).catch(() => {}); },
    work: async note => {
      const parts = [];
      let rows = 0;
      let cursor = null;
      do {
        inflight = randomId();
        const r = await exportPage(srv, { query: sql, query_id: inflight, page_size: EXPORT_PAGE, timeout_ms: EXPORT_TIMEOUT_MS, workload_class: 'batch', ...(cursor ? { cursor } : {}) }, () => stopped);
        if (stopped) throw new Error('stopped');
        parts.push(pageText(o, r.rows, o.header && !parts.length));
        rows += r.rows.length;
        cursor = r.next_cursor;
        note(`${plural(rows, 'row')} read.`);
      } while (cursor);
      const file = new Blob(parts, { type: MIME[o.format] });
      download(o.file, file, MIME[o.format]);
      return [`${plural(rows, 'row')} (${fmt.bytes(file.size)}) saved as ${o.file}`];
    },
  });
}

/** The statement in three parts: before the filter, the filter, and after it. */
function exportSql(table, v) {
  const filter = v.filter.trim();
  return [`SELECT ${v.columns.split('\n').join(', ')}\nFROM ${table}${filter ? '\nWHERE ' : ''}`, filter, `${v.order ? `\nORDER BY event_time${v.order === 'newest' ? ' DESC' : ''}` : ''}\nLIMIT ${v.limit}`];
}

/** format: () => the chosen format; the options are those of csv files. */
function exportTabs(table, columns, format) {
  const enabled = () => format() === 'csv';
  const direction = createToggles({ options: [['import', 'Import', 'Events are sent to the ingest API of the server; the studio only reads.'], ['export', 'Export']], value: 'export', label: 'Import/Export' });
  return [
    { id: 'general', label: 'General', fields: [
      { name: 'direction', label: 'Import/Export', type: 'custom', control: direction },
      { name: 'file', label: 'Filename', required: true, value: `${table}-${stamp()}`, maxlength: 200, validate: v => (/[\\/:]/.test(v) ? "'Filename' is a name without a directory: the browser decides where it is saved." : null) },
      { name: 'format', label: 'Format', type: 'select', value: 'csv', options: ['csv', 'json'], help: 'csv: one line per row. json: one object per line.' },
      { name: 'encoding', label: 'Encoding', type: 'static', value: 'UTF8' },
      ...(columns.includes('event_time') ? [{ name: 'order', label: 'Order', type: 'select', value: 'newest', options: [['newest', 'Newest first'], ['oldest', 'Oldest first']] }] : []),
      { name: 'limit', label: 'Row limit', type: 'number', required: true, value: 10000, min: 1, max: EXPORT_MAX_ROWS, step: 1, validate: v => (Number.isInteger(v) ? null : "'Row limit' must be a whole number.") },
      { name: 'filter', label: 'Filter', type: 'textarea', rows: 2, placeholder: columns.includes('severity') ? "severity = 'ERROR' AND service = 'auth'" : undefined, help: 'A condition as in WHERE. Leave it empty to export all rows, up to the limit.' },
    ] },
    { id: 'options', label: 'Options', fields: [
      { name: 'header', label: 'Header', type: 'switch', value: true, enabled, help: 'The first line has the names of the columns.' },
      { name: 'delimiter', label: 'Delimiter', type: 'select', value: ',', enabled, options: [[',', ','], [';', ';'], ['|', '|'], ['\t', '[tab]']], help: 'The character between the columns of a line.' },
      { name: 'quote', label: 'Quote', type: 'select', value: '"', enabled, options: [['"', '"'], ["'", "'"]], help: 'The character around a value that contains the delimiter, a quote or a line break.' },
      { name: 'nulls', label: 'NULL string', value: '', enabled, maxlength: 20, help: 'What stands for a null value. A value that the event does not have at all is always left empty.' },
    ] },
    { id: 'columns', label: 'Columns', fields: [
      {
        name: 'columns', label: 'Columns to export', type: 'custom', help: 'The columns of the file, in this order.', control: chipsField({ options: columns, value: columns, label: 'Columns to export' }),
        validate: v => (v ? null : "'Columns to export' cannot be empty."),
      },
    ] },
  ];
}

export async function exportDialog(name, table) {
  const { schema } = servers.data(name);
  const t = schema && schema.ok ? schema.v.tables.find(x => x.name === table) : null;
  if (!t) { toast('The columns of this table are not known. Refresh the server and try again.', 'warn'); return; }
  if (t.enabled === false) { toast(whyClosed(t), 'warn'); return; }
  let format = 'csv';
  const v = await objectDialog({
    title: `Export data - table '${table}'`, help: () => showHelp('export'), saveText: 'OK', saveIcon: 'check', requireChange: false,
    info: `SELECT <columns> FROM <table> WHERE <filter>${hasEvents(t) ? ' ORDER BY event_time' : ''} LIMIT <row limit>\n\nRead in pages of 2,000 rows, as work of the class batch. The token needs the permission query.`,
    tabs: exportTabs(table, t.columns.map(c => c.name), () => format), onSave: async values => { await checkFilter(name, ...exportSql(table, values)); return values; },
    onChange(name, value, form) {
      if (name !== 'format') return;
      format = value;
      form.set('header', form.values().header); // set() also enables or disables the options
    },
  });
  if (!v) return;
  const o = { ...v, columns: v.columns.split('\n'), file: /\.[A-Za-z0-9]+$/.test(v.file) ? v.file : `${v.file.trim()}.${v.format}` };
  startExport(name, table, exportSql(table, v).join(''), o);
}

/** Several of the options, as removable chips: the control of a 'custom' field. */
function chipsField({ options, value, label }) {
  let chosen = [...value];
  const list = h('ul', { class: 'dialog-chip-list', 'aria-label': label });
  const more = iconButton({ icon: 'caret-down', label: `Add to ${label}`, size: 'small', ghost: true, onClick: () => openMenu([
    { label: 'All', enabled: chosen.length < options.length || 'All are chosen.', onClick: () => change([...options]) },
    { separator: true },
    ...options.map(o => ({ label: o, checked: chosen.includes(o), onClick: () => change(chosen.includes(o) ? chosen.filter(x => x !== o) : options.filter(x => x === o || chosen.includes(x))) })),
  ], { anchor: more }) });
  const api = {
    onChange: null, el: h('div', { class: 'dialog-chips' }, list, more), get: () => chosen.join('\n'), setEnabled() {},
    set: v => { chosen = v ? v.split('\n') : []; draw(); },
  };
  const chip = o => h('li', { class: 'dialog-chip' }, o,
    h('button', { type: 'button', 'aria-label': `Remove ${o}`, onclick: () => { change(chosen.filter(x => x !== o)); more.focus(); } }, icon('close', { size: 14 })));
  function draw() {
    replace(list, chosen.length ? chosen.map(chip) : h('li', { class: 'muted' }, 'Select columns...'));
  }
  function change(next) {
    chosen = next;
    draw();
    if (api.onChange) api.onChange();
  }
  draw();
  return api;
}
