// The Object Explorer: draws js/explorer/model.js as a tree.
//
//   const tree = createTree();       a view (js/shell/dock.js), and:
//   tree.select(id, { focus })       tree.focus()
//   tree.expandServer(name)          connects it and shows its objects
//   tree.reveal(id, above)           opens the nodes in `above`, selects id
//   tree.restore()                   selects what was selected last time
//   tree.setFilter(text)             shows only matching objects; '' ends it
//   tree.toggleFilterPanel()
//
// One node is selected at a time; the panels follow it through the selection
// store. Keyboard: arrows, Home/End, Enter or Space to expand or open,
// Shift+Left to collapse a node with everything below it, menu key or
// Shift+F10. A server connects when it is expanded. Open nodes and the
// selected one are remembered in this browser. Tables, columns and keys can
// be dragged into an editor, which pastes their name.

import { h } from './dom.js';
import { icon } from './icons.js';
import { storageGet, storageSet, markOrder } from './util.js';
import { openMenu } from './ui/menu.js';
import { spinner } from './ui/state.js';
import { on, emit } from './shell/events.js';
import { prefs } from './shell/prefs.js';
import { selection } from './shell/selection.js';
import { servers } from './shell/servers.js';
import { rootNode, childrenOf, walk } from './explorer/model.js';
import { contextItems, openLeaf } from './explorer/actions.js';
import { createFilterPanel } from './explorer/filter.js';

const OPEN_KEY = 'strata-studio:tree-open';
const SELECTED_KEY = 'strata-studio:tree-selected';
const MAX_OPEN = 500;
const INDENT = 16;
const DRAGGABLE = ['table', 'column', 'attribute'];

/** What a server's health check says when something is wrong, or null. */
function problemOf(name) {
  const s = servers.status(name);
  if (!s || (s.reachable && s.ready && s.state !== 'DEGRADED')) return null;
  return s.reachable ? { cls: 'warn', text: `Not ready${s.state ? ` (${s.state})` : ''}` } : { cls: 'bad', text: 'Unreachable' };
}

/** Which nodes a filter keeps, and which of them have to be open for it. */
function applyFilter(text) {
  const hits = new Set();
  const kept = new Set(['servers']);
  const opened = new Set();
  for (const { node, above } of walk(rootNode())) {
    const hit = node.kind !== 'placeholder' && node.kind !== 'servers' && node.label.toLowerCase().includes(text);
    if (hit) { hits.add(node.id); for (const id of above) { kept.add(id); opened.add(id); } }
    if (hit || above.some(id => hits.has(id))) kept.add(node.id);
  }
  return { kept, opened, none: !hits.size };
}

