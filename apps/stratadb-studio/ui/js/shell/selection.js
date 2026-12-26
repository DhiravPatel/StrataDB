// The object selected in the Object Explorer, and panels that follow it.
//
//   selection.get()  → node or null        selection.set(node)
//
// A node is { id, kind, icon, label, server, table?, data?, parentId? }; its
// kinds are listed in js/explorer/model.js.
//
//   selectionPanel(async node => nodes)    a view that renders for the selected
//   node: only while visible, again on each change, dropping stale results.

import { h, replace } from '../dom.js';
import { loading, errorBox } from '../ui/state.js';
import { on, emit } from './events.js';

let current = null;

export const selection = {
  get: () => current,
  set(node) {
    current = node;
    emit('selection', node);
    emit('commands');
  },
};

export function selectionPanel(render, { cls = '' } = {}) {
  const el = h('div', { class: `follow-panel ${cls}`.trim() });
  let turn = 0;
  let stale = true;
  let visible = false;
  const update = async () => {
    stale = false;
    turn += 1;
    const mine = turn;
    const wait = setTimeout(() => { if (mine === turn) replace(el, loading()); }, 120);
    let out;
    try { out = await render(current); } catch (e) { out = errorBox(e, { onRetry: update }); }
    clearTimeout(wait);
    if (mine === turn) replace(el, out);
  };
  const changed = () => { stale = true; if (visible) update(); };
  const offs = [on('selection', changed)];
  return {
    el,
    refresh: update,
    shown() { visible = true; if (stale) update(); },
    hidden() { visible = false; },
    dispose() { turn += 1; for (const off of offs) off(); },
  };
}
