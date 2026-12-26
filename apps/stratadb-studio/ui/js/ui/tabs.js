// A plain tab strip with its panels, for tabs inside a panel or a dialog
// (the workspace's dockable tabs are js/shell/dock.js).
//
//   const t = createTabs({ label: 'Dashboard', tabs: [
//     { id: 'activity', label: 'Activity', el: node },
//     { id: 'state', label: 'State', render: () => node },   built when first shown
//   ], active: 'state', onSelect: id => {} });
//   parent.append(t.el);  t.select('activity');  t.active;  t.markError('state', true)

import { h, uid } from '../dom.js';

export function createTabs({ tabs, active, onSelect, label, extra }) {
  const items = new Map();
  let current = null;
  const strip = h('div', { class: 'tabs', role: 'tablist', 'aria-label': label });
  const body = h('div', { class: 'tabs-body' });

  function select(id, { focus = false } = {}) {
    const t = items.get(id);
    if (!t) return;
    if (t.def.render && !t.panel.firstChild) t.panel.append(t.def.render());
    current = id;
    for (const [k, x] of items) {
      x.btn.setAttribute('aria-selected', String(k === id));
      x.btn.tabIndex = k === id ? 0 : -1;
      x.panel.hidden = k !== id;
    }
    if (focus) t.btn.focus();
    if (onSelect) onSelect(id);
  }

  tabs.forEach((def, i) => {
    const tid = uid('tab');
    const panel = h('div', { class: 'tabs-panel', role: 'tabpanel', id: `${tid}-p`, 'aria-labelledby': tid, hidden: true }, def.el || null);
    const btn = h('button', { class: 'tabs-tab', type: 'button', role: 'tab', id: tid, 'aria-controls': `${tid}-p`, onclick: () => select(def.id) }, def.label);
    btn.addEventListener('keydown', e => {
      const n = { ArrowRight: i + 1, ArrowLeft: i - 1, Home: 0, End: tabs.length - 1 }[e.key];
      if (n === undefined) return;
      e.preventDefault();
      select(tabs[(n + tabs.length) % tabs.length].id, { focus: true });
    });
    items.set(def.id, { def, btn, panel });
    strip.append(btn);
    body.append(panel);
  });
  if (extra) strip.append(h('span', { class: 'grow' }), extra);
  const el = h('div', { class: 'tabs-host' }, strip, body);
  select(items.has(active) ? active : tabs[0].id);
  return {
    el, select,
    get active() { return current; },
    panel: id => items.get(id).panel,
    markError(id, on) { items.get(id).btn.classList.toggle('has-error', on); },
  };
}
