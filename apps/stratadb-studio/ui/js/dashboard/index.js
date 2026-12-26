// The Dashboard panel and its preferences.

import { h, replace } from '../dom.js';
import { on } from '../shell/events.js';
import { prefs } from '../shell/prefs.js';
import { selection } from '../shell/selection.js';
import { servers } from '../shell/servers.js';
import { workspace } from '../shell/workspace.js';
import { emptyState, errorBox, loading } from '../ui/state.js';
import { createDashboard } from '../dashboard.js';
import { createWelcome } from './welcome.js';

// Earlier versions had one refresh rate for everything, with 0 for "paused".
prefs.define([{ key: 'dashboard.refresh', default: 5, type: 'hidden' }]);
const before = Number(prefs.get('dashboard.refresh')) || 0;

const refresh = { section: 'Dashboards', category: 'Refresh rates' };
const display = { section: 'Dashboards', category: 'Display' };
const graphs = { section: 'Graphs', category: 'Display' };
const RATES = [
  ['io', 'Block I/O statistics'], ['cache', 'Cache memory usage statistics'], ['threadCpu', 'CPU usage per thread statistics'], ['cpu', 'CPU usage statistics'], ['events', 'Events in'],
  ['device', 'I/O analysis statistics'], ['latency', 'Latency statistics'], ['load', 'Load by work class statistics'], ['regions', 'Memory usage per region statistics'], ['memory', 'Memory usage statistics'],
  ['queries', 'Query throughput'], ['rows', 'Rows out'], ['sessions', 'Session statistics'], ['threads', 'Thread & snapshot count statistics'],
];

prefs.define([
  { key: 'dashboard.showActivity', default: true, type: 'switch', ...display, label: 'Show activity?', help: 'If set to True, activity will be displayed on dashboards.' },
  { key: 'dashboard.showState', default: true, type: 'switch', ...display, label: 'Show state?', help: 'If set to True, state tables will be displayed on dashboards.' },
  { key: 'dashboard.longRunningWarning', default: 2, type: 'number', min: 0, max: 100000, ...display, label: 'Long running query warning (in minutes)', help: 'Sessions whose query runs for longer are highlighted on the dashboard.' },
  { key: 'dashboard.longRunningAlert', default: 5, type: 'number', min: 0, max: 100000, ...display, label: 'Long running query alert (in minutes)', help: 'And in a stronger colour from here on.' },
  { key: 'dashboard.autoRefresh', default: before !== 0, type: 'switch', ...refresh, label: 'Refresh automatically?', help: 'If set to False, graphs and tables are read again only when you refresh them.' },
  ...RATES.map(([id, label]) => ({ key: `dashboard.rate.${id}`, default: before || 5, type: 'number', min: 1, max: 999999, ...refresh, label: `${label} refresh rate`, help: 'The number of seconds between graph samples.' })),
  { key: 'dashboard.lineWidth', default: 1, type: 'number', min: 1, max: 10, ...graphs, label: 'Chart line width', help: 'Set the width of the lines on the line chart.' },
  { key: 'dashboard.dataPoints', default: false, type: 'switch', ...graphs, label: 'Show graph data points?', help: 'If set to True, data points will be visible on graph lines.' },
  { key: 'dashboard.hover', default: true, type: 'switch', ...graphs, label: 'Show mouse hover tooltip?', help: 'If set to True, tooltip will appear on mouse hover on the graph lines giving the data point details.' },
  { key: 'dashboard.pointStyles', default: false, type: 'switch', ...graphs, label: 'Use different data point styles?', help: 'If set to True, data points will be visible in a different style on each graph lines.' },
  { key: 'dashboard.tab', default: 'activity', type: 'hidden' },
]);

const DATABASE_KINDS = new Set(['database', 'tables', 'table', 'columns', 'column', 'attributes', 'attribute']);

function notConnected(name, state) {
  if (state === 'connecting') return loading('Connecting to the server...');
  if (state === 'failed') return h('div', { class: 'dash-problem' }, errorBox(servers.error(name), { onRetry: () => servers.connect(name) }));
  return emptyState('Please connect to the selected server to view the dashboard.');
}

/** The Dashboard panel: welcome, or the dashboard of the selected server or database. */
function createDashboardPanel() {
  const el = h('div', { class: 'dashboard-panel' });
  let view = null;
  let visible = false;
  let shows = null; // what is on screen: 'welcome', 'server|database <server>', or the state of one that is not connected

  function show(want, make) {
    if (want === shows) return;
    shows = want;
    if (view && view.dispose) view.dispose();
    view = make();
    replace(el, view.el);
    if (visible && view.shown) view.shown();
  }

  function update() {
    const node = selection.get();
    const name = node && node.server;
    if (!name) { show('welcome', createWelcome); return; }
    if (servers.isConnected(name)) {
      const scope = DATABASE_KINDS.has(node.kind) ? 'database' : 'server';
      show(`${scope} ${name}`, () => createDashboard(name, scope));
    } else {
      const state = servers.state(name);
      show(`${state} ${name}`, () => ({ el: notConnected(name, state) }));
    }
  }
  const again = () => { shows = null; update(); };
  const offs = [on('selection', update), on('server', update), prefs.subscribe('dashboard.showActivity', again), prefs.subscribe('dashboard.showState', again)];
  update();
  return {
    el,
    shown() { visible = true; if (view.shown) view.shown(); },
    hidden() { visible = false; if (view.hidden) view.hidden(); },
    dispose() { for (const off of offs) off(); if (view.dispose) view.dispose(); },
  };
}

export function register() {
  workspace.registerPanel({ id: 'dashboard', title: 'Dashboard', order: 10, create: createDashboardPanel });
}
