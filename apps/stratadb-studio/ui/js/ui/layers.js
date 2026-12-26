// Where floating elements (menus, tooltips, toasts, select lists) attach.
//
// A modal <dialog> lives in the browser's top layer and makes the rest of
// the page inert, so anything that must appear over it has to be its child.
//
//   floatHost(anchor)   the dialog around `anchor`, or <body>
//   topModal()          the modal dialog on top, or null
//   placeNear(el, rect) position a fixed element next to a rectangle, on screen

import { clamp } from '../util.js';

const MARGIN = 4;

export function floatHost(anchor) {
  return (anchor && anchor.closest('dialog')) || document.body;
}

export function topModal() {
  const open = [...document.querySelectorAll('dialog.modal[open]')];
  return open[open.length - 1] || null;
}

/** side: 'bottom' (default), 'right' or 'top'; flips when there is no room. */
export function placeNear(el, r, { side = 'bottom', gap = 0, align = 'start' } = {}) {
  const w = el.offsetWidth, ht = el.offsetHeight;
  const vw = window.innerWidth, vh = window.innerHeight;
  let left, top, used = side;
  if (side === 'right') {
    left = r.right + gap;
    top = r.top + (align === 'center' ? (r.height - ht) / 2 : 0);
    if (left + w > vw - MARGIN) { left = r.left - w - gap; used = 'left'; }
  } else {
    left = align === 'center' ? r.left + (r.width - w) / 2 : r.left;
    const below = r.bottom + gap, above = r.top - ht - gap;
    const fitsBelow = below + ht <= vh - MARGIN;
    if (side === 'top' ? above >= MARGIN : !fitsBelow && above >= MARGIN) { top = above; used = 'top'; }
    else { top = below; used = 'bottom'; }
  }
  el.style.left = `${Math.round(clamp(left, MARGIN, Math.max(MARGIN, vw - w - MARGIN)))}px`;
  el.style.top = `${Math.round(clamp(top, MARGIN, Math.max(MARGIN, vh - ht - MARGIN)))}px`;
  return used;
}
