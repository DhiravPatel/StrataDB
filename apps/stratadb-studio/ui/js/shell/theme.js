// Applies the preference "ui.theme". The colours are in css/base.css: without
// html[data-theme] they follow the system, so there is nothing to do for it.

import { prefs } from './prefs.js';
import { emit } from './events.js';

function apply() {
  const t = prefs.get('ui.theme');
  if (t === 'system') delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = t;
  emit('theme', t);
}

export function initTheme() {
  apply();
  prefs.subscribe('ui.theme', apply);
}
