// The browser panels that follow the Object Explorer's selection:
// Properties, SQL, Statistics, Dependencies and Dependents. Each renders
// only while visible, and again when the selection changes.

import { h, replace, fmt, kv, table, empty, loading, errorBox, badge, sqlString } from './dom.js';
import { server, studio } from './api.js';
import { icon } from './icons.js';

const STAT_TIMEOUT_MS = 10000;

function title(n) {
  return h('div', { class: 'panel-heading' }, n.icon ? icon(n.icon) : null, h('span', {}, n.label));
}

function placeholder(text) {
  return h('div', { class: 'panel-empty' }, text);
}

function quoteKey(k) {
  return `'${String(k).replace(/'/g, "''")}'`;
}

/** A pgAdmin-like two-column property grid. */
function propGrid(groups) {
  const out = [];
  for (const [group, rows] of groups) {
    const body = rows.filter(([, v]) => v !== undefined);
    if (!body.length) continue;
    out.push(h('details', { class: 'prop-group', open: true },
      h('summary', {}, group),
      h('table', { class: 'prop-table' }, h('tbody', {}, body.map(([k, v]) =>
        h('tr', {}, h('th', { scope: 'row' }, k), h('td', {}, v === null || v === '' ? '–' : v)))))));
  }
  return out.length ? out : [placeholder('No properties for this object.')];
}

// -----------------------------------------------------------------------------
// Properties

