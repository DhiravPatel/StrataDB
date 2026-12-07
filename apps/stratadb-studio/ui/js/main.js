// StrataStudio bootstrap and workbench, laid out like desktop database
// administration tools: a menu bar (File, Object, Tools, Help), the Object
// Explorer on the left, and on the right the browser tabs that follow the
// selection (Dashboard, Properties, SQL, Statistics, Dependencies,
// Dependents) next to closable tool tabs (Query Tool, Query Log,
// Administration).

import { h, replace, toast, storageGet, storageSet, loading, errorBox, fmt } from './dom.js';
import { studio, server } from './api.js';
import { createTree } from './tree.js';
import { createServersPanel, connectionForm, testAndReport, removeConnection } from './connections.js';
import { createQueryTool } from './query.js';
import { createDashboard } from './dashboard.js';
import { createAdmin } from './admin.js';
import { createQueryLog } from './querylog.js';
import { createMenuBar } from './menu.js';
import { icon } from './icons.js';
import { infoDialog } from './modal.js';
import { renderProperties, renderStatistics, renderDeps, sqlFor } from './browser.js';
import { highlight } from './editor.js';

const $ = id => document.getElementById(id);
const STATUS_REFRESH_MS = 30000;
const MAX_TABS = 30;
const WIDTH_KEY = 'strata-studio:explorer-width';

// ---------------------------------------------------------------------------
// Theme

function isDark() {
  const t = document.documentElement.dataset.theme;
  return t === 'dark' || (t !== 'light' && window.matchMedia('(prefers-color-scheme: dark)').matches);
}

function applyTheme(t) {
  if (t === 'light' || t === 'dark') document.documentElement.dataset.theme = t;
  else delete document.documentElement.dataset.theme;
  const dark = isDark();
  $('theme-toggle').textContent = dark ? 'Light' : 'Dark';
  $('theme-toggle').setAttribute('aria-label', dark ? 'Switch to the light theme' : 'Switch to the dark theme');
}

function toggleTheme() {
  const next = isDark() ? 'light' : 'dark';
  storageSet('strata-studio:theme', next);
  applyTheme(next);
}

function initTheme() {
  applyTheme(storageGet('strata-studio:theme', 'auto'));
  $('theme-toggle').addEventListener('click', toggleTheme);
}

// ---------------------------------------------------------------------------
// Tabs: fixed browser tabs first, then closable tool tabs.

const tabs = new Map(); // id → {id, title, tab, panel, view, fixed}
let activeId = null;
let queryCounter = 0;

function activate(id) {
  const t = tabs.get(id);
  if (!t) return;
  activeId = id;
  for (const x of tabs.values()) {
    const on = x.id === id;
    x.tab.setAttribute('aria-selected', String(on));
    x.tab.classList.toggle('active', on);
    x.tab.tabIndex = on ? 0 : -1;
    x.panel.hidden = !on;
  }
  if (t.view && t.view.shown) t.view.shown();
  if (t.view && t.view.focus) t.view.focus();
}

function closeTab(id) {
  const t = tabs.get(id);
  if (!t || t.fixed) return;
  if (t.view && t.view.dispose) t.view.dispose();
  t.tab.remove();
  t.panel.remove();
  tabs.delete(id);
  if (activeId === id) {
    const last = [...tabs.keys()].pop();
    activeId = null;
    if (last) activate(last);
  }
}

function openTab(id, title, factory, { flush = false, fixed = false, tabIcon = null } = {}) {
  if (tabs.has(id)) {
    activate(id);
    return tabs.get(id).view;
  }
  if (tabs.size >= MAX_TABS) {
    const oldest = [...tabs.values()].find(t => !t.fixed && t.id !== activeId);
    if (oldest) closeTab(oldest.id);
  }
  const view = factory();
  const safe = id.replace(/[^A-Za-z0-9_-]/g, '_');
  const tab = h('div', { class: ['tab', fixed ? 'fixed' : ''], role: 'tab', id: `tab-${safe}`, 'aria-controls': `panel-${safe}`, 'aria-selected': 'false', tabindex: -1, title },
    tabIcon ? icon(tabIcon) : null,
    h('span', { class: 'tab-title' }, title),
    fixed ? null : h('button', { class: 'tab-close', type: 'button', 'aria-label': `Close ${title}`, onclick: e => { e.stopPropagation(); closeTab(id); } }, icon('close')));
  tab.addEventListener('click', () => activate(id));
  tab.addEventListener('auxclick', e => { if (e.button === 1) closeTab(id); });
  tab.addEventListener('keydown', e => {
    const ids = [...tabs.keys()];
    const i = ids.indexOf(id);
    if (e.key === 'ArrowRight' && ids[i + 1]) { activate(ids[i + 1]); tabs.get(ids[i + 1]).tab.focus(); }
    if (e.key === 'ArrowLeft' && ids[i - 1]) { activate(ids[i - 1]); tabs.get(ids[i - 1]).tab.focus(); }
    if (e.key === 'Delete') closeTab(id);
  });
  const panel = h('div', { class: ['panel', flush ? 'flush' : ''], role: 'tabpanel', id: `panel-${safe}`, 'aria-labelledby': `tab-${safe}`, hidden: true }, view.el);
  $('tabs').append(tab);
  $('panels').append(panel);
  tabs.set(id, { id, title, tab, panel, view, fixed });
  activate(id);
  return view;
}

