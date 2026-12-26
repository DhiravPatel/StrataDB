// Dark tooltips on every element with data-tip (one listener for the page).
//
//   h('button', { 'data-tip': 'Refresh', 'data-tip-keys': 'F5', 'data-tip-side': 'right' })
//
// data-tip-note adds a second line, used for "why is this disabled". Buttons
// made with js/ui/button.js set these attributes for you.

import { h } from '../dom.js';
import { floatHost, placeNear } from './layers.js';
import { keyCaps } from './keys.js';
import { clamp, markOrder } from '../util.js';

const DELAY_MS = 400;
const MODIFIERS = ['Shift', 'Alt', 'Control', 'Meta'];
const ARROW = 9;     // least distance of the arrow from a corner, in pixels
let tip = null;
let owner = null;    // the element of the tip on screen
let waiting = null;  // the element whose tip is about to show
let timer = 0;

/** Hides the tip on screen and forgets the one that is due. */
export function hideTooltip() {
  clearTimeout(timer);
  if (tip) tip.remove();
  tip = owner = waiting = null;
}

function show(el) {
  hideTooltip();
  const text = el.dataset.tip;
  if (!text || !el.getClientRects().length) return; // hidden or removed meanwhile
  owner = el;
  tip = h('div', { class: 'tooltip', role: 'tooltip' },
    h('div', { class: 'tooltip-line' }, markOrder(text), el.dataset.tipKeys ? keyCaps(el.dataset.tipKeys) : null),
    el.dataset.tipNote ? h('div', { class: 'tooltip-note' }, markOrder(el.dataset.tipNote)) : null);
  floatHost(el).append(tip);
  const r = el.getBoundingClientRect();
  tip.dataset.side = placeNear(tip, r, { side: el.dataset.tipSide || 'bottom', gap: 7, align: 'center' });
  // Near the edge of the window the tip is moved in; its arrow stays at the element.
  const t = tip.getBoundingClientRect();
  tip.style.setProperty('--arrow-x', `${clamp(r.left + r.width / 2 - t.left, ARROW, t.width - ARROW)}px`);
  tip.style.setProperty('--arrow-y', `${clamp(r.top + r.height / 2 - t.top, ARROW, t.height - ARROW)}px`);
}

function later(el) {
  if (el === owner || el === waiting) return;
  hideTooltip();
  waiting = el;
  timer = setTimeout(() => show(el), DELAY_MS);
}

const tipped = target => (target instanceof Element ? target.closest('[data-tip]') : null);

export function initTooltips() {
  document.addEventListener('pointerover', e => {
    const el = tipped(e.target);
    if (el && e.pointerType !== 'touch') later(el); else hideTooltip();
  });
  document.addEventListener('focusin', e => {
    const el = tipped(e.target);
    if (el && el.matches(':focus-visible')) later(el);
  });
  // In a menu the focus follows the pointer, so the tip may already belong to the next item.
  document.addEventListener('focusout', e => {
    const el = tipped(e.target);
    if (el && (el === owner || el === waiting)) hideTooltip();
  });
  document.addEventListener('pointerdown', hideTooltip, true);
  document.addEventListener('keydown', e => { if (!MODIFIERS.includes(e.key)) hideTooltip(); }, true);
  window.addEventListener('blur', hideTooltip);
}
