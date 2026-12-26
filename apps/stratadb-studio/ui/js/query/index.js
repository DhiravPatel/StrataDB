// The Query Tool: commands, preferences, the welcome of its workspace, and
// its tabs after a reload of the page.

import { commands } from '../shell/commands.js';
import { prefs } from '../shell/prefs.js';
import { servers } from '../shell/servers.js';
import { workspace } from '../shell/workspace.js';
import { createQueryTool, connectionLabel } from '../query.js';
import { canFilter, openFilter, openOptions } from './toolbar.js';
import { createQueryWelcome } from './welcome.js';

let count = 0;

const option = (key, value, label, help) => ({ key: `query.${key}`, default: value, type: 'switch', section: 'Query Tool', category: 'Options', label, help });

prefs.define([
  { key: 'query.pageSize', default: 1000, type: 'select', section: 'Query Tool', category: 'Results grid', label: 'Data result rows per page', options: [[50, '50 rows'], [100, '100 rows'], [500, '500 rows'], [1000, '1000 rows'], [5000, '5000 rows']], help: 'The number of rows to fetch at a time.' },
  { key: 'query.timeout', default: 60, type: 'number', min: 1, max: 300, section: 'Query Tool', category: 'Options', label: 'Query timeout (seconds)', help: 'How long the server may work on a query, from 1 to 300 seconds.' },
  { key: 'query.workloadClass', default: '', type: 'select', section: 'Query Tool', category: 'Options', label: 'Work class', options: [['', 'Automatic'], ['normal', 'Normal'], ['batch', 'Batch']], help: 'A request can lower the class of its query, never raise it.' },
  option('promptSave', true, 'Prompt to save unsaved query changes?', 'Asks whether to save a changed query before its tab closes.'),
  option('openInNewTab', false, 'Open the file in a new tab?', 'Open File uses a new Query Tool tab.'),
  option('promotionWarning', true, 'Show View Data promotion warning?', 'Asks before a View Data tab becomes a Query Tool tab because its query was edited.'),
  option('underlineAtCursor', false, 'Underline query at cursor?', 'Underlines the query at the cursor, which is the one that Execute query runs.'),
  option('cursorWarning', true, 'Underlined query execute warning?', 'Shows the query before Execute query runs it, while "Underline query at cursor?" is off.'),
  option('restoreTabs', true, 'Restore query tabs after a reload?', 'The texts of open Query Tools are kept in this browser tab, until it is closed.'),
  { key: 'query.notify', default: true, type: 'switch', section: 'Query Tool', category: 'Display', label: 'Show query success notification?', help: 'Shows a notification when a query was executed.' },
]);

const toolOf = (ctx, args) => args.tool || (ctx.tab && ctx.tab.kind === 'query' ? ctx.view : null);
const NO_TOOL = 'Open a Query Tool first.';
const READ_ONLY = 'StrataDB has no transactions: queries only read.';

const always = t => Boolean(t) || NO_TOOL;
const whenIdle = t => (t ? !t.running || 'A query is running.' : NO_TOOL);
const whenRunning = t => (t ? t.running || 'No query is running.' : NO_TOOL);
const whenDirty = t => (t ? t.dirty || 'There are no unsaved changes.' : NO_TOOL);
const whenSelected = t => (t ? t.editor.selection.from !== t.editor.selection.to || 'Select some text first.' : NO_TOOL);
const whenView = t => (t ? canFilter(t) : NO_TOOL);

/** args: { server, sql, draft, run, object, file }. Resolves with the tool, or null. */
function openTool(ctx, args) {
  const server = args.server || ctx.server;
  count += 1;
  const id = `query:${count}`;
  const title = `${args.object ? `${args.object}/` : ''}${connectionLabel(server)}`;
  const tool = workspace.open({ id, title, tip: title, icon: args.object ? 'view-data' : 'query-tool', kind: 'query', server, create: () => createQueryTool({ id, server, sql: args.sql, draft: args.draft, object: args.object, file: args.file }) });
  if (tool && args.run) tool.execute('run');
  return tool;
}

// ---------------------------------------------------------------------------
// Tabs after a reload. sessionStorage belongs to this browser tab alone and
// ends with it; it holds texts only: no results, no tokens.

const TABS_KEY = 'strata-studio:query-tabs';

function keepTabs() {
  try {
    sessionStorage.removeItem(TABS_KEY);
    const tabs = prefs.get('query.restoreTabs') ? workspace.tabs('query').filter(t => t.view) : [];
    const now = workspace.active();
    if (tabs.length) sessionStorage.setItem(TABS_KEY, JSON.stringify(tabs.map(t => ({ ...t.view.state(), active: Boolean(now) && now.id === t.id }))));
  } catch {
    // Too much text, or no storage: the page asks before it is left while there are unsaved changes.
  }
}

