// The Query Log: queries of the tenant from system.query_log, or the most
// expensive ones by CPU time, with the details of the selected one below.

import { h, replace } from './dom.js';
import { server } from './api.js';
import { highlight } from './sql.js';
import { download, toCSV } from './export.js';
import { fmt, likeEscape, plural, sqlString, stamp } from './util.js';
import { button, buttonGroup } from './ui/button.js';
import { infoDialog } from './ui/dialog.js';
import { openMenu } from './ui/menu.js';
import { createSplit } from './ui/split.js';
import { emptyState, errorBox, kv, loading, notice } from './ui/state.js';
import { createTable } from './ui/table.js';
import { copyText } from './ui/toast.js';
import { commands } from './shell/commands.js';
import { createFilters } from './panels/filters.js';
import { panelBar } from './panels/form.js';

const HELP = "Every query of this tenant, from the table system.query_log. The server writes new entries every few seconds, so the newest can take a moment to appear.\n\nThe text of a query is normalized: its literals are replaced by ?. Queries with the same normalized text have the same fingerprint.\n\nOpen in Query Tool opens the statement that this page runs.";
const TIMEOUT_MS = 30000;
const NO_FINGERPRINT = 'This entry has no fingerprint.';

function attr(k, alias = k) {
  return `attributes['${k}'] AS ${alias}`;
}

/** Build the StrataQL for the current filters. */
function buildQueryLogSql(f) {
  const since = new Date(Date.now() - Number(f.window)).toISOString();
  const where = [`event_time >= TIMESTAMP ${sqlString(since)}`];
  if (f.status === 'ok') where.push("attributes['status'] = 'ok'");
  if (f.status === 'failed') where.push("attributes['status'] != 'ok'");
  if (f.fingerprint) where.push(`attributes['fingerprint'] = ${sqlString(f.fingerprint)}`);
  if (f.text) where.push(`body ILIKE ${sqlString(`%${likeEscape(f.text)}%`)}`);
  if (f.minMs > 0) where.push(`attributes['elapsed_us'] >= ${Math.round(f.minMs * 1000)}`);
  if (f.mode === 'top') {
    // Queries that never ran have no CPU time, and missing values sort first.
    if (f.status !== 'failed') where.push("attributes['cpu_us'] >= 0");
    return [
      `SELECT attributes['fingerprint'] AS fingerprint, count(*) AS n,`,
      `       sum(attributes['cpu_us']) AS cpu_us, avg(attributes['elapsed_us']) AS avg_elapsed_us,`,
      `       max(attributes['elapsed_us']) AS max_elapsed_us, sum(attributes['rows_scanned']) AS rows_scanned`,
      'FROM system.query_log',
      `WHERE ${where.join('\n  AND ')}`,
      "GROUP BY attributes['fingerprint']",
      'ORDER BY cpu_us DESC',
      `LIMIT ${Number(f.limit)}`,
    ].join('\n');
  }
  return [
    `SELECT event_time, ${attr('query_id')}, ${attr('fingerprint')}, ${attr('status')},`,
    `       ${attr('elapsed_us')}, ${attr('queue_us')}, ${attr('exec_us')}, ${attr('cpu_us')},`,
    `       ${attr('rows_scanned')}, ${attr('result_rows')}, ${attr('table', 'source_table')}, body`,
    'FROM system.query_log',
    `WHERE ${where.join('\n  AND ')}`,
    'ORDER BY event_time DESC',
    `LIMIT ${Number(f.limit)}`,
  ].join('\n');
}

const us = (key, label, width) => ({ key, label, width, render: x => fmt.us(x[key]) });
const count = (key, label, width) => ({ key, label, width, render: x => fmt.num(x[key]) });
const bodyText = x => (typeof x.body === 'string' ? x.body : JSON.stringify(x.body ?? ''));
const statusCell = x => h('span', { class: `status-cell ${x.status === 'ok' ? 'ok' : 'bad'}` }, x.status || '?');

