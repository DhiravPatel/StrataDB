// Help > Quick Search: finds a menu command or a help article by its name,
// and opens it.

import { h, replace, uid } from '../dom.js';
import { icon } from '../icons.js';
import { textInput } from '../ui/field.js';
import { keyCaps } from '../ui/keys.js';
import { openDialog } from '../ui/dialog.js';
import { commands } from '../shell/commands.js';
import { findHelp, showHelp } from './help.js';

const MENU_NAMES = { file: 'File', object: 'Object', tools: 'Tools', help: 'Help' };
const MAX = 15;

function menuPath(c) {
  const [m] = [c.menu].flat().filter(Boolean);
  return m && [MENU_NAMES[m.in], m.sub].filter(Boolean).join(' > ');
}

/** [{ label, note, keys, why, run }] of the menu commands with `text` in their name. */
function findCommands(text) {
  return commands.list().filter(c => menuPath(c) && commands.label(c.id).toLowerCase().includes(text.toLowerCase())).slice(0, MAX).map(c => {
    const ok = commands.enabled(c.id);
    return { label: commands.label(c.id), note: menuPath(c), keys: commands.shortcut(c.id), why: ok === true ? null : ok || 'Not available here.', run: () => commands.run(c.id) };
  });
}

export function openQuickSearch() {
  const id = uid('qs');
  const list = h('div', { class: 'quick-search-list', role: 'listbox', id, 'aria-label': 'Results' });
  let hits = [];
  let at = 0;

  const run = i => { if (hits[i] && !hits[i].why) dlg.close().then(hits[i].run); };
  function mark(i) {
    at = i;
    const rows = list.querySelectorAll('[role=option]');
    rows.forEach((el, k) => el.setAttribute('aria-selected', String(k === i)));
    if (rows[i]) { rows[i].scrollIntoView({ block: 'nearest' }); input.setAttribute('aria-activedescendant', rows[i].id); } else input.removeAttribute('aria-activedescendant');
  }
  function row(hit) {
    const i = hits.indexOf(hit);
    return h('div', { class: 'quick-search-item', role: 'option', id: `${id}-${i}`, 'aria-disabled': hit.why ? 'true' : null, onclick: () => run(i), onpointermove: () => { if (at !== i) mark(i); } },
      h('div', { class: 'quick-search-line' }, h('span', { class: 'grow' }, hit.label), hit.keys ? keyCaps(hit.keys) : null),
      hit.note ? h('div', {}, hit.note, hit.why ? h('span', { class: 'muted' }, `: ${hit.why}`) : null) : null);
  }
  const group = (name, title, found) => (found.length
    ? h('div', { role: 'group', 'aria-label': title }, h('div', { class: 'quick-search-group' }, icon(name, { size: 14 }), `${title.toUpperCase()} (${found.length})`), found.map(row)) : null);

  function update() {
    const text = input.value.trim();
    const menu = text ? findCommands(text) : [];
    const help = text ? findHelp(text).map(a => ({ label: a.title, run: () => showHelp(a.id) })) : [];
    hits = [...menu, ...help];
    replace(list, group('format', 'Menu items', menu), group('help', 'Help articles', help), text && !hits.length ? h('div', { class: 'quick-search-none', role: 'status' }, icon('info', { size: 18 }), 'No search results') : null);
    mark(0);
  }
  const input = textInput({ type: 'search', placeholder: 'Quick Search', label: 'Quick Search', role: 'combobox', 'aria-expanded': 'true', 'aria-controls': id, onInput: update });
  input.addEventListener('keydown', e => {
    const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
    if (step && hits.length) { e.preventDefault(); mark((at + step + hits.length) % hits.length); }
    if (e.key === 'Enter') { e.preventDefault(); run(at); }
    if (e.key === 'Escape') { e.preventDefault(); dlg.close(); } // the browser would only empty the box
  });
  const dlg = openDialog({ title: 'Quick Search', body: h('div', { class: 'quick-search' }, input, list), width: 600, cls: 'dialog-quick' });
  dlg.el.addEventListener('click', e => { if (e.target === dlg.el) dlg.close(); }); // on the backdrop
}
