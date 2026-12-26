// The sign-in screen, shown when the studio has a password and there is no
// session, also when a session expires while the studio is open. It is a modal
// dialog, so that nothing else can be reached, not even another open dialog.
//
//   const login = createLogin({ signedIn: () => {} });  login.show()  login.shown

import { h } from '../dom.js';
import { studio } from '../api.js';
import { button } from '../ui/button.js';

function brand(size) {
  return h('div', { class: 'brand' }, h('img', { src: '/assets/favicon.svg', alt: '', width: size, height: size }), h('span', {}, 'Strata', h('strong', {}, 'Studio')));
}

export function createLogin({ signedIn }) {
  const password = h('input', { class: 'input', id: 'login-password', name: 'password', type: 'password', autocomplete: 'current-password', required: true });
  let done = false;
  const error = h('p', { class: 'login-error', id: 'login-error', role: 'alert', hidden: true });
  const form = h('form', { class: 'login-card', id: 'login-form', autocomplete: 'on' },
    brand(40), h('h1', { id: 'login-title' }, 'Login'),
    h('label', { for: 'login-password' }, 'Password'), password, error,
    button({ label: 'Login', kind: 'primary', type: 'submit' }));
  const el = h('dialog', { class: 'login-screen', id: 'login', 'aria-labelledby': 'login-title' }, form);
  form.addEventListener('submit', async e => {
    e.preventDefault();
    error.hidden = true;
    try {
      await studio.login(password.value);
      done = true;
      password.value = '';
      el.close();
      signedIn();
    } catch (ex) {
      error.textContent = ex.status === 429 ? 'Too many failed attempts. Wait a minute and retry.' : (ex.message || 'Sign-in failed.');
      error.hidden = false;
    }
  });
  // Escape does not dismiss it.
  el.addEventListener('keydown', e => { if (e.key === 'Escape') e.preventDefault(); });
  el.addEventListener('cancel', e => e.preventDefault());
  el.addEventListener('close', () => { if (!done) el.showModal(); });
  return {
    el, get shown() { return el.open; },
    show() { done = false; password.value = ''; el.showModal(); password.focus(); },
  };
}