export async function renderProperties(n, ctx) {
  if (!n) return placeholder('Select an object in the Object Explorer to see its properties.');
  const d = n.server ? ctx.serverData(n.server) : null;
  switch (n.kind) {
    case 'servers': {
      const conns = ctx.connections();
      return [title(n), table([
        { key: 'name', label: 'Name' },
        { key: 'url', label: 'Address' },
        { key: 'tls_verify', label: 'Verify TLS', render: c => (c.tls_verify ? 'Yes' : 'No') },
        { key: 'token_set', label: 'Token', render: c => (c.token_set ? 'set' : badge('missing', 'warn')) },
      ], conns, { emptyText: 'No servers registered.' })];
    }
    case 'server': {
      const c = n.data;
      const s = ctx.status(n.server) || {};
      const who = d && d.who && d.who.ok ? d.who.v : null;
      const v = s.version || {};
      return [title(n), ...propGrid([
        ['General', [['Name', c.name], ['Address', c.url], ['Verify TLS', c.tls_verify ? 'Yes' : 'No'], ['CA file', c.ca_file || null], ['Token', c.token_set ? 'set (never shown)' : 'missing']]],
        ['Connection', [['Reachable', s.reachable === undefined ? '–' : (s.reachable ? 'Yes' : 'No')], ['Ready', s.ready ? 'Yes' : (s.reachable ? 'No' : '–')], ['State', s.state || null], ['Checked in', s.elapsed_ms !== undefined ? `${fmt.num(s.elapsed_ms)} ms` : undefined]]],
        ['Version', [['Server', v.server || null], ['API', v.api || null], ['WAL format', v.formats ? `v${v.formats.wal}` : undefined], ['Segment format', v.formats ? `v${v.formats.segment}` : undefined]]],
        ['Login', who ? [['Tenant', who.tenant], ['Token id', who.token_id], ['Permissions', who.permissions.join(', ')], ['Expires', who.expires_ms ? fmt.time(who.expires_ms) : 'never']] : [['Login', d && d.loading ? 'loading…' : 'expand the server to load']]],
      ])];
    }
    case 'databases':
      return [title(n), placeholder('A StrataDB server holds one database, “default”, per tenant token.')];
    case 'database':
      return [title(n), ...propGrid([['General', [['Name', 'default'], ['Tables', 'logs, system.query_log'], ['Owner (tenant)', d && d.who && d.who.ok ? d.who.v.tenant : null]]]])];
    case 'tables':
      return [title(n), table([
        { key: 'name', label: 'Name' },
        { key: 'kind', label: 'Kind', render: t => (t.name.startsWith('system.') ? 'system' : 'user') },
        { key: 'enabled', label: 'Enabled', render: t => (t.enabled === false ? 'No' : 'Yes') },
        { key: 'cols', label: 'Columns', num: true, render: t => fmt.num((t.columns || []).length) },
        { key: 'keys', label: 'Attribute keys', num: true, render: t => `${fmt.num((t.attribute_keys || []).length)}${t.attribute_keys_truncated ? '+' : ''}` },
      ], n.data || [])];
    case 'table': {
      const t = n.data;
      const keys = t.attribute_keys || [];
      return [title(n), ...propGrid([
        ['General', [['Name', t.name], ['Kind', t.name.startsWith('system.') ? 'System table (query log)' : 'User table (events)'], ['Enabled', t.enabled === false ? 'No' : 'Yes'], ['Schema', 'default']]],
        ['Columns', [['Columns', fmt.num((t.columns || []).length)], ['Attribute keys', `${fmt.num(keys.filter(k => k.scope === 'attributes').length)}${t.attribute_keys_truncated ? ' (truncated at 500)' : ''}`], ['Resource attribute keys', fmt.num(keys.filter(k => k.scope !== 'attributes').length)]]],
        ['Storage', [['Retention', retentionText(d && d.retention)], ['Ordering key', 'event_time']]],
      ])];
    }
    case 'columns':
      return [title(n), table([
        { key: 'name', label: 'Name' },
        { key: 'type', label: 'Data type' },
        { key: 'doc', label: 'Comment', render: c => c.doc || '' },
      ], (n.children ? n.children() : []).map(x => x.data))];
    case 'column':
      return [title(n), ...propGrid([['General', [['Name', n.data.name], ['Data type', n.data.type], ['Table', n.table], ['Comment', n.data.doc || null]]]])];
    case 'attributes':
      return [title(n), table([
        { key: 'key', label: 'Key' },
        { key: 'rows', label: 'Rows', num: true, render: k => fmt.num(k.rows) },
      ], (n.data && n.data.keys) || [], { emptyText: 'No keys seen in this table yet.' })];
    case 'attribute':
      return [title(n), ...propGrid([['General', [['Key', n.data.key], ['Scope', n.data.scope], ['Table', n.table], ['Rows with the key', fmt.num(n.data.rows)], ['Expression', `${n.data.scope}[${quoteKey(n.data.key)}]`]]]])];
    case 'roles':
    case 'role': {
      const who = d && d.who && d.who.ok ? d.who.v : null;
      if (!who) return placeholder('Login information is unavailable.');
      return [title(n), ...propGrid([['General', [['Tenant', who.tenant], ['Token id', who.token_id], ['Expires', who.expires_ms ? fmt.time(who.expires_ms) : 'never']]],
        ['Privileges', who.permissions.map(p => [p, 'granted'])]])];
    }
    case 'retention':
      return [title(n), ...propGrid([['Policy', [['Policy', retentionText(n.data)], ['Hold', n.data && n.data.ok && n.data.v.policy ? (n.data.v.policy.hold ? 'Yes' : 'No') : undefined]]]]),
        h('p', { class: 'muted small' }, 'Change it under Administration › Retention (permission retention.manage).')];
    case 'backups':
      if (n.data && n.data.ok === false) return [title(n), errorBox(n.data.e)];
      return [title(n), table([
        { key: 'name', label: 'Name' },
        { key: 'created_unix_ms', label: 'Created', render: b => fmt.time(b.created_unix_ms) },
        { key: 'rows', label: 'Rows', num: true, render: b => fmt.num(b.rows) },
        { key: 'segments', label: 'Segments', num: true, render: b => fmt.num(b.segments) },
        { key: 'bytes', label: 'Size', num: true, render: b => fmt.bytes(b.bytes) },
      ], (n.data && n.data.backups) || [], { emptyText: 'No backups.' })];
    case 'backup':
      return [title(n), kv(Object.entries(n.data).map(([k, v]) => [k, typeof v === 'object' ? JSON.stringify(v) : String(v)]))];
    case 'querylog':
      return [title(n), placeholder('Every query of this tenant, from system.query_log. Double-click (or Enter) opens the Query Log browser.')];
    case 'admin':
      return [title(n), placeholder('Compaction, backups, retention and server internals. Double-click (or Enter) opens Administration.')];
    default:
      return placeholder('No properties for this object.');
  }
}

function retentionText(r) {
  if (!r) return '–';
  if (!r.ok) return r.e.status === 403 ? 'needs retention.manage' : `unavailable (${r.e.message})`;
  const p = r.v.policy;
  if (!p) return 'none set (the server default applies)';
  return `${fmt.num(p.max_age_ms / 86400000, 1)} days${p.hold ? ' (on hold)' : ''}`;
}

// -----------------------------------------------------------------------------
// SQL

