// Dockable tabs: strips of tabs that can be reordered, dragged to another
// strip or to its edge (which splits it), closed, maximised and resized. The
// workspace and every Query Tool use one.
//
//   const dock = createDock({
//     id: 'query', label: 'Query Tool',              id: key of the remembered layout
//     panels: [{ id: 'messages', title: 'Messages', create: () => view }],
//     layout: { dir: 'column', children: [
//       { stack: 'top', tabs: ['query', 'history'] }, { stack: 'main', tabs: ['data', 'messages'] } ] },
//     keep: ['main'],                                strips that stay when they are empty
//     maximise: true,                                a maximise button on each strip
//     extra: stack => element,                       more at the right end of a strip
//     onActive: tab => {},                           the tab in use changed
//   });
//
// A panel or tab: { id, title, icon, tip, kind, server, closable, create }.
// transient: true on a panel: when open, it is not part of the remembered layout.
// A view: { el, kind?, shown?(), hidden?(), focus?(), canClose?() → bool or
// promise, dispose?(), tabMenu?() → menu items }. It is created when its tab
// is first shown; shown and hidden follow its visibility.
//
//   dock.open(def, { stack, activate })   add a tab, or activate it
//   dock.openPanel(id)                    one of `panels`, also after it was closed
//   dock.activate(id, { focus })  dock.close(id)  dock.closeMany(ids)  dock.closeAll(stack)
//   dock.active()                 { id, kind, server, view, title } or null
//   dock.view(id)  dock.has(id)  dock.isShown(id)  dock.tabs()
//   dock.update(id, { title, tip, icon, server, dirty, busy })
//   dock.stackOf(id)              the strip a tab is in, for open()
//   dock.setVisible(on)  dock.reset()  dock.toggleMaximise(stackId)  dock.cycle(+1 | -1)  dock.dispose()

import { h, replace, uid } from '../dom.js';
import { icon } from '../icons.js';
import { iconButton } from '../ui/button.js';
import { openMenu, contextMenu } from '../ui/menu.js';
import { makeSplitter } from '../ui/split.js';
import { storageGet, storageSet } from '../util.js';
import { stacks, tidy, insertBeside, serialise, restore } from './dock-model.js';

const EDGE = 0.25;   // the part of a panel, on each side, where a drop splits it
const MIN = 90;      // smallest strip, in pixels
const STAYS = 'This tab cannot be closed.';
let dragged = null;  // { dock, id } while a tab is being dragged
let nextStack = 0;

