// Background processes: backups, compaction, retention changes and exports that
// Studio started, the Processes panel that lists them, and the Process Watcher.
//
//   createProcesses()    the panel
//   watchProcess(def)    lists work that another part of Studio runs, as
//                        commands.run('process.watch', def):
//     { type: 'Backup', server, object, title, text, command, promise,
//       describe: result => ['line'], cancel: () => {} }
//   Without cancel the process cannot be stopped. Returns the process.
//
// A process: { id, type, server, object, title, text, command, startedAt,
// endedAt, state, log: [{ at, text }] }. The list lives as long as this page:
// StrataDB keeps none, so a reload forgets it. Emits: processes.

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { button, iconButton, setEnabled } from '../ui/button.js';
import { infoDialog, openDialog } from '../ui/dialog.js';
import { spinner } from '../ui/state.js';
import { createTable } from '../ui/table.js';
import { toast } from '../ui/toast.js';
import { emit, on } from '../shell/events.js';
import { prefs } from '../shell/prefs.js';
import { workspace } from '../shell/workspace.js';
import { panelBar } from './form.js';

const MAX_LOG = 500;
const KEEP = 'processes.keep';
const HELP = 'Backups, compaction and exports run in the background. This list shows the ones started from this page: their status, how long they took and what they reported.\n\nStop Process ends an export. A backup or a compaction runs on the server, which finishes it once it has started.\n\nThe list is kept until the page is reloaded. Select finished processes and use Delete and Acknowledge to clear them.';
const STATES = { Running: 'info', Finished: 'ok', Failed: 'bad', Terminated: 'bad' };

prefs.define([{
  key: KEEP, default: 50, type: 'number', min: 10, max: 200, section: 'Browser', category: 'Processes',
  label: 'Finished processes to keep', help: 'When there are more, the oldest ones are cleared from the Processes panel.',
}]);

// ---------------------------------------------------------------------------
// The list

let all = []; // newest first
let lastId = 0;

const isRunning = p => p.state === 'Running';
const seconds = p => ((p.endedAt || Date.now()) - p.startedAt) / 1000;

function log(p, text) {
  p.log.push({ at: Date.now(), text });
  if (p.log.length > MAX_LOG) p.log.splice(0, p.log.length - MAX_LOG);
  emit('processes', p);
}

function add(def) {
  const p = { id: lastId += 1, state: 'Running', startedAt: Date.now(), endedAt: null, log: [], cancel: null, ...def };
  let finished = 0;
  all = [p, ...all].filter(x => isRunning(x) || (finished += 1) <= prefs.get(KEEP));
  log(p, `${def.title} started.`);
  notify(p, `${p.title}: started.`, 'info');
  return p;
}

function finish(p, state, text) {
  p.state = state;
  p.endedAt = Date.now();
  log(p, text);
  notify(p, `${p.title}: ${state === 'Finished' ? 'successfully completed.' : text}`, state === 'Finished' ? 'ok' : 'bad');
}

function notify(p, text, kind) {
  const close = toast([h('div', {}, text), button({ label: 'View Processes', icon: 'log', onClick: () => { close(); workspace.activate('processes'); } })], kind);
}

async function follow(p, promise, describe) {
  try {
    const result = await promise;
    for (const line of describe ? describe(result) : []) log(p, line);
    finish(p, 'Finished', 'Successfully completed.');
  } catch (e) {
    if (p.stopping) finish(p, 'Terminated', 'The process was stopped.');
    else finish(p, 'Failed', (e.body && e.body.message) || e.message || String(e));
  }
}

/** The objects that processes of a type work on right now, such as the names of backups. */
export const inProgress = (type, server) => all.filter(p => isRunning(p) && p.type === type && p.server === server).map(p => p.object);

export function watchProcess({ promise, describe, ...def }) {
  const p = add(def);
  follow(p, promise, describe);
  return p;
}

function stop(p) {
  if (!isRunning(p) || !p.cancel || p.stopping) return;
  p.stopping = true;
  log(p, 'Stopping…');
  p.cancel();
}

const stoppable = p => (!isRunning(p) ? 'The process has ended.' : p.cancel ? !p.stopping || 'It is being stopped.' : 'The server finishes this work once it has started; it cannot be stopped.');

// ---------------------------------------------------------------------------
// The Process Watcher

const watchers = new Map(); // process id → dialog

function statusLine(p) {
  if (isRunning(p)) return [spinner(), h('span', {}, p.stopping ? 'Stopping…' : 'Running…')];
  const done = p.state === 'Finished';
  return [icon(done ? 'check' : 'error'), h('span', {}, done ? 'Successfully completed.' : p.state === 'Failed' ? 'Failed.' : 'Terminated.')];
}

