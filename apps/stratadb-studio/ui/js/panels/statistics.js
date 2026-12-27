// The Statistics panel: names and values for one object, a table for a
// collection. Numbers of tables and columns come from queries with a time
// limit, which run only while the panel is shown.

import { h } from '../dom.js';
import { server } from '../api.js';
import { fmt } from '../util.js';
import { hasEvents, whyClosed } from '../schema.js';
import { valueText } from '../results/cells.js';
import { servers } from '../shell/servers.js';
import { gridPage, nothing, SELECT_FIRST, statisticsPage } from './form.js';
import { keyExpression } from './sql.js';

const TIMEOUT_MS = 10000;
const COMMON_VALUES = 10;
const MAX_GROUPS = 10000; // more distinct values than this are not grouped
const NOT_COUNTED = '–';

/** The button and the note that every page of statistics has. */
const page = (refresh, stats) => ({
  groups: [[{ icon: 'refresh', label: 'Refresh', onClick: refresh }]],
  note: stats ? `Read in ${fmt.ms(stats.elapsed_ms)}` : null,
});

/** exact: for values that are shown with all their digits. */
async function query(conn, sql, { exact = false } = {}) {
  const srv = server(conn);
  const r = await (exact ? srv.queryExact : srv.query)({ query: sql, timeout_ms: TIMEOUT_MS, workload_class: 'normal' });
  return { rows: r.rows || [], row: (r.rows || [])[0] || {}, stats: r.stats };
}

const perSecond = v => (v === undefined ? NOT_COUNTED : `${fmt.bytes(v)}/s`);
const share = (n, total) => (total > 0 ? fmt.pct(n / total) : NOT_COUNTED);

// ---------------------------------------------------------------------------
// Servers and databases

async function serverStatistics(n, refresh) {
  const m = await server(n.server).metrics();
  const g = m.gauges || {};
  const r = m.rates || {};
  const outcomes = m.queries_by_outcome || {};
  const life = (m.latency && m.latency.lifetime && m.latency.lifetime.query) || {};
  return statisticsPage([
    ['Events written', fmt.num(g.events_written_total)], ['Ingest events/s', fmt.rate(r.ingest_events_per_s)],
    ['Queries/s', fmt.rate(r.queries_per_s)], ['Queries completed', fmt.num(outcomes.ok)], ['Queries failed', fmt.num((outcomes.error || 0) + (outcomes.invalid || 0) + (outcomes.timeout || 0))],
    ['Queries refused', fmt.num(outcomes.rejected)], ['Queries cancelled', fmt.num(outcomes.cancelled)], ['Query time, median', fmt.ms(life.p50_ms)], ['Query time, 95th percentile', fmt.ms(life.p95_ms)],
    ['Segments', fmt.num(g.segments)], ['Segment bytes', fmt.bytes(g.segment_bytes)], ['Memtable rows', fmt.num(g.memtable_rows)], ['Memtable bytes', fmt.bytes(g.memtable_bytes)],
    ['Compactions', fmt.num(g.compactions_total)], ['Compaction write limit', g.merge_write_rate_bytes === 0 ? 'unlimited' : perSecond(g.merge_write_rate_bytes)],
    ['Device write bandwidth', g.device_write_bandwidth_bytes ? perSecond(g.device_write_bandwidth_bytes) : 'not measured yet'],
    ['Disk free', fmt.bytes(g.disk_free_bytes)], ['Open snapshots', fmt.num(g.snapshots_open)], ['Memory resident', fmt.bytes(g.memory_resident_bytes)], ['Memory budget', fmt.bytes(g.memory_budget_bytes)], ['Scan pool workers', fmt.num(g.scan_pool_workers)],
  ], { ...page(refresh), note: 'Totals are counted since the server started.' });
}

const stateOf = s => (s.reachable === false ? 'Unreachable' : s.state || NOT_COUNTED);

function serverList(n, refresh) {
  const kind = s => (s.reachable === false ? 'bad' : s.ready ? 'ok' : '');
  return gridPage({
    label: 'Statistics', ...page(refresh), emptyText: 'No servers are registered.',
    rows: servers.list().map(c => { const s = servers.status(c.name) || {}; return { name: c.name, s, state: stateOf(s), version: (s.version && s.version.server) || '', ms: s.elapsed_ms }; }),
    columns: [
      { key: 'name', label: 'Server' }, { key: 'state', label: 'State', cls: 'panel-state', render: r => h('span', { class: `panel-status ${kind(r.s)}` }, r.state) },
      { key: 'version', label: 'Version' }, { key: 'ms', label: 'Response time', render: r => fmt.ms(r.ms) },
    ],
  });
}