/** The StrataQL (or reference DDL) shown in the SQL panel. */
export function sqlFor(n) {
  if (!n) return '';
  switch (n.kind) {
    case 'table': {
      const t = n.data;
      const cols = t.columns || [];
      const w = Math.max(...cols.map(c => c.name.length), 8);
      const keys = t.attribute_keys || [];
      return [
        `-- Table: ${t.name}`,
        '',
        '-- StrataDB tables have a fixed shape; this CREATE statement is for',
        '-- reference only and cannot be run.',
        `-- CREATE TABLE ${t.name} (`,
        ...cols.map((c, i) => `--     ${c.name.padEnd(w)} ${c.type}${i < cols.length - 1 ? ',' : ''}`),
        '-- );',
        keys.length ? `-- ${keys.length}${t.attribute_keys_truncated ? '+' : ''} attribute keys seen, most frequent first:` : null,
        ...keys.slice(0, 10).map(k => `--   ${k.scope}[${quoteKey(k.key)}]  (${k.rows} rows)`),
        '',
        `SELECT *`,
        `FROM ${t.name}`,
        `ORDER BY event_time DESC`,
        `LIMIT 100;`,
      ].filter(x => x !== null).join('\n');
    }
    case 'column':
      return `SELECT ${n.data.name}, count(*) AS rows\nFROM ${n.table}\nGROUP BY ${n.data.name}\nORDER BY rows DESC\nLIMIT 100;`;
    case 'attribute': {
      const e = `${n.data.scope}[${quoteKey(n.data.key)}]`;
      return `SELECT ${e} AS value, count(*) AS rows\nFROM ${n.table}\nWHERE ${e} IS NOT MISSING\nGROUP BY ${e}\nORDER BY rows DESC\nLIMIT 100;`;
    }
    case 'columns':
    case 'attributes':
      return `SELECT *\nFROM ${n.table}\nLIMIT 100;`;
    case 'retention': {
      const r = n.data;
      const p = r && r.ok ? r.v.policy : null;
      return p
        ? `-- Retention of this tenant (HTTP API; not SQL):\n-- PUT /api/v1/retention {"max_age_days": ${fmt.num(p.max_age_ms / 86400000, 3)}, "hold": ${p.hold}}`
        : '-- No retention policy: events are kept until deleted by the server default.';
    }
    case 'querylog':
      return "SELECT event_time, attributes['status'] AS status, attributes['elapsed_us'] AS elapsed_us, body\nFROM system.query_log\nORDER BY event_time DESC\nLIMIT 100;";
    case 'server':
    case 'database':
      return "-- Events per service and minute (most recent first)\nSELECT time_bucket(INTERVAL '1 minute', event_time) AS minute, service, count(*) AS events\nFROM logs\nGROUP BY time_bucket(INTERVAL '1 minute', event_time), service\nORDER BY minute DESC, events DESC\nLIMIT 100;";
    default:
      return '';
  }
}

// -----------------------------------------------------------------------------
// Statistics

async function runStat(conn, sql) {
  const r = await server(conn).query({ query: sql, timeout_ms: STAT_TIMEOUT_MS, workload_class: 'normal' });
  return r;
}

