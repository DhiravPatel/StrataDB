// Menus: drop-down menus, context menus and the application menu bar.
//
//   openMenu(items, { anchor })            below a button
//   openMenu(items, { x, y })              at the pointer
//   contextMenu(el, event => items)        right-click, Shift+F10, menu key
//   createMenuBar(host, [{ label, items }])
//
// An item is { label, icon, shortcut, enabled, checked, onClick, children }
// or { separator: true }. enabled: true, false or the reason. children makes a
// submenu. `items` may be a function, evaluated when the menu opens.
// Keyboard: arrows, Home/End, Enter, Escape, and typing the first letter.

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { floatHost, placeNear } from './layers.js';
import { keyParts } from './keys.js';

let current = null;    // {el, anchor, close}
let byKeyboard = false; // was the last input a key? then the first item gets the focus

export function closeMenus() {
  if (current) current.close();
}

document.addEventListener('keydown', () => { byKeyboard = true; }, true);
document.addEventListener('pointerdown', e => {
  byKeyboard = false;
  if (current && !current.el.contains(e.target) && !(current.anchor && current.anchor.contains(e.target))) closeMenus();
}, true);
window.addEventListener('blur', closeMenus);
window.addEventListener('resize', closeMenus);

/** Drop empty entries, and separators that would start, end or repeat. */
function tidy(items) {
  const out = [];
  for (const it of items) {
    if (!it || (it.separator && (!out.length || out[out.length - 1].separator))) continue;
    out.push(it);
  }
  while (out.length && out[out.length - 1].separator) out.pop();
  return out;
}

const listOf = items => tidy((typeof items === 'function' ? items() : items) || []);

function menuItem(it, done) {
  const off = it.enabled === false || typeof it.enabled === 'string';
  const role = it.checked === undefined ? 'menuitem' : 'menuitemcheckbox';
  const btn = h('button', {
    class: 'menu-item', type: 'button', role, tabindex: -1,
    'aria-disabled': off ? 'true' : null, 'aria-haspopup': it.children ? 'menu' : null, 'aria-expanded': it.children ? 'false' : null,
    'aria-checked': it.checked === undefined ? null : String(Boolean(it.checked)),
    'data-tip': typeof it.enabled === 'string' ? it.enabled : null, 'data-tip-side': 'right',
  },
  it.checked !== undefined ? h('span', { class: 'menu-check' }, it.checked ? icon('check', { size: 16 }) : null) : null,
  it.icon ? icon(it.icon, { size: 18 }) : null,
  h('span', { class: 'menu-label' }, it.label),
  it.shortcut ? h('span', { class: 'menu-keys', 'aria-hidden': 'true' }, keyParts(it.shortcut).map(k => h('span', {}, k))) : null,
  it.children ? icon('caret-right', { size: 18, cls: 'menu-sub-caret' }) : null);
  if (!it.children) {
    btn.addEventListener('click', () => {
      if (off) return;
      done();
      if (it.onClick) it.onClick();
    });
  }
  return btn;
}

function buildMenu(items, done, name) {
  const ul = h('ul', { class: 'menu', role: 'menu', 'aria-label': name, tabindex: -1 });
  let openSub = null;
  const closeSub = () => { if (openSub) { openSub.menu.remove(); openSub.btn.setAttribute('aria-expanded', 'false'); openSub = null; } };
  const showSub = (li, btn, it, focus) => {
    if (openSub && openSub.btn === btn) { if (focus) focusItem(openSub.menu, 0); return; }
    closeSub();
    const menu = buildMenu(listOf(it.children), done, it.label);
    menu.classList.add('submenu');
    li.append(menu);
    placeNear(menu, btn.getBoundingClientRect(), { side: 'right' });
    btn.setAttribute('aria-expanded', 'true');
    openSub = { btn, menu };
    if (focus) focusItem(menu, 0);
  };
  for (const it of items) {
    if (it.separator) { ul.append(h('li', { class: 'menu-sep', role: 'separator' })); continue; }
    const btn = menuItem(it, done);
    const li = h('li', { role: 'none' }, btn);
    if (it.children) {
      btn.addEventListener('click', () => showSub(li, btn, it, false));
      li.addEventListener('pointerenter', () => showSub(li, btn, it, false));
      btn.addEventListener('keydown', e => {
        if (e.key === 'ArrowRight' || e.key === 'Enter' || e.key === ' ') { e.preventDefault(); e.stopPropagation(); showSub(li, btn, it, true); }
      });
    } else {
      li.addEventListener('pointerenter', closeSub);
    }
    btn.addEventListener('pointermove', () => { if (document.activeElement !== btn) btn.focus({ preventScroll: true }); });
    ul.append(li);
  }
  if (!items.length) ul.append(h('li', { role: 'none' }, h('button', { class: 'menu-item', type: 'button', role: 'menuitem', 'aria-disabled': 'true', tabindex: -1 }, h('span', { class: 'menu-label' }, 'No object selected'))));
  ul.addEventListener('keydown', e => menuKeys(e, ul));
  return ul;
}

const itemsOf = ul => [...ul.querySelectorAll(':scope > li > .menu-item')];

function focusItem(ul, i) {
  const all = itemsOf(ul);
  if (all.length) all[(i + all.length) % all.length].focus();
}

