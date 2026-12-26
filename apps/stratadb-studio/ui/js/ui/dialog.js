// Dialogs on the native <dialog> element.
//
//   const d = openDialog({ title: 'Register - Server', icon: 'server', body: node,
//     left: [button(...)], right: [button(...)], modal: false, width: 700, height: 550 });
//   d.close();  d.setError('…');  const done = d.busy('Saving…');  done();
//
//   if (await confirmDialog({ title: 'Remove Server', message: '…', confirmText: 'Remove', danger: true })) …
//   await infoDialog({ title: 'About', message: '…', details: node });
//
// Object dialogs (modal: false) float over the workspace: drag the title bar,
// resize at the corner, maximise with the button. Modal ones dim the page.
// Escape and the close button ask onBeforeClose() first. Focus returns to
// where it was. Every dialog removes itself from the page when it closes.

import { h, uid } from '../dom.js';
import { icon as drawIcon } from '../icons.js';
import { clamp } from '../util.js';
import { button, iconButton, setEnabled } from './button.js';
import { formError } from './field.js';
import { overlay } from './state.js';
import { rehostToasts } from './toast.js';
import { hideTooltip } from './tooltip.js';

function makeDraggable(dlg, bar) {
  bar.addEventListener('pointerdown', e => {
    if (e.button !== 0 || e.target.closest('button') || dlg.classList.contains('maximised')) return;
    const r = dlg.getBoundingClientRect();
    const dx = e.clientX - r.left, dy = e.clientY - r.top;
    bar.setPointerCapture(e.pointerId);
    const move = ev => {
      dlg.style.margin = '0';
      dlg.style.left = `${clamp(ev.clientX - dx, 60 - r.width, window.innerWidth - 60)}px`;
      dlg.style.top = `${clamp(ev.clientY - dy, 0, window.innerHeight - 32)}px`;
    };
    const up = () => { bar.removeEventListener('pointermove', move); bar.removeEventListener('pointerup', up); };
    bar.addEventListener('pointermove', move);
    bar.addEventListener('pointerup', up);
  });
}

export function openDialog({ title, icon, body, left = [], right = [], modal = true, width, height, maximise = !modal, onBeforeClose, onClosed, cls }) {
  const back = document.activeElement;
  const titleId = uid('dlg');
  const error = h('div', { class: 'dialog-error' });
  const maxBtn = maximise ? iconButton({ icon: 'maximise', label: 'Maximise', size: 'small', ghost: true, onClick: () => toggleMax() }) : null;
  const bar = h('header', { class: 'dialog-bar' },
    icon ? drawIcon(icon, { size: 18 }) : null, h('h2', { class: 'dialog-title', id: titleId }, title), maxBtn,
    iconButton({ icon: 'close', label: 'Close', size: 'small', ghost: true, onClick: () => api.close() }));
  const main = h('div', { class: 'dialog-body' }, body);
  const footer = left.length || right.length ? h('footer', { class: 'dialog-footer' }, left, h('span', { class: 'grow' }), right) : null;
  const dlg = h('dialog', { class: ['dialog', modal ? 'modal' : 'floating', cls], 'aria-labelledby': titleId }, bar, main, error, footer);
  if (width) dlg.style.width = `min(${width}px, calc(100vw - 24px))`;
  if (height) dlg.style.height = `min(${height}px, calc(100vh - 60px))`;

  function toggleMax() {
    const on = dlg.classList.toggle('maximised');
    maxBtn.replaceChildren(drawIcon(on ? 'restore' : 'maximise'));
    maxBtn.dataset.tip = on ? 'Restore' : 'Maximise';
    maxBtn.setAttribute('aria-label', maxBtn.dataset.tip);
  }

  let closing = false;
  const api = {
    el: dlg, body: main, footer,
    /** Resolves true when closed. force skips onBeforeClose. */
    async close({ force = false } = {}) {
      if (closing) return true;
      closing = true;
      if (!force && onBeforeClose && !(await onBeforeClose())) { closing = false; return false; }
      dlg.close();
      dlg.remove();
      rehostToasts();
      if (back && back.isConnected && back.focus) back.focus({ preventScroll: true });
      if (onClosed) onClosed();
      return true;
    },
    setError(text) { formError(error, text); },
    busy(text) { return overlay(main, text); },
  };
  dlg.addEventListener('cancel', e => { e.preventDefault(); api.close(); });
  dlg.addEventListener('keydown', e => { if (!modal && e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); api.close(); } });
  makeDraggable(dlg, bar);
  hideTooltip();
  document.body.append(dlg);
  if (modal) dlg.showModal(); else dlg.show();
  rehostToasts();
  const first = dlg.querySelector('[autofocus]') || main.querySelector('input:not([readonly]):not([disabled]), textarea, select, [role=combobox]') || (footer && footer.querySelector('.btn.primary, .btn.danger, .btn'));
  if (first) first.focus({ preventScroll: true });
  return api;
}

const messageBody = (message, details) => h('div', { class: 'dialog-message' },
  message ? h('div', { class: 'dialog-text' }, message) : null,
  details ? (details instanceof Node ? details : h('pre', { class: 'dialog-details' }, details)) : null);

/** Resolves true or false. typeToConfirm: the text that must be typed first. */
export function confirmDialog({ title, message, details, confirmText = 'Yes', cancelText = 'No', danger = false, typeToConfirm }) {
  return new Promise(resolve => {
    let answer = false;
    const why = `Type ${typeToConfirm} first.`;
    const yes = button({ label: confirmText, icon: 'check', kind: danger ? 'danger' : 'primary', enabled: typeToConfirm ? why : true, onClick: () => { answer = true; dlg.close(); } });
    const no = button({ label: cancelText, icon: 'close', onClick: () => dlg.close() });
    const body = messageBody(message, details);
    if (typeToConfirm) {
      const input = h('input', { class: 'input', type: 'text', autocomplete: 'off', spellcheck: 'false', 'aria-label': `Type ${typeToConfirm} to confirm` });
      input.addEventListener('input', () => setEnabled(yes, input.value === typeToConfirm || why));
      input.addEventListener('keydown', e => { if (e.key === 'Enter') { e.preventDefault(); yes.click(); } });
      body.append(h('div', { class: 'dialog-confirm' }, h('label', {}, 'Type ', h('code', {}, typeToConfirm), ' to confirm'), input));
    }
    const dlg = openDialog({ title, body, right: [no, yes], width: 600, onClosed: () => resolve(answer) });
    if (!typeToConfirm) (danger ? no : yes).focus();
  });
}

/** Resolves when closed. */
export function infoDialog({ title, message, details, width = 600, actions = [] }) {
  return new Promise(resolve => {
    const ok = button({ label: 'OK', icon: 'check', kind: 'primary', onClick: () => dlg.close() });
    const extra = actions.map(a => button({ ...a, onClick: () => { dlg.close(); a.onClick(); } }));
    const dlg = openDialog({ title, body: messageBody(message, details), right: [...extra, ok], width, onClosed: resolve });
    ok.focus();
  });
}
