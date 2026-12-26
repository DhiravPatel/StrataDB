// The dashboard of a server or of its database: tabs of graphs and tables.
//
//   const view = createDashboard('local', 'server' | 'database');
//   view.el  view.shown()  view.hidden()  view.dispose()
//
// Every tab is made by { id, label, create(ctx) } → { el, start(), stop(),
// dispose?() }. Only the tab on screen runs; nothing polls while the panel or
// the page is hidden. ctx gives a tab what it needs:
//
//   ctx.conn, ctx.scope
//   ctx.source.metrics() …     reads of the server; asks at the same moment share one
//   ctx.poll('cpu', work)      runs work at the refresh rate "cpu" of the preferences
//   ctx.tabbed(label, defs)    a view made of tabs, for the tabs inside a tab

import { h } from './dom.js';
import { server } from './api.js';
import { settle } from './util.js';
import { createTabs } from './ui/tabs.js';
import { emptyState } from './ui/state.js';
import { prefs } from './shell/prefs.js';
import { ACTIVITY } from './dashboard/activity.js';
import { STATE } from './dashboard/state.js';
import { CONFIGURATION } from './dashboard/configuration.js';
import { LOGS } from './dashboard/logs.js';
import { SYSTEM } from './dashboard/system.js';

const SHARE_MS = 400;
const REFUSED_MS = 60000; // a token does not get a permission while the server runs

/** Settled reads of one server. Graphs with the same rate ask together and get one answer. */
function createSource(conn) {
  const srv = server(conn);
  const recent = new Map();
  const shared = (key, read) => () => {
    const last = recent.get(key);
    if (last && Date.now() < last.until) return last.answer;
    const answer = settle(read());
    const mine = { until: Date.now() + SHARE_MS, answer };
    recent.set(key, mine);
    answer.then(r => { if (!r.ok && r.e.status === 403) mine.until = Date.now() + REFUSED_MS; });
    return answer;
  };
  const admin = which => shared(which, () => srv.admin(which));
  return {
    status: shared('status', srv.status), metrics: shared('metrics', srv.metrics), families: shared('families', srv.families), queries: shared('queries', srv.queries),
    workload: admin('workload'), memory: admin('memory'), threads: admin('threads'), snapshots: admin('snapshots'), throttle: admin('throttle'),
  };
}

/** Runs `work` at once and then every `seconds()` until stop(); 0 waits for now(). */
function createPoller(seconds, work) {
  let timer = 0;
  let on = false;
  let busy = false;
  async function tick() {
    clearTimeout(timer);
    if (!on || busy) return;
    busy = true;
    try { await work(() => on); } finally { busy = false; }
    const rate = seconds();
    if (on && rate > 0) timer = setTimeout(tick, rate * 1000);
  }
  return {
    start() { on = true; tick(); },
    stop() { on = false; clearTimeout(timer); },
    now: tick,
  };
}

const poll = (id, work) => createPoller(() => (prefs.get('dashboard.autoRefresh') ? prefs.get(`dashboard.rate.${id}`) : 0), work);

/** Tabs as one view: starts and stops the tab on screen. key: the preference that remembers it. */
function tabbed(label, defs, ctx, key) {
  const views = new Map();
  let running = false;
  let current = null;
  const show = id => {
    if (running && current) views.get(current).stop();
    if (key && current) prefs.set(key, id); // not the first time: the tab may not exist here
    current = id;
    if (running) views.get(id).start();
  };
  const build = d => { const v = d.create(ctx); views.set(d.id, v); return v.el; };
  const tabs = createTabs({ label, active: key ? prefs.get(key) : defs[0].id, tabs: defs.map(d => ({ id: d.id, label: d.label, render: () => build(d) })), onSelect: show });
  tabs.el.classList.add('dash-tabs');
  return {
    el: tabs.el,
    start() { running = true; views.get(current).start(); },
    stop() { running = false; views.get(current).stop(); },
    dispose() { for (const v of views.values()) { v.stop(); if (v.dispose) v.dispose(); } },
  };
}

function tabsFor(scope) {
  return [
    prefs.get('dashboard.showActivity') && ACTIVITY, prefs.get('dashboard.showState') && STATE,
    ...(scope === 'server' ? [CONFIGURATION, LOGS, SYSTEM] : []),
  ].filter(Boolean);
}

export function createDashboard(conn, scope = 'server') {
  const defs = tabsFor(scope);
  if (!defs.length) return { el: emptyState('Activity and state are switched off in the preferences (Dashboards > Display).') };
  const ctx = { conn, scope, source: createSource(conn), poll, tabbed: (label, inner) => tabbed(label, inner, ctx) };
  const tabs = tabbed('Dashboard', defs, ctx, 'dashboard.tab');
  let visible = false;
  let running = false;

  const update = ({ restart = false } = {}) => {
    const want = visible && !document.hidden;
    if (running && (!want || restart)) { running = false; tabs.stop(); }
    if (want && !running) { running = true; tabs.start(); }
  };
  const onVisibility = () => update();
  document.addEventListener('visibilitychange', onVisibility);
  const off = prefs.subscribe('dashboard.', key => { if (key !== 'dashboard.tab') update({ restart: true }); });
  return {
    el: h('div', { class: 'dashboard' }, tabs.el),
    shown() { visible = true; update(); },
    hidden() { visible = false; update(); },
    dispose() {
      visible = false;
      update();
      tabs.dispose();
      off();
      document.removeEventListener('visibilitychange', onVisibility);
    },
  };
}