// ---------------------------------------------------------------------------
// Tables and columns

const rangeSql = t => `SELECT count(*) AS rows${hasEvents(t) ? ', min(event_time) AS oldest, max(event_time) AS newest' : ''} FROM ${t.name}`;

async function tableStatistics(n, refresh) {
  const { row, stats } = await query(n.server, rangeSql(n.data));
  if (!hasEvents(n.data)) return statisticsPage([['Rows', fmt.num(row.rows)]], page(refresh, stats));
  return statisticsPage([
    ['Rows', fmt.num(row.rows)], ['Oldest event', fmt.time(row.oldest)], ['Newest event', fmt.time(row.newest)],
    ['Time covered', row.oldest ? fmt.age(new Date(row.newest) - new Date(row.oldest)) : undefined],
    ['Attribute keys', `${fmt.num((n.data.attribute_keys || []).length)}${n.data.attribute_keys_truncated ? '+' : ''}`],
    ['Segments', stats ? fmt.num(stats.segments_total) : undefined], ['Segments read to answer', stats ? fmt.num(stats.segments_scanned) : undefined],
  ], page(refresh, stats));
}

async function tablesStatistics(n, refresh) {
  const rows = await Promise.all((n.data || []).map(async t => (t.enabled === false ? { name: t.name } : { name: t.name, ...(await query(n.server, rangeSql(t))).row })));
  return gridPage({
    label: 'Statistics', ...page(refresh), rows,
    columns: [{ key: 'name', label: 'Table name' }, { key: 'rows', label: 'Rows', render: r => fmt.num(r.rows) }, { key: 'oldest', label: 'Oldest event', render: r => fmt.time(r.oldest) }, { key: 'newest', label: 'Newest event', render: r => fmt.time(r.newest) }],
  });
}

const hasRange = c => c.type === 'timestamp' || c.type === 'int';
const showValue = (c, v) => (v === undefined || v === null ? '' : c.type === 'timestamp' ? fmt.time(v) : String(v));

/** One query for all columns, except maps, whose keys have their own page. */
async function columnsStatistics(n, refresh) {
  const cols = n.data.filter(c => c.type !== 'map');
  const items = cols.flatMap((c, i) => [`count(${c.name}) AS n${i}`, `approx_count_distinct(${c.name}) AS d${i}`, ...(hasRange(c) ? [`min(${c.name}) AS lo${i}`, `max(${c.name}) AS hi${i}`] : [])]);
  const { row, stats } = await query(n.server, `SELECT count(*) AS total,\n  ${items.join(',\n  ')}\nFROM ${n.table}`, { exact: true });
  const present = i => row[`n${i}`] || 0;
  const rows = n.data.map(c => {
    const i = cols.indexOf(c);
    if (i < 0) return { name: c.name, type: c.type };
    return { name: c.name, type: c.type, present: present(i), missing: row.total - present(i), distinct: row[`d${i}`], min: showValue(c, row[`lo${i}`]), max: showValue(c, row[`hi${i}`]) };
  });
  return gridPage({
    label: 'Statistics', ...page(refresh, stats), rows,
    columns: [
      { key: 'name', label: 'Column' }, { key: 'type', label: 'Data type', width: 110 }, { key: 'present', label: 'Values', width: 110, render: r => fmt.num(r.present) },
      { key: 'missing', label: 'Null or missing', width: 130, render: r => fmt.num(r.missing) }, { key: 'distinct', label: 'Distinct (approx.)', render: r => fmt.num(r.distinct) },
      { key: 'min', label: 'Minimum', width: 190 }, { key: 'max', label: 'Maximum', width: 190 },
    ],
  });
}