export function createTree() {
  const last = storageGet(OPEN_KEY, null);
  const open = new Set(Array.isArray(last) ? last : ['servers']);
  const host = h('div', { class: 'tree', id: 'tree', role: 'tree', 'aria-label': 'Object Explorer' });
  const scroller = h('div', { class: 'explorer-scroll' }, host);
  const panel = createFilterPanel({ apply: text => setFilter(text), closed: () => focusSelected() });
  const el = h('div', { class: 'explorer', dataset: { scope: 'explorer' } }, panel.el, scroller);
  let selectedId = null;
  let wanted = null;          // selected last time, and not loaded yet
  let rows = [];              // [{ node, el, level }], from top to bottom
  let byId = new Map();
  let byEl = new WeakMap();
  let filter = null;          // { text, toggled: ids opened or closed by hand, kept, opened, none }
  let hovered = null;

  const saveOpen = () => storageSet(OPEN_KEY, [...open].slice(0, MAX_OPEN));
  const nodeOf = id => (byId.get(id) || {}).node || null;
  const isOpen = id => (filter ? filter.opened.has(id) !== filter.toggled.has(id) : open.has(id));

  // ---------------------------------------------------------------------------
  // Drawing

  function mark(node) {
    const p = node.kind === 'server' ? problemOf(node.server) : null;
    return p && h('span', { class: ['tree-status', p.cls], role: 'img', 'aria-label': p.text, 'data-tip': p.text }, icon('warning', { size: 15 }));
  }

  function toggleMark(node, isOpened) {
    const busy = node.kind === 'server' && servers.isLoading(node.server);
    return h('span', { class: 'tree-toggle', 'aria-hidden': 'true' }, busy ? spinner() : icon(isOpened ? 'caret-down' : 'caret-right', { size: 14 }));
  }

  function drawRow(node, level) {
    const opened = Boolean(node.children) && isOpen(node.id);
    const row = h('div', {
      class: ['tree-row', node.kind === 'placeholder' ? 'placeholder' : ''], role: 'treeitem', 'aria-level': level, tabindex: -1,
      'aria-expanded': node.children ? String(opened) : null, 'aria-selected': 'false', draggable: DRAGGABLE.includes(node.kind) ? 'true' : null,
    },
    node.children ? toggleMark(node, opened) : null,
    h('span', { class: 'tree-label' }, node.icon ? icon(node.icon, { size: 18 }) : null, h('span', { class: 'tree-name' }, markOrder(node.label)),
      node.count === undefined ? null : h('span', {}, ` (${node.count})`), node.extra ? h('span', { class: 'tree-extra' }, ` ${node.extra}`) : null, mark(node)));
    row.style.setProperty('--indent', `${(level - 1) * INDENT}px`);
    return row;
  }

  function collect(node, level) {
    const row = { node, level, el: drawRow(node, level) };
    rows.push(row);
    byId.set(node.id, row);
    byEl.set(row.el, row);
    if (!node.children || !isOpen(node.id)) return;
    for (const c of childrenOf(node)) if (!filter || filter.kept.has(c.id)) collect(c, level + 1);
  }

  function draw() {
    const hadFocus = host.contains(document.activeElement);
    if (filter) Object.assign(filter, applyFilter(filter.text));
    rows = [];
    byId = new Map();
    byEl = new WeakMap();
    collect(rootNode(), 1);
    if (filter && filter.none) rows.push({ level: 2, node: { id: 'none', kind: 'placeholder' }, el: drawRow({ kind: 'placeholder', label: 'No objects match the filter.' }, 2) });
    host.replaceChildren(...rows.map(r => r.el));
    const lost = selectedId && !byId.has(selectedId);
    if (lost) selectedId = nearestTo(selectedId);
    paintSelected(true);
    if (hadFocus) focusSelected();
    if (lost) selection.set(nodeOf(selectedId));
    if (wanted && byId.has(wanted)) select(wanted, { focus: false });
  }

  /** The node to select when the selected one is gone: what held it. */
  function nearestTo(id) {
    while (id && !byId.has(id)) id = id.includes('/') ? id.slice(0, id.lastIndexOf('/')) : null;
    return id || 'servers';
  }

  function paintSelected(yes) {
    const row = byId.get(selectedId);
    if (row) row.el.setAttribute('aria-selected', String(yes));
    (row || rows[0]).el.tabIndex = yes ? 0 : -1;
  }

  const focusSelected = () => (byId.get(selectedId) || rows[0]).el.focus({ preventScroll: true });

  // ---------------------------------------------------------------------------
  // Acting

  function select(id, { focus = true } = {}) {
    const row = byId.get(id);
    if (!row || row.node.kind === 'placeholder') return;
    wanted = null;
    const changed = id !== selectedId;
    paintSelected(false);
    selectedId = id;
    paintSelected(true);
    if (focus) focusSelected();
    row.el.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    if (!changed) return;
    storageSet(SELECTED_KEY, id);
    selection.set(row.node);
  }

  function setOpen(node, yes) {
    if (yes === isOpen(node.id)) return;
    flip(node.id);
    draw();
    if (yes && node.kind === 'server') servers.connect(node.server);
  }

  /** What is opened or closed under a filter is forgotten with the filter. */
  function flip(id) {
    const set = filter ? filter.toggled : open;
    if (!set.delete(id)) set.add(id);
    if (!filter) saveOpen();
  }

  /** Expands or collapses; an only child is expanded and selected with it. */
  function toggle(node) {
    const yes = !isOpen(node.id);
    setOpen(node, yes);
    if (!yes || !prefs.get('explorer.autoExpand')) return;
    const kids = childrenOf(node);
    if (kids.length !== 1 || !kids[0].children || !byId.has(kids[0].id)) return;
    select(kids[0].id);
    if (!isOpen(kids[0].id)) toggle(kids[0]);
  }

  const activate = node => (node.children ? toggle(node) : openLeaf(node));

  /** Closes a node and everything below it; a closed one closes its parent. */
  function collapse(node) {
    const top = node.children && isOpen(node.id) ? node : nodeOf(node.parentId);
    if (!top) return;
    for (const { node: n } of walk(top)) if (n.children && isOpen(n.id)) flip(n.id);
    draw();
    select(top.id);
  }

  function showMenu(at) {
    const row = byId.get(selectedId);
    if (!row) return;
    const r = row.el.getBoundingClientRect();
    openMenu(contextItems(row.node), { ...(at || { x: Math.max(r.left, scroller.getBoundingClientRect().left) + 40, y: r.bottom - 3 }), returnFocus: row.el });
  }

  /** Where a key moves the selection to, or null. */
  function target(key, i) {
    const { node, level } = rows[i];
    switch (key) {
      case 'ArrowDown': return rows[i + 1];
      case 'ArrowUp': return rows[i - 1];
      case 'Home': return rows[0];
      case 'End': return rows[rows.length - 1];
      case 'ArrowRight': return rows[i + 1] && rows[i + 1].level > level ? rows[i + 1] : null;
      case 'ArrowLeft': return byId.get(node.parentId);
      default: return null;
    }
  }

  function onKey(e) {
    if (e.altKey || e.ctrlKey || e.metaKey) return;
    const i = Math.max(0, rows.findIndex(r => r.node.id === selectedId));
    const { node } = rows[i];
    const opened = Boolean(node.children) && isOpen(node.id);
    if (e.key === 'Enter' || e.key === ' ') activate(node);
    else if (e.key === 'ContextMenu' || (e.key === 'F10' && e.shiftKey)) showMenu();
    else if (e.key === 'ArrowLeft' && e.shiftKey) collapse(node);
    else if (e.key === 'ArrowRight' && node.children && !opened) toggle(node);
    else if (e.key === 'ArrowLeft' && opened) setOpen(node, false);
    else if (['ArrowDown', 'ArrowUp', 'ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) { const t = target(e.key, i); if (t) select(t.node.id); }
    else return;
    e.preventDefault();
  }

  function hover(row) {
    if (row === hovered) return;
    hovered = row;
    const node = row && row.node.kind !== 'placeholder' ? row.node : null;
    // A name that does not fit can also be read without scrolling sideways.
    if (row) nameInTitle(row.el, row.el.querySelector('.tree-label'));
    emit('hover', node);
  }

  function nameInTitle(el, label) {
    const cut = label.getBoundingClientRect().right > scroller.getBoundingClientRect().right;
    if (cut) el.title = label.textContent; else el.removeAttribute('title');
  }

  const rowAt = e => byEl.get(e.target instanceof Element ? e.target.closest('.tree-row') : null) || null;
  const onToggle = e => Boolean(e.target.closest('.tree-toggle'));

  host.addEventListener('keydown', onKey);
  host.addEventListener('click', e => { const r = rowAt(e); if (!r) return; select(r.node.id); if (onToggle(e)) toggle(r.node); });
  host.addEventListener('dblclick', e => { const r = rowAt(e); if (r && !onToggle(e) && r.node.kind !== 'placeholder') activate(r.node); });
  host.addEventListener('contextmenu', e => {
    const r = rowAt(e);
    if (!r) return;
    e.preventDefault();
    select(r.node.id);
    if (r.node.kind !== 'placeholder') showMenu(e.clientX || e.clientY ? { x: e.clientX, y: e.clientY } : null);
  });
  host.addEventListener('pointerover', e => hover(rowAt(e)));
  host.addEventListener('pointerleave', () => hover(null));
  host.addEventListener('dragstart', e => {
    const r = rowAt(e);
    if (!r) return;
    e.dataTransfer.setData('text/plain', r.node.label);
    e.dataTransfer.effectAllowed = 'copy';
  });

  // ---------------------------------------------------------------------------
  // Following the stores

  const reselect = () => { const n = nodeOf(selectedId); if (n) selection.set(n); };
  const problems = new Map();
  const offs = [
    on('connections', list => {
      draw();
      for (const c of list) if (open.has(`srv:${c.name}`)) servers.connect(c.name);
      reselect();
    }),
    on('server', ({ name }) => {
      draw();
      // Panels need the new data of the selected object, not the loading state.
      const n = nodeOf(selectedId);
      if (n && n.server === name && !servers.isLoading(name)) reselect();
    }),
    on('status', ({ name }) => {
      const p = (problemOf(name) || {}).text;
      if (p !== problems.get(name)) { problems.set(name, p); draw(); }
    }),
    on('disconnect', ({ name }) => { open.delete(`srv:${name}`); saveOpen(); }),
    prefs.subscribe('explorer.', draw),
  ];

  function setFilter(text) {
    const q = text.trim().toLowerCase();
    filter = q ? { text: q, toggled: new Set() } : null;
    el.classList.toggle('filtered', Boolean(filter));
    if (filter) host.setAttribute('aria-description', `Filtered by "${text.trim()}"`); else host.removeAttribute('aria-description');
    draw();
  }

  function endFilter() {
    panel.reset();
    setFilter('');
  }

  const api = {
    el, select, setFilter,
    focus: focusSelected,
    toggleFilterPanel: () => panel.toggle(),
    expandServer(name) {
      const id = `srv:${name}`;
      if (filter && !byId.has(id)) endFilter();
      if (!isOpen('servers')) flip('servers');
      if (!isOpen(id)) flip(id);
      draw();
      return servers.connect(name);
    },
    reveal(id, above) {
      if (filter) endFilter();
      for (const a of above) open.add(a);
      saveOpen();
      draw();
      select(id, { focus: false });
      const row = byId.get(id);
      if (row) row.el.scrollIntoView({ block: 'center', inline: 'nearest' });
      return Boolean(row);
    },
    restore() {
      const id = storageGet(SELECTED_KEY, null);
      const c = typeof id === 'string' && servers.list().find(x => `${id}/`.startsWith(`srv:${x.name}/`));
      if (!c || !open.has('servers')) return false;
      select(`srv:${c.name}`, { focus: false });
      wanted = byId.has(id) ? null : id;
      if (!wanted) select(id, { focus: false });
      return true;
    },
    dispose() { for (const off of offs) off(); },
  };
  draw();
  return api;
}