function closeTabsOf(conn) {
  for (const t of [...tabs.values()]) if (!t.fixed && t.id.split(':')[1] === conn) closeTab(t.id);
}

// ---------------------------------------------------------------------------
// Browser panels that follow the selection

let tree;
let connections = [];
const statuses = new Map();
let selected = null;

const ctx = {
  connections: () => connections,
  status: name => statuses.get(name),
  serverData: name => tree.serverData(name),
};

/** A panel re-rendered (async) when shown or when the selection changes. */
function selectionPanel(render) {
  const el = h('div', { class: 'browser-panel' });
  let seq = 0;
  let stale = true;
  const update = async () => {
    stale = false;
    const mine = ++seq;
    replace(el, loading());
    try {
      const out = await render(selected);
      if (mine === seq) replace(el, out);
    } catch (e) {
      if (mine === seq) replace(el, errorBox(e));
    }
  };
  return {
    el,
    shown: () => { if (stale) update(); },
    changed: () => { stale = true; if (!el.closest('[hidden]')) update(); },
  };
}

function sqlPanel() {
  const code = h('code');
  const open = h('button', { class: 'btn small', type: 'button', onclick: () => { const s = sqlFor(selected); if (s && selected.server) actions.openQuery(selected.server, s); } }, icon('querytool'), 'Open in Query Tool');
  const el = h('div', { class: 'browser-panel sql-panel' }, h('div', { class: 'panel-actions' }, open), h('pre', { class: 'sql-view', tabindex: 0, 'aria-label': 'SQL of the selected object' }, code));
  const render = () => {
    const s = sqlFor(selected);
    open.disabled = !s || !selected || !selected.server;
    replace(code, s ? highlight(s) : h('span', { class: 'tok-com' }, selected ? '-- No SQL for this object.' : '-- Select an object in the Object Explorer.'));
  };
  return { el, shown: render, changed: render };
}

function dashboardPanel() {
  const el = h('div', { class: 'browser-panel flush' });
  let current = null; // {conn, view}
  const render = () => {
    const conn = selected && selected.server;
    if (current && current.conn === conn) return;
    if (current && current.view.dispose) current.view.dispose();
    current = null;
    if (!conn) {
      replace(el, welcome());
      return;
    }
    const view = createDashboard(conn);
    current = { conn, view };
    replace(el, view.el);
  };
  return { el, shown: render, changed: () => { if (!el.closest('[hidden]')) render(); } };
}

function welcome() {
  return h('div', { class: 'welcome' },
    h('div', { class: 'welcome-hero' },
      h('img', { src: '/assets/favicon.svg', alt: '', width: 48, height: 48 }),
      h('div', {}, h('h1', {}, 'Welcome to StrataStudio'), h('p', {}, 'Management and query tools for StrataDB servers.'))),
    h('section', { class: 'welcome-section' }, h('h2', {}, 'Quick Links'),
      h('div', { class: 'quick-links' },
        quick('server', 'Add New Server', addServer),
        quick('querytool', 'Open Query Tool', () => (selected && selected.server ? actions.openQuery(selected.server) : toast('Select a server first.'))),
        quick('help', 'Keyboard Shortcuts', showShortcuts))),
    h('section', { class: 'welcome-section' }, h('h2', {}, 'Getting Started'),
      h('ul', { class: 'welcome-list' },
        h('li', {}, 'Register a StrataDB server (Object › Register › Server…) with an API token.'),
        h('li', {}, 'Expand it in the Object Explorer to browse tables, columns and attribute keys.'),
        h('li', {}, 'Select an object to see its Properties, SQL and Statistics; right-click for actions.'),
        h('li', {}, 'Open the Query Tool (Alt+Shift+Q) and run StrataQL with F5.'))));
}

