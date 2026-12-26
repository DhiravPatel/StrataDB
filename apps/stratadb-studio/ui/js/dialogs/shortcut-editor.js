// Editing keyboard shortcuts in Preferences: one row of modifier buttons and
// a box that takes the key, for every command that has a shortcut.
//
//   shortcutDefs()                   rows for Preferences: { key: 'keys:<id>', id, section, category, label }
//   shortcutField(id, value)         the row as a field of fieldsForm (js/dialogs/help.js)
//   shortcutName(id)                 what the command is called outside its menu
//   shortcutProblems(valueOf)        Map key → what is wrong, for the values valueOf(id) returns
//   saveShortcuts(new Map([[id, 'Ctrl+K']]))    '' removes a shortcut

import { h } from '../dom.js';
import { IS_MAC } from '../util.js';
import { icon } from '../icons.js';
import { fromEvent, keyText } from '../ui/keys.js';
import { commands } from '../shell/commands.js';
import { emit } from '../shell/events.js';
import { prefs } from '../shell/prefs.js';

/** Groups of buttons that share a border: [modifier, label]. */
const MODIFIERS = IS_MAC ? [[['Shift', 'Shift']], [['Ctrl', 'Ctrl'], ['Meta', 'Cmd']], [['Alt', 'Option']]]
  : [[['Shift', 'Shift']], [['Ctrl', 'Ctrl']], [['Alt', 'Alt']]];
const ORDER = ['Ctrl', 'Meta', 'Alt', 'Shift'];

const parts = text => text.replace('Mod', IS_MAC ? 'Meta' : 'Ctrl').split('+').filter(Boolean);

/** One spelling for the same keys, to compare them. */
function plain(text) {
  if (!text) return '';
  const all = parts(text);
  const key = all.pop();
  return [...ORDER.filter(m => all.includes(m)), key.toUpperCase()].join('+');
}

const defaultOf = id => commands.get(id).shortcut || '';
const defaults = () => commands.list().filter(c => c.shortcut || prefs.get('keys')[c.id]);

function sectionOf(c) {
  if (c.scope === 'editor' || c.id.startsWith('editor.')) return 'Editor';
  return { query: 'Query Tool', querylog: 'Query Log' }[c.scope] || 'Browser';
}

/** Commands with the same label in the menus of different objects. */
const NAMES = { 'server.edit': 'Edit server properties', 'object.properties': 'Show object properties', 'querylog.refresh': 'Refresh the query log' };

/** What the command is called outside its menu: a submenu's name is part of it. */
export function shortcutName(id) {
  const sub = [commands.get(id).menu].flat().map(m => m && m.sub).find(Boolean);
  const label = commands.label(id).replace(/\.\.\.$/, '');
  return NAMES[id] || (sub ? `${sub}: ${label}` : label);
}

export function shortcutDefs() {
  return defaults().map(c => ({ key: `keys:${c.id}`, id: c.id, type: 'shortcut', section: sectionOf(c), category: 'Keyboard shortcuts', label: shortcutName(c.id) }));
}

export function shortcutField(def, value) {
  const id = def.id;
  let mods = new Set();
  let key = '';
  const boxes = new Map();
  const input = h('input', { class: 'input pref-key', type: 'text', autocomplete: 'off', spellcheck: 'false', 'aria-label': `Key for ${def.label}` });
  const el = h('div', { class: 'pref-shortcut', role: 'group', 'aria-label': def.label }, MODIFIERS.map(group => h('div', { class: 'toggles' }, group.map(([m, label]) => {
    const b = h('button', { class: 'toggle', type: 'button', role: 'checkbox', onclick: () => { if (mods.has(m)) mods.delete(m); else mods.add(m); changed(); } }, icon('check', { size: 19 }), label);
    boxes.set(m, b);
    return b;
  }))), input);
  const api = {
    onChange: null, el, input,
    get() {
      const text = key ? [...ORDER.filter(m => mods.has(m)), key].join('+') : '';
      return plain(text) === plain(defaultOf(id)) ? defaultOf(id) : text;
    },
    set(text) {
      const all = parts(text || '');
      key = all.pop() || '';
      mods = new Set(all);
      paint();
    },
    setEnabled() {},
  };
  function paint() {
    for (const [m, b] of boxes) b.setAttribute('aria-checked', String(mods.has(m)));
    input.value = key.length === 1 ? key.toLowerCase() : key;
  }
  function changed() {
    paint();
    if (api.onChange) api.onChange();
  }
  input.addEventListener('keydown', e => {
    if (e.key === 'Tab' || e.key === 'Escape') return;
    e.preventDefault();
    const pressed = e.key === 'Backspace' || e.key === 'Delete' ? '' : (fromEvent(e) || '').split('+').pop();
    if (pressed === '' && !['Backspace', 'Delete'].includes(e.key)) return; // a modifier alone, or "+"
    key = pressed;
    changed();
  });
  api.set(value);
  return { name: def.key, label: def.label, type: 'custom', control: api };
}

const overlap = (a, b) => !a.scope || !b.scope || a.scope === b.scope;

/** Two commands may share a key only if they do so by default. */
function clash(c, text, valueOf) {
  return defaults().find(o => o.id !== c.id && overlap(o, c) && plain(valueOf(o.id)) === plain(text) && plain(defaultOf(o.id)) !== plain(defaultOf(c.id)));
}

export function shortcutProblems(valueOf) {
  const out = new Map();
  for (const c of defaults()) {
    const text = valueOf(c.id);
    if (!text) continue;
    const label = shortcutName(c.id);
    const all = parts(text);
    const other = clash(c, text, valueOf);
    if (all[all.length - 1].length === 1 && !all.some(m => ['Ctrl', 'Meta', 'Alt'].includes(m))) out.set(`keys:${c.id}`, `'${label}' needs Ctrl, ${IS_MAC ? 'Cmd or Option' : 'or Alt'} with this key.`);
    else if (other) out.set(`keys:${c.id}`, `'${label}' and '${shortcutName(other.id)}' have the same shortcut: ${keyText(text)}.`);
  }
  return out;
}

export function saveShortcuts(edits) {
  const next = { ...prefs.get('keys') };
  for (const [id, text] of edits) if (text === defaultOf(id)) delete next[id]; else next[id] = text;
  prefs.set('keys', next);
  emit('commands');
}