/** Names and values for one column or attribute; e is its StrataQL expression. */
async function valueStatistics(n, refresh, e, type) {
  const range = hasRange({ type }) ? `, min(${e}) AS lo, max(${e}) AS hi` : '';
  const { row, stats } = await query(n.server, `SELECT count(*) AS total, count(${e}) AS present, approx_count_distinct(${e}) AS distinct_values${range} FROM ${n.table}`, { exact: true });
  const groups = row.distinct_values > 0 && row.distinct_values <= MAX_GROUPS;
  const common = groups ? (await query(n.server, `SELECT ${e} AS v, count(*) AS n FROM ${n.table} WHERE ${e} IS NOT NULL AND ${e} IS NOT MISSING GROUP BY ${e} ORDER BY n DESC LIMIT ${COMMON_VALUES}`, { exact: true })).rows : [];
  return statisticsPage([
    ['Rows', fmt.num(row.total)], ['Values', fmt.num(row.present)], ['Null or missing', fmt.num(row.total - row.present)], ['Null fraction', share(row.total - row.present, row.total)],
    ['Distinct values (approx.)', fmt.num(row.distinct_values)],
    ['Minimum', row.lo === undefined ? undefined : showValue({ type }, row.lo)], ['Maximum', row.hi === undefined ? undefined : showValue({ type }, row.hi)],
    ['Most common values', common.length ? common.map(r => valueText(r.v)).join(', ') : `too many to list (over ${fmt.num(MAX_GROUPS)})`],
    ['Most common frequencies', common.length ? common.map(r => share(r.n, row.total)).join(', ') : undefined],
  ].filter(r => r[0] !== 'Most common values' || row.distinct_values > 0), page(refresh, stats));
}

function attributesStatistics(n) {
  const most = Math.max(1, ...n.data.keys.map(k => k.rows));
  return gridPage({
    label: 'Statistics', rows: n.data.keys, emptyText: 'No keys seen in this table yet.', sort: { key: 'rows', dir: 'desc' },
    columns: [{ key: 'key', label: 'Key' }, { key: 'rows', label: 'Rows in segments with the key', width: 200, render: k => fmt.num(k.rows) }, { key: 'share', label: 'Compared with the largest', width: 160, sortValue: k => k.rows, render: k => share(k.rows, most) }],
  });
}

// ---------------------------------------------------------------------------
// Backups and the query log

function backupsStatistics(n) {
  const list = (n.data && n.data.backups) || [];
  const newest = Math.max(0, ...list.map(b => b.created_unix_ms || 0));
  return statisticsPage([
    ['Backups', fmt.num(list.length)], ['Total size', fmt.bytes(list.reduce((sum, b) => sum + (b.bytes || 0), 0))], ['Newest backup', newest ? fmt.time(newest) : 'none'],
    ['Age of the newest backup', newest ? fmt.age(Date.now() - newest) : undefined],
  ]);
}

async function queryLogStatistics(n, refresh) {
  const a = key => `attributes['${key}']`;
  const { row, stats } = await query(n.server, `SELECT count(*) AS rows, min(event_time) AS oldest, max(event_time) AS newest, approx_count_distinct(${a('fingerprint')}) AS fingerprints,\n  sum(${a('cpu_us')}) AS cpu_us, avg(${a('elapsed_us')}) AS avg_us, approx_quantile(${a('elapsed_us')}, 0.95) AS p95_us, max(${a('elapsed_us')}) AS max_us, sum(${a('rows_scanned')}) AS scanned\nFROM system.query_log`);
  return statisticsPage([
    ['Queries', fmt.num(row.rows)], ['Different queries (approx.)', fmt.num(row.fingerprints)], ['Oldest entry', fmt.time(row.oldest)], ['Newest entry', fmt.time(row.newest)],
    ['CPU time, total', fmt.us(row.cpu_us)], ['Elapsed time, average', fmt.us(row.avg_us)], ['Elapsed time, 95th percentile (approx.)', fmt.us(row.p95_us)], ['Elapsed time, maximum', fmt.us(row.max_us)], ['Rows scanned, total', fmt.num(row.scanned)],
  ], page(refresh, stats));
}

const PAGES = {
  servers: serverList, server: serverStatistics, databases: serverStatistics, database: serverStatistics,
  tables: tablesStatistics, table: tableStatistics, columns: columnsStatistics,
  column: (n, refresh) => (n.data.type === 'map' ? nothing('Maps have no column statistics; see the attribute keys.') : valueStatistics(n, refresh, n.data.name, n.data.type)),
  attributes: attributesStatistics, attribute: (n, refresh) => valueStatistics(n, refresh, keyExpression(n.data)),
  backups: backupsStatistics, querylog: queryLogStatistics,
};

/** The table that a node is, or is part of. */
function tableOf(n) {
  const { schema } = n.table ? servers.data(n.server) : {};
  return schema && schema.ok ? schema.v.tables.find(t => t.name === n.table) : null;
}

export async function renderStatistics(n, refresh) {
  if (!n) return nothing(SELECT_FIRST);
  const t = tableOf(n);
  if (t && t.enabled === false) return nothing(whyClosed(t));
  return PAGES[n.kind] && !n.error ? PAGES[n.kind](n, refresh) : nothing('No statistics are available for the selected object.');
}