function quick(ic, label, onClick) {
  return h('button', { class: 'quick-link', type: 'button', onclick: onClick }, icon(ic), h('span', {}, label));
}

const browserPanels = [];

function openBrowserTabs() {
  const defs = [
    ['dashboard', 'Dashboard', 'dashboard', dashboardPanel()],
    ['properties', 'Properties', 'properties', selectionPanel(n => renderProperties(n, ctx))],
    ['sql', 'SQL', 'sql', sqlPanel()],
    ['statistics', 'Statistics', 'stats', selectionPanel(n => renderStatistics(n, ctx))],
    ['dependencies', 'Dependencies', 'deps', selectionPanel(n => renderDeps(n, 'dependencies'))],
    ['dependents', 'Dependents', 'deps', selectionPanel(n => renderDeps(n, 'dependents'))],
  ];
  for (const [id, title, ic, view] of defs) {
    browserPanels.push(view);
    openTab(`browser:${id}`, title, () => view, { fixed: true, tabIcon: ic, flush: id === 'dashboard' });
  }
  activate('browser:dashboard');
}

function onSelect(n) {
  selected = n;
  for (const p of browserPanels) p.changed();
}

// ---------------------------------------------------------------------------
// Actions

/** Declared column types of the server's tables (name → type). */
function schemaTypes(conn) {
  const d = tree.serverData(conn);
  const out = new Map();
  const tables = d && d.schema && d.schema.ok ? d.schema.v.tables || [] : [];
  for (const t of tables) for (const c of t.columns || []) if (!out.has(c.name)) out.set(c.name, c.type);
  return out;
}

function queryTitle(conn) {
  const d = tree.serverData(conn);
  const who = d && d.who && d.who.ok ? d.who.v.tenant : 'token';
  return `default/${who}@${conn}`;
}

const actions = {
  openServers() {
    openTab('servers', 'Servers', () => createServersPanel({ onChange: reloadConnections, openDashboard: () => activate('browser:dashboard') }), { tabIcon: 'servers' });
  },
  openAdmin(conn) {
    openTab(`admin:${conn}`, `Administration · ${conn}`, () => createAdmin(conn), { tabIcon: 'gear' });
  },
  openQueryLog(conn) {
    openTab(`qlog:${conn}`, `Query Log · ${conn}`, () => createQueryLog(conn, { openQuery: sql => actions.openQuery(conn, sql) }), { tabIcon: 'log' });
  },
  openQuery(conn, sql, { run = false } = {}) {
    const n = ++queryCounter;
    const v = openTab(`query:${conn}:${n}`, `${queryTitle(conn)}${n > 1 ? ` (${n})` : ''}`, () => createQueryTool(conn, { sql: sql || '', columnTypes: () => schemaTypes(conn) }), { flush: true, tabIcon: 'querytool' });
    if (run && v.run) v.run();
  },
  viewData(n, which) {
    const t = n.table || (n.data && n.data.name);
    const sql = which === 'last'
      ? `SELECT *\nFROM ${t}\nORDER BY event_time DESC\nLIMIT 100`
      : which === 'all' ? `SELECT *\nFROM ${t}\nORDER BY event_time` : `SELECT *\nFROM ${t}\nORDER BY event_time\nLIMIT 100`;
    actions.openQuery(n.server, sql, { run: true });
  },
  async countRows(n) {
    try {
      const r = await server(n.server).query({ query: `SELECT count(*) AS n FROM ${n.data.name}`, timeout_ms: 10000 });
      toast(`Table ${n.data.name}: ${fmt.num(r.rows && r.rows[0] && r.rows[0].n)} rows.`, 'ok');
    } catch (e) {
      toast(`Count failed: ${e.message}`, 'bad');
    }
  },
  async editServer(name) {
    const c = connections.find(x => x.name === name);
    if (!c) return;
    const r = await connectionForm(c);
    if (r) { toast(`Saved ${r.name}.`, 'ok'); await reloadConnections(); }
  },
  async removeServer(name) {
    if (await removeConnection(name)) { closeTabsOf(name); await reloadConnections(); }
  },
};