export async function renderStatistics(n, ctx) {
  if (!n) return placeholder('Select an object to see its statistics.');
  switch (n.kind) {
    case 'servers': {
      const rows = ctx.connections().map(c => ({ c, s: ctx.status(c.name) || {} }));
      return [title(n), table([
        { key: 'name', label: 'Server', render: r => r.c.name },
        { key: 'state', label: 'State', render: r => (r.s.reachable === false ? badge('unreachable', 'bad') : (r.s.state || '–')) },
        { key: 'version', label: 'Version', render: r => (r.s.version && r.s.version.server) || '–' },
        { key: 'ms', label: 'Response', num: true, render: r => (r.s.elapsed_ms !== undefined ? `${fmt.num(r.s.elapsed_ms)} ms` : '–') },
      ], rows)];
    }
    case 'server':
    case 'database': {
      const m = await server(n.server).metrics();
      const g = m.gauges || {};
      const r = m.rates || {};
      return [title(n), table([{ key: 'k', label: 'Statistic' }, { key: 'v', label: 'Value', num: true }], [
        { k: 'Events written', v: fmt.num(g.events_written_total) },
        { k: 'Ingest events/s', v: fmt.rate(r.ingest_events_per_s) },
        { k: 'Queries/s', v: fmt.rate(r.queries_per_s) },
        { k: 'Segments', v: fmt.num(g.segments) },
        { k: 'Segment bytes', v: fmt.bytes(g.segment_bytes) },
        { k: 'Memtable rows', v: fmt.num(g.memtable_rows) },
        { k: 'Memtable bytes', v: fmt.bytes(g.memtable_bytes) },
        { k: 'Compactions', v: fmt.num(g.compactions_total) },
        { k: 'Compaction write limit', v: g.merge_write_rate_bytes === 0 ? 'unlimited' : (g.merge_write_rate_bytes !== undefined ? `${fmt.bytes(g.merge_write_rate_bytes)}/s` : '–') },
        { k: 'Device write bandwidth', v: g.device_write_bandwidth_bytes ? `${fmt.bytes(g.device_write_bandwidth_bytes)}/s` : 'not measured yet' },
        { k: 'Disk free', v: fmt.bytes(g.disk_free_bytes) },
        { k: 'Open snapshots', v: fmt.num(g.snapshots_open) },
        { k: 'Memory resident', v: fmt.bytes(g.memory_resident_bytes) },
        { k: 'Scan pool workers', v: fmt.num(g.scan_pool_workers) },
      ])];
    }
    case 'table': {
      const t = n.data;
      if (t.enabled === false) return [title(n), placeholder('This table is disabled on the server.')];
      const r = await runStat(n.server, `SELECT count(*) AS rows, min(event_time) AS oldest, max(event_time) AS newest FROM ${t.name}`);
      const row = (r.rows || [])[0] || {};
      return [title(n), table([{ key: 'k', label: 'Statistic' }, { key: 'v', label: 'Value', num: true }], [
        { k: 'Rows', v: fmt.num(row.rows) },
        { k: 'Oldest event', v: row.oldest ? fmt.time(row.oldest) : '–' },
        { k: 'Newest event', v: row.newest ? fmt.time(row.newest) : '–' },
        { k: 'Segments scanned to answer', v: r.stats ? `${fmt.num(r.stats.segments_scanned)} of ${fmt.num(r.stats.segments_total)}` : '–' },
        { k: 'Answered in', v: r.stats ? fmt.ms(r.stats.elapsed_ms) : '–' },
      ])];
    }
    case 'column': {
      const c = n.data.name;
      if (n.data.type === 'map') return [title(n), placeholder('Maps have no column statistics; see the attribute keys.')];
      const r = await runStat(n.server, `SELECT count(*) AS rows, count(${c}) AS present, approx_count_distinct(${c}) AS distinct_values FROM ${n.table}`);
      const row = (r.rows || [])[0] || {};
      return [title(n), table([{ key: 'k', label: 'Statistic' }, { key: 'v', label: 'Value', num: true }], [
        { k: 'Rows', v: fmt.num(row.rows) },
        { k: 'Rows with a value', v: fmt.num(row.present) },
        { k: 'Missing or null', v: row.rows !== undefined ? fmt.num(row.rows - row.present) : '–' },
        { k: 'Distinct values (approx.)', v: fmt.num(row.distinct_values) },
      ])];
    }
    case 'attribute':
      return [title(n), table([{ key: 'k', label: 'Statistic' }, { key: 'v', label: 'Value', num: true }], [
        { k: 'Rows with the key', v: fmt.num(n.data.rows) },
      ])];
    case 'backups': {
      const list = (n.data && n.data.backups) || [];
      return [title(n), table([{ key: 'k', label: 'Statistic' }, { key: 'v', label: 'Value', num: true }], [
        { k: 'Backups', v: fmt.num(list.length) },
        { k: 'Total size', v: fmt.bytes(list.reduce((s, b) => s + (b.bytes || 0), 0)) },
      ])];
    }
    default:
      return placeholder('No statistics for this object.');
  }
}

// -----------------------------------------------------------------------------
// Dependencies

export function renderDeps(n, which) {
  const cols = [{ key: 'type', label: 'Type' }, { key: 'name', label: 'Name' }, { key: 'restriction', label: 'Restriction' }];
  let rows = [];
  if (n && n.kind === 'table' && which === 'dependencies') rows = [{ type: 'database', name: 'default', restriction: 'auto' }];
  if (n && (n.kind === 'column' || n.kind === 'attribute') && which === 'dependencies') rows = [{ type: 'table', name: n.table, restriction: 'auto' }];
  if (n && n.kind === 'database' && which === 'dependents') rows = [{ type: 'table', name: 'logs', restriction: 'auto' }, { type: 'table', name: 'system.query_log', restriction: 'auto' }];
  if (n && n.kind === 'table' && which === 'dependents') rows = (n.data.columns || []).map(c => ({ type: 'column', name: c.name, restriction: 'auto' }));
  return [n ? title(n) : null, table(cols, rows, { emptyText: n ? `No ${which} for this object.` : `Select an object to see its ${which}.` })];
}

export { placeholder, sqlString, loading, empty, replace, studio };
