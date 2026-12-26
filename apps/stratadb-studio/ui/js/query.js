// One Query Tool: connection bar, toolbar, a dock of panels, status bar.
//
//   Query, Query History | Scratch Pad
//   Data Output, Messages (js/results), Explain (js/explain)
//
//   const tool = createQueryTool({ id, server, sql, object, file });    a view, and:
//   tool.server  tool.running  tool.run (see js/query/runner.js)  tool.results  tool.explain
//   tool.execute(mode, { cursor })  tool.runMacro(macro)  tool.cancel()
//   tool.openFile()  tool.saveFile()  tool.saveFileAs()  tool.dirty  tool.clear()
//   tool.setServer(name)  tool.showPanel(id)  tool.switchPanel()  tool.resetLayout()
//   tool.editor (js/editor.js)  tool.find (js/query/find.js)  tool.complete()
//   tool.object  tool.view()  tool.setView(view)   View Data tabs, see js/query/toolbar.js
//   tool.limit  tool.setLimit(n)                   rows, 0 for no limit
//   tool.state()                                   for createQueryTool after a reload: { server, sql, draft, object, file }
//
// The panels below the editor implement the "result view" interface, called
// with the runs of this tool: { panels, started, received, failed, message,
// dispose }. host, which they get, is documented in js/results/index.js.

import { h } from './dom.js';
import { fmt, plural, stamp } from './util.js';
import { TABLES } from './schema.js';
import { createEditor } from './editor.js';
import { statements } from './sql.js';
import { button } from './ui/button.js';
import { openDialog } from './ui/dialog.js';
import { checkbox } from './ui/field.js';
import { matches } from './ui/keys.js';
import { createToolbar } from './ui/toolbar.js';
import { toast } from './ui/toast.js';
import { commands } from './shell/commands.js';
import { createDock } from './shell/dock.js';
import { emit, on } from './shell/events.js';
import { prefs } from './shell/prefs.js';
import { servers } from './shell/servers.js';
import { workspace } from './shell/workspace.js';
import { createResults } from './results/index.js';
import { createExplain } from './explain/index.js';
import { createRunner } from './query/runner.js';
import { createCompletion } from './query/complete.js';
import { connectionLabel, createConnectionBar } from './query/connection.js';
import { createFind } from './query/find.js';
import { addHistory, createHistory } from './query/history.js';
import { macroForKey, sqlOf } from './query/macros.js';
import { createScratchPad } from './query/scratch.js';
import { askToSave, pickFile, saveFile, saveFileAs } from './query/files.js';
import { createStatusBar } from './query/statusbar.js';
import { parseView, toolbarGroups, viewSql } from './query/toolbar.js';

export { connectionLabel };

const MAX_SCRIPT = 200;  // statements
const LAYOUT = {
  dir: 'column', children: [
    { dir: 'row', size: 40, children: [{ stack: 'top', size: 72, tabs: ['query', 'history'] }, { stack: 'scratch', size: 28, tabs: ['scratch'] }] },
    { stack: 'results', size: 60, tabs: ['data', 'messages'] },
  ],
};

/** Refused, cancelled or failed: why a run ended. */
function endOf(e) {
  const code = (e.body && (e.body.code || e.body.error)) || '';
  if (e.status === 499 || /^cancell?ed$/i.test(code)) return 'cancelled';
  return isRefused(e) ? 'refused' : 'failed';
}

/** The server did not run it; a query that is over a limit by itself (not retryable) did run and failed. */
const isRefused = ({ status, body }) => (body && ['TOO_MANY_QUERIES', 'SERVER_OVERLOADED'].includes(body.code)) || (status === 429 && !(body && body.retryable === false));

function progressText(s) {
  if (s.state !== 'queued') return `Running (${s.class})${s.cancel_requested ? ', cancelling' : ''}...`;
  const at = s.queue_position === null || s.queue_position === undefined ? '' : `, position ${s.queue_position}`;
  return `Queued (${s.class}${at})...`;
}

