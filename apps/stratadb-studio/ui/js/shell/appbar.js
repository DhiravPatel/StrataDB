// The application bar: logo, menus (built from the command registry) and,
// when the studio has a password, the account menu.

import { h } from '../dom.js';
import { icon } from '../icons.js';
import { createMenuBar, openMenu } from '../ui/menu.js';
import { commands } from './commands.js';

const MENUS = [['File', 'file'], ['Object', 'object'], ['Tools', 'tools'], ['Help', 'help']];

export function createAppbar(session) {
  const bar = h('div', { class: 'menubar', role: 'menubar', 'aria-label': 'Main menu' });
  createMenuBar(bar, MENUS.map(([label, name]) => ({ label, items: () => commands.menu(name) })));
  const account = session.auth_required
    ? h('button', { class: 'menubar-item', type: 'button', 'aria-haspopup': 'menu', onclick: () => openMenu([commands.item('session.logout')], { anchor: account }) }, icon('role', { size: 18 }), 'Signed in', icon('caret-down', { size: 18 }))
    : null;
  return h('header', { class: 'appbar' },
    h('div', { class: 'brand' }, h('img', { src: '/assets/favicon.svg', alt: '', width: 18, height: 18 }), h('span', {}, 'Strata', h('strong', {}, 'Studio'))),
    bar, h('span', { class: 'grow' }), account);
}
