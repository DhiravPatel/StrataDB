// The Properties panel: a table of its members for a collection, grouped
// properties for a single object. Edit opens the dialog of what can change:
// a server's registration and the retention policy.

import { server as api, studio } from '../api.js';
import { hasEvents, TABLES } from '../schema.js';
import { fmt, plural } from '../util.js';
import { confirmDialog } from '../ui/dialog.js';
import { textInput } from '../ui/field.js';
import { errorBox } from '../ui/state.js';
import { toast } from '../ui/toast.js';
import { commands } from '../shell/commands.js';
import { prefs } from '../shell/prefs.js';
import { servers } from '../shell/servers.js';
import { allows, allowsBackup } from '../dialogs/servers.js';
import { dropButtons, gridPage, nothing, objectPage, SELECT_FIRST } from './form.js';
import { keyExpression } from './sql.js';

const DAY_MS = 86400000;
const COUNT_TIMEOUT_MS = 5000;
const PERMISSIONS = ['ingest', 'query', 'schema.read', 'schema.write', 'index.manage', 'retention.manage', 'backup.create', 'backup.restore', 'user.manage', 'cluster.read', 'cluster.admin', 'security.audit'];

prefs.define([{
  key: 'properties.countRows', default: true, type: 'switch', section: 'Browser', category: 'Properties',
  label: 'Count rows?', help: 'Counts the rows of the selected table for the Properties tab, with a limit of 5 seconds.',
}]);

const ABOUT = {
  server: 'A StrataDB server, reached with the address and the API token of its registration. The token decides which tenant you see and what you may do. StrataStudio keeps the token and never shows it.',
  database: 'Each tenant has one database, named default. It cannot be created, renamed or dropped.',
  table: 'StrataDB has a fixed set of tables: logs, with the events of the tenant, system.query_log, with one row for each query that the tenant ran, and other system tables about the server. The first two have the same columns; everything else about an event is in the maps attributes and resource_attributes.',
  systemTable: 'The server makes the rows of this table for each query, from what it knows at that moment. They cannot be written, are not stored and are not in a backup.',
  column: "The columns of a table are fixed and cannot be changed. In a table of events a value may be missing: use IS MISSING to find those rows.",
  attribute: 'An attribute key appears here once an event with it was written to disk. The number of rows is that of the segments that hold the key, so it can be higher than the number of events with it.',
  role: 'The API token that this server is registered with. Tokens are created and revoked on the server: strata-server token create, strata-server token revoke.',
  retention: 'The policy of the tenant. The server deletes events older than the maximum age in the background, about once a minute. While the hold is on, it deletes nothing.',
  backup: 'A backup in the directory that strata-server was started with (--backup-dir). Restore it with the server stopped: strata backup restore DIR --data-dir NEW',
  querylog: 'StrataDB records every query of the tenant in system.query_log, with its timings and its text; literals are replaced by ?. New entries appear after a few seconds.',
};

const login = n => { const { who } = servers.data(n.server); return who && who.ok ? who.v : null; };
const owner = n => (login(n) || {}).tenant || null;
const expiry = who => (who.expires_ms ? fmt.time(who.expires_ms) : 'never');
const isSystem = name => name.startsWith('system.');
const tableDoc = name => (TABLES.find(t => t.name === name) || {}).doc || '';
const keyCount = t => `${fmt.num((t.attribute_keys || []).length)}${t.attribute_keys_truncated ? '+' : ''}`;

/** The tenant's retention policy in words; r is a settled result. */
function retentionText(r) {
  if (!r) return null;
  if (!r.ok) return r.e.status === 403 ? 'needs retention.manage' : `unavailable (${r.e.message})`;
  const p = r.v.policy;
  return p ? `${fmt.num(p.max_age_ms / DAY_MS, 1)} days${p.hold ? ' (on hold)' : ''}` : 'none set (the server default applies)';
}

/** A read-only value that is filled in when `promise` answers. */
function later(label, waiting, promise) {
  const input = textInput({ label, value: waiting, readonly: true });
  promise.then(text => { input.value = text; }, e => { input.value = `Not counted (${e.message})`; });
  return input;
}

function countedRows(n) {
  if (n.data.enabled === false) return null;
  if (!prefs.get('properties.countRows')) return 'Not counted';
  const counted = api(n.server).query({ query: `SELECT count(*) AS n FROM ${n.table}`, timeout_ms: COUNT_TIMEOUT_MS, workload_class: 'normal' });
  return later('Rows (counted)', 'Counting…', counted.then(r => fmt.num(r.rows[0].n)));
}