function openWatcher(p) {
  if (watchers.has(p.id)) { watchers.get(p.id).el.querySelector('button').focus(); return; }
  const lines = h('div', { class: 'watcher-log', role: 'log', tabindex: 0, 'aria-label': 'Output of the process' });
  const status = h('div', { class: 'watcher-status', role: 'status' });
  const time = h('span', { class: 'nowrap' });
  const end = button({ label: 'End Process', icon: 'terminate', kind: 'danger', onClick: () => stop(p) });
  let shown = 0;

  const tick = () => { time.textContent = `Execution time: ${seconds(p).toFixed(2)} seconds`; };
  function paint(changed) {
    if (changed && changed !== p) return;
    const atEnd = lines.scrollTop + lines.clientHeight >= lines.scrollHeight - 4;
    if (shown !== p.log.length) replace(lines, p.log.map(x => h('div', {}, h('span', { class: 'muted' }, new Date(x.at).toLocaleTimeString()), ` ${x.text}`)));
    shown = p.log.length;
    if (atEnd) lines.scrollTop = lines.scrollHeight;
    status.className = `watcher-status ${STATES[p.state]}`;
    replace(status, statusLine(p));
    setEnabled(end, stoppable(p));
    tick();
  }

  const off = on('processes', paint);
  const timer = setInterval(() => { if (isRunning(p)) tick(); }, 1000);
  const dlg = openDialog({
    title: `Process Watcher - ${p.title}`, modal: false, width: 700, height: 400,
    body: h('div', { class: 'watcher' },
      h('div', {}, p.text), h('div', {}, 'Running command:'), h('pre', { class: 'watcher-command', tabindex: 0, role: 'group', 'aria-label': 'Running command' }, p.command),
      h('div', { class: 'watcher-row' }, icon('retention', { size: 24 }), h('span', { class: 'grow' }, `Start time: ${new Date(p.startedAt)}`), end),
      lines, h('div', { class: 'watcher-row' }, status, time)),
    onClosed() { off(); clearInterval(timer); watchers.delete(p.id); },
  });
  watchers.set(p.id, dlg);
  paint();
}

// ---------------------------------------------------------------------------
// The Processes panel

const timeCell = p => h('span', { dataset: { process: p.id } }, seconds(p).toFixed(2));

const COLUMNS = [
  { fixed: 35, render: p => iconButton({ icon: 'terminate', label: 'Stop Process', size: 'small', ghost: true, enabled: stoppable(p), onClick: () => stop(p) }) },
  { fixed: 35, render: p => iconButton({ icon: 'log', label: 'View details', size: 'small', ghost: true, onClick: () => openWatcher(p) }) },
  { key: 'id', label: 'ID' }, { key: 'type', label: 'Type' }, { key: 'server', label: 'Server' }, { key: 'object', label: 'Object' },
  { key: 'startedAt', label: 'Start Time', render: p => new Date(p.startedAt).toLocaleString() },
  { key: 'state', label: 'Status', cls: 'status', render: p => h('span', { class: `status-cell ${STATES[p.state]}` }, p.state) },
  { key: 'seconds', label: 'Time Taken (sec)', sortValue: seconds, render: timeCell },
];

export function createProcesses() {
  const grid = createTable({
    label: 'Processes', rowKey: p => p.id, sort: { key: 'startedAt', dir: 'desc' }, columns: COLUMNS, rows: all, onRowOpen: openWatcher,
    select: { enabled: p => !isRunning(p), onChange: () => bar.update() },
  });
  const clearSelected = () => { const gone = new Set(grid.selected()); all = all.filter(p => !gone.has(p)); emit('processes'); };
  const bar = panelBar({ label: 'Processes', search: grid.filter, groups: [[
    { icon: 'trash', label: 'Delete and Acknowledge', enabled: () => grid.selected().length > 0 || 'Select finished processes first.', onClick: clearSelected },
    { icon: 'help', label: 'Help', onClick: () => infoDialog({ title: 'Help: Processes', message: HELP }) },
  ]] });
  const el = h('div', { class: 'panel-page' }, bar.el, h('div', { class: 'panel-canvas' }, grid.el));

  let drawn = '';
  /** Draws the rows again only when one was added, removed or changed its state. */
  function paint() {
    const now = all.map(p => `${p.id}${p.state}${p.stopping || ''}`).join();
    if (now !== drawn) grid.setRows(all);
    drawn = now;
  }
  function tick() {
    for (const p of all.filter(isRunning)) {
      const cell = el.querySelector(`[data-process="${p.id}"]`);
      if (cell) cell.textContent = seconds(p).toFixed(2);
    }
  }
  const off = on('processes', paint);
  let timer = 0;
  paint();
  return {
    el,
    shown() { clearInterval(timer); tick(); timer = setInterval(tick, 1000); },
    hidden() { clearInterval(timer); },
    dispose() { clearInterval(timer); off(); },
  };
}
