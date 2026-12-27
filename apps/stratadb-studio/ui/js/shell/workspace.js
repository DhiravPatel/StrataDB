// The workspaces: the rail at the left edge, and one dock of tabs for each.
//
//   default   Object Explorer | Dashboard, Properties, SQL, … and tool tabs
//   query     Welcome and Query Tool tabs, without the Object Explorer
//
//   workspace.registerPanel({ id: 'sql', title: 'SQL', icon: 'sql', order: 30, create: () => view });
//     A panel is part of the default layout and can be closed and opened again.
//     in: 'query' puts it in the query workspace, group: 'side' beside the tabs.
//   workspace.open({ id: 'qlog:local', title: 'Query Log', icon: 'log', kind: 'querylog',
//                    server: 'local', create: () => view })          → the view
//     A tool tab; opening an id again activates it. Tabs with `server` close
//     when that server is disconnected, except Query Tools: they hold text.
//     View: see js/shell/dock.js.
//   workspace.activate(id)      a panel or a tab; opens a closed panel
//   workspace.close(id)         → promise of whether it closed
//   workspace.update(id, { title, tip, icon, server, dirty, busy })
//   workspace.active()          { id, kind, server, title, view } or null
//   workspace.tabs(kind)        the open tool tabs, of one kind if given
//   workspace.show('query')     switch workspace; workspace.current
//   workspace.resetLayout()     workspace.suspend()     workspace.resume()

import { h } from '../dom.js';
import { icon } from '../icons.js';
import { iconButton } from '../ui/button.js';
import { openMenu } from '../ui/menu.js';
import { createToolbar } from '../ui/toolbar.js';
import { toast } from '../ui/toast.js';
import { createDock } from './dock.js';
import { commands } from './commands.js';
import { prefs } from './prefs.js';
import { on, emit } from './events.js';

const MAX_TABS = 30;
const EXPLORER_WIDTH = 280;
const SPACES = [
  { id: 'default', label: 'Default Workspace', icon: 'workspace' },
  { id: 'query', label: 'Query Tool Workspace', icon: 'query-tool' },
];

const panels = [];
const docks = new Map();  // workspace id → dock
const railButtons = new Map();
let current = 'default';

const panelsOf = space => panels.filter(p => (p.in || 'default') === space).sort((a, b) => a.order - b.order);
const dockOf = id => [...docks.values()].find(d => d.has(id)) || null;
const spaceOf = dock => [...docks].find(([, d]) => d === dock)[0];
const isPanel = id => panels.some(p => p.id === id);

function layoutOf(space) {
  const list = panelsOf(space);
  const main = { stack: 'main', tabs: list.filter(p => p.group !== 'side').map(p => p.id) };
  const side = { stack: 'side', group: 'side', size: EXPLORER_WIDTH, fixed: true, tabs: list.filter(p => p.group === 'side').map(p => p.id) };
  return { dir: 'row', children: side.tabs.length ? [side, main] : [main] };
}

/** What stands at the right end of a tab strip. */
function stripExtra(stack) {
  if (stack.group === 'side') {
    const bar = createToolbar({ label: 'Object Explorer', small: true, groups: [commands.toolbar('explorer')] }).el;
    bar.dataset.scope = 'explorer'; // its buttons act on the selected object, whatever tab is active
    return bar;
  }
  const kebab = iconButton({ icon: 'kebab', label: 'Panels', size: 'small', ghost: true, onClick: () => openMenu(stack.menu, { anchor: kebab }) });
  return kebab;
}

function announce() {
  emit('tab', workspace.active());
  emit('commands');
}

function createSpace(space) {
  const dock = createDock({ id: space.id, label: space.label, panels: panelsOf(space.id), layout: layoutOf(space.id), keep: ['main'], extra: stripExtra, onActive: () => { if (space.id === current && docks.has(space.id)) announce(); } });
  dock.el.hidden = space.id !== current;
  dock.setVisible(space.id === current);
  docks.set(space.id, dock);
  return dock.el;
}

function railButton({ id, label, icon: name }, onClick) {
  const b = h('button', { class: 'rail-btn', type: 'button', 'aria-label': label, 'data-tip': label, 'data-tip-side': 'right', onclick: onClick }, icon(name, { size: 24 }));
  railButtons.set(id, b);
  return b;
}

/** Query Tools may have a workspace of their own (preference). */
function spaceFor(kind) {
  if (kind !== 'query') return 'default';
  return prefs.get('ui.queryWorkspace') ? 'query' : current;
}

export const workspace = {
  get current() { return current; },
  registerPanel(def) { panels.push({ order: 100, ...def }); },
  /** Builds the rail and the docks; called once, after the areas registered. */
  mount(host) {
    const rail = h('nav', { class: 'rail', 'aria-label': 'Workspaces' },
      SPACES.map(s => railButton(s, () => workspace.show(s.id))), h('span', { class: 'grow' }),
      railButton({ id: 'preferences', label: 'Preferences', icon: 'settings' }, () => commands.run('preferences.open')));
    host.append(rail, h('main', { class: 'workspaces', id: 'main', tabindex: -1 }, SPACES.map(createSpace)));
    workspace.show(current);
    on('disconnect', ({ name }) => workspace.closeServer(name));
  },
  show(id) {
    const changed = id !== current;
    current = id;
    for (const [k, d] of docks) {
      d.el.hidden = k !== id;
      d.setVisible(k === id);
      railButtons.get(k).setAttribute('aria-current', String(k === id));
    }
    if (changed) announce();
  },
  open(def, options) {
    const there = dockOf(def.id);
    if (!there && workspace.tabs().length >= MAX_TABS) {
      toast(`${MAX_TABS} tabs are open. Close some of them first.`, 'warn');
      return null;
    }
    const dock = there || docks.get(spaceFor(def.kind));
    workspace.show(spaceOf(dock));
    return dock.open(def, options);
  },
  activate(id, options = { focus: false }) {
    const p = panels.find(x => x.id === id);
    const dock = dockOf(id) || (p && docks.get(p.in || 'default'));
    if (!dock) return;
    workspace.show(spaceOf(dock));
    if (!dock.has(id)) dock.openPanel(id, { activate: false });
    dock.activate(id, options);
  },
  close: (id, options) => { const d = dockOf(id); return d ? d.close(id, options) : Promise.resolve(true); },
  update(id, changes) { const d = dockOf(id); if (d) d.update(id, changes); },
  active: () => (docks.has(current) ? docks.get(current).active() : null),
  view: id => { const d = dockOf(id); return d ? d.view(id) : null; },
  isShown: id => { const d = dockOf(id); return Boolean(d && d.isShown(id)); },
  tabs: kind => [...docks.values()].flatMap(d => d.tabs()).filter(t => !isPanel(t.id) && (!kind || t.kind === kind)),
  cycle: step => docks.get(current).cycle(step),
  closeServer(name) {
    for (const t of workspace.tabs()) if (t.server === name && t.kind !== 'query') workspace.close(t.id, { force: true });
  },
  /** Tells every view that it is hidden, so that nothing polls behind the login. */
  suspend() { for (const d of docks.values()) d.setVisible(false); },
  resume() { for (const [id, d] of docks) d.setVisible(id === current); },
  resetLayout() {
    for (const d of docks.values()) d.reset();
    emit('layout');
  },
};