// ---------------------------------------------------------------------------
// Single objects

function serverPage(n) {
  const c = n.data;
  const s = servers.status(n.server) || {};
  const v = s.version || {};
  const formats = v.formats || {};
  const who = login(n);
  const url = new URL(c.url);
  return objectPage({
    node: n, about: ABOUT.server, edit: () => commands.run('server.edit', { server: n.server }),
    groups: [
      ['General', [['Name', c.name], ['Server type', 'StrataDB'], ['Version', v.server || null], ['Connected?', servers.isConnected(n.server)], ['Ready?', Boolean(s.ready)], ['State', s.reachable === false ? 'unreachable' : s.state || null]]],
      ['Connection', [['Host name/address', url.hostname], ['Port', url.port || (url.protocol === 'https:' ? '443' : '80')], ['Tenant', who ? who.tenant : null], ['Token', c.token_set ? 'saved (never shown)' : 'missing'], ['Response time', s.elapsed_ms !== undefined ? fmt.ms(s.elapsed_ms) : undefined]]],
      ['TLS', [['Use TLS?', url.protocol === 'https:'], ['Verify certificate?', c.tls_verify], ['Root certificate', c.ca_file || null]]],
      ['Formats', [['API', v.api || null], ['WAL', formats.wal], ['Segment', formats.segment], ['Manifest', formats.manifest], ['Event encoding', formats.event_encoding]]],
    ],
  });
}

function tablePage(n) {
  const t = n.data;
  const keys = t.attribute_keys || [];
  const events = hasEvents(t);
  const inScope = attributes => fmt.num(keys.filter(k => (k.scope === 'attributes') === attributes).length);
  return objectPage({
    node: n, about: events ? ABOUT.table : ABOUT.systemTable, edit: 'StrataDB tables have a fixed shape; there is nothing to edit.',
    groups: [
      ['General', [['Name', t.name], ['Owner', owner(n)], ['Database', 'default'], ['Comment', t.description || tableDoc(t.name)]]],
      ['Definition', [['Columns', fmt.num((t.columns || []).length)], ...(events ? [['Attribute keys', `${inScope(true)}${t.attribute_keys_truncated ? ' (truncated at 500)' : ''}`], ['Resource attribute keys', inScope(false)], ['Ordering key', 'event_time']] : []), ['System table?', isSystem(t.name)], ['Permission', t.requires], ['Enabled?', t.enabled !== false]]],
      ['Storage', [['Rows (counted)', countedRows(n)], ['Retention', isSystem(t.name) ? undefined : retentionText(servers.data(n.server).retention)]]],
    ],
  });
}

function columnPage(n) {
  const { schema } = servers.data(n.server);
  const t = ((schema && schema.ok && schema.v.tables) || []).find(x => x.name === n.table);
  const position = t ? t.columns.findIndex(c => c.name === n.data.name) + 1 : 0;
  return objectPage({
    node: n, about: ABOUT.column, edit: 'The columns of StrataDB tables are fixed.',
    groups: [
      ['General', [['Name', n.data.name], ['Table', n.table], ['Comment', n.data.doc || null]]],
      ['Definition', [['Data type', n.data.type], ['Position', position || undefined]]],
    ],
  });
}

function rolePage(who, n) {
  return objectPage({
    node: n, about: ABOUT.role, edit: 'Tokens are changed on the server, with strata-server token.',
    groups: [
      ['General', [['Name', who.tenant], ['Token id', who.token_id]]],
      ['Definition', [['Tenant', who.tenant], ['Expires', expiry(who)]]],
      ['Privileges', [...PERMISSIONS, ...who.permissions.filter(p => !PERMISSIONS.includes(p))].map(p => [p, who.permissions.includes(p)])],
    ],
  });
}

function retentionPage(n) {
  const r = n.data;
  if (!r) return nothing('The retention policy is not loaded yet.');
  if (!r.ok && r.e.status !== 403) return errorBox(r.e);
  const policy = r.ok ? r.v.policy : null;
  return objectPage({
    node: n, about: ABOUT.retention, edit: r.ok ? () => commands.run('server.retention', { server: n.server }) : 'The token lacks retention.manage.',
    groups: [['General', [
      ['Tenant', r.ok ? r.v.tenant : owner(n)], ['Policy', retentionText(r)],
      ['Maximum age (days)', policy ? fmt.num(policy.max_age_ms / DAY_MS, 2) : undefined], ['Hold?', policy ? Boolean(policy.hold) : undefined],
    ]]],
  });
}