function activateNode(n) {
  switch (n.kind) {
    case 'table': actions.viewData(n, 'first'); break;
    case 'column':
    case 'attribute': actions.openQuery(n.server, sqlFor(n)); break;
    case 'querylog': actions.openQueryLog(n.server); break;
    case 'admin':
    case 'retention':
    case 'backups':
    case 'backup': actions.openAdmin(n.server); break;
    case 'servers': actions.openServers(); break;
    default:
      activate('browser:properties');
  }
}

/** Context menu of an Object Explorer node. */
function menuFor(n) {
  const refresh = { label: 'Refresh', icon: 'refresh', onClick: () => (n.server ? tree.refresh(n.server) : reloadConnections()) };
  const props = { label: 'Properties…', icon: 'properties', onClick: () => activate('browser:properties') };
  switch (n.kind) {
    case 'servers':
      return [{ label: 'Register', icon: 'plus', children: [{ label: 'Server…', icon: 'server', onClick: addServer }] }, refresh, { separator: true }, { label: 'Manage Servers…', icon: 'servers', onClick: actions.openServers }];
    case 'server':
      return [
        { label: 'Connect / Refresh', icon: 'connect', onClick: () => { tree.expandServer(n.server); tree.refresh(n.server); refreshStatuses(); } },
        { label: 'Test Connection', icon: 'check', onClick: () => testAndReport(n.server) },
        { separator: true },
        { label: 'Query Tool', icon: 'querytool', shortcut: 'Alt+Shift+Q', onClick: () => actions.openQuery(n.server) },
        { label: 'Dashboard', icon: 'dashboard', onClick: () => activate('browser:dashboard') },
        { label: 'Query Log', icon: 'log', onClick: () => actions.openQueryLog(n.server) },
        { label: 'Administration', icon: 'gear', onClick: () => actions.openAdmin(n.server) },
        { separator: true },
        { label: 'Edit Connection…', icon: 'properties', onClick: () => actions.editServer(n.server) },
        { label: 'Remove Server…', icon: 'trash', onClick: () => actions.removeServer(n.server) },
      ];
    case 'table':
      return [
        { label: 'Query Tool', icon: 'querytool', onClick: () => actions.openQuery(n.server, sqlFor(n)) },
        { label: 'View/Edit Data', icon: 'viewdata', children: [
          { label: 'All Rows', onClick: () => actions.viewData(n, 'all') },
          { label: 'First 100 Rows', onClick: () => actions.viewData(n, 'first') },
          { label: 'Last 100 Rows', onClick: () => actions.viewData(n, 'last') },
        ] },
        { label: 'Count Rows', icon: 'stats', onClick: () => actions.countRows(n), disabled: n.data.enabled === false },
        { separator: true }, refresh, props,
      ];
    case 'column':
    case 'attribute':
      return [{ label: 'Query Tool', icon: 'querytool', onClick: () => actions.openQuery(n.server, sqlFor(n)) }, refresh, props];
    case 'querylog':
      return [{ label: 'Open Query Log', icon: 'log', onClick: () => actions.openQueryLog(n.server) }, refresh];
    case 'admin':
    case 'retention':
    case 'backups':
    case 'backup':
      return [{ label: 'Open Administration', icon: 'gear', onClick: () => actions.openAdmin(n.server) }, refresh, props];
    default:
      return n.server ? [{ label: 'Query Tool', icon: 'querytool', onClick: () => actions.openQuery(n.server) }, refresh, props] : [refresh];
  }
}

// ---------------------------------------------------------------------------
// Menu bar, toolbar, splitter, shortcuts

function selectedServer() {
  return selected && selected.server ? selected.server : (connections.length === 1 ? connections[0].name : null);
}

function needServer(fn) {
  return () => {
    const s = selectedServer();
    if (s) fn(s); else toast('Select a server in the Object Explorer first.');
  };
}

function showShortcuts() {
  infoDialog({
    title: 'Keyboard shortcuts',
    message: 'Shortcuts work like other database admin tools:',
    details: [
      'Alt+Shift+Q    Open the Query Tool for the selected server',
      'F5 / Ctrl+Enter    Execute the query (or the selection)',
      'F7    Explain    ·    Shift+F7    Explain Analyze',
      'F8    Download the results as CSV',
      'Esc    Cancel the running query (in the Query Tool)',
      'Arrow keys    Move in the Object Explorer; ← / → collapse / expand',
      'Shift+F10 or the context menu key    Object menu',
      'Ctrl+Alt+]  /  Ctrl+Alt+[    Next / previous tab',
    ].join('\n'),
  });
}