export function createDock({ id: dockId, label, panels = [], layout, keep = [], maximise = false, extra, onActive }) {
  const store = `strata-studio:layout:${dockId}`;
  const known = new Map(panels.map(p => [p.id, p]));
  const tabs = new Map();       // id → { def, view, btn, panel, titleEl, node }
  const views = new Map();      // stack id → { el, bar, strip, panels, more }
  const el = h('div', { class: 'dock', dataset: { dock: dockId } });
  const watch = new ResizeObserver(list => { for (const e of list) fitStrip(e.target); });
  let root = null;
  let inUse = null;             // the stack last clicked or focused
  let visible = true;
  let maximised = null;

  const lasting = id => known.has(id) && !known.get(id).transient;
  const save = () => storageSet(store, { layout: serialise(root, lasting), seen: [...known.keys()] });
  const mainStacks = () => stacks(root).filter(s => s.group !== 'side');

  // ---------------------------------------------------------------------------
  // Tabs

  function makeTab(def, node) {
    const name = uid('tab'); // several Query Tools have docks with the same panels
    const titleEl = h('span', { class: 'dock-title' }, def.title);
    const btn = h('div', { class: 'dock-tab', role: 'tab', id: name, 'aria-controls': `${name}-panel`, 'aria-selected': 'false', tabindex: -1, draggable: 'true', 'data-tip': def.tip, 'aria-keyshortcuts': def.closable === false ? null : 'Delete' },
      def.icon ? icon(def.icon, { size: 18 }) : null, titleEl,
      def.closable === false ? null : h('span', { class: 'dock-close', 'aria-hidden': 'true', onclick: e => { e.stopPropagation(); close(def.id); } }, icon('close')));
    const panel = h('div', { class: 'dock-panel', role: 'tabpanel', id: `${name}-panel`, 'aria-labelledby': name, hidden: true });
    const t = { def, view: null, btn, panel, titleEl, node };
    btn.addEventListener('click', () => activate(def.id));
    btn.addEventListener('auxclick', e => { if (e.button === 1) { e.preventDefault(); close(def.id); } });
    btn.addEventListener('keydown', e => tabKeys(e, t));
    contextMenu(btn, () => tabMenu(t));
    btn.addEventListener('dragstart', e => {
      dragged = { dock: api, id: def.id };
      e.dataTransfer.effectAllowed = 'move';
      e.dataTransfer.setData('text/plain', def.title);
    });
    btn.addEventListener('dragend', () => { dragged = null; clearDrop(); });
    tabs.set(def.id, t);
    return t;
  }

  function tabKeys(e, t) {
    if (e.target !== t.btn) return;
    const list = t.node.tabs;
    const i = list.indexOf(t.def.id);
    const to = { ArrowRight: list[i + 1], ArrowLeft: list[i - 1], Home: list[0], End: list[list.length - 1] }[e.key];
    if (to) { e.preventDefault(); activate(to, { focusTab: true }); }
    if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); activate(t.def.id, { focus: true }); }
    if (e.key === 'Delete') { e.preventDefault(); close(t.def.id); }
  }

  const closable = id => tabs.get(id).def.closable !== false;

  function tabMenu(t) {
    const list = t.node.tabs.filter(closable);
    const others = list.filter(id => id !== t.def.id);
    const after = t.node.tabs.slice(t.node.tabs.indexOf(t.def.id) + 1).filter(closable);
    return [
      ...(t.view && t.view.tabMenu ? [...t.view.tabMenu(), { separator: true }] : []),
      { label: 'Close', enabled: closable(t.def.id) || STAYS, onClick: () => close(t.def.id) },
      { label: 'Close Others', enabled: others.length > 0 || 'There are no other tabs to close.', onClick: () => closeMany(others) },
      { label: 'Close to the Right', enabled: after.length > 0 || 'There are no tabs to close on the right.', onClick: () => closeMany(after) },
      { label: 'Close All', enabled: list.length > 0 || STAYS, onClick: () => closeMany(list) },
    ];
  }

  /** The kebab menu of a strip. */
  function stripMenu(node) {
    const shown = [...known.values()].filter(p => p.group !== 'side' && !p.transient);
    return [
      { label: 'Close All', enabled: node.tabs.some(closable) || STAYS, onClick: () => closeMany(node.tabs.filter(closable)) },
      { separator: true },
      { label: 'Open', children: shown.map(p => ({ label: p.title, checked: tabs.has(p.id), onClick: () => openPanel(p.id) })) },
    ];
  }

  // ---------------------------------------------------------------------------
  // Strips

  function stackView(node) {
    if (views.has(node.stack)) return views.get(node.stack);
    const strip = h('div', { class: 'dock-strip', role: 'tablist', 'aria-label': label });
    const more = iconButton({ icon: 'more', label: 'More tabs', size: 'small', ghost: true, cls: 'dock-more', onClick: () => openMenu(hiddenTabs(node, strip), { anchor: more }) });
    more.hidden = true;
    const maxBtn = maximise ? iconButton({ icon: 'maximise', label: 'Maximise', size: 'small', ghost: true, onClick: () => toggleMaximise(node.stack) }) : null;
    const bar = h('div', { class: 'dock-bar' }, strip, more, h('div', { class: 'dock-extra' }, extra ? extra({ id: node.stack, group: node.group, menu: () => stripMenu(findStack(node.stack) || node) }) : null, maxBtn));
    const body = h('div', { class: 'dock-body' }, h('div', { class: 'dock-drop', hidden: true }));
    const v = { el: h('section', { class: 'dock-stack', dataset: { stack: node.stack } }, bar, body), bar, strip, body, more, maxBtn };
    views.set(node.stack, v);
    v.el.addEventListener('pointerdown', () => use(findStack(node.stack)), true);
    v.el.addEventListener('focusin', () => use(findStack(node.stack)));
    strip.addEventListener('wheel', e => { if (!e.deltaX && strip.scrollWidth > strip.clientWidth) { e.preventDefault(); strip.scrollLeft += e.deltaY; } }, { passive: false });
    acceptDrops(v, node.stack);
    watch.observe(strip);
    return v;
  }

  const findStack = id => stacks(root).find(s => s.stack === id) || null;

  function fitStrip(strip) {
    const v = [...views.values()].find(x => x.strip === strip);
    if (v) v.more.hidden = strip.scrollWidth <= strip.clientWidth + 1;
  }

  function hiddenTabs(node, strip) {
    const s = strip.getBoundingClientRect();
    const live = findStack(node.stack);
    return live.tabs.map(id => tabs.get(id)).filter(t => {
      const r = t.btn.getBoundingClientRect();
      return r.left < s.left - 1 || r.right > s.right + 1;
    }).map(t => ({ label: t.titleEl.textContent, icon: t.def.icon, onClick: () => activate(t.def.id, { focus: true }) }));
  }

  // ---------------------------------------------------------------------------
  // Drawing the tree. Strips and panels are kept and moved, never rebuilt.

  function draw() {
    const live = new Set(stacks(root).map(s => s.stack));
    for (const [id, v] of views) if (!live.has(id)) { watch.unobserve(v.strip); v.el.remove(); views.delete(id); }
    if (maximised && !live.has(maximised)) maximised = null;
    replace(el, drawNode(root));
    el.firstChild.style.flex = '1 1 0px';
    for (const s of stacks(root)) paint(s);
  }

  function drawNode(node) {
    if (node.stack) {
      const v = stackView(node);
      const ids = node.tabs.map(id => tabs.get(id));
      v.strip.replaceChildren(...ids.map(t => t.btn));
      for (const p of [...v.body.querySelectorAll(':scope > .dock-panel')]) if (!ids.some(t => t.panel === p)) p.remove();
      for (const t of ids) if (t.panel.parentElement !== v.body) v.body.append(t.panel);
      sizeOf(node, v.el);
      return v.el;
    }
    const box = h('div', { class: ['dock-box', node.dir] });
    node.children.forEach((c, i) => {
      if (i) box.append(line(node, i, box));
      box.append(drawNode(c));
    });
    sizeOf(node, box);
    return box;
  }

  function sizeOf(node, target) {
    node.view = target;
    target.style.flex = node.fixed ? `0 0 ${Math.round(node.size)}px` : `${node.size || 1} 1 0px`;
  }

  /** The line between children i-1 and i of a box. */
  function line(box, i) {
    const a = box.children[i - 1], b = box.children[i];
    const px = n => (box.dir === 'row' ? n.view.offsetWidth : n.view.offsetHeight);
    return makeSplitter({
      dir: box.dir, label: box.dir === 'row' ? 'Resize the panels to the left and right' : 'Resize the panels above and below',
      onStart: () => ({ a: px(a), b: px(b), weight: (a.size || 1) + (b.size || 1) }),
      onDrag(d, s) {
        const first = Math.min(Math.max(s.a + d, MIN), Math.max(MIN, s.a + s.b - MIN));
        if (a.fixed) a.size = first;
        else if (b.fixed) b.size = s.a + s.b - first;
        else { a.size = s.weight * first / (s.a + s.b); b.size = s.weight - a.size; }
        sizeOf(a, a.view);
        sizeOf(b, b.view);
      },
      onEnd: save,
    });
  }

  /** Selection state of one strip, and creation of the view it shows. */
  function paint(node) {
    const v = views.get(node.stack);
    if (!node.tabs.includes(node.active)) node.active = node.tabs[0];
    v.el.classList.toggle('maximised', maximised === node.stack);
    if (v.maxBtn) {
      const on = maximised === node.stack;
      v.maxBtn.replaceChildren(icon(on ? 'restore' : 'maximise'));
      v.maxBtn.dataset.tip = on ? 'Restore' : 'Maximise';
      v.maxBtn.setAttribute('aria-label', v.maxBtn.dataset.tip);
    }
    for (const id of node.tabs) {
      const t = tabs.get(id);
      const on = id === node.active;
      t.node = node;
      t.btn.setAttribute('aria-selected', String(on));
      t.btn.tabIndex = on ? 0 : -1;
      t.panel.hidden = !on;
      show(t, on && visible);
    }
    fitStrip(v.strip);
  }

  function show(t, on) {
    if (on && !t.view) {
      t.view = t.def.create();
      t.panel.append(t.view.el);
    }
    if (!t.view || t.shown === on) return;
    t.shown = on;
    const f = on ? t.view.shown : t.view.hidden;
    if (f) f.call(t.view);
  }

  function use(node) {
    if (!node || node.group === 'side') return;
    inUse = node;
    tell();
  }

  let told;
  function tell() {
    const now = active();
    if (told && now && told.id === now.id && told.view === now.view) return;
    if (!told && !now) return;
    told = now;
    if (onActive) onActive(now);
  }

  // ---------------------------------------------------------------------------
  // Moving tabs

  function clearDrop() {
    for (const d of document.querySelectorAll('.dock-drop')) d.hidden = true;
    for (const t of document.querySelectorAll('.dock-tab.drop-before')) t.classList.remove('drop-before');
  }

  function acceptDrops(v, stackId) {
    const mark = v.body.querySelector('.dock-drop');
    const allowed = () => dragged && dragged.dock === api && findStack(stackId).group === tabs.get(dragged.id).node.group;
    const before = e => [...v.strip.children].find(b => { const r = b.getBoundingClientRect(); return e.clientX < r.left + r.width / 2; }) || null;
    v.bar.addEventListener('dragover', e => {
      if (!allowed()) return;
      e.preventDefault();
      clearDrop();
      const b = before(e);
      if (b) b.classList.add('drop-before');
    });
    v.bar.addEventListener('drop', e => {
      if (!allowed()) return;
      e.preventDefault();
      const b = before(e);
      const next = [...tabs.values()].find(t => t.btn === b);
      move(dragged.id, stackId, { before: next && next.def.id });
      clearDrop();
    });
    v.body.addEventListener('dragover', e => {
      if (!allowed()) return;
      e.preventDefault();
      clearDrop();
      mark.dataset.side = sideAt(e, v.body);
      mark.hidden = false;
    });
    v.body.addEventListener('dragleave', e => { if (!v.body.contains(e.relatedTarget)) mark.hidden = true; });
    v.body.addEventListener('drop', e => {
      if (!allowed()) return;
      e.preventDefault();
      move(dragged.id, stackId, { side: sideAt(e, v.body) });
      clearDrop();
    });
  }

  function sideAt(e, body) {
    const r = body.getBoundingClientRect();
    const x = (e.clientX - r.left) / r.width, y = (e.clientY - r.top) / r.height;
    const near = [['left', x], ['right', 1 - x], ['top', y], ['bottom', 1 - y]].sort((a, b) => a[1] - b[1])[0];
    return near[1] < EDGE ? near[0] : 'centre';
  }

  /** side: 'centre' (default), 'left', 'right', 'top' or 'bottom' of the strip. */
  function move(id, stackId, { side = 'centre', before } = {}) {
    const t = tabs.get(id);
    const target = findStack(stackId);
    if (!t || !target || target.group !== t.node.group) return;
    if (side !== 'centre' && target === t.node && target.tabs.length === 1) return;
    t.node.tabs = t.node.tabs.filter(x => x !== id);
    let into = target;
    if (side !== 'centre') {
      nextStack += 1;
      into = { stack: `s${Date.now().toString(36)}${nextStack}`, group: target.group, tabs: [], active: id };
      root = insertBeside(root, target, into, side);
    }
    const at = before && before !== id ? into.tabs.indexOf(before) : into.tabs.length;
    into.tabs.splice(at < 0 ? into.tabs.length : at, 0, id);
    into.active = id;
    settle();
    use(into);
  }

  /** After a structural change: drop empty strips, draw, remember. */
  function settle() {
    root = tidy(root, keep) || root;
    if (!inUse || !stacks(root).includes(inUse)) inUse = mainStacks()[0] || null;
    draw();
    save();
    tell();
  }

  // ---------------------------------------------------------------------------
  // Public operations

  function open(def, { stack, activate: focus = true } = {}) {
    if (!tabs.has(def.id)) {
      const wanted = stack && findStack(stack);
      const node = wanted || (def.group === 'side' ? stacks(root).find(s => s.group === 'side') : inUse && stacks(root).includes(inUse) ? inUse : findStack('main')) || mainStacks()[0];
      makeTab(def, node);
      node.tabs.push(def.id);
      if (!node.active) node.active = def.id;
      draw();
      save();
    }
    if (focus) activate(def.id, { focus: true });
    return tabs.get(def.id).view;
  }

  function openPanel(id, options) {
    return open(known.get(id), options);
  }

  function activate(id, { focus = false, focusTab = false } = {}) {
    const t = tabs.get(id);
    if (!t) return;
    t.node.active = id;
    if (maximised && maximised !== t.node.stack) toggleMaximise(maximised);
    paint(t.node);
    t.btn.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    if (focusTab) t.btn.focus();
    else if (focus && t.view && t.view.focus && visible) t.view.focus();
    save();
    use(t.node);
  }

  async function close(id, { force = false } = {}) {
    const t = tabs.get(id);
    if (!t || (!force && t.def.closable === false)) return false;
    if (!force && t.view && t.view.canClose && !(await t.view.canClose())) return false;
    if (!tabs.has(id)) return true;
    const hadFocus = t.btn.contains(document.activeElement) || t.panel.contains(document.activeElement);
    show(t, false);
    if (t.view && t.view.dispose) t.view.dispose();
    const i = t.node.tabs.indexOf(id);
    t.node.tabs.splice(i, 1);
    if (t.node.active === id) t.node.active = t.node.tabs[Math.min(i, t.node.tabs.length - 1)];
    t.btn.remove();
    t.panel.remove();
    tabs.delete(id);
    settle();
    if (hadFocus && inUse && tabs.has(inUse.active)) tabs.get(inUse.active).btn.focus();
    return true;
  }

  /** One after the other: a tab may ask whether to save, and stop the rest. */
  async function closeMany(ids) {
    for (const id of [...ids]) if (!(await close(id))) return false;
    return true;
  }

  function toggleMaximise(stackId) {
    maximised = maximised === stackId ? null : stackId;
    el.classList.toggle('has-maximised', Boolean(maximised));
    for (const s of stacks(root)) paint(s);
  }

  function active() {
    const t = inUse && tabs.get(inUse.active);
    return t ? { id: t.def.id, kind: t.def.kind, server: t.def.server, title: t.titleEl.textContent, view: t.view } : null;
  }

  function update(id, { title, tip, icon: name, server, dirty, busy }) {
    const t = tabs.get(id);
    if (!t) return;
    if (server !== undefined) t.def = { ...t.def, server };
    if (title !== undefined) t.titleEl.textContent = title;
    if (tip !== undefined) t.btn.dataset.tip = tip;
    if (name) t.btn.querySelector('.ico').replaceWith(icon(name, { size: 18 }));
    if (dirty !== undefined) t.btn.classList.toggle('dirty', dirty);
    if (busy !== undefined) t.btn.classList.toggle('busy', busy);
    fitStrip(views.get(t.node.stack).strip);
  }

  function cycle(step) {
    if (!inUse || !inUse.tabs.length) return;
    const list = inUse.tabs;
    activate(list[(list.indexOf(inUse.active) + step + list.length) % list.length], { focusTab: true });
  }

  function setVisible(on) {
    visible = on;
    for (const s of stacks(root)) paint(s);
  }

  /** Back to the default layout; tabs that are not part of it stay in "main". */
  function reset() {
    const loose = [...tabs.keys()].filter(id => !known.has(id));
    build(structuredClone(layout));
    const main = findStack('main') || mainStacks()[0];
    for (const id of loose) main.tabs.push(id);
    maximised = null;
    el.classList.remove('has-maximised');
    settle();
  }

  /** Makes `tree` the layout, with a tab for each of its ids. */
  function build(tree) {
    root = tree;
    for (const s of stacks(root)) {
      s.group = s.group || 'main';
      s.active = s.active || s.tabs[0];
      for (const id of s.tabs) if (!tabs.has(id)) makeTab(known.get(id), s);
    }
    inUse = mainStacks()[0] || null;
  }

  const api = {
    el, open, openPanel, activate, close, closeMany, active, update, cycle, setVisible, reset, toggleMaximise, move,
    closeAll: stack => closeMany(findStack(stack).tabs.filter(closable)),
    has: id => tabs.has(id),
    stackOf: id => (tabs.has(id) ? tabs.get(id).node.stack : null),
    view: id => (tabs.get(id) ? tabs.get(id).view : null),
    isShown: id => Boolean(tabs.get(id) && tabs.get(id).shown),
    tabs: () => [...tabs.values()].map(t => ({ id: t.def.id, kind: t.def.kind, server: t.def.server, title: t.titleEl.textContent, view: t.view })),
    dispose() { watch.disconnect(); for (const t of tabs.values()) if (t.view && t.view.dispose) t.view.dispose(); },
  };

  const saved = storageGet(store, null);
  const usable = saved && restore(saved.layout, lasting);
  const good = usable && keep.every(id => stacks(usable).some(s => s.stack === id));
  build(good ? usable : structuredClone(layout));
  if (good) {
    // Panels added in a newer version appear once, those that cannot be closed always.
    const missing = p => !tabs.has(p.id) && stacks(layout).some(s => s.tabs.includes(p.id)) && (p.closable === false || !(saved.seen || []).includes(p.id));
    for (const p of panels.filter(missing)) { const s = findStack('main') || mainStacks()[0]; makeTab(p, s); s.tabs.push(p.id); }
  }
  root = tidy(root, keep) || root;
  draw();
  tell();
  return api;
}