const COLUMNS = {
  recent: [
    { key: 'event_time', label: 'Start Time', width: 165, render: x => fmt.time(x.event_time) },
    { key: 'status', label: 'Status', width: 120, cls: 'status', render: statusCell },
    us('elapsed_us', 'Duration', 80), us('queue_us', 'Queue', 75), us('exec_us', 'Execution', 85), us('cpu_us', 'CPU', 75), count('rows_scanned', 'Scanned', 75), count('result_rows', 'Rows', 60),
    { key: 'body', label: 'Query', width: 280, cls: 'mono', sortValue: bodyText, render: bodyText },
    { key: 'fingerprint', label: 'Fingerprint', width: 140, cls: 'mono' },
  ],
  top: [
    { key: 'fingerprint', label: 'Fingerprint', cls: 'mono', render: x => x.fingerprint || '(none)' },
    count('n', 'Queries'), us('cpu_us', 'CPU, total'), us('avg_elapsed_us', 'Duration, average'), us('max_elapsed_us', 'Duration, maximum'), count('rows_scanned', 'Rows scanned'),
  ],
};

/** The values at the head of the details, each above its name. */
const headline = pairs => h('dl', { class: 'querylog-head' }, pairs.map(([name, value]) => h('div', {}, h('dd', {}, value), h('dt', {}, name))));

