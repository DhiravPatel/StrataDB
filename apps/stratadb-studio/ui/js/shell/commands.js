// The command registry: everything a menu item, a toolbar button or a
// keyboard shortcut can do. Menus, context menus, toolbars and shortcuts are
// built from it, so an area adds a feature by registering a command.
//
//   commands.register({
//     id: 'table.view.first', label: 'First 100 Rows', icon: 'view-data',
//     menu: [{ in: 'object', kinds: ['table'], group: 30, order: 2, sub: 'View/Edit Data' }],
//     toolbar: { in: 'explorer', order: 20 },
//     shortcut: 'Alt+Shift+V', scope: 'explorer',
//     enabled: ctx => ctx.node?.kind === 'table' || 'Select a table first.',
//     run: (ctx, args) => {},
//   });
//
//   commands.run('query.open', { server: 'local', sql: 'SELECT 1', run: true });
//
// ctx (js/shell/context.js): { node, server, tab, view, workspace, focus }.
// enabled(ctx, args): true, false, or the reason, shown as the tooltip.
// visible(ctx): false hides the menu item. label may be a function of ctx.
// menu.in: 'file' | 'object' | 'tools' | 'help' | 'context'. The context menu
//   of the Object Explorer holds what is in 'object' and 'context'; kinds
//   limits both to those nodes.
//   group (a number) separates blocks, order sorts within one, sub puts the
//   item in a submenu of that name (its place is that of its first item).
// scope: the shortcut works only while that part has the focus: 'explorer',
//   or the kind of a tab ('query', …). Without scope it works everywhere.
//   The user can change shortcuts (preference "keys": { id: 'Ctrl+K' }).

import { prefs } from './prefs.js';
import { matches } from '../ui/keys.js';
import { toast } from '../ui/toast.js';

const all = new Map();
let context = () => ({});

const labelOf = (c, ctx) => (typeof c.label === 'function' ? c.label(ctx) : c.label);

function menuPlaces(c) {
  return !c.menu ? [] : Array.isArray(c.menu) ? c.menu : [c.menu];
}

function check(c, ctx, args) {
  return c.enabled ? c.enabled(ctx, args) : true;
}

export const commands = {
  /** The shell sets the function that builds ctx. */
  setContext(fn) { context = fn; },
  context: () => context(),
  register(...list) {
    for (const c of list) {
      if (all.has(c.id)) throw new Error(`command ${c.id} is registered twice`);
      all.set(c.id, c);
    }
  },
  get(id) {
    if (!all.has(id)) throw new Error(`unknown command ${id}`);
    return all.get(id);
  },
  has: id => all.has(id),
  list: () => [...all.values()],
  label: id => labelOf(commands.get(id), context()),
  shortcut(id) {
    const own = prefs.get('keys')[id];
    return own === undefined ? commands.get(id).shortcut : own || undefined;
  },
  enabled: (id, args = {}) => check(commands.get(id), context(), args),
  /** Runs a command if it is enabled; says why when it is not. */
  async run(id, args = {}) {
    const c = commands.get(id);
    const ctx = context();
    const ok = check(c, ctx, args);
    if (ok !== true) {
      toast(typeof ok === 'string' ? ok : `${labelOf(c, ctx)} is not available here.`, 'warn');
      return undefined;
    }
    try {
      return await c.run(ctx, args);
    } catch (e) {
      toast(`${labelOf(c, ctx)}: ${e.message}`, 'bad');
      return undefined;
    }
  },

  /** The items of a menu of the menu bar. */
  menu(name) {
    const ctx = context();
    const found = [];
    for (const c of all.values()) {
      for (const m of menuPlaces(c)) {
        const applies = name !== 'object' || (ctx.node && (!m.kinds || m.kinds.includes(ctx.node.kind)));
        if (m.in !== name || !applies || (c.visible && !c.visible(ctx))) continue;
        found.push({ m, item: commands.item(c.id, ctx) });
      }
    }
    found.sort((a, b) => (a.m.group || 0) - (b.m.group || 0) || (a.m.order || 0) - (b.m.order || 0));
    return withSubmenus(found);
  },
  item(id, ctx = context(), args = {}) {
    const c = commands.get(id);
    return { label: labelOf(c, ctx), shortcut: commands.shortcut(id), enabled: check(c, ctx, args), checked: c.checked ? c.checked(ctx) : undefined, onClick: () => commands.run(id, args) };
  },
  /** Ids of the commands placed on a toolbar, in order. */
  toolbar: name => [...all.values()].filter(c => c.toolbar && c.toolbar.in === name).sort((a, b) => a.toolbar.order - b.toolbar.order).map(c => c.id),

  /** The command a keydown triggers: enabled ones first, then scoped ones. */
  forKey(e, scope) {
    const hit = [...all.values()].filter(c => (!c.scope || c.scope === scope) && matches(commands.shortcut(c.id), e));
    const ctx = hit.length > 1 ? context() : null;
    const rank = c => (check(c, ctx, {}) === true ? 0 : 2) + (c.scope ? 0 : 1);
    return hit.length > 1 ? hit.sort((a, b) => rank(a) - rank(b))[0] : hit[0] || null;
  },
};

function withSubmenus(found) {
  const out = [];
  const subs = new Map();
  let group = null;
  for (const { m, item } of found) {
    if (group !== null && (m.group || 0) !== group && !subs.has(m.sub)) out.push({ separator: true });
    group = m.group || 0;
    if (!m.sub) { out.push(item); continue; }
    if (!subs.has(m.sub)) {
      const parent = { label: m.sub, children: [] };
      subs.set(m.sub, parent);
      out.push(parent);
    }
    subs.get(m.sub).children.push(item);
  }
  return out;
}