function showAbout() {
  infoDialog({
    title: 'About StrataStudio',
    message: `StrataStudio ${$('studio-version').textContent || ''}`,
    details: 'Management and query tools for StrataDB. Tokens stay in the studio process; the browser never sees them.',
  });
}

function initMenus(session) {
  createMenuBar($('menubar'), [
    { label: 'File', items: () => [
      { label: 'Preferences: switch to the ' + (isDark() ? 'light' : 'dark') + ' theme', icon: isDark() ? 'sun' : 'moon', onClick: toggleTheme },
      { label: 'Reset Layout', icon: 'refresh', onClick: () => { storageSet(WIDTH_KEY, 300); setExplorerWidth(300); } },
      session.auth_required ? { separator: true } : null,
      session.auth_required ? { label: 'Log out', icon: 'logout', onClick: logout } : null,
    ] },
    { label: 'Object', items: () => {
      const n = selected;
      return [
        { label: 'Register', icon: 'plus', children: [{ label: 'Server…', icon: 'server', onClick: addServer }] },
        { label: 'Refresh', icon: 'refresh', shortcut: '', onClick: () => (n && n.server ? tree.refresh(n.server) : reloadConnections()) },
        { separator: true },
        { label: 'Properties…', icon: 'properties', disabled: !n, onClick: () => activate('browser:properties') },
        { label: 'View/Edit Data', icon: 'viewdata', disabled: !n || n.kind !== 'table', children: n && n.kind === 'table' ? [
          { label: 'All Rows', onClick: () => actions.viewData(n, 'all') },
          { label: 'First 100 Rows', onClick: () => actions.viewData(n, 'first') },
          { label: 'Last 100 Rows', onClick: () => actions.viewData(n, 'last') },
        ] : [] },
        { label: 'Count Rows', icon: 'stats', disabled: !n || n.kind !== 'table', onClick: () => actions.countRows(n) },
        { separator: true },
        { label: 'Edit Connection…', icon: 'properties', disabled: !n || n.kind !== 'server', onClick: () => actions.editServer(n.server) },
        { label: 'Remove Server…', icon: 'trash', disabled: !n || n.kind !== 'server', onClick: () => actions.removeServer(n.server) },
      ];
    } },
    { label: 'Tools', items: () => [
      { label: 'Query Tool', icon: 'querytool', shortcut: 'Alt+Shift+Q', onClick: needServer(s => actions.openQuery(s)) },
      { label: 'Query Log', icon: 'log', onClick: needServer(actions.openQueryLog) },
      { label: 'Administration', icon: 'gear', onClick: needServer(actions.openAdmin) },
      { separator: true },
      { label: 'Manage Servers…', icon: 'servers', onClick: actions.openServers },
    ] },
    { label: 'Help', items: () => [
      { label: 'Keyboard Shortcuts', icon: 'help', onClick: showShortcuts },
      { label: 'About StrataStudio', icon: 'help', onClick: showAbout },
    ] },
  ]);
}

function initToolbar() {
  const btn = (ic, label, onClick) => h('button', { class: 'tool-btn', type: 'button', title: label, 'aria-label': label, onclick: onClick }, icon(ic));
  replace($('explorer-toolbar'),
    btn('querytool', 'Query Tool (Alt+Shift+Q)', needServer(s => actions.openQuery(s))),
    btn('viewdata', 'View Data: first 100 rows of the selected table', () => {
      if (selected && selected.kind === 'table') actions.viewData(selected, 'first'); else toast('Select a table first.');
    }),
    btn('plus', 'Register a server', addServer),
    btn('refresh', 'Refresh', () => (selected && selected.server ? tree.refresh(selected.server) : reloadConnections())));
}

function setExplorerWidth(px) {
  const w = Math.max(180, Math.min(px, Math.round(window.innerWidth * 0.6)));
  $('explorer').style.width = `${w}px`;
  return w;
}

