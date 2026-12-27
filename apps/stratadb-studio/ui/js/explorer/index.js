// Object Explorer: the panel, its toolbar and the Object menu.

import { hasEvents, whyClosed } from '../schema.js';
import { commands } from '../shell/commands.js';
import { on } from '../shell/events.js';
import { servers } from '../shell/servers.js';
import { workspace } from '../shell/workspace.js';
import { createTree } from '../tree.js';
import { viewData, openSelect, countRows, refresh, sayIfFailed, disconnect } from './actions.js';
import { openDataFilter } from './filter.js';
import { isCollection } from './model.js';
import { openSearch } from './search.js';

const SEARCHABLE = ['server', 'databases', 'database', 'tables', 'table', 'columns', 'column', 'attributes', 'attribute', 'roles', 'role', 'backups', 'backup'];
const SCRIPTABLE = ['table', 'column', 'attribute'];

let tree = null;

const connected = () => servers.list().map(c => c.name).filter(servers.isConnected);

function needs(kinds, text) {
  return ctx => Boolean(ctx.node && kinds.includes(ctx.node.kind)) || text;
}

function readable(ctx) {
  if (!ctx.node || ctx.node.kind !== 'table') return 'Select a table in the Object Explorer first.';
  return ctx.node.data.enabled !== false || whyClosed(ctx.node.data);
}

/** Connect or Disconnect: the Object menu always shows both. */
function serverIs(on, text) {
  return ctx => {
    if (!ctx.node || ctx.node.kind !== 'server') return 'Select a server first.';
    return servers.isConnected(ctx.node.server) === on || text;
  };
}

function registerObjectCommands() {
  commands.register(
    { id: 'table.count', label: 'Count Rows', icon: 'statistics', menu: { in: 'object', kinds: ['table'], group: 10, order: 20 }, enabled: readable, run: ctx => countRows(ctx.node) },
    {
      id: 'object.refresh', label: ctx => (ctx.node && isCollection(ctx.node) && ctx.node.kind !== 'servers' ? 'Refresh' : 'Refresh...'), icon: 'refresh', shortcut: 'F5', scope: 'explorer',
      menu: { in: 'object', group: 10, order: 30 }, run: ctx => refresh(ctx.node),
    },
    {
      id: 'server.connect', label: 'Connect Server', icon: 'connect', menu: { in: 'object', kinds: ['server'], group: 10, order: 40 },
      enabled: serverIs(false, 'This server is already connected.'), run: ctx => sayIfFailed(ctx.node.server, tree.expandServer(ctx.node.server)),
    },
    {
      id: 'server.disconnect', label: 'Disconnect from server', icon: 'disconnect', menu: { in: 'object', kinds: ['server'], group: 10, order: 50 },
      enabled: serverIs(true, 'This server is not connected.'), run: ctx => disconnect([ctx.node.server]),
    },
    {
      id: 'server.disconnectAll', label: 'Disconnect from all servers', icon: 'disconnect', menu: { in: 'object', kinds: ['servers'], group: 10, order: 50 },
      enabled: () => connected().length > 0 || 'No server is connected.', run: () => disconnect(connected()),
    },
    {
      id: 'object.script.select', label: 'SELECT Script', menu: { in: 'object', kinds: SCRIPTABLE, group: 10, order: 60, sub: 'Scripts' },
      enabled: needs(SCRIPTABLE, 'Select a table or a column first.'), run: ctx => openSelect(ctx.node),
    },
    {
      id: 'object.search', label: 'Search Objects...', icon: 'search', shortcut: 'Alt+Shift+S', toolbar: { in: 'explorer', order: 40 },
      menu: [{ in: 'tools', group: 20, order: 60 }, { in: 'context', kinds: SEARCHABLE }],
      enabled: ctx => Boolean(ctx.server && servers.isConnected(ctx.server)) || 'Select a connected server first.',
      run: ctx => openSearch(ctx.server, { reveal: tree.reveal }),
    },
    { id: 'explorer.filter', label: 'Filter Objects', icon: 'filter', toolbar: { in: 'explorer', order: 5 }, run: () => tree.toggleFilterPanel() },
    { id: 'explorer.focus', label: 'Object Explorer', shortcut: 'Alt+Shift+B', run: () => { workspace.show('default'); tree.focus(); } },
  );
}

function registerViewData() {
  const view = (which, label, order, more) => ({
    id: `table.view.${which}`, label, icon: 'view-data', menu: { in: 'object', kinds: ['table'], group: 10, order, sub: 'View/Edit Data' },
    enabled: readable, run: ctx => viewData(ctx.node, which), ...more,
  });
  commands.register(
    view('all', 'All Rows', 70, { shortcut: 'Alt+Shift+V', scope: 'explorer', toolbar: { in: 'explorer', order: 20 } }),
    view('first', 'First 100 Rows', 71),
    view('last', 'Last 100 Rows', 72, { enabled: ctx => { const ok = readable(ctx); return ok !== true || hasEvents(ctx.node.data) || 'The rows of this table have no order in time.'; } }),
    view('filtered', 'Filtered Rows...', 73, { icon: 'view-filtered', toolbar: { in: 'explorer', order: 30 }, run: ctx => openDataFilter(ctx.node) }),
  );
}

export function register() {
  workspace.registerPanel({ id: 'explorer', title: 'Object Explorer', group: 'side', closable: false, order: 0, create: () => { tree = createTree(); return tree; } });
  registerObjectCommands();
  registerViewData();
  on('registered', ({ name }) => { tree.expandServer(name); tree.select(`srv:${name}`); });
}

/** After the servers are known: back to the last object, or open an only server. */
export function started() {
  const list = servers.list();
  if (tree.restore() || list.length !== 1) return;
  tree.expandServer(list[0].name);
  tree.select(`srv:${list[0].name}`, { focus: false });
}
