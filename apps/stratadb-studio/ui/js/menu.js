// Menus: the menu bar (File, Object, Tools, Help) and context menus of the
// object explorer, in the desktop style of database admin tools. One menu
// is open at a time; keyboard: arrows move, Enter/Space activate, Escape
// closes and returns focus.
//
// An item is {label, icon, shortcut, disabled, onClick, children, separator}.
// Items may be given as a function returning the list, evaluated on open
// (so "disabled" follows the current selection).

import { h, replace } from './dom.js';
import { icon } from './icons.js';

let openMenu = null; // {el, close}

function closeOpen() {
  if (openMenu) openMenu.close();
}

document.addEventListener('mousedown', e => {
  if (openMenu && !openMenu.el.contains(e.target) && !(openMenu.anchor && openMenu.anchor.contains(e.target))) closeOpen();
});
window.addEventListener('blur', closeOpen);
window.addEventListener('resize', closeOpen);

function build(items, onDone) {
  const ul = h('ul', { class: 'menu', role: 'menu' });
  for (const it of items) {
    if (!it) continue;
    if (it.separator) {
      ul.append(h('li', { class: 'menu-sep', role: 'separator' }));
      continue;
    }
    const btn = h('button', {
      class: 'menu-item', type: 'button', role: 'menuitem', tabindex: -1,
      disabled: it.disabled || null,
      'aria-haspopup': it.children ? 'menu' : null,
    },
    h('span', { class: 'menu-ico' }, it.icon ? icon(it.icon) : null),
    h('span', { class: 'menu-label' }, it.label),
    h('span', { class: 'menu-shortcut' }, it.shortcut || (it.children ? '▸' : '')));
    const li = h('li', { role: 'none' }, btn);
    if (it.children) {
      const sub = build(typeof it.children === 'function' ? it.children() : it.children, onDone);
      sub.classList.add('submenu');
      li.append(sub);
      li.classList.add('has-sub');
    } else {
      btn.addEventListener('click', () => {
        if (it.disabled) return;
        onDone();
        if (it.onClick) it.onClick();
      });
    }
    ul.append(li);
  }
  ul.addEventListener('keydown', e => {
    const items = [...ul.querySelectorAll(':scope > li > .menu-item:not([disabled])')];
    const i = items.indexOf(document.activeElement);
    if (e.key === 'ArrowDown') { e.preventDefault(); (items[i + 1] || items[0])?.focus(); }
    else if (e.key === 'ArrowUp') { e.preventDefault(); (items[i - 1] || items[items.length - 1])?.focus(); }
    else if (e.key === 'ArrowRight' && document.activeElement?.parentElement?.classList.contains('has-sub')) {
      e.preventDefault();
      e.stopPropagation();
      document.activeElement.parentElement.querySelector('.submenu .menu-item:not([disabled])')?.focus();
    } else if (e.key === 'ArrowLeft' && ul.classList.contains('submenu')) {
      e.preventDefault();
      e.stopPropagation();
      ul.parentElement.querySelector(':scope > .menu-item')?.focus();
    } else if (e.key === 'Home') { e.preventDefault(); items[0]?.focus(); }
    else if (e.key === 'End') { e.preventDefault(); items[items.length - 1]?.focus(); }
  });
  return ul;
}

/** Open a menu at (x, y) (page coordinates) or below `anchor`. */
export function openMenuAt(items, { x, y, anchor, onClose } = {}) {
  closeOpen();
  const list = typeof items === 'function' ? items() : items;
  const host = h('div', { class: 'menu-host' });
  const close = () => {
    if (!openMenu || openMenu.el !== host) return;
    host.remove();
    openMenu = null;
    if (anchor) anchor.setAttribute('aria-expanded', 'false');
    if (onClose) onClose();
  };
  const menu = build(list, () => {
    close();
    if (anchor) anchor.focus();
  });
  host.append(menu);
  document.body.append(host);
  // Position within the viewport.
  const r = anchor ? anchor.getBoundingClientRect() : null;
  let left = r ? r.left : x;
  let top = r ? r.bottom : y;
  const mw = host.offsetWidth, mh = host.offsetHeight;
  if (left + mw > window.innerWidth - 4) left = Math.max(4, window.innerWidth - mw - 4);
  if (top + mh > window.innerHeight - 4) top = Math.max(4, (r ? r.top : y) - mh);
  host.style.left = `${left}px`;
  host.style.top = `${top}px`;
  host.addEventListener('keydown', e => {
    if (e.key === 'Escape' || e.key === 'Tab') {
      e.preventDefault();
      close();
      if (anchor) anchor.focus();
    }
  });
  openMenu = { el: host, anchor, close };
  if (anchor) anchor.setAttribute('aria-expanded', 'true');
  menu.querySelector('.menu-item:not([disabled])')?.focus();
  return close;
}

/** The application menu bar: [{label, items}] → <nav role="menubar">. */
export function createMenuBar(host, menus) {
  const buttons = [];
  replace(host, menus.map((m, i) => {
    const b = h('button', { class: 'menubar-item', type: 'button', role: 'menuitem', 'aria-haspopup': 'menu', 'aria-expanded': 'false', tabindex: i === 0 ? 0 : -1 }, m.label);
    const open = () => openMenuAt(m.items, { anchor: b });
    b.addEventListener('click', () => {
      if (openMenu && openMenu.anchor === b) closeOpen(); else open();
    });
    // Hovering across the bar while a menu is open switches menus.
    b.addEventListener('mouseenter', () => {
      if (openMenu && openMenu.anchor && openMenu.anchor !== b && buttons.includes(openMenu.anchor)) open();
    });
    b.addEventListener('keydown', e => {
      if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') { e.preventDefault(); open(); }
      if (e.key === 'ArrowRight') { e.preventDefault(); const n = buttons[(i + 1) % buttons.length]; n.focus(); if (openMenu) n.click(); }
      if (e.key === 'ArrowLeft') { e.preventDefault(); const n = buttons[(i - 1 + buttons.length) % buttons.length]; n.focus(); if (openMenu) n.click(); }
    });
    buttons.push(b);
    return b;
  }));
  host.setAttribute('role', 'menubar');
}

export { closeOpen as closeMenus };