function initSplitter() {
  setExplorerWidth(storageGet(WIDTH_KEY, 300));
  const sp = $('splitter');
  sp.addEventListener('pointerdown', e => {
    e.preventDefault();
    sp.setPointerCapture(e.pointerId);
    const left = $('explorer').getBoundingClientRect().left;
    const move = ev => setExplorerWidth(ev.clientX - left);
    const up = ev => {
      sp.releasePointerCapture(ev.pointerId);
      sp.removeEventListener('pointermove', move);
      sp.removeEventListener('pointerup', up);
      storageSet(WIDTH_KEY, $('explorer').getBoundingClientRect().width);
    };
    sp.addEventListener('pointermove', move);
    sp.addEventListener('pointerup', up);
  });
  sp.addEventListener('keydown', e => {
    const w = $('explorer').getBoundingClientRect().width;
    if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
      e.preventDefault();
      storageSet(WIDTH_KEY, setExplorerWidth(w + (e.key === 'ArrowLeft' ? -20 : 20)));
    }
  });
}

function initShortcuts() {
  document.addEventListener('keydown', e => {
    if (e.altKey && e.shiftKey && (e.key === 'Q' || e.key === 'q' || e.code === 'KeyQ')) {
      e.preventDefault();
      needServer(s => actions.openQuery(s))();
    }
    if (e.ctrlKey && e.altKey && (e.key === ']' || e.key === '[')) {
      e.preventDefault();
      const ids = [...tabs.keys()];
      const i = ids.indexOf(activeId);
      const next = ids[(i + (e.key === ']' ? 1 : -1) + ids.length) % ids.length];
      if (next) activate(next);
    }
  });
}

// ---------------------------------------------------------------------------
// Connections

async function refreshStatuses() {
  clearTimeout(refreshStatuses.timer);
  await Promise.all(connections.map(async c => {
    let s;
    try { s = await server(c.name).status(); } catch { s = { reachable: false }; }
    statuses.set(c.name, s);
    tree.setStatus(c.name, s);
  }));
  refreshStatuses.timer = setTimeout(refreshStatuses, STATUS_REFRESH_MS);
}

async function reloadConnections() {
  try {
    const r = await studio.connections();
    const before = new Set(connections.map(c => c.name));
    connections = r.connections;
    for (const name of before) if (!connections.some(c => c.name === name)) closeTabsOf(name);
    tree.setConnections(connections);
    refreshStatuses();
  } catch (e) {
    toast(`Could not load servers: ${e.message}`, 'bad');
  }
}

async function addServer() {
  const r = await connectionForm(null);
  if (r) {
    toast(`Registered ${r.name}.`, 'ok');
    await reloadConnections();
    tree.expandServer(r.name);
    tree.select(`srv:${r.name}`);
  }
}

// ---------------------------------------------------------------------------
// Boot

async function logout() {
  try { await studio.logout(); } catch { /* the session may already be gone */ }
  window.location.reload();
}

async function startApp(session) {
  $('login').hidden = true;
  $('boot').hidden = true;
  $('app').hidden = false;
  $('logout').hidden = !session.auth_required;
  tree = createTree($('tree'), { onSelect, onActivate: activateNode, menuFor });
  initMenus(session);
  initToolbar();
  initSplitter();
  initShortcuts();
  openBrowserTabs();
  await reloadConnections();
  if (connections.length === 1) {
    tree.expandServer(connections[0].name);
    tree.select(`srv:${connections[0].name}`);
  }
}

function showLogin() {
  $('boot').hidden = true;
  $('app').hidden = true;
  $('login').hidden = false;
  const pw = $('login-password');
  pw.value = '';
  pw.focus();
}

function initLogin() {
  $('login-form').addEventListener('submit', async e => {
    e.preventDefault();
    const err = $('login-error');
    err.hidden = true;
    try {
      await studio.login($('login-password').value);
      window.location.reload();
    } catch (ex) {
      err.textContent = ex.status === 429 ? 'Too many failed attempts. Wait a minute and retry.' : (ex.message || 'Sign-in failed.');
      err.hidden = false;
    }
  });
  $('logout').addEventListener('click', logout);
  window.addEventListener('studio:unauthenticated', () => showLogin());
}

async function boot() {
  initTheme();
  initLogin();
  let session;
  try {
    session = await studio.session();
  } catch (e) {
    replace($('boot'), h('div', { class: 'error-box' }, `Cannot reach the studio backend: ${e.message}`));
    return;
  }
  $('studio-version').textContent = `v${session.version}`;
  if (session.auth_required && !session.authenticated) showLogin();
  else await startApp(session);
}

boot();
