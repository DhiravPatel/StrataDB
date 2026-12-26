// The preferences store: definitions with defaults, and what the user changed.
// Values live in this browser (localStorage), one JSON object of overrides.
//
//   prefs.define([{ key: 'query.pageSize', default: 1000, type: 'number', min: 1, max: 5000,
//                   section: 'Query Tool', category: 'Results grid',
//                   label: 'Data result rows per page', help: '…' }]);
//   prefs.get('query.pageSize')
//   prefs.set('query.pageSize', 500)          a value equal to the default is forgotten
//   prefs.subscribe('query.', (key, value) => {})   a key, or a prefix ending in "."
//   prefs.definitions()                       everything the Preferences panel lists
//
// type: 'switch' | 'number' | 'text' | 'select' (options) | 'hidden' (never listed).

import { storageGet, storageSet } from '../util.js';

const KEY = 'strata-studio:prefs';
const defs = new Map();
const subs = new Set();
const over = { ...migrated(), ...storageGet(KEY, {}) };

/** Settings of earlier versions, which had one storage key each. */
function migrated() {
  const old = {};
  const theme = storageGet('strata-studio:theme', null);
  if (theme === 'light' || theme === 'dark') old['ui.theme'] = theme;
  const rows = Number(storageGet('strata-studio:qt-limit', null));
  if (rows > 0) old['query.pageSize'] = rows;
  const every = storageGet('strata-studio:dashboard-interval', null);
  if (every !== null && isFinite(Number(every))) old['dashboard.refresh'] = Number(every) / 1000;
  return old;
}

function valid(def, v) {
  if (v === undefined) return false;
  if (def.type === 'switch') return typeof v === 'boolean';
  if (def.type === 'number') return typeof v === 'number' && isFinite(v) && v >= (def.min ?? -Infinity) && v <= (def.max ?? Infinity);
  if (def.type === 'select') return def.options.some(o => (Array.isArray(o) ? o[0] : o.value ?? o) === v);
  return true;
}

export const prefs = {
  define(list) {
    for (const d of list) defs.set(d.key, d);
  },
  get(key) {
    const def = defs.get(key);
    if (!def) throw new Error(`undefined preference ${key}`);
    return valid(def, over[key]) ? over[key] : def.default;
  },
  set(key, value) {
    const def = defs.get(key);
    if (!def || !valid(def, value)) throw new Error(`'${def ? def.label || key : key}' has no valid value`);
    if (JSON.stringify(value) === JSON.stringify(prefs.get(key))) return;
    if (JSON.stringify(value) === JSON.stringify(def.default)) delete over[key]; else over[key] = value;
    storageSet(KEY, over);
    for (const s of [...subs]) if (s.key === key || (s.key.endsWith('.') && key.startsWith(s.key))) s.fn(key, value);
  },
  /** One key, or everything. */
  reset(key) {
    for (const k of key ? [key] : [...defs.keys()]) prefs.set(k, defs.get(k).default);
  },
  subscribe(key, fn) {
    const s = { key, fn };
    subs.add(s);
    return () => subs.delete(s);
  },
  definitions: () => [...defs.values()].filter(d => d.type !== 'hidden'),
};

// Preferences of the shell itself.
prefs.define([
  { key: 'ui.theme', default: 'system', type: 'select', section: 'Miscellaneous', category: 'User Interface', label: 'Theme',
    options: [['system', 'System'], ['light', 'Light'], ['dark', 'Dark'], ['high-contrast', 'High Contrast']], help: 'System follows the light or dark setting of the operating system.' },
  { key: 'ui.queryWorkspace', default: false, type: 'switch', section: 'Miscellaneous', category: 'User Interface', label: 'Open the Query Tool in its respective workspace?',
    help: 'When off, a Query Tool opens in the workspace that is active at that moment.' },
  { key: 'browser.breadcrumbs', default: true, type: 'switch', section: 'Browser', category: 'Object Breadcrumbs', label: 'Enable object breadcrumbs?',
    help: 'Shows the path of the object under the pointer, or of the selected one, at the bottom left.' },
  { key: 'browser.breadcrumbComment', default: true, type: 'switch', section: 'Browser', category: 'Object Breadcrumbs', label: 'Show comment with object breadcrumbs?' },
  { key: 'keys', default: {}, type: 'hidden' },
]);
