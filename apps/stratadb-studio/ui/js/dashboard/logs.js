// The Logs tab of the dashboard: the entries of system.query_log, as text,
// JSON, CSV or a table.

import { h, replace } from '../dom.js';
import { server } from '../api.js';
import { fmt, settle, stamp } from '../util.js';
import { iconButton, setEnabled } from '../ui/button.js';
import { formRow, switchControl } from '../ui/field.js';
import { errorBox, loading, notice } from '../ui/state.js';
import { createToggles } from '../ui/toggles.js';
import { highlight } from '../sql.js';
import { download, toCSV } from '../export.js';
import { card, tableCard } from './cards.js';

const ENTRIES = 500;
const LOG_COLUMNS = ['event_time', 'severity', 'query_id', 'status', 'elapsed_us', 'queue_us', 'cpu_us', 'rows_scanned', 'result_rows', 'table', 'fingerprint', 'statement'];
const attribute = k => `attributes['${k}'] AS ${k === 'table' ? 'source_table' : k}`;
const LOG_SQL = `SELECT event_time, severity, body, ${['query_id', 'status', 'elapsed_us', 'queue_us', 'cpu_us', 'rows_scanned', 'result_rows', 'table', 'fingerprint'].map(attribute).join(', ')}
FROM system.query_log
ORDER BY event_time DESC
LIMIT ${ENTRIES}`;

/** The rows of the log, oldest first, with the names of LOG_COLUMNS. */
const entriesOf = rows => rows.map(r => ({ ...r, table: r.source_table, statement: typeof r.body === 'string' ? r.body : JSON.stringify(r.body ?? '') })).reverse();
const pick = r => Object.fromEntries(LOG_COLUMNS.filter(k => r[k] !== undefined).map(k => [k, r[k]]));

const token = (cls, text) => h('span', { class: `tok-${cls}` }, text);

const timeOf = r => `${String(r.event_time).slice(0, 23).replace('T', ' ')} UTC`;

/** Two lines for each query, in the style of a server log. */
function textLines(r) {
  const time = timeOf(r);
  const failed = r.status !== 'ok';
  const facts = [['duration', fmt.us(r.elapsed_us)], ['queue', fmt.us(r.queue_us)], ['cpu', r.cpu_us === undefined ? null : fmt.us(r.cpu_us)], ['rows scanned', r.rows_scanned], ['rows returned', r.result_rows], ['table', r.table]]
    .filter(([, v]) => v !== undefined && v !== null).map(([k, v]) => `${k}: ${v}`).join('  ');
  return [
    { time, id: r.query_id, level: failed ? 'ERROR' : 'LOG', text: failed ? `query failed (${r.status})  ${facts}` : facts },
    { time, id: r.query_id, level: 'STATEMENT', text: r.statement.replace(/\s*\n\s*/g, ' '), sql: true },
  ];
}

const lineText = l => `${l.time} [${l.id}] ${l.level}:  ${l.text}`;
const lineView = l => [token('num', l.time), ` [${l.id}] `, token('kw', `${l.level}:`), '  ', l.sql ? highlight(l.text) : l.text];

const FORMATS = {
  text: { label: 'Text', file: 'log', type: 'text/plain', lines: list => list.flatMap(textLines).map(lineText), view: list => list.flatMap(textLines).map(lineView) },
  json: { label: 'JSON', file: 'json', type: 'application/x-ndjson', lines: list => list.map(r => JSON.stringify(pick(r))) },
  csv: { label: 'CSV', file: 'csv', type: 'text/csv', lines: list => toCSV(LOG_COLUMNS, list.map(pick)).trimEnd().split('\r\n') },
};

function logTable() {
  const us = (key, label) => ({ key, label, width: 80, render: r => (r[key] === undefined ? '' : fmt.us(r[key])) });
  return tableCard({
    label: 'Logs', title: '', rowKey: r => `${r.query_id}/${r.event_time}`, sort: { key: 'event_time', dir: 'desc' },
    columns: [
      { key: 'event_time', label: 'Timestamp', width: 205, render: timeOf }, { key: 'severity', label: 'Error severity', width: 112 }, { key: 'query_id', label: 'Query ID', width: 156 },
      { key: 'status', label: 'Status', width: 96 }, us('elapsed_us', 'Duration'), us('cpu_us', 'CPU'), { key: 'rows_scanned', label: 'Rows scanned', width: 115, render: r => (r.rows_scanned === undefined ? '' : fmt.num(r.rows_scanned)) },
      { key: 'statement', label: 'Statement', width: 240 },
    ],
  });
}

function logView(lines) {
  const gutter = h('div', { class: 'dash-log-gutter', 'aria-hidden': 'true' }, lines.map((_, i) => i + 1).join('\n'));
  return h('div', { class: 'dash-log', tabindex: 0, role: 'log', 'aria-live': 'off', 'aria-label': 'Log entries' }, gutter,
    h('pre', { class: 'dash-log-text' }, lines.map((l, i) => [l, i < lines.length - 1 ? '\n' : null])));
}

export const LOGS = {
  id: 'logs', label: 'Logs',
  create(ctx) {
    let entries = null;
    let turn = 0;
    const table = logTable();
    const body = h('div', { class: 'dash-log-body' }, loading('Loading logs...'));
    const format = createToggles({ label: 'Log Format', options: Object.entries(FORMATS).map(([id, f]) => [id, f.label]), value: 'text', onChange: () => draw() });
    const tabular = switchControl({ label: 'Logs in tabular format?', onChange: () => draw() });
    const save = iconButton({ icon: 'download', label: 'Download logs', enabled: 'The logs are not loaded.', onClick: () => {
      const f = FORMATS[format.get()];
      download(`${ctx.conn}-query-log-${stamp()}.${f.file}`, `${f.lines(entries).join('\n')}\n`, f.type);
    } });

    function draw() {
      if (!entries) return;
      if (tabular.input.checked || !entries.length) { replace(body, table.el); table.show(entries); return; }
      const f = FORMATS[format.get()];
      const view = logView((f.view || f.lines)(entries));
      replace(body, card(null, view));
      view.scrollTop = view.scrollHeight;
    }

    async function load() {
      turn += 1;
      const mine = turn;
      const r = await settle(server(ctx.conn).query({ query: LOG_SQL, timeout_ms: 30000, workload_class: 'normal' }));
      if (mine !== turn) return;
      if (!r.ok) {
        entries = null;
        const off = r.e.body && r.e.body.error === 'unsupported';
        replace(body, off ? notice('Logs are not available: the query log is switched off on this server ([observability] query_log).') : errorBox(r.e, { onRetry: load }));
        setEnabled(save, 'The logs are not loaded.');
        return;
      }
      entries = entriesOf(r.v.rows || []);
      setEnabled(save, entries.length ? true : 'There is nothing to download.');
      draw();
    }

    const refresh = iconButton({ icon: 'refresh', label: 'Refresh logs', onClick: load });
    return {
      el: h('div', { class: 'dash-page dash-fill' },
        h('div', { class: 'dash-log-options' }, formRow({ label: 'Log Format', control: format.el }).el, formRow({ label: 'Logs in tabular format?', control: tabular.el }).el),
        h('div', { class: 'dash-actions' }, h('span', { class: 'muted small' }, `The last ${ENTRIES} queries of this role, from system.query_log. New entries appear after a few seconds.`), h('span', { class: 'grow' }), h('div', { class: 'btn-group' }, refresh, save)),
        body),
      start: load,
      stop() { turn += 1; },
    };
  },
};