export function createQueryLog(conn) {
  const view = { current: null, data: null, grid: null };
  const filters = createFilters(() => load());
  const rows = h('div', { class: 'querylog-rows panel-canvas' });
  const details = h('div', { class: 'querylog-details' });
  const bar = panelBar({ label: 'Query Log', note: ' ', search: text => { if (view.grid) view.grid.filter(text); }, groups: [
    [
      { icon: 'refresh', label: 'Refresh', shortcut: commands.shortcut('querylog.refresh'), onClick: () => load() },
      { icon: 'query-tool', label: 'Open in Query Tool', onClick: () => openInTool(buildQueryLogSql(filters.values())) },
      { icon: 'download', label: 'Save results to file', enabled: () => Boolean(view.data && view.data.rows.length) || 'There are no rows to save.', onClick: save },
    ],
    [{ icon: 'help', label: 'Help', onClick: () => infoDialog({ title: 'Help: Query Log', message: HELP }) }],
  ] });
  const note = bar.el.querySelector('.panel-note');
  let request = null; // the one whose answer is shown next

  const openInTool = sql => commands.run('query.open', { server: conn, sql });
  const openEntry = x => openInTool(`-- From system.query_log (literals were replaced by ?)\n${bodyText(x)}`);
  const showQueriesOf = x => { if (!x.fingerprint) return; filters.set({ mode: 'recent', fingerprint: x.fingerprint }); load(); };

  function save() {
    download(`query-log-${conn}-${stamp()}.csv`, toCSV(view.data.columns, view.data.rows), 'text/csv');
  }

  async function load() {
    if (request) request.abort();
    request = null;
    const problem = filters.problem();
    if (problem) { show(null, notice(problem, 'bad'), ''); return; }
    const mine = new AbortController();
    request = mine;
    const f = filters.values();
    show(null, loading('Reading the query log…'), '');
    try {
      const r = await server(conn).query({ query: buildQueryLogSql(f), timeout_ms: TIMEOUT_MS, workload_class: 'normal' }, { signal: mine.signal });
      if (request !== mine) return;
      showRows(f, { columns: r.columns, rows: r.rows || [], stats: r.stats || {} });
    } catch (e) {
      if (request !== mine) return;
      show(null, e.body && e.body.error === 'unsupported' ? notice('The query log is disabled on this server.') : errorBox(e, { onRetry: load }), '');
    }
  }

  function show(data, content, text) {
    view.data = data;
    view.grid = null;
    pick(null);
    note.textContent = text;
    replace(rows, content);
    bar.update();
  }

  function showRows({ mode, status }, data) {
    const what = mode !== 'top' ? plural(data.rows.length, 'query', 'queries') : `${plural(data.rows.length, 'fingerprint')}${status === 'failed' ? '' : ' of queries that used CPU time'}`;
    show(data, null, `${what}, read in ${fmt.ms(data.stats.elapsed_ms)}`);
    view.grid = createTable({
      label: mode === 'top' ? 'Fingerprints' : 'Queries', columns: COLUMNS[mode], rows: data.rows, emptyText: 'No queries match these filters.',
      current: true, onRowClick: pick, onRowOpen: mode === 'top' ? showQueriesOf : openEntry,
    });
    view.grid.el.addEventListener('contextmenu', e => rowMenu(e, mode));
    view.grid.filter(bar.search.value);
    replace(rows, view.grid.el);
  }

  function rowMenu(e, mode) {
    const tr = e.target.closest('tr.clickable');
    if (!tr) return;
    e.preventDefault();
    tr.click();
    const x = view.current;
    openMenu([
      ...(mode === 'top' ? [] : [{ label: 'Open in Query Tool', onClick: () => openEntry(x) }, { label: 'Copy Query', onClick: () => copyText(bodyText(x)) }]),
      { label: 'Show Queries with this Fingerprint', enabled: Boolean(x.fingerprint) || NO_FINGERPRINT, onClick: () => showQueriesOf(x) },
      { label: 'Copy Fingerprint', enabled: Boolean(x.fingerprint) || NO_FINGERPRINT, onClick: () => copyText(x.fingerprint) },
    ], { x: e.clientX, y: e.clientY, returnFocus: tr });
  }

  function pick(x) {
    view.current = x;
    replace(details, !x ? emptyState('Select a query to see its details.') : view.data.columns.includes('n') ? topDetails(x) : entryDetails(x));
    details.scrollTop = 0;
  }

  function entryDetails(x) {
    const text = bodyText(x);
    return [
      headline([['Date', fmt.time(x.event_time)], ['Rows', fmt.num(x.result_rows)], ['Duration', fmt.us(x.elapsed_us)], ['Status', h('span', { class: x.status === 'ok' ? '' : 'querylog-failed' }, x.status || '?')]]),
      h('div', { class: 'querylog-query' },
        buttonGroup([button({ label: 'Copy', onClick: () => copyText(text) }), button({ label: 'Open in Query Tool', onClick: () => openEntry(x) })], 'Query'),
        h('pre', { tabindex: 0, 'aria-label': 'The normalized query' }, highlight(text))),
      kv([
        ['Queue', fmt.us(x.queue_us)], ['Execution', fmt.us(x.exec_us)], ['CPU', fmt.us(x.cpu_us)], ['Rows scanned', fmt.num(x.rows_scanned)], ['Table', x.source_table], ['Query id', x.query_id],
        ['Fingerprint', x.fingerprint ? [x.fingerprint, ' ', button({ label: 'Show its queries', kind: 'link', onClick: () => showQueriesOf(x) })] : undefined],
      ]),
    ];
  }

  function topDetails(x) {
    return [
      headline([['Queries', fmt.num(x.n)], ['CPU, total', fmt.us(x.cpu_us)], ['Duration, average', fmt.us(x.avg_elapsed_us)], ['Duration, maximum', fmt.us(x.max_elapsed_us)]]),
      kv([['Fingerprint', x.fingerprint || '(none)'], ['CPU, average', fmt.us(x.cpu_us === null ? null : x.cpu_us / x.n)], ['Rows scanned', fmt.num(x.rows_scanned)]]),
      button({ label: 'Show its queries', icon: 'filter', enabled: x.fingerprint ? true : 'These queries have no fingerprint.', onClick: () => showQueriesOf(x) }),
    ];
  }

  const split = createSplit({ dir: 'column', first: rows, second: details, width: 0.62, min: 120, key: 'querylog', label: 'Resize the details' });
  load();
  return {
    el: h('div', { class: 'panel-page querylog' }, bar.el, filters.el, h('div', { class: 'querylog-body' }, split.el)),
    refresh: load,
    dispose() { if (request) request.abort(); request = null; },
  };
}
