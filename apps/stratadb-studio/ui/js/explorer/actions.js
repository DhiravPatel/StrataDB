// What the Object Explorer can do with the selected object, and its menu.

import { h } from '../dom.js';
import { fmt, plural } from '../util.js';
import { server } from '../api.js';
import { toast } from '../ui/toast.js';
import { confirmDialog } from '../ui/dialog.js';
import { commands } from '../shell/commands.js';
import { servers } from '../shell/servers.js';
import { workspace } from '../shell/workspace.js';
import { hasEvents } from '../schema.js';
import { selectFor } from '../panels/sql.js';
import { isCollection } from './model.js';

const COUNT_TIMEOUT_MS = 10000;

const LEAF_ACTIONS = {
  column: 'object.script.select', attribute: 'object.script.select', querylog: 'querylog.open',
  admin: 'admin.open', retention: 'admin.open', backups: 'admin.open', backup: 'admin.open',
};

/** The order of the context menu. '*' is where commands not named here go. */
const MENU_ORDER = [
  'server.register', '-', 'table.count', 'object.refresh', 'server.connect', 'server.disconnect', 'server.disconnectAll',
  'server.remove', 'server.test', 'servers.manage', 'object.script.select', 'table.view.all', 'table.view.first',
  'table.view.last', 'table.view.filtered', '*', 'querylog.open', 'admin.open', 'object.search', 'query.open',
  'server.edit', 'object.properties',
];

/** Double-click or Enter on an object without children. */
export function openLeaf(node) {
  if (LEAF_ACTIONS[node.kind]) commands.run(LEAF_ACTIONS[node.kind]);
}

/**
 * The context menu of a node: the commands placed in the menus "object" and
 * "context" that work right now.
 */
export function contextItems(node) {
  const ctx = commands.context();
  const found = commands.list().map(c => ({ c, m: [c.menu || []].flat().find(m => ['object', 'context'].includes(m.in) && (!m.kinds || m.kinds.includes(node.kind))) }))
    .filter(({ c, m }) => m && (!c.visible || c.visible(ctx)))
    .filter(({ c }) => c.id !== 'object.properties' || !isCollection(node) || node.kind === 'servers');
  const rest = found.filter(f => !MENU_ORDER.includes(f.c.id));
  const items = [];
  const subs = new Map();
  for (const id of MENU_ORDER) {
    if (id === '-') items.push({ separator: true });
    for (const { c, m } of id === '*' ? rest : found.filter(f => f.c.id === id)) {
      const item = commands.item(c.id, ctx);
      if (item.enabled !== true) continue;
      if (m.sub && !subs.has(m.sub)) { subs.set(m.sub, []); items.push({ label: m.sub, children: subs.get(m.sub) }); }
      (m.sub ? subs.get(m.sub) : items).push(item);
    }
  }
  return items;
}

/** which: 'all', 'first' or 'last' (100 rows). Opens a Query Tool and runs it. */
export function viewData(node, which) {
  const order = hasEvents(node.data) ? `ORDER BY event_time${which === 'last' ? ' DESC' : ''}` : null;
  const sql = [`SELECT *`, `FROM ${node.table}`, order, which === 'all' ? null : 'LIMIT 100'].filter(Boolean).join('\n');
  return commands.run('query.open', { server: node.server, sql, run: true, object: node.table });
}

export const openSelect = node => commands.run('query.open', { server: node.server, sql: selectFor(node) });

export async function countRows(node) {
  try {
    const r = await server(node.server).query({ query: `SELECT count(*) AS n FROM ${node.table}`, timeout_ms: COUNT_TIMEOUT_MS });
    toast(`Table rows counted: ${fmt.num(r.rows && r.rows[0] && r.rows[0].n)}`, 'ok');
  } catch (e) {
    toast(`Count failed: ${e.message}`, 'bad');
  }
}

/** Reads the objects of the node's server again, or the list of servers. */
export function refresh(node) {
  if (!node || !node.server) return servers.reload();
  return servers.isConnected(node.server) ? servers.refresh(node.server) : servers.checkHealth();
}

/** Asks first. names: one server, or all the connected ones. */
export async function disconnect(names) {
  const queries = workspace.tabs('query').filter(t => names.includes(t.server));
  const running = () => queries.filter(t => t.view && t.view.running);
  const note = running().length ? ` ${plural(running().length, 'running query is', 'running queries are')} cancelled.` : '';
  const ok = await confirmDialog({
    title: names.length === 1 ? 'Disconnect from server' : 'Disconnect from all servers', confirmText: 'Disconnect', cancelText: 'Cancel',
    message: ['Are you sure you want to disconnect from ', names.length === 1 ? ['the server ', h('strong', {}, names[0])] : 'all servers', '?', note, queries.length ? ' The Query Tool tabs stay open.' : ''],
  });
  if (!ok) return;
  for (const t of running()) t.view.cancel();
  for (const name of names) servers.disconnect(name);
}

export async function sayIfFailed(name, connecting) {
  const r = await connecting;
  if (r.state === 'failed') toast(`Could not connect to ${name}: ${r.error.message}`, 'bad');
}