/** Continue or Cancel, with a box that turns the question off. Resolves true to continue. */
function askFirst({ title, body, pref, onClosed }) {
  return new Promise(resolve => {
    let answer = false;
    const never = checkbox({ label: "Don't ask again" });
    const go = button({ label: 'Continue', icon: 'check', kind: 'primary', onClick: () => { answer = true; if (never.input.checked) prefs.set(pref, false); dlg.close(); } });
    const dlg = openDialog({ title, width: 600, body: h('div', { class: 'dialog-message' }, body), left: [never.el], right: [button({ label: 'Cancel', icon: 'close', onClick: () => dlg.close() }), go], onClosed: () => { if (onClosed) onClosed(); resolve(answer); } });
    go.focus();
  });
}

/** Shows the statement that is about to run. */
function askToRun(sql) {
  const text = createEditor({ value: sql, label: 'Query' });
  text.input.readOnly = true;
  const box = h('div', { class: 'query-preview' }, text.el);
  box.style.height = `${Math.min(12, text.lineCount) * 20 + 10}px`;
  return askFirst({ title: 'Execute query', body: ['Do you want to run this query -', box], pref: 'query.cursorWarning', onClosed: text.dispose });
}

/** Where the server's error is, in characters of the statement that was sent; -1 when it does not say. */
function errorOffset(run, e) {
  const m = e.status === 400 && /at offset (\d+)/.exec((e.body && e.body.message) || '');
  return m ? new TextDecoder().decode(new TextEncoder().encode(run.sql).slice(0, Number(m[1]))).length - run.prefix : -1;
}

