// Dialogs and Preferences: registering, editing, testing and removing
// servers, backup, maintenance, retention and export, the Preferences tab,
// and the Help menu.

import { commands } from '../shell/commands.js';
import { servers } from '../shell/servers.js';
import { prefs } from '../shell/prefs.js';
import { workspace } from '../shell/workspace.js';
import { connectionDialog, createServersPanel, newConnectionDialog, testServer, removeServer } from '../connections.js';
import { applyLayout, createPreferences } from '../preferences.js';
import { allows, allowsBackup, backupDialog, maintenanceDialog, retentionDialog } from './servers.js';
import { exportDialog } from './export.js';
import { openHelp } from './help.js';
import { openQuickSearch } from './quicksearch.js';
import { showShortcuts } from './shortcuts.js';
import { showAbout } from './about.js';

/** args: { section, category }. */
function openPreferences(ctx, { section, category }) {
  const view = workspace.open({ id: 'preferences', title: 'Preferences', kind: 'preferences', create: createPreferences });
  if (view && section) view.open(section, category);
  return view;
}

const serverNode = (ctx, args) => Boolean(args.server) || (ctx.node && ctx.node.kind === 'server') || 'Select a server in the Object Explorer first.';
const nameOf = (ctx, args) => args.server || ctx.node.server;

function registerServerCommands() {
  commands.register(
    {
      id: 'server.register', label: 'Server...', icon: 'server', shortcut: 'Alt+Shift+N', scope: 'explorer',
      menu: { in: 'object', kinds: ['servers', 'server'], group: 5, sub: 'Register' }, run: () => connectionDialog(null),
    },
    {
      id: 'server.edit', label: 'Properties...', icon: 'edit', shortcut: 'Alt+Shift+E', scope: 'explorer',
      menu: { in: 'object', kinds: ['server'], group: 10, order: 95 }, enabled: serverNode, run: (ctx, args) => connectionDialog(nameOf(ctx, args)),
    },
    {
      id: 'server.test', label: 'Test Connection', icon: 'connect', menu: { in: 'object', kinds: ['server'], group: 10, order: 85 },
      enabled: serverNode, run: (ctx, args) => testServer(nameOf(ctx, args)),
    },
    {
      id: 'server.remove', label: 'Remove Server', icon: 'trash', shortcut: 'Alt+Shift+D', scope: 'explorer',
      menu: { in: 'object', kinds: ['server'], group: 10, order: 80 }, enabled: serverNode, run: (ctx, args) => removeServer(nameOf(ctx, args)),
    },
    {
      id: 'servers.manage', label: 'Manage Servers', icon: 'servers', menu: [{ in: 'tools', group: 20, order: 40 }, { in: 'context', kinds: ['servers'] }],
      run: () => workspace.open({ id: 'servers', title: 'Servers', icon: 'servers', kind: 'servers', create: createServersPanel }),
    },
    {
      // args: { server }, the one in use. Resolves with the name of the chosen one, or null.
      id: 'server.newConnection', label: 'New Connection...', icon: 'add', enabled: () => servers.list().length > 0 || 'Register a server first.',
      run: (ctx, args) => newConnectionDialog(args.server || ctx.server),
    },
  );
}

/** Work on the server of the selected object, or on args.server. */
function registerWork() {
  const server = (ctx, args) => args.server || ctx.server;
  const work = (id, label, icon, order, kinds, permission, dialog) => ({
    id, label, icon, menu: [{ in: 'tools', group: 20, order }, { in: 'context', kinds }],
    enabled: (ctx, args) => permission(server(ctx, args)), run: (ctx, args) => dialog(server(ctx, args)),
  });
  const tableOf = (ctx, args) => args.table || (ctx.node && ctx.node.table);
  commands.register(
    work('server.backup', 'Backup Server...', 'backup', 10, ['server', 'database', 'backups', 'backup'], allowsBackup, backupDialog),
    {
      // args: { server, table }
      id: 'table.export', label: 'Export Data...', icon: 'download', menu: [{ in: 'tools', group: 20, order: 20 }, { in: 'context', kinds: ['table'] }],
      enabled: (ctx, args) => (tableOf(ctx, args) ? allows(server(ctx, args), 'query') : 'Select a table in the Object Explorer first.'),
      run: (ctx, args) => exportDialog(server(ctx, args), tableOf(ctx, args)),
    },
    work('server.maintenance', 'Maintenance...', 'maintenance', 30, ['server', 'database', 'tables', 'table'], name => allows(name, 'cluster.admin'), maintenanceDialog),
    work('server.retention', 'Retention...', 'retention', 50, ['server', 'database', 'retention'], name => allows(name, 'retention.manage'), retentionDialog),
    {
      // The dialog that belongs to the object: a double-click in the Object Explorer runs this.
      id: 'admin.open', label: 'Administration', icon: 'maintenance', enabled: (ctx, args) => Boolean(server(ctx, args)) || 'Select a server in the Object Explorer first.',
      run: (ctx, args) => {
        const id = { retention: 'server.retention', backups: 'server.backup', backup: 'server.backup' }[ctx.node && ctx.node.kind] || 'server.maintenance';
        return commands.run(id, { server: server(ctx, args) });
      },
    },
  );
}

function registerHelp(session) {
  commands.register(
    { id: 'preferences.open', label: 'Preferences', icon: 'settings', menu: { in: 'file', group: 10, order: 10 }, run: openPreferences },
    { id: 'help.search', label: 'Quick Search', icon: 'search', shortcut: 'Ctrl+Shift+F', menu: { in: 'help', order: 10 }, run: openQuickSearch },
    { id: 'help.topics', label: 'Help Topics', icon: 'help', menu: { in: 'help', order: 20 }, run: openHelp },
    {
      id: 'help.shortcuts', label: 'Keyboard Shortcuts', icon: 'keyboard', menu: { in: 'help', order: 30 },
      run: ctx => showShortcuts(() => openPreferences(ctx, { section: ctx.focus === 'query' ? 'Query Tool' : 'Browser', category: 'Keyboard shortcuts' })),
    },
    { id: 'help.about', label: 'About StrataStudio', icon: 'info', menu: { in: 'help', order: 40 }, run: () => showAbout(session) },
  );
}

export function register(session) {
  registerServerCommands();
  registerWork();
  registerHelp(session);
}

export function started() {
  applyLayout();
  prefs.subscribe('dialogs.layout', applyLayout);
  prefs.subscribe('ui.queryWorkspace', applyLayout);
}
