// Notifications at the bottom right: a coloured bar with an icon, the text
// and a close button. Errors stay longer and are announced at once.
//
//   toast('Server saved.', 'ok');   toast('Save failed: …', 'bad');
//
// kinds: 'info' (default), 'ok', 'warn', 'bad'. At most 5 are shown, the same
// text only once.

import { h } from '../dom.js';
import { icon } from '../icons.js';
import { topModal } from './layers.js';

const MAX = 5;
const SHOW_MS = { info: 4000, ok: 3000, warn: 6000, bad: 9000 };
const ICONS = { info: 'info', ok: 'success', warn: 'warning', bad: 'error' };
let host = null;

/** Keep toasts above, and clickable next to, an open modal dialog. */
export function rehostToasts() {
  if (host) (topModal() || document.body).append(host);
}

export function toast(text, kind = 'info') {
  if (!host) host = h('div', { class: 'toasts', role: 'region', 'aria-label': 'Notifications' });
  rehostToasts();
  for (const old of [...host.childNodes]) if (old.dataset.says === `${kind} ${text}`) old.remove(); // the same again: only once
  let timer = 0;
  const close = () => { clearTimeout(timer); el.remove(); };
  const arm = () => { clearTimeout(timer); timer = setTimeout(close, SHOW_MS[kind] || SHOW_MS.info); };
  const el = h('div', { class: ['toast', kind], role: kind === 'bad' ? 'alert' : 'status', 'data-says': `${kind} ${text}` },
    icon(ICONS[kind] || 'info'), h('div', { class: 'toast-text' }, text),
    h('button', { class: 'toast-close', type: 'button', 'aria-label': 'Close notification', onclick: close }, icon('close', { size: 18 })));
  el.addEventListener('pointerenter', () => clearTimeout(timer));
  el.addEventListener('pointerleave', arm);
  host.append(el);
  while (host.childNodes.length > MAX) host.firstChild.remove();
  arm();
  return close;
}

/** Copy text and say so; what: null for a caller that says it itself. True when it worked. */
export async function copyText(text, what = 'Copied to the clipboard.') {
  try {
    await navigator.clipboard.writeText(text);
    if (what) toast(what, 'ok');
    return true;
  } catch {
    toast('Copy failed: the browser refused access to the clipboard.', 'bad');
    return false;
  }
}