function backupPage(n) {
  const b = n.data;
  return objectPage({
    node: n, about: ABOUT.backup, edit: 'A backup cannot be changed.',
    groups: [
      ['General', [['Name', b.name], ['Created', fmt.time(b.created_unix_ms)]]],
      ['Contents', [['Rows', fmt.num(b.rows)], ['Segments', fmt.num(b.segments)], ['Size', fmt.bytes(b.bytes)]]],
    ],
  });
}

function queryLogPage(n) {
  const { schema } = servers.data(n.server);
  const t = ((schema && schema.ok && schema.v.tables) || []).find(x => x.name === 'system.query_log');
  const on = Boolean(t && t.enabled !== false);
  return objectPage({
    node: n, about: ABOUT.querylog, edit: 'The query log is configured on the server.',
    extra: [[{ icon: 'log', label: 'Open the Query Log', enabled: on || 'The query log is disabled on this server.', onClick: () => commands.run('querylog.open', { server: n.server }) }]],
    groups: [['General', [['Name', 'system.query_log'], ['Owner', owner(n)], ['Enabled?', on], ['Rows (counted)', on ? countedRows({ ...n, table: 'system.query_log', data: t }) : undefined], ['Attribute keys', on ? keyCount(t) : undefined], ['Comment', tableDoc('system.query_log')]]]],
  });
}

const OBJECTS = {
  server: serverPage,
  database: n => objectPage({
    node: n, about: ABOUT.database, edit: 'The database is fixed; there is nothing to edit.',
    groups: [['General', [['Database', 'default'], ['Owner', owner(n)], ['Comment', 'The events of this tenant']]]],
  }),
  table: tablePage,
  column: columnPage,
  attribute: n => objectPage({
    node: n, about: ABOUT.attribute, edit: 'Attribute keys come from the events; they cannot be changed.',
    groups: [['General', [['Key', n.data.key], ['Table', n.table], ['Scope', n.data.scope]]], ['Definition', [['Expression', keyExpression(n.data)], ['Rows in segments with the key', fmt.num(n.data.rows)]]]],
  }),
  role: n => rolePage(n.data, n),
  retention: retentionPage,
  backup: backupPage,
  querylog: queryLogPage,
};

// ---------------------------------------------------------------------------
// Collections

async function removeServers(list) {
  const names = list.map(c => c.name);
  const ok = await confirmDialog({
    title: 'Remove multiple servers', danger: true, message: 'Are you sure you want to remove the selected servers? Their saved tokens are deleted too. The servers and their data are not touched.', details: names.join('\n'),
  });
  if (!ok) return;
  for (const name of names) {
    try { await studio.removeConnection(name); } catch (e) { toast(`Remove ${name}: ${e.message}`, 'bad'); }
  }
  await servers.reload();
}

function serversPage() {
  let chosen = [];
  const page = gridPage({
    label: 'Servers', emptyText: 'No servers are registered.', rowKey: c => c.name, rows: servers.list(),
    groups: [
      [{ icon: 'trash', label: 'Remove Server', enabled: () => chosen.length > 0 || 'Select servers first.', onClick: () => removeServers(chosen) }],
      [{ icon: 'add', label: 'Register Server...', onClick: () => commands.run('server.register') }],
    ],
    select: { onChange(rows) { chosen = rows; page.bar.update(); } },
    columns: [
      { key: 'name', label: 'Name' }, { key: 'url', label: 'Address', width: 220 },
      { key: 'state', label: 'Connected?', sortValue: c => String(servers.isConnected(c.name)), render: c => (servers.isConnected(c.name) ? 'Yes' : 'No') },
      { key: 'version', label: 'Version', sortValue: c => ((servers.status(c.name) || {}).version || {}).server || '', render: c => ((servers.status(c.name) || {}).version || {}).server || '' },
      { key: 'tls_verify', label: 'Verify certificate?', render: c => (c.tls_verify ? 'Yes' : 'No') }, { key: 'token_set', label: 'Token', render: c => (c.token_set ? 'saved' : 'missing') },
    ],
  });
  return page;
}

