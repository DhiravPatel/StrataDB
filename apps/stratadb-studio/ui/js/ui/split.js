// Resizable panes.
//
//   const s = createSplit({ dir: 'row', first, second, size: 280, min: 160, key: 'history', label: 'Resize the list' });
//   parent.append(s.el);  s.reset();
//
// dir 'row' puts the panes side by side, 'column' one above the other. size
// is the first pane in pixels, or a fraction (0..1) of the whole; with `key`
// it is remembered in this browser. Drag the line, or focus it and use the
// arrow keys; double-click resets it.
//
// makeSplitter is the bare line, for components with their own layout.

import { h } from '../dom.js';
import { storageGet, storageSet, clamp } from '../util.js';

const STEP = 24;

/** onDrag(delta, start) gets the distance in pixels from where the drag began. */
export function makeSplitter({ dir, label, onStart, onDrag, onEnd, onReset }) {
  const row = dir === 'row';
  const el = h('div', { class: ['splitter', dir], role: 'separator', tabindex: 0, 'aria-orientation': row ? 'vertical' : 'horizontal', 'aria-label': label });
  const at = e => (row ? e.clientX : e.clientY);
  el.addEventListener('pointerdown', e => {
    if (e.button !== 0) return;
    e.preventDefault();
    el.setPointerCapture(e.pointerId);
    const from = at(e);
    const start = onStart();
    const move = ev => onDrag(at(ev) - from, start);
    const up = () => {
      el.removeEventListener('pointermove', move);
      el.removeEventListener('pointerup', up);
      el.removeEventListener('pointercancel', up);
      if (onEnd) onEnd();
    };
    el.addEventListener('pointermove', move);
    el.addEventListener('pointerup', up);
    el.addEventListener('pointercancel', up);
  });
  el.addEventListener('keydown', e => {
    const d = { [row ? 'ArrowLeft' : 'ArrowUp']: -STEP, [row ? 'ArrowRight' : 'ArrowDown']: STEP }[e.key];
    if (!d) return;
    e.preventDefault();
    onDrag(d, onStart());
    if (onEnd) onEnd();
  });
  if (onReset) el.addEventListener('dblclick', onReset);
  return el;
}

export function createSplit({ dir = 'row', first, second, size = 0.5, min = 80, key, label = 'Resize' }) {
  const row = dir === 'row';
  const store = key && `strata-studio:split:${key}`;
  const a = h('div', { class: 'split-pane first' }, first);
  const b = h('div', { class: 'split-pane second' }, second);
  const el = h('div', { class: ['split', dir] });
  const extent = () => (row ? el.offsetWidth : el.offsetHeight);
  let now = store ? storageGet(store, size) : size;
  const apply = () => { a.style.flexBasis = now <= 1 ? `${(now * 100).toFixed(2)}%` : `${Math.round(now)}px`; };
  const set = px => {
    const total = extent();
    const v = clamp(px, min, Math.max(min, total - min));
    now = size <= 1 && total ? v / total : v;
    apply();
  };
  const reset = () => { now = size; apply(); if (store) storageSet(store, now); };
  const line = makeSplitter({
    dir, label,
    onStart: () => (row ? a.offsetWidth : a.offsetHeight),
    onDrag: (d, from) => set(from + d),
    onEnd: () => { if (store) storageSet(store, now); },
    onReset: reset,
  });
  el.append(a, line, b);
  apply();
  return { el, reset, setSize: set };
}
