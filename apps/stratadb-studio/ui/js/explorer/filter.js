// The two filters of the Object Explorer.
//
//   createFilterPanel({ apply(text), closed() })   "Filter Objects": the panel
//     above the tree. { el, toggle(), reset() }
//   openDataFilter(node)   View/Edit Data > Filtered Rows...: asks for the
//     WHERE condition, has the server check it, and shows the rows.

import { h } from '../dom.js';
import { icon } from '../icons.js';
import { server } from '../api.js';
import { createEditor } from '../editor.js';
import { connectionLabel } from '../query.js';
import { hasEvents } from '../schema.js';
import { commands } from '../shell/commands.js';
import { button, iconButton, setEnabled } from '../ui/button.js';
import { openDialog, confirmDialog, infoDialog } from '../ui/dialog.js';
import { textInput } from '../ui/field.js';

const CHECK_TIMEOUT_MS = 10000;
const EXPLAIN = 'EXPLAIN ';
const EMPTY = 'Data filter cannot be empty.';
const HELP = `Type the condition that a row has to meet, as after WHERE in a query. For example:

severity = 'ERROR' AND service = 'checkout'
attributes['http.status'] >= 500
event_time > TIMESTAMP '2026-01-01T00:00:00Z'

The rows open in a Query Tool, events sorted by their time.`;

export function createFilterPanel({ apply, closed }) {
  const input = textInput({ type: 'search', id: 'explorer-filter', placeholder: 'Specify the name...' });
  const el = h('form', { class: 'explorer-filter', hidden: true, 'aria-label': 'Filter Objects' },
    h('div', { class: 'explorer-filter-row' }, h('label', { for: input.id }, 'Name'), input),
    h('p', { class: 'explorer-filter-note' }, icon('log', { size: 20 }), 'Applying the filter will only hide the objects from view, it won\'t close any active connections.'),
    h('div', { class: 'explorer-filter-buttons' }, button({ label: 'Close', onClick: close }), button({ label: 'Apply', kind: 'primary', type: 'submit' })));

  function close() {
    el.hidden = true;
    closed();
  }
  el.addEventListener('submit', e => { e.preventDefault(); apply(input.value); close(); });
  el.addEventListener('keydown', e => { if (e.key === 'Escape') { e.preventDefault(); close(); } });
  return {
    el,
    reset() { input.value = ''; },
    toggle() { if (!el.hidden) { close(); return; } el.hidden = false; input.focus(); input.select(); },
  };
}

/**
 * Has the server plan a query, which reads no rows: throws when the filter is
 * wrong. The server counts from the start of the query, the user sees only
 * the filter.
 */
export async function checkFilter(name, before, filter, after) {
  const start = EXPLAIN.length + before.length;
  try {
    await server(name).query({ query: EXPLAIN + before + filter + after, timeout_ms: CHECK_TIMEOUT_MS });
  } catch (e) {
    throw new Error(e.message.replace(/at offset (\d+)(?: \(line \d+, column \d+\))?/, (text, n) => (Number(n) >= start ? `at character ${Number(n) - start + 1}` : text)));
  }
}

export function openDataFilter(node) {
  const editor = createEditor({ label: 'Data filter', onRun: submit });
  const ok = button({ label: 'OK', icon: 'save', kind: 'primary', onClick: submit });
  const reset = button({ label: 'Reset', icon: 'reset', onClick: () => { editor.value = ''; update(); editor.focus(); } });
  const help = iconButton({ icon: 'help', label: 'Help for this dialog.', onClick: () => infoDialog({ title: 'Data Filter', message: HELP }) });
  let sending = false;
  const dlg = openDialog({
    title: `Data Filter - ${node.table}/${connectionLabel(node.server)}`, cls: 'explorer-data-filter', modal: false, maximise: false, width: 700, height: 400, body: editor.el,
    left: [help], right: [button({ label: 'Close', icon: 'close', onClick: () => dlg.close() }), reset, ok],
    onBeforeClose: async () => !editor.value.trim() || confirmDialog({ title: 'Confirm', message: 'Changes will be lost. Are you sure you want to close the dialog?' }),
  });

  function update() {
    const empty = !editor.value.trim();
    dlg.setError(empty ? EMPTY : null);
    setEnabled(ok, !empty && !sending);
    setEnabled(reset, !empty);
  }

  /** A wrong filter stays here. */
  async function submit() {
    const filter = editor.value.trim();
    if (!filter || sending) return;
    const before = `SELECT *\nFROM ${node.table}\nWHERE `;
    const after = hasEvents(node.data) ? '\nORDER BY event_time' : '';
    sending = true;
    update();
    const done = dlg.busy('Checking the filter...');
    try {
      await checkFilter(node.server, before, filter, after);
      await dlg.close({ force: true });
      commands.run('query.open', { server: node.server, sql: before + filter + after, run: true, object: node.table });
    } catch (e) {
      sending = false;
      update();
      dlg.setError(e.message);
      editor.focus();
    } finally {
      done();
    }
  }
  editor.el.addEventListener('input', update);
  update();
  editor.focus();
}
