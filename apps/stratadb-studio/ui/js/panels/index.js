// The browser panels that follow the Object Explorer, Processes and the Query
// Log, with their commands. The panels have no icons on their tabs, as in
// other tools of this kind; tool tabs have one.

import { commands } from '../shell/commands.js';
import { on } from '../shell/events.js';
import { selection } from '../shell/selection.js';
import { workspace } from '../shell/workspace.js';
import { createQueryLog } from '../querylog.js';
import { renderDependencies } from './dependencies.js';
import { followPanel } from './form.js';
import { createProcesses, watchProcess } from './processes.js';
import { healthKey, renderProperties } from './properties.js';
import { createSqlPanel } from './sql.js';
import { renderStatistics } from './statistics.js';

const NO_SERVER = 'Select a server in the Object Explorer first.';
const serverOf = (ctx, args) => args.server || ctx.server;
const needsServer = (ctx, args) => Boolean(serverOf(ctx, args)) || NO_SERVER;

/** Also draws the selected server again when its health check says something new. */
function createProperties() {
  const view = followPanel(renderProperties, { cls: 'properties-panel' });
  let visible = false;
  let seen = '';
  const off = on('status', ({ name }) => {
    const n = selection.get();
    if (!visible || !n || n.kind !== 'server' || n.server !== name || healthKey(name) === seen) return;
    seen = healthKey(name);
    view.refresh();
  });
  return {
    ...view,
    shown() { visible = true; const n = selection.get(); seen = n && n.kind === 'server' ? healthKey(n.server) : ''; view.shown(); },
    hidden() { visible = false; view.hidden(); },
    dispose() { off(); view.dispose(); },
  };
}

function openQueryLog(server) {
  return workspace.open({ id: `qlog:${server}`, title: `Query Log - ${server}`, icon: 'log', kind: 'querylog', server, create: () => createQueryLog(server) });
}

export function register() {
  workspace.registerPanel({ id: 'properties', title: 'Properties', order: 20, create: createProperties });
  workspace.registerPanel({ id: 'sql', title: 'SQL', order: 30, create: createSqlPanel });
  workspace.registerPanel({ id: 'statistics', title: 'Statistics', order: 40, create: () => followPanel(renderStatistics) });
  workspace.registerPanel({ id: 'dependencies', title: 'Dependencies', order: 50, create: () => followPanel(n => renderDependencies(n, 'dependencies')) });
  workspace.registerPanel({ id: 'dependents', title: 'Dependents', order: 60, create: () => followPanel(n => renderDependencies(n, 'dependents')) });
  workspace.registerPanel({ id: 'processes', title: 'Processes', order: 70, create: createProcesses });

  commands.register(
    {
      id: 'object.properties', label: 'Properties...', icon: 'properties', shortcut: 'Alt+Shift+E', scope: 'explorer', menu: { in: 'object', group: 10, order: 95 },
      visible: ctx => Boolean(ctx.node) && ctx.node.kind !== 'server', enabled: ctx => Boolean(ctx.node && ctx.node.kind !== 'server') || 'Select an object first.',
      run: () => workspace.activate('properties'),
    },
    {
      id: 'querylog.open', label: 'Query Log', icon: 'log', menu: [{ in: 'tools', group: 10, order: 20 }, { in: 'context', kinds: ['server', 'querylog'] }],
      enabled: needsServer, run: (ctx, args) => openQueryLog(serverOf(ctx, args)),
    },
    { id: 'querylog.refresh', label: 'Refresh', icon: 'refresh', shortcut: 'F5', scope: 'querylog', run: ctx => ctx.view.refresh() },
    // For other areas: lists work that they run themselves.
    { id: 'process.watch', label: 'Watch a process', run: (ctx, def) => watchProcess(def) },
  );
}
