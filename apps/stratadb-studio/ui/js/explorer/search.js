// Search Objects: finds objects of a connected server by name. A result opens
// its place in the Object Explorer with a double-click or Enter.
//
//   openSearch(server, { reveal(id, above) → found })

import { h } from '../dom.js';
import { icon } from '../icons.js';
import { markOrder, plural } from '../util.js';
import { connectionLabel } from '../query.js';
import { on } from '../shell/events.js';
import { workspace } from '../shell/workspace.js';
import { button, iconButton, setEnabled } from '../ui/button.js';
import { openDialog, infoDialog } from '../ui/dialog.js';
import { textInput } from '../ui/field.js';
import { createSelect } from '../ui/select.js';
import { createTable } from '../ui/table.js';
import { toast } from '../ui/toast.js';
import { serverRoot, walk } from './model.js';

const MIN_CHARS = 3;
const TYPES = [
  ['attributes', 'Attribute Keys', 'key'], ['backup', 'Backups', 'backup'], ['column', 'Columns', 'column'], ['database', 'Databases', 'database'],
  ['role', 'Login Roles', 'role'], ['resource_attributes', 'Resource Attribute Keys', 'key'], ['table', 'Tables', 'table'],
];
const HELP = `Type at least ${MIN_CHARS} characters of a name and press Enter, or choose a type to look only at objects of that type.

The search covers the objects of this server that the Object Explorer knows: Refresh there reads them again.

Double-click a result, or press Enter on it, to show the object in the Object Explorer.`;

const typeOf = node => (node.kind === 'attribute' ? node.data.scope : node.kind);
const nameOf = node => (node.kind === 'attribute' ? node.data.key : node.label);

/** The objects of a server whose name contains text; an empty type is any. */
function find(server, text, type) {
  const labels = new Map(TYPES.map(([id, label]) => [id, label]));
  const root = serverRoot(server);
  const q = text.toLowerCase();
  const out = [];
  if (!root) return out;
  for (const { node, above } of walk(root, ['servers'])) {
    const kind = typeOf(node);
    if (!labels.has(kind) || (type && kind !== type) || !nameOf(node).toLowerCase().includes(q)) continue;
    // Like the title, the path of an object in a database starts there.
    const from = node.path.length > 4 && node.path[2] === 'Databases' ? 4 : 2;
    out.push({ id: node.id, above, icon: node.icon, name: nameOf(node), type: labels.get(kind), path: [...node.path.slice(from, -1), nameOf(node)].join('/') });
  }
  return out;
}

let current = null;

export function openSearch(server, { reveal }) {
  if (current) current.close();
  const input = textInput({ type: 'search', placeholder: `Type at least ${MIN_CHARS} characters`, label: 'Object name', onInput: () => update() });
  const type = createSelect({ label: 'Type', value: '', searchable: true, options: [['', 'All types'], ...TYPES.map(([value, label, name]) => ({ value, label, icon: name }))] });
  const go = button({ label: 'Search', icon: 'search', kind: 'primary', onClick: search });
  const count = h('div', { class: 'explorer-search-count', role: 'status' }, '0 matches found.');
  const results = createTable({
    label: 'Objects found', rowKey: r => r.id, onRowOpen: show,
    columns: [
      { key: 'name', label: 'Object name', width: 200, render: r => h('span', { class: 'explorer-search-name' }, icon(r.icon), h('span', {}, markOrder(r.name))) },
      { key: 'type', label: 'Type', width: 95 },
      { key: 'path', label: 'Object path' },
    ],
  });
  const help = iconButton({ icon: 'help', label: 'Help for this dialog.', onClick: () => infoDialog({ title: 'Search Objects', message: HELP }) });
  const dlg = openDialog({
    title: `Search Objects - ${connectionLabel(server)}`, cls: 'explorer-search', modal: false, maximise: false, width: 700, height: 550,
    body: h('div', { class: 'explorer-search-body' }, h('form', { class: 'explorer-search-bar', onsubmit: e => { e.preventDefault(); search(); } }, input, type.el, go), results.el, count),
    left: [help], onClosed: () => { off(); current = null; },
  });
  const off = on('disconnect', ({ name }) => { if (name === server) dlg.close(); });
  current = dlg;

  const ready = () => input.value.trim().length >= MIN_CHARS;
  function update() { setEnabled(go, ready() || `Type at least ${MIN_CHARS} characters.`); }

  function search() {
    if (!ready()) return;
    const found = find(server, input.value.trim(), type.value);
    results.setRows(found);
    count.textContent = `${plural(found.length, 'match', 'matches')} found`;
  }

  function show(r) {
    workspace.show('default');
    if (!reveal(r.id, r.above)) toast(`"${r.name}" is not in the Object Explorer any more.`, 'warn');
  }
  update();
  input.focus();
}
