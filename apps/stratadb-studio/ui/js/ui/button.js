// Buttons.
//
//   button({ label: 'Save', icon: 'save', kind: 'primary', onClick })
//   iconButton({ icon: 'refresh', label: 'Refresh', shortcut: 'F5', onClick })
//   buttonGroup([iconButton(...), iconButton(...)], 'File')
//   setEnabled(btn, true | false | 'Reason shown in the tooltip')
//
// A disabled button stays focusable (aria-disabled, not disabled), so that
// keyboard and screen reader users can find out why it is off. Clicks on it
// are swallowed here; callers need no check of their own.

import { h, append } from '../dom.js';
import { icon as drawIcon } from '../icons.js';

function guard(onClick) {
  return e => {
    if (e.currentTarget.getAttribute('aria-disabled') === 'true') { e.preventDefault(); e.stopImmediatePropagation(); return; }
    if (onClick) onClick(e);
  };
}

/** kind: 'default' | 'primary' | 'danger' | 'link'. type: 'button' | 'submit'. */
export function button({ label, icon, kind = 'default', onClick, type = 'button', enabled = true, tip, cls }) {
  const b = h('button', { class: ['btn', kind !== 'default' ? kind : '', cls], type, 'data-tip': tip },
    icon ? drawIcon(icon) : null, h('span', { class: 'btn-label' }, label));
  b.addEventListener('click', guard(onClick));
  setEnabled(b, enabled);
  return b;
}

/**
 * An icon-only button; `label` is its name and tooltip.
 * size 'small' is the 24px button of panel bars. ghost: no border.
 * caret: adds the small arrow of a menu button. pressed: a toggle.
 */
export function iconButton({ icon, label, shortcut, onClick, enabled = true, size, ghost = false, caret = false, pressed, side, cls }) {
  const b = h('button', {
    class: ['icon-btn', size === 'small' ? 'small' : '', ghost ? 'ghost' : '', caret ? 'with-caret' : '', cls],
    type: 'button', 'aria-label': label, 'data-tip': label, 'data-tip-keys': shortcut, 'data-tip-side': side,
    'aria-pressed': pressed === undefined ? null : String(Boolean(pressed)), 'aria-haspopup': caret ? 'menu' : null,
  }, icon ? drawIcon(icon) : null, caret ? drawIcon('caret-down', { size: 16, cls: 'btn-caret' }) : null);
  b.addEventListener('click', guard(onClick));
  setEnabled(b, enabled);
  return b;
}

/** Buttons that share borders, as one block of a toolbar. */
export function buttonGroup(buttons, label) {
  return append(h('div', { class: 'btn-group', role: 'group', 'aria-label': label }), [buttons]);
}

/** enabled: true, false, or a string that says why the button is disabled. */
export function setEnabled(btn, enabled) {
  const on = enabled === true;
  if (on) btn.removeAttribute('aria-disabled'); else btn.setAttribute('aria-disabled', 'true');
  if (typeof enabled === 'string' && enabled) {
    btn.dataset.tipNote = enabled;
    if (!btn.dataset.tip) btn.dataset.tip = btn.textContent;
    btn.setAttribute('aria-description', enabled);
  } else {
    delete btn.dataset.tipNote;
    btn.removeAttribute('aria-description');
  }
  return btn;
}

export function setPressed(btn, on) {
  btn.setAttribute('aria-pressed', String(Boolean(on)));
}
