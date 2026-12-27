// What commands act on right now.
//
//   { node, server, tab, view, workspace, focus }
//
//   node       the object selected in the Object Explorer, or null
//   server     the server of the active tool tab when it has the focus, else
//              of the selected object, else the only registered one, or null
//   tab, view  the active tab ({ id, kind, server, title, view }) and its view
//   workspace  'default' or 'query'
//   focus      the part that has the keyboard: the nearest data-scope around
//              the focused element, for a menu that around the element that had
//              the focus before it, else the kind of the active tab

import { workspace } from './workspace.js';
import { selection } from './selection.js';
import { servers } from './servers.js';

const MENUS = '.menubar, .menu-host';
let before = null; // the scope that had the focus before a menu took it

document.addEventListener('focusin', e => {
  const part = e.target.closest(`[data-scope], ${MENUS}`);
  if (!part) before = null; else if (part.dataset.scope) before = part.dataset.scope;
});

export function focusScope() {
  const el = document.activeElement;
  const region = el instanceof Element ? el.closest('[data-scope]') : null;
  if (region) return region.dataset.scope;
  const tab = workspace.active();
  // The tab that had the focus may be closed by now.
  if (before && (before === 'explorer' || (tab && tab.kind === before)) && el instanceof Element && el.closest(MENUS)) return before;
  return (tab && tab.kind) || 'explorer';
}

export function buildContext() {
  const node = selection.get();
  const tab = workspace.active();
  const list = servers.list();
  const only = list.length === 1 ? list[0].name : null;
  const focus = focusScope();
  const ofTab = tab && tab.server && tab.kind === focus ? tab.server : null;
  return {
    node, tab, focus, view: tab ? tab.view : null, workspace: workspace.current,
    server: ofTab || (node && node.server) || (tab && tab.server) || only,
  };
}