function backupsPage(n) {
  const v = n.data;
  return gridPage({
    label: 'Backups', rows: v.backups || [], sort: { key: 'created_unix_ms', dir: 'desc' },
    emptyText: v.enabled ? 'No backups. Use Backup Server... to create one.' : 'Backups are not configured on this server: start strata-server with --backup-dir to enable them.',
    note: v.truncated ? 'Only the newest 200 backups are listed.' : null,
    groups: [dropButtons('StrataDB has no command to delete a backup; remove its directory on the server.'), [{ icon: 'backup', label: 'Backup Server...', enabled: allowsBackup(n.server), onClick: () => commands.run('server.backup', { server: n.server }) }]],
    columns: [
      { key: 'name', label: 'Name', width: 200 }, { key: 'created_unix_ms', label: 'Created', render: b => fmt.time(b.created_unix_ms) },
      { key: 'rows', label: 'Rows', render: b => fmt.num(b.rows) }, { key: 'segments', label: 'Segments', render: b => fmt.num(b.segments) }, { key: 'bytes', label: 'Size', render: b => fmt.bytes(b.bytes) },
    ],
  });
}

const COLLECTIONS = {
  servers: serversPage,
  databases: n => gridPage({
    label: 'Databases', groups: [dropButtons('The database cannot be dropped.')], rows: [{ name: 'default', owner: owner(n) || '', comment: 'The events of this tenant' }],
    columns: [{ key: 'name', label: 'Database' }, { key: 'owner', label: 'Owner' }, { key: 'comment', label: 'Comment', width: 300 }],
  }),
  tables: n => gridPage({
    label: 'Tables', groups: [dropButtons('The tables of StrataDB are fixed; they cannot be dropped.')], rows: (n.data || []).map(t => ({ ...t, owner: owner(n) || '', count: (t.columns || []).length, keys: (t.attribute_keys || []).length, comment: t.description || tableDoc(t.name) })),
    columns: [
      { key: 'name', label: 'Name' }, { key: 'owner', label: 'Owner' }, { key: 'enabled', label: 'Enabled?', render: t => (t.enabled === false ? 'No' : 'Yes') },
      { key: 'count', label: 'Columns' }, { key: 'keys', label: 'Attribute keys', render: keyCount }, { key: 'comment', label: 'Comment', width: 240 },
    ],
  }),
  columns: n => gridPage({
    label: 'Columns', groups: [dropButtons('The columns of StrataDB tables are fixed.')], rows: n.data,
    columns: [{ key: 'name', label: 'Name' }, { key: 'type', label: 'Data type' }, { key: 'doc', label: 'Comment', width: 400 }],
  }),
  attributes: n => gridPage({
    label: 'Attribute keys', groups: [dropButtons('Attribute keys come from the events; they cannot be dropped.')], rows: n.data.keys, emptyText: 'No keys seen in this table yet.',
    note: n.data.keys.length ? `${plural(n.data.keys.length, 'key')}, with the rows of the segments that hold them` : null,
    columns: [{ key: 'key', label: 'Key', width: 200 }, { key: 'expression', label: 'Expression', width: 260, sortValue: keyExpression, render: keyExpression }, { key: 'rows', label: 'Rows in segments with the key', width: 200, render: k => fmt.num(k.rows) }],
  }),
  roles: n => gridPage({
    label: 'Login Roles', groups: [dropButtons('Tokens are revoked on the server, with strata-server token revoke.')], rows: login(n) ? [login(n)] : [], emptyText: 'Login information is unavailable.',
    columns: [{ key: 'tenant', label: 'Name' }, { key: 'token_id', label: 'Token id' }, { key: 'expires_ms', label: 'Expires', render: expiry }, { key: 'permissions', label: 'Privileges', width: 400, render: w => w.permissions.join(', ') }],
  }),
  backups: backupsPage,
};

const SENTENCES = {
  admin: 'Administration has no properties. Double-click it for maintenance. Backups and Retention are objects of their own.',
};

function lacksFor(n) {
  const why = allows(n.server, n.kind === 'backups' ? 'backup.create' : 'query');
  return why === true ? null : nothing(why);
}

export async function renderProperties(n) {
  if (!n) return nothing(SELECT_FIRST);
  if (n.error) return (n.error.status === 403 && lacksFor(n)) || errorBox(n.error);
  const page = COLLECTIONS[n.kind] || OBJECTS[n.kind];
  return page ? page(n) : nothing(SENTENCES[n.kind] || 'No properties are available for the selected object.');
}

/** What the page of a server shows of its health check; a change draws it again. */
export function healthKey(name) {
  const s = servers.status(name) || {};
  return JSON.stringify([s.reachable, s.ready, s.state, s.version]);
}
