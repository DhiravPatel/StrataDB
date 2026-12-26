// Keyboard shortcuts as text: "Ctrl+Shift+F", "Alt+F5", "Mod+S".
// Mod is Cmd on a Mac and Ctrl elsewhere.
//
//   matches('Mod+Enter', event)   does this keydown match?
//   keyParts('Alt+Shift+Q')       ['⌥','⇧','Q'] on a Mac, ['Alt','Shift','Q'] elsewhere
//   keyCaps('F5')                 <span class="keys"><kbd>F5</kbd></span>
//   fromEvent(event)              the text for a keydown (to record a shortcut)

import { h } from '../dom.js';
import { IS_MAC } from '../util.js';

const MAC = { Ctrl: '⌃', Alt: '⌥', Shift: '⇧', Mod: '⌘', Meta: '⌘' };
const NAMES = { ' ': 'Space', ArrowUp: 'Up', ArrowDown: 'Down', ArrowLeft: 'Left', ArrowRight: 'Right', Escape: 'Esc' };

/** The physical key where a modifier changes the character (Alt+Shift+Q gives "Œ" on a Mac). */
function keyName(e) {
  const m = /^(?:Key([A-Z])|Digit(\d))$/.exec(e.code || '');
  if (m) return m[1] || m[2];
  const codes = { BracketLeft: '[', BracketRight: ']', Slash: '/', Comma: ',', Period: '.', Minus: '-', Equal: '=', Space: 'Space' };
  return codes[e.code] || NAMES[e.key] || (e.key && e.key.length === 1 ? e.key.toUpperCase() : e.key);
}

function parse(text) {
  const parts = text.split('+').filter(Boolean);
  const mods = new Set(parts.slice(0, -1));
  return {
    key: parts[parts.length - 1],
    ctrl: mods.has('Ctrl') || (mods.has('Mod') && !IS_MAC),
    meta: mods.has('Meta') || (mods.has('Mod') && IS_MAC),
    alt: mods.has('Alt'),
    shift: mods.has('Shift'),
  };
}

export function matches(text, e) {
  if (!text) return false;
  const k = parse(text);
  return k.ctrl === e.ctrlKey && k.meta === e.metaKey && k.alt === e.altKey && k.shift === e.shiftKey
    && k.key.toUpperCase() === String(keyName(e)).toUpperCase();
}

export function keyParts(text) {
  const parts = text.split('+').filter(Boolean);
  return parts.map(p => (IS_MAC ? MAC[p] : p === 'Mod' ? 'Ctrl' : null) || (p.length === 1 ? p.toUpperCase() : p));
}

export function keyText(text) {
  return keyParts(text).join(IS_MAC ? ' ' : '+');
}

export function keyCaps(text) {
  return h('span', { class: 'keys' }, keyParts(text).map(p => h('kbd', {}, p)));
}

export function fromEvent(e) {
  if (['Shift', 'Control', 'Alt', 'Meta'].includes(e.key)) return null;
  const mods = [e.ctrlKey && 'Ctrl', e.metaKey && 'Meta', e.altKey && 'Alt', e.shiftKey && 'Shift'].filter(Boolean);
  return [...mods, keyName(e)].join('+');
}
