// The path of the object under the pointer, or of the selected one while the
// Object Explorer has the focus, in a dark strip at the bottom left.
// Preferences: browser.breadcrumbs, and browser.breadcrumbComment for the
// comment of the object.
// A node gives its path as node.path: ['Servers', 'local', 'Databases', …].

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { markOrder } from '../util.js';
import { on } from './events.js';
import { prefs } from './prefs.js';
import { selection } from './selection.js';
import { workspace } from './workspace.js';

export function createBreadcrumbs() {
  const el = h('div', { class: 'breadcrumbs', 'aria-hidden': 'true', hidden: true });
  let hovered = null;
  let focused = false;
  const paint = () => {
    const n = hovered || (focused ? selection.get() : null);
    el.hidden = !prefs.get('browser.breadcrumbs') || !n || !n.path || workspace.current !== 'default';
    if (el.hidden) return;
    const comment = prefs.get('browser.breadcrumbComment') && n.data && n.data.doc;
    replace(el,
      h('div', { class: 'crumbs' }, icon('workspace', { size: 16 }), n.path.map((label, i) => [i ? icon('caret-right', { size: 14 }) : null, h('span', {}, markOrder(label))])),
      comment ? h('div', { class: 'crumbs' }, icon('comment', { size: 16 }), h('span', {}, comment)) : null);
  };
  on('hover', n => { hovered = n; paint(); });
  on('selection', paint);
  document.addEventListener('focusin', e => {
    const now = Boolean(e.target instanceof Element && e.target.closest('[data-scope="explorer"]'));
    if (now !== focused) { focused = now; paint(); }
  });
  on('tab', paint);
  prefs.subscribe('browser.', paint);
  return el;
}
