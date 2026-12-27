// The objects shown in the Object Explorer, built from the servers store.
//
//   Servers (n) › <server>
//     Databases (1) › default › Tables (n) › logs | system.query_log | …
//       Columns (14) › event_time …
//       Attribute Keys (n) › attributes['k'] …          (tables of events)
//       Resource Attribute Keys (n) › …
//     Login Roles (1) › <tenant>                        (GET /whoami)
//     Retention                                         (GET /retention)
//     Backups (n) › <backup>                            (admin backup list)
//     Query Log
//     Administration
//
// A node: { id, kind, icon, label, count?, extra?, server, path, parentId,
// table?, data?, error?, children? }. count is the "(n)" after the label of a
// collection, extra a muted note. children() builds the nodes below it; path
// is the labels from the root, for the breadcrumbs. Kinds: servers, server,
// databases, database, tables, table, columns, column, attributes, attribute,
// roles, role, retention, backups, backup, querylog, admin, placeholder.

import { fmt, sqlString } from '../util.js';
import { hasEvents } from '../schema.js';
import { prefs } from '../shell/prefs.js';
import { servers } from '../shell/servers.js';

const COLLECTIONS = ['servers', 'databases', 'tables', 'columns', 'attributes', 'roles', 'backups'];
const display = { section: 'Browser', category: 'Display', type: 'switch', default: true };

prefs.define([
  { ...display, key: 'explorer.autoExpand', label: 'Auto-expand sole children', help: 'If a node is expanded and has only a single child, the child is expanded as well.' },
  { ...display, key: 'explorer.columnTypes', label: 'Show column data type?', help: 'If turned off, the data types of the columns are not shown alongside their names.' },
  { ...display, key: 'explorer.emptyCollections', label: 'Show empty object collections?', help: 'If turned off, collections without objects are hidden from the Object Explorer.' },
  { ...display, key: 'explorer.systemObjects', label: 'Show system objects?', help: 'If turned off, the tables of the server itself (system.*) are hidden from the Object Explorer.' },
]);

/** Column docs, for servers whose schema endpoint gives only names and types. */
const COLUMN_DOCS = {
  event_time: 'Event time (ns, UTC)',
  ingest_time: 'When the server accepted the event',
  service: 'Emitting service (or missing)',
  severity: 'UNSPECIFIED TRACE DEBUG INFO WARN ERROR FATAL',
  severity_number: '0, 1, 5, 9, 13, 17, 21',
  severity_text: 'Original severity text',
  body: 'Message body: any value or missing',
  trace_id: 'Trace id (hex)',
  span_id: 'Span id (hex)',
  event_id: 'Event id',
  tenant_id: "Constant: the caller's tenant",
  schema_version: 'Event schema version',
  attributes: "attributes['key'] selects one value",
  resource_attributes: "resource_attributes['key'] selects one value",
};

export const isCollection = node => COLLECTIONS.includes(node.kind);
const isSystem = table => table.name.startsWith('system.');
const placeholder = (id, label) => ({ id, kind: 'placeholder', label });

/** A collection node; an empty one cannot be expanded. */
function collection(node, list, build) {
  return { count: list.length, ...node, children: list.length ? () => list.map(build) : undefined };
}

function keysNode(table, id, scope, label) {
  const keys = (table.attribute_keys || []).filter(k => (k.scope === 'attributes') === (scope === 'attributes'));
  const cut = table.attribute_keys_truncated;
  const node = collection({ id: `${id}/${scope}`, kind: 'attributes', icon: 'keys', table: table.name, label, count: `${keys.length}${cut && keys.length ? '+' : ''}`, data: { scope, keys } }, keys, k => ({
    id: `${id}/key:${scope}:${k.key}`, kind: 'attribute', icon: 'key', table: table.name,
    label: `${scope}[${sqlString(k.key)}]`, extra: `up to ${fmt.num(k.rows)} rows`, data: { ...k, scope },
  }));
  if (!cut || !keys.length) return node;
  return { ...node, children: () => [...node.children(), placeholder(`${node.id}/more`, 'Only the most frequent keys are listed.')] };
}

