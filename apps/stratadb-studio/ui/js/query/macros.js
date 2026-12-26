// Macros: queries of the user that run with a key or from the toolbar's menu.
// They are kept in this browser. $SELECTION$ stands for the selected text.
//
//   macroMenu(tool)       items of the toolbar's menu
//   macroForKey(event)    the macro of a shortcut, or null
//   sqlOf(macro, chosen)  its text with the selection filled in

import { h, replace } from '../dom.js';
import { createEditor } from '../editor.js';
import { storageGet, storageSet } from '../util.js';
import { button, iconButton, setEnabled } from '../ui/button.js';
import { confirmDialog, infoDialog, openDialog } from '../ui/dialog.js';
import { textInput } from '../ui/field.js';
import { createSelect } from '../ui/select.js';
import { keyText, matches } from '../ui/keys.js';
import { toast } from '../ui/toast.js';

const KEY = 'strata-studio:macros';
const MAX = 50;
const SQL_MAX = 16 * 1024;
const NAME_MAX = 128;
// Alt+F5 executes the query at the cursor.
const SHORTCUTS = [...'1234567890'].map(d => `Ctrl+${d}`).concat(Array.from({ length: 12 }, (_, i) => `Alt+F${i + 1}`).filter(k => k !== 'Alt+F5'));
const HELP = 'Choose a key, a name and a query for each macro. In the query, $SELECTION$ stands for the text that is selected in the editor. Macros are kept in this browser.';

function loadMacros() {
  const list = storageGet(KEY, []);
  return (Array.isArray(list) ? list : []).filter(m => m && typeof m.name === 'string' && typeof m.sql === 'string').slice(0, MAX);
}

const saveMacros = list => storageSet(KEY, list.slice(0, MAX));

export const macroForKey = e => loadMacros().find(m => m.key && matches(m.key, e)) || null;

export const sqlOf = (macro, chosen) => macro.sql.replaceAll('$SELECTION$', () => chosen);

function addMacro(sql) {
  const list = loadMacros();
  if (list.length >= MAX) { toast(`${MAX} macros are saved. Delete some of them first.`, 'warn'); return; }
  const names = new Set(list.map(m => m.name));
  let n = 1;
  while (names.has(`Macro ${n}`)) n += 1;
  saveMacros([...list, { name: `Macro ${n}`, key: null, sql: sql.slice(0, SQL_MAX) }]);
  toast(`Saved as "Macro ${n}".`, 'ok');
}

function problem(list) {
  const seen = { name: new Set(), key: new Set() };
  for (const m of list) {
    if (!m.name.trim()) return 'Name cannot be empty.';
    if (!m.sql.trim()) return `The query of "${m.name}" cannot be empty.`;
    if (seen.name.has(m.name)) return `The name "${m.name}" is used twice.`;
    if (m.key && seen.key.has(m.key)) return `The key ${keyText(m.key)} is used twice.`;
    seen.name.add(m.name);
    if (m.key) seen.key.add(m.key);
  }
  return null;
}

function manageMacros() {
  let rows = [];       // { value: { key, name, sql }, el, dispose }
  const body = h('tbody');
  const values = () => rows.map(r => r.value);
  const same = () => JSON.stringify(values()) === JSON.stringify(loadMacros().map(({ key = null, name, sql }) => ({ key, name, sql })));

  function addRow({ key = null, name = '', sql = '' } = {}) {
    const value = { key, name, sql };
    const label = `macro ${rows.length + 1}`;
    const keys = createSelect({ label: `Key of ${label}`, options: SHORTCUTS.map(k => [k, keyText(k)]), value: key, placeholder: 'Select key', clearable: true, onChange: v => { value.key = v; update(); } });
    const title = textInput({ label: `Name of ${label}`, value: name, maxlength: NAME_MAX, onInput: v => { value.name = v; update(); } });
    const editor = createEditor({ value: sql, label: `Query of ${label}`, gutter: false, onChange: () => { value.sql = editor.value.slice(0, SQL_MAX); grow(); update(); } });
    const box = h('div', { class: 'macro-sql' }, editor.el);
    const grow = () => { box.style.height = `${Math.min(8, editor.lineCount) * 20 + 10}px`; };
    const row = { value, dispose: editor.dispose };
    row.el = h('tr', {}, h('td', { class: 'macro-delete' }, iconButton({ icon: 'trash', label: 'Delete row', size: 'small', ghost: true, onClick: () => removeRow(row) })), h('td', { class: 'macro-key' }, keys.el), h('td', { class: 'macro-name' }, title), h('td', {}, box));
    grow();
    rows.push(row);
    body.append(row.el);
    return title;
  }

  async function removeRow(row) {
    if (!(await confirmDialog({ title: 'Delete Row', message: 'Are you sure you wish to delete this row?' }))) return;
    rows = rows.filter(r => r !== row);
    row.dispose();
    row.el.remove();
    update();
  }

  function fill() {
    for (const r of rows) r.dispose();
    rows = [];
    replace(body);
    for (const m of loadMacros()) addRow(m);
  }

  const add = iconButton({ icon: 'add', label: 'Add row', size: 'small', ghost: true, onClick: () => { addRow().focus(); update(); } });
  const reset = button({ label: 'Reset', icon: 'reset', onClick: () => { fill(); update(); } });
  const save = button({ label: 'Save', icon: 'save', kind: 'primary', onClick: () => { saveMacros(values()); toast('Macros saved.', 'ok'); dlg.close({ force: true }); } });

  function update() {
    const error = problem(values());
    dlg.setError(error);
    setEnabled(add, rows.length < MAX || `At most ${MAX} macros can be saved.`);
    setEnabled(reset, !same());
    setEnabled(save, !error && !same());
  }

  fill();
  const dlg = openDialog({
    title: 'Manage Macros', modal: false, width: 850, height: 500, cls: 'macro-dialog',
    body: h('div', { class: 'macro-page' }, h('div', { class: 'macro-bar' }, add),
      h('table', { class: 'macro-table' }, h('thead', {}, h('tr', {}, h('th', { class: 'macro-delete' }, h('span', { class: 'visually-hidden' }, 'Delete')), h('th', { class: 'macro-key' }, 'Key'), h('th', { class: 'macro-name' }, 'Name'), h('th', {}, 'SQL'))), body)),
    left: [iconButton({ icon: 'help', label: 'Help', onClick: () => infoDialog({ title: 'Help: Manage Macros', message: HELP }) })],
    right: [button({ label: 'Close', icon: 'close', onClick: () => dlg.close() }), reset, save],
    onBeforeClose: async () => same() || confirmDialog({ title: 'Confirm', message: 'Changes will be lost. Are you sure you want to close the dialog?' }),
    onClosed: () => { for (const r of rows) r.dispose(); },
  });
  dlg.el.dataset.scope = 'macros'; // the shortcuts of the Query Tool below stay off
  update();
}

export function macroMenu(tool) {
  const { from, to } = tool.editor.selection;
  const chosen = tool.editor.slice(from, to);
  return [
    { label: 'Manage macros', onClick: manageMacros },
    { label: 'Add to macros', enabled: Boolean(chosen.trim()) || 'Select the text of a query first.', onClick: () => addMacro(chosen) },
    { separator: true },
    ...loadMacros().map(m => ({ label: m.name, shortcut: m.key || undefined, enabled: !tool.running || 'A query is running.', onClick: () => tool.runMacro(m) })),
  ];
}