/** draft: the text to show when it is not the saved one, which is sql or that of the file. */
export function createQueryTool({ id, server, sql = '', draft = null, object = '', file = null }) {
  const options = { pageSize: prefs.get('query.pageSize'), timeout: prefs.get('query.timeout'), workloadClass: prefs.get('query.workloadClass') };
  let name = server;
  let source = { name: '', eol: 'LF', handle: null, ...file };  // the file, once there is one
  let saved = file ? file.text : sql;
  let savedEol = source.eol;
  let limit = 0;
  let last = null;          // { list, mode } of the last run
  let wasDirty = false;
  let writing = false;      // the tool itself changes the text of a View Data tab
  let dismiss = () => {};   // closes the notification of the last run
  let tool = null;

  const status = createStatusBar({ onEol: eol => { source.eol = eol; status.eol = eol; drawDirty(); } });
  const editor = createEditor({ value: saved, label: 'SQL editor', onCursor: status.cursor, onChange: textChanged });
  const find = createFind(editor);
  const completion = createCompletion(editor, { tables });
  const runner = createRunner({ server: () => name, options: () => ({ ...options, limit }), events: { started, progress, received, failed, finished: changed } });
  status.eol = source.eol;

  function tables() {
    const { schema } = servers.data(name);
    return (schema && schema.ok && schema.v.tables) || TABLES;
  }

  // ---------------------------------------------------------------------------
  // What the result views may use

  const host = {
    get tool() { return tool; },
    args: { get tool() { return tool; } },
    server: () => name,
    columnTypes: () => servers.columnTypes(name),
    isRunning: () => runner.running,
    loadPage: () => runner.loadPage(),
    rerun: () => { if (last) runner.execute(last.list, last.mode); },
    show(panel, { focus = false } = {}) {
      dock.openPanel(panel, { stack: dock.stackOf('data') || dock.stackOf('messages'), activate: false });
      dock.activate(panel, { focus });
    },
    close: panel => dock.close(panel, { force: true }),
    rowsSelected: status.selected,
    changed,
  };
  const views = [createResults(host), createExplain(host)];
  const history = createHistory({ conn: () => name, onPick: text => { editor.value = text; tool.showPanel('query'); } });
  const queryPanel = {
    el: editor.el, focus: editor.focus,
    tabMenu: () => [{ label: 'Scratch Pad', checked: dock.has('scratch'), onClick: () => (dock.has('scratch') ? dock.close('scratch') : dock.reset()) }],
  };

  const dock = createDock({
    id: 'query-tool', label: 'Query Tool panels', layout: LAYOUT, maximise: true,
    panels: [
      { id: 'query', title: 'Query', closable: false, create: () => queryPanel },
      { id: 'history', title: 'Query History', closable: false, create: () => history },
      { id: 'scratch', title: 'Scratch Pad', create: createScratchPad },
      ...views.flatMap(v => v.panels),
    ],
  });
  // The arrangement is remembered, but a new tool starts with the text and the data in front.
  for (const panel of ['data', 'query']) dock.activate(panel);
  const connectionBar = createConnectionBar({ current: () => name, running: () => runner.running, onSelect: n => tool.setServer(n), onReset: () => dock.reset() });

  // ---------------------------------------------------------------------------
  // The text and its file

  const isDirty = () => (source.name ? editor.value !== saved || source.eol !== savedEol : editor.value !== saved && Boolean(editor.value.trim()));

  function drawTitle() {
    const label = connectionLabel(name);
    const title = source.name || (object ? `${object}/${label}` : label);
    workspace.update(id, { title, tip: source.name ? `${source.name} (${label})` : title, server: name });
  }

  function drawDirty() {
    const dirty = isDirty();
    if (dirty === wasDirty) return;
    wasDirty = dirty;
    workspace.update(id, { dirty });
    emit('commands');
  }

  function textChanged() {
    drawDirty();
    if (object && !writing) promote();
  }

  /** Puts another text in the editor without asking about it. */
  function write(text) {
    writing = true;
    editor.value = text;
    writing = false;
  }

  /** Editing the query of a View Data tab by hand makes it an ordinary Query Tool. */
  async function promote() {
    const from = object;
    object = '';
    const text = 'If you edit this query, the View Data tab becomes a normal Query Tool tab. You can then write any query you like, but the sort and filter buttons stop working in this tab. Continue?';
    if (prefs.get('query.promotionWarning') && !(await askFirst({ title: 'Promote to Query Tool', body: text, pref: 'query.promotionWarning' }))) {
      object = from;
      writing = true;
      editor.undo();
      writing = false;
      return;
    }
    workspace.update(id, { icon: 'query-tool' });
    drawTitle();
    changed();
    editor.focus();
  }

  /** Takes over what was opened or saved: { name, handle, eol? } and its text. */
  function fromFile(f, text) {
    source = { ...source, ...f };
    saved = text;
    savedEol = source.eol;
    status.eol = source.eol;
    drawTitle();
    drawDirty();
  }

  async function store(save) {
    const text = editor.value;
    let f = null;
    try {
      f = await save({ name: source.name || `query-${name}-${stamp()}.sql`, text, eol: source.eol, handle: source.handle });
    } catch (e) {
      toast(`The file could not be saved: ${e.message}`, 'bad');
    }
    if (!f) return false;
    fromFile(f, text);
    toast(f.handle ? 'File saved successfully.' : `Downloaded as ${f.name}.`, 'ok');
    return true;
  }

  /** Asks about unsaved text; false: do not go on. */
  async function mayDrop() {
    if (!isDirty() || !prefs.get('query.promptSave')) return true;
    workspace.activate(id);
    const answer = await askToSave(source.name || connectionLabel(name));
    return answer === 'save' ? store(saveFile) : answer === 'discard';
  }

  // ---------------------------------------------------------------------------
  // Runs

  /** What is enabled depends on the state of the run. */
  function changed() {
    connectionBar.update();
    workspace.update(id, { busy: runner.running });
    emit('commands');
  }

  function started(run) {
    dismiss();
    status.running(run);
    editor.setMarks('error', []);
    for (const v of views) v.started(run);
    changed();
  }

  function progress(run, state) {
    status.running(run, progressText(state));
  }

  const record = (run, entry) => addHistory(name, { sql: run.source, at: Date.now(), mode: run.mode, internal: Boolean(object), ...entry });

  function received(run) {
    const { stats, rows = [] } = run.resp;
    const total = run.pages.reduce((n, p) => n + p.rows.length, 0);
    const more = run.pages.length && run.pages[run.pages.length - 1].next;
    const ms = stats && stats.elapsed_ms !== undefined ? stats.elapsed_ms : run.ms;
    status.done('Query complete', ms, run.explain ? null : `${fmt.num(total)}${more ? '+' : ''}`);
    if (run.pages.length <= 1) {
      const message = `Successfully run. Total query runtime: ${fmt.runtime(ms)}.${run.explain ? '' : ` ${plural(rows.length, 'row')} affected.`}`;
      record(run, { ok: true, rows: run.explain ? null : rows.length, ms, message });
      if (prefs.get('query.notify') && run.part.index === run.part.count - 1) dismiss = toast(message, 'ok');
    }
    servers.heard(run.server, true);
    for (const v of views) v.received(run);
    changed();
  }

  function failed(run, e) {
    const ms = performance.now() - run.startedAt;
    if (e.status === 502 && e.body.source === 'studio' && e.body.error === 'unavailable') servers.heard(run.server, false);
    status.done(`Query ${endOf(e)}`, ms, run.explain || run.pages.length ? null : '0');
    if (!run.pages.length) record(run, { ok: false, rows: null, ms, message: `ERROR:  ${(e.body && e.body.message) || e.message}` });
    markError(run, errorOffset(run, e));
    for (const v of views) v.failed(run, e);
    changed();
  }

  /** Underlines the word the server complained about. */
  function markError(run, offset) {
    if (offset < 0 || run.from === null || editor.slice(run.from, run.from + run.source.length) !== run.source) return;
    const rest = run.source.slice(offset);
    // At the end of the text the last word is what misses something.
    const from = rest.trim() ? offset : run.source.search(/\S+\s*$/);
    const length = Math.max(1, /^(?:[\w.]+|'[^'\n]*'?|)/.exec(run.source.slice(from))[0].length);
    editor.setMarks('error', [{ from: run.from + from, to: run.from + from + length, cls: 'mark-error' }]);
  }

  const say = (text, kind) => { for (const v of views) if (v.message) v.message(text, kind); };

  /** The statements of a text: [{ sql, from }]. */
  const listOf = (text, at) => statements(text).map(s => ({ sql: text.slice(s.from, s.to), from: at + s.from }));

  /**
   * What to run: the statements in the selection, else those of the whole
   * text, or the one at the cursor. null when the user said no.
   */
  async function chosen(mode, cursor) {
    const { from, to } = editor.selection;
    const picked = listOf(editor.slice(from, to), from);
    if (picked.length) return mode === 'run' ? picked : picked.slice(0, 1);
    if (mode === 'run' && !cursor) return listOf(editor.value, 0);
    const s = editor.statementAt(from);
    if (!s) return [];
    const text = editor.slice(s.from, s.to);
    const ask = cursor && !prefs.get('query.underlineAtCursor') && prefs.get('query.cursorWarning');
    if (ask && !(await askToRun(text))) return null;
    return [{ sql: text, from: s.from }];
  }

  async function run(list, mode) {
    if (runner.running || !list) return;
    if (!list.length) { toast('No query to execute.', 'warn'); return; }
    if (list.length > MAX_SCRIPT) { toast(`The script has ${fmt.num(list.length)} statements; at most ${MAX_SCRIPT} run at once.`, 'warn'); return; }
    last = { list, mode };
    if (servers.get(name)) servers.connect(name); // again, after Disconnect
    await runner.execute(list, mode);
  }

  function underline() {
    const s = prefs.get('query.underlineAtCursor') ? editor.statementAt(editor.selection.from) : null;
    editor.setMarks('statement', s ? [{ from: s.from, to: s.to, cls: 'mark-statement' }] : []);
  }

  tool = {
    kind: 'query', editor, find, options, results: views[0], explain: views[1],
    get server() { return name; },
    get running() { return runner.running; },
    get run() { return runner.run; },
    get dirty() { return isDirty(); },
    get object() { return object; },
    baseOrder: (parseView(sql) || { order: [] }).order,
    view: () => parseView(editor.value),
    /** Writes the filter, order or limit into the query, and runs it. */
    setView(view) {
      write(viewSql(view));
      saved = editor.value;
      drawDirty();
      tool.execute('run');
    },
    get limit() { return object && tool.view() ? tool.view().limit : limit; },
    setLimit(n) {
      if (object && tool.view()) { tool.setView({ ...tool.view(), limit: n }); return; }
      limit = n;
      emit('commands');
    },
    async execute(mode = 'run', { cursor = false } = {}) {
      if (!runner.running) await run(await chosen(mode, cursor), mode);
    },
    async runMacro(macro) {
      const { from, to } = editor.selection;
      await run(listOf(sqlOf(macro, editor.slice(from, to)), 0).map(s => ({ ...s, from: null })), 'run');
    },
    async cancel() {
      try {
        await runner.cancel();
        say('Cancellation requested.', 'warn');
      } catch (e) {
        if (e.status === 404) toast('The query has already finished.'); else toast(`Cancel failed: ${e.message}`, 'bad');
      }
    },
    async openFile() {
      const newTab = prefs.get('query.openInNewTab');
      if (!newTab && !(await mayDrop())) return;
      const f = await pickFile();
      if (!f) return;
      if (newTab) { commands.run('query.open', { server: name, file: f }); return; }
      write(f.text);
      object = '';
      fromFile(f, f.text);
      workspace.update(id, { icon: 'query-tool' });
      tool.showPanel('query');
    },
    saveFile: () => store(saveFile),
    saveFileAs: () => store(saveFileAs),
    clear() { editor.value = ''; editor.focus(); },
    complete: () => { editor.focus(); completion.open(); },
    setServer(next) {
      if (runner.running || next === name) return;
      name = next;
      servers.connect(name);
      drawTitle();
      history.refresh();
      changed();
    },
    state: () => ({ server: name, sql: saved, draft: editor.value, object, file: source.name ? { name: source.name, eol: source.eol, text: saved } : null }),
    showPanel(panel) { host.show(panel, { focus: true }); },
    /** Moves the focus to the next panel on screen. */
    switchPanel() {
      const shown = dock.tabs().map(t => t.id).filter(dock.isShown);
      const at = shown.findIndex(t => dock.view(t).el.contains(document.activeElement));
      dock.activate(shown[(at + 1) % shown.length], { focus: true });
    },
    resetLayout: () => dock.reset(),
    focus: () => editor.focus(),
    canClose: mayDrop,
    shown() { dock.setVisible(true); },
    hidden() { completion.close(); dock.setVisible(false); },
    dispose() {
      runner.dispose();
      status.dispose();
      completion.dispose();
      editor.dispose();
      bar.dispose();
      connectionBar.dispose();
      for (const off of offs) off();
      for (const v of views) if (v.dispose) v.dispose();
      dock.dispose();
    },
  };

  const buttons = toolbarGroups(tool);
  const bar = createToolbar({ label: 'Query Tool', args: { tool }, groups: buttons.groups });
  tool.el = h('div', { class: 'query-tool', dataset: { scope: 'query' } }, connectionBar.el, bar.el, dock.el, status.el);
  tool.el.addEventListener('keydown', e => {
    if (e.defaultPrevented || e.repeat) return;
    const macro = macroForKey(e);
    if (macro) tool.runMacro(macro);
    else if (e.key === 'Escape' && runner.running) tool.cancel();
    else return;
    e.preventDefault();
  });
  editor.onKey(e => { const go = matches('Mod+Enter', e); if (go) tool.execute('run'); return go; });
  editor.onMove(underline);
  const offs = [on('server', drawTitle), on('connections', drawTitle), on('commands', buttons.update), prefs.subscribe('query.underlineAtCursor', underline)];
  servers.connect(name);
  if (draft !== null && draft !== editor.value) write(draft);
  buttons.update();
  drawTitle();
  return tool;
}