function menuKeys(e, ul) {
  const all = itemsOf(ul);
  const i = all.indexOf(document.activeElement);
  if (i < 0 && document.activeElement !== ul) return;
  if (e.key === 'ArrowDown') focusItem(ul, i + 1);
  else if (e.key === 'ArrowUp') focusItem(ul, i < 0 ? -1 : i - 1);
  else if (e.key === 'Home') focusItem(ul, 0);
  else if (e.key === 'End') focusItem(ul, -1);
  else if (e.key === 'ArrowLeft' && ul.classList.contains('submenu')) ul.parentElement.querySelector(':scope > .menu-item').focus();
  else if (e.key.length === 1 && e.key !== ' ' && !e.ctrlKey && !e.metaKey && !e.altKey) {
    const order = [...all.slice(i + 1), ...all.slice(0, i + 1)];
    const hit = order.find(b => b.textContent.trim().toLowerCase().startsWith(e.key.toLowerCase()));
    if (hit) hit.focus();
  } else return;
  e.preventDefault();
  e.stopPropagation();
}

/** Opens a menu and returns a function that closes it. */
export function openMenu(items, { x, y, anchor, onClose, returnFocus } = {}) {
  closeMenus();
  const back = returnFocus || anchor || document.activeElement;
  const host = h('div', { class: 'menu-host' });
  const close = () => {
    if (!current || current.el !== host) return;
    current = null;
    host.remove();
    if (anchor) anchor.setAttribute('aria-expanded', 'false');
    if (onClose) onClose();
  };
  const refocus = () => { if (back && back.isConnected && back.focus) back.focus({ preventScroll: true }); };
  const name = anchor ? anchor.getAttribute('aria-label') || anchor.textContent.trim() : 'Context menu';
  const menu = buildMenu(listOf(items), () => { close(); refocus(); }, name);
  host.append(menu);
  floatHost(anchor || back).append(host);
  const r = anchor ? anchor.getBoundingClientRect() : { left: x, right: x, top: y, bottom: y, width: 0, height: 0 };
  placeNear(host, r);
  host.addEventListener('keydown', e => {
    if (e.key !== 'Escape' && e.key !== 'Tab') return;
    e.preventDefault();
    e.stopPropagation();
    close();
    refocus();
  });
  current = { el: host, anchor, close };
  if (anchor) anchor.setAttribute('aria-expanded', 'true');
  if (byKeyboard) focusItem(menu, 0); else menu.focus({ preventScroll: true });
  return close;
}

/** Attach a context menu; itemsFor(event) returns the items or nothing. */
export function contextMenu(el, itemsFor) {
  el.addEventListener('contextmenu', e => {
    const items = itemsFor(e);
    if (!items || !items.length) return;
    e.preventDefault();
    e.stopPropagation();
    const byKey = e.clientX === 0 && e.clientY === 0;
    const r = (e.target instanceof Element ? e.target : el).getBoundingClientRect();
    openMenu(items, byKey ? { x: r.left + 12, y: r.bottom } : { x: e.clientX, y: e.clientY });
  });
}

/** The application menu bar; `menus` = [{ label, items }]. */
export function createMenuBar(host, menus) {
  const buttons = menus.map((m, i) => {
    const b = h('button', { class: 'menubar-item', type: 'button', role: 'menuitem', 'aria-haspopup': 'menu', 'aria-expanded': 'false', tabindex: i ? -1 : 0 },
      m.label, icon('caret-down', { size: 18 }));
    const isOpen = () => current && current.anchor === b;
    const open = () => openMenu(m.items, { anchor: b });
    const go = d => {
      const wasOpen = Boolean(current);
      const n = buttons[(i + d + buttons.length) % buttons.length];
      n.focus();
      if (wasOpen) n.dispatchEvent(new CustomEvent('menubar:open'));
    };
    b.addEventListener('menubar:open', open);
    b.addEventListener('click', () => (isOpen() ? closeMenus() : open()));
    b.addEventListener('pointerenter', () => { if (current && buttons.includes(current.anchor) && !isOpen()) open(); });
    b.addEventListener('keydown', e => {
      if (e.key === 'ArrowDown') { e.preventDefault(); open(); }
      if (e.key === 'ArrowRight') { e.preventDefault(); go(1); }
      if (e.key === 'ArrowLeft') { e.preventDefault(); go(-1); }
    });
    return b;
  });
  // Left and right inside an open menu move to the neighbouring menu.
  document.addEventListener('keydown', e => {
    if (!current || !buttons.includes(current.anchor) || !current.el.contains(document.activeElement)) return;
    const i = buttons.indexOf(current.anchor);
    const d = e.key === 'ArrowRight' ? 1 : e.key === 'ArrowLeft' ? -1 : 0;
    if (d) { e.preventDefault(); buttons[(i + d + buttons.length) % buttons.length].dispatchEvent(new CustomEvent('menubar:open')); }
  });
  host.setAttribute('role', 'menubar');
  replace(host, buttons);
  return { open: label => { const b = buttons[menus.findIndex(m => m.label === label)]; if (b) b.dispatchEvent(new CustomEvent('menubar:open')); } };
}