function tableChildren(id, t) {
  const cols = (t.columns || []).map(c => ({ ...c, doc: c.description || COLUMN_DOCS[c.name] }));
  const types = prefs.get('explorer.columnTypes');
  const columns = collection({ id: `${id}/cols`, kind: 'columns', icon: 'columns', table: t.name, label: 'Columns', data: cols }, cols,
    c => ({ id: `${id}/col:${c.name}`, kind: 'column', icon: 'column', table: t.name, label: c.name, extra: types ? c.type : null, data: c }));
  if (t.enabled === false || !hasEvents(t)) return [columns];
  return [columns, keysNode(t, id, 'attributes', 'Attribute Keys'), keysNode(t, id, 'resource_attributes', 'Resource Attribute Keys')];
}

function tableNode(base, t) {
  const id = `${base}/t:${t.name}`;
  return {
    id, kind: 'table', icon: isSystem(t) ? 'table-system' : 'table', table: t.name, label: t.name,
    extra: t.enabled !== false ? null : t.requires ? `needs ${t.requires}` : 'disabled', data: t, children: () => tableChildren(id, t),
  };
}

function tablesNode(base, schema) {
  const node = { id: `${base}/tables`, kind: 'tables', icon: 'tables', label: 'Tables' };
  if (schema && !schema.ok) return { ...node, error: schema.e, children: () => [placeholder(`${node.id}/err`, `Unavailable: ${schema.e.message}`)] };
  const all = (schema && schema.v.tables) || [];
  const tables = prefs.get('explorer.systemObjects') ? all : all.filter(t => !isSystem(t));
  return collection({ ...node, data: tables }, tables, t => tableNode(base, t));
}

function backupsNode(base, backups) {
  const node = { id: `${base}/backups`, kind: 'backups', icon: 'backups', label: 'Backups' };
  if (!backups || !backups.ok) return { ...node, error: backups && backups.e };
  return collection({ ...node, data: backups.v }, backups.v.backups || [], b => ({ id: `${base}/backup:${b.name}`, kind: 'backup', icon: 'backup', label: b.name, data: b }));
}

function serverChildren(name) {
  const base = `srv:${name}`;
  const state = servers.state(name);
  const { who, schema, backups, retention } = servers.data(name);
  if (!who) return [placeholder(`${base}/loading`, state === 'connecting' ? 'Connecting…' : 'Not connected')];
  if (state === 'failed') return [placeholder(`${base}/failed`, `Connection failed: ${servers.error(name).message}`)];
  const db = { id: `${base}/db`, kind: 'database', icon: 'database', label: 'default', children: () => [tablesNode(`${base}/db`, schema)] };
  const role = who.ok ? { id: `${base}/role`, kind: 'role', icon: 'role', label: who.v.tenant, extra: `token ${who.v.token_id}`, data: who.v } : null;
  return [
    collection({ id: `${base}/dbs`, kind: 'databases', icon: 'databases', label: 'Databases' }, [db], x => x),
    role && collection({ id: `${base}/roles`, kind: 'roles', icon: 'roles', label: 'Login Roles' }, [role], x => x),
    { id: `${base}/retention`, kind: 'retention', icon: 'retention', label: 'Retention', data: retention },
    backupsNode(base, backups),
    { id: `${base}/qlog`, kind: 'querylog', icon: 'log', label: 'Query Log' },
    { id: `${base}/admin`, kind: 'admin', icon: 'settings', label: 'Administration' },
  ].filter(Boolean);
}

function serverNode(c) {
  const on = servers.isConnected(c.name) || servers.state(c.name) === 'connecting';
  return { id: `srv:${c.name}`, kind: 'server', icon: on ? 'server' : 'server-off', server: c.name, label: c.name, data: c, children: () => serverChildren(c.name) };
}

export function rootNode() {
  const list = servers.list();
  return {
    id: 'servers', kind: 'servers', icon: 'servers', label: 'Servers', count: list.length, path: ['Servers'], data: list,
    children: () => (list.length ? list.map(serverNode) : [placeholder('servers/none', 'Use Object > Register > Server...')]),
  };
}

/** The children of a node, with what they inherit from it. */
export function childrenOf(node) {
  const hideEmpty = !prefs.get('explorer.emptyCollections');
  return (node.children ? node.children() : [])
    .filter(c => !(hideEmpty && isCollection(c) && !c.children && !c.error))
    .map(c => ({ ...c, parentId: node.id, server: c.server || node.server, path: [...node.path, c.label] }));
}

/** A node and everything below it, top to bottom, each with the ids above it. */
export function* walk(node, above = []) {
  yield { node, above };
  for (const c of childrenOf(node)) yield* walk(c, [...above, node.id]);
}

export const serverRoot = name => childrenOf(rootNode()).find(n => n.server === name) || null;
