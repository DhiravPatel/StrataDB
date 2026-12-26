// Joined buttons of which one is chosen, as a radio group.
//
//   const t = createToggles({ label: 'Log Format', options: [['text', 'Text'], ['json', 'JSON']], value: 'text', onChange: value => {} });
//   el.append(t.el);  t.get()  t.set('json')  t.setEnabled(false)
//
// A third entry of an option says why it cannot be chosen. In a form it is the
// control of a field: { type: 'custom', control: createToggles({ … }) }.

import { h } from '../dom.js';
import { icon } from '../icons.js';

export function createToggles({ options, value, label, onChange = null }) {
  let current = value;
  const el = h('div', { class: 'toggles', role: 'radiogroup', 'aria-label': label });
  const items = options.map(([v, text, why]) => {
    const b = h('button', { class: 'toggle', type: 'button', role: 'radio', 'aria-disabled': why ? 'true' : null, 'data-tip': why ? text : null, 'data-tip-note': why }, icon('check', { size: 19 }), text);
    b.addEventListener('click', () => { if (!why) choose(v); });
    el.append(b);
    return { v, b, why };
  });
  const paint = () => {
    for (const { v, b } of items) { b.setAttribute('aria-checked', String(v === current)); b.tabIndex = v === current ? 0 : -1; }
  };
  function choose(v) {
    if (v === current) return;
    current = v;
    paint();
    if (api.onChange) api.onChange(v);
  }
  el.addEventListener('keydown', e => {
    const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[e.key];
    if (!step) return;
    e.preventDefault();
    const able = items.filter(x => !x.why);
    const next = able[(able.findIndex(x => x.v === current) + step + able.length) % able.length];
    choose(next.v);
    next.b.focus();
  });
  paint();
  const api = { onChange, el, get: () => current, set: v => { current = v; paint(); }, setEnabled: on => { for (const x of items) x.b.disabled = !on; } };
  return api;
}
