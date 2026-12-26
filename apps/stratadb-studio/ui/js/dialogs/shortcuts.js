// Help > Keyboard Shortcuts: every shortcut in the command registry, and the
// fixed keys of the tree, the tabs and the grids.

import { h } from '../dom.js';
import { searchBox } from '../ui/field.js';
import { infoDialog } from '../ui/dialog.js';
import { keyCaps, keyText } from '../ui/keys.js';
import { createTable } from '../ui/table.js';
import { commands } from '../shell/commands.js';
import { shortcutName } from './shortcut-editor.js';

const SCOPES = { explorer: 'Object Explorer', query: 'Query Tool', editor: 'Editor', querylog: 'Query Log' };
const FIXED = [
  { part: 'Object Explorer', what: 'Move, collapse and expand', keys: ['Up', 'Down', 'Left', 'Right'] },
  { part: 'Object Explorer', what: 'Object menu', keys: ['Shift+F10'] },
  { part: 'Tabs', what: 'Previous and next tab', keys: ['Left', 'Right'] },
  { part: 'Tabs', what: 'Close the focused tab', keys: ['Delete'] },
  { part: 'Data Output', what: 'Move between cells', keys: ['Up', 'Down', 'Left', 'Right'] },
  { part: 'Data Output', what: 'Show the whole value', keys: ['Enter'] },
  { part: 'Data Output', what: 'Copy the selected cells', keys: ['Mod+C'] },
  { part: 'Data Output', what: 'Cell menu', keys: ['Shift+F10'] },
  { part: 'Editor', what: 'Leave the editor: Escape, then Tab', keys: ['Escape', 'Tab'] },
];

/** onChange: opens the page of Preferences that edits them. */
export function showShortcuts(onChange) {
  const rows = commands.list().filter(c => commands.shortcut(c.id))
    .map(c => ({ part: SCOPES[c.scope] || 'Everywhere', what: shortcutName(c.id), keys: [commands.shortcut(c.id)] }));
  const list = createTable({
    label: 'Keyboard shortcuts', sort: { key: 'part', dir: 'asc' }, emptyText: 'No shortcuts found.', rows: [...rows, ...FIXED],
    columns: [
      { key: 'part', label: 'Where', width: 150 }, { key: 'what', label: 'Action' },
      { key: 'keys', label: 'Shortcut', width: 220, sortValue: r => r.keys.map(keyText).join(' '), render: r => r.keys.map(k => keyCaps(k)) },
    ],
  });
  const search = searchBox({ placeholder: 'Search', label: 'Search shortcuts', onInput: v => list.filter(v) });
  return infoDialog({
    title: 'Keyboard Shortcuts', width: 700, details: h('div', { class: 'dialog-shortcuts' }, search.el, list.el),
    actions: [{ label: 'Change', icon: 'settings', onClick: onChange }],
  });
}