/** Opens them again, without running anything. Those of servers that are gone are left out. */
export function started() {
  let kept = [];
  try { kept = JSON.parse(sessionStorage.getItem(TABS_KEY)) || []; } catch { /* nothing usable */ }
  if (!Array.isArray(kept)) return;
  const front = workspace.active();
  let active = null;
  for (const { active: wasActive, ...args } of kept.filter(t => t && servers.get(t.server))) {
    const tool = openTool({}, args);
    if (tool && wasActive) active = `query:${count}`;
  }
  if (active) workspace.activate(active, { focus: true }); else if (front) workspace.activate(front.id);
}

/** A command of the Query Tool: run and enabled get the tool. */
function command(id, label, icon, shortcut, enabled, run) {
  return { id: `query.${id}`, label, icon, shortcut, scope: 'query', enabled: (ctx, args) => enabled(toolOf(ctx, args)), run: (ctx, args) => run(toolOf(ctx, args)) };
}

const inEditor = action => t => { t.showPanel('query'); action(t); };

export function register() {
  commands.register(
    {
      id: 'query.open', label: 'Query Tool', icon: 'query-tool', shortcut: 'Alt+Shift+Q', toolbar: { in: 'explorer', order: 10 },
      menu: [{ in: 'tools', group: 10, order: 10 }, { in: 'context', kinds: ['server', 'databases', 'database', 'tables', 'table', 'columns', 'column', 'attributes', 'attribute', 'querylog'] }],
      enabled: (ctx, args) => Boolean(args.server || ctx.server) || 'Select a server in the Object Explorer first.', run: openTool,
    },
    command('openFile', 'Open File', 'open', 'Mod+O', always, t => t.openFile()),
    command('saveFile', 'Save', 'save', 'Mod+S', whenDirty, t => t.saveFile()),
    command('saveFileAs', 'Save As', 'save-as', undefined, always, t => t.saveFileAs()),
    command('find', 'Find', 'search', 'Mod+F', always, inEditor(t => t.find.open())),
    command('replace', 'Replace', 'search', 'Mod+R', always, inEditor(t => t.find.open({ replacing: true }))),
    command('goto', 'Go to Line/Column', undefined, 'Mod+L', always, inEditor(t => t.find.goTo())),
    command('comment', 'Toggle Comment', 'comment', 'Mod+/', always, inEditor(t => t.editor.toggleComment())),
    command('toggleCase', 'Toggle Case Of Selected Text', 'case', 'Ctrl+Shift+U', whenSelected, inEditor(t => t.editor.toggleCase())),
    command('clear', 'Clear Query', 'clear', 'Ctrl+Alt+L', always, inEditor(t => t.clear())),
    command('format', 'Format SQL', 'format', 'Mod+K', always, inEditor(t => t.editor.format())),
    command('complete', 'Auto complete', undefined, 'Ctrl+Space', always, inEditor(t => t.complete())),
    command('editOptions', 'Edit options', 'edit', 'Alt+Shift+N', always, t => openOptions(t, 'Edit')),
    command('filter', 'Sort/Filter', 'filter', 'Alt+Shift+F', whenView, openFilter),
    command('filterOptions', 'Filter options', 'filter', 'Alt+Shift+I', whenView, t => openOptions(t, 'Filter options')),
    command('cancel', 'Cancel query', 'stop', 'Alt+Shift+C', whenRunning, t => t.cancel()),
    command('execute', 'Execute script', 'execute', 'F5', whenIdle, t => t.execute('run')),
    command('executeCursor', 'Execute query', 'execute-cursor', 'Alt+F5', whenIdle, t => t.execute('run', { cursor: true })),
    command('executeOptions', 'Execute options', 'execute', 'Alt+Shift+X', always, t => openOptions(t, 'Execute options')),
    command('explain', 'Explain', 'explain', 'F7', whenIdle, t => t.execute('explain')),
    command('analyze', 'Explain Analyze', 'analyze', 'Shift+F7', whenIdle, t => t.execute('analyze')),
    command('commit', 'Commit', 'commit', 'Ctrl+Shift+M', () => READ_ONLY, () => {}),
    command('rollback', 'Rollback', 'rollback', 'Ctrl+Shift+R', () => READ_ONLY, () => {}),
    command('switchPanel', 'Switch panel', undefined, 'Alt+Shift+Tab', always, t => t.switchPanel()),
  );
  workspace.registerPanel({ id: 'query-welcome', in: 'query', title: 'Welcome', closable: false, order: 0, create: createQueryWelcome });
  window.addEventListener('pagehide', keepTabs);
  window.addEventListener('beforeunload', e => {
    if (prefs.get('query.promptSave') && workspace.tabs('query').some(t => t.view && t.view.dirty)) e.preventDefault();
  });
}
