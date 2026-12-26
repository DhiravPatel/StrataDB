// The State tab of the dashboard: sessions, work classes and snapshots.

import { h } from '../dom.js';
import { server } from '../api.js';
import { fmt } from '../util.js';
import { iconButton } from '../ui/button.js';
import { confirmDialog } from '../ui/dialog.js';
import { checkbox } from '../ui/field.js';
import { badge } from '../ui/state.js';
import { toast } from '../ui/toast.js';
import { commands } from '../shell/commands.js';
import { prefs } from '../shell/prefs.js';
import { servers } from '../shell/servers.js';
import { tableCard } from './cards.js';

const text = (key, label, width, render) => ({ key, label, width, render });
const count = (key, label, width = 90) => text(key, label, width, r => (r[key] === undefined || r[key] === null ? '' : fmt.num(r[key])));

const terminateButton = () => iconButton({ icon: 'terminate', label: 'Terminate the session', size: 'small', ghost: true, enabled: 'StrataDB keeps no sessions. Cancel the active query instead.' });

async function cancelQuery(conn, q, again) {
  const ok = await confirmDialog({ title: 'Cancel Active Query?', message: `Are you sure you wish to cancel the active query ${q.query_id} (${q.state}, ${q.class})?` });
  if (!ok) return;
  try {
    await server(conn).cancel(q.query_id);
    toast('Active query cancelled successfully.', 'ok');
    again();
  } catch (e) {
    if (e.status === 404) toast('The query has already finished.'); else toast(`An error occurred whilst cancelling the active query: ${e.message}`, 'bad');
  }
}

/** The colour of a session that runs for longer than the thresholds of the preferences. */
function sessionClass(q) {
  const minutes = q.elapsed_ms / 60000;
  return minutes >= prefs.get('dashboard.longRunningAlert') ? 'row-alert' : minutes >= prefs.get('dashboard.longRunningWarning') ? 'row-warning' : null;
}

const logOf = fingerprint => [
  "SELECT event_time, attributes['query_id'] AS query_id, attributes['status'] AS status, attributes['elapsed_us'] AS elapsed_us, body",
  'FROM system.query_log', `WHERE attributes['fingerprint'] = '${fingerprint}'`, 'ORDER BY event_time DESC', 'LIMIT 100'].join('\n');

function sessionDetails(conn, q) {
  const field = (label, value) => [h('dt', {}, label), h('dd', {}, h('input', { class: 'input', readonly: true, value: value ?? '', 'aria-label': label }))];
  const known = /^[0-9a-f]{16}$/.test(q.fingerprint || '');
  return h('div', { class: 'dash-session' },
    h('dl', {}, field('Query ID', q.query_id), field('Fingerprint', q.fingerprint), field('Queue position', q.queue_position), field('Cancel requested?', q.cancel_requested ? 'Yes' : 'No')),
    known ? h('button', { class: 'btn link', type: 'button', onclick: () => commands.run('query.open', { server: conn, sql: logOf(q.fingerprint), run: true }) }, 'Earlier runs of this query in the query log') : null);
}

function sessionsCard(conn, controls, again) {
  return tableCard({
    title: 'Sessions', controls, rowKey: q => q.query_id, rowClass: sessionClass,
    columns: [
      { fixed: 35, render: terminateButton },
      { fixed: 35, render: q => iconButton({ icon: 'stop', label: 'Cancel the active query', size: 'small', ghost: true, cls: 'cancel-query', enabled: q.cancel_requested ? 'It is being cancelled.' : true, onClick: () => cancelQuery(conn, q, again) }) },
      { details: q => sessionDetails(conn, q) },
      text('query_id', 'Query ID', 156), text('database', 'Database', 78), text('user', 'User', 80), text('class', 'Work class', 92),
      text('started', 'Query start', 162, q => localTime(q.started)), text('elapsed_ms', 'Elapsed', 80, q => (q.elapsed_ms < 60000 ? fmt.ms : fmt.age)(q.elapsed_ms)),
      text('state', 'State', 66, q => (q.state === 'running' ? 'active' : q.state)), count('queue_position', 'Queue position', 116), text('fingerprint', 'Fingerprint', 146),
    ],
  });
}

/** 2026-12-26 09:30:00, the local time of the browser. */
function localTime(d) {
  const two = n => String(n).padStart(2, '0');
  return `${[d.getFullYear(), two(d.getMonth() + 1), two(d.getDate())].join('-')} ${[d.getHours(), d.getMinutes(), d.getSeconds()].map(two).join(':')}`;
}

const refusals = c => (c.rejected_queue_full_total || 0) + (c.rejected_overloaded_total || 0) + (c.queue_timeouts_total || 0);

function classesCard() {
  return tableCard({
    title: 'Work classes', rowKey: c => c.class,
    columns: [
      text('class', 'Work class', 96), text('slots', 'Slots', 76, c => (c.slots === c.configured_slots ? fmt.num(c.slots) : `${fmt.num(c.slots)} of ${fmt.num(c.configured_slots)}`)),
      count('running', 'Running', 76), count('queued', 'Queued', 74), count('admitted_total', 'Admitted', 84), { ...text('refused', 'Refused', 78, c => fmt.num(refusals(c))), sortValue: refusals },
      count('cancelled_queued_total', 'Cancelled in queue', 134), count('demoted_total', 'Demoted', 84), text('utilization', 'Utilization', 92, c => (c.utilization >= 0.9 ? badge(fmt.pct(c.utilization), 'bad') : fmt.pct(c.utilization))),
      text('mean_service_ms', 'Mean time', 92, c => (c.admitted_total ? fmt.ms(c.mean_service_ms) : '')), text('queue_wait_p99_ms', 'Queue wait p99', 125, c => (c.queue_wait_p99_ms === null ? '' : fmt.ms(c.queue_wait_p99_ms))),
      text('cpu_seconds_total', 'CPU time', 84, c => fmt.ms(c.cpu_seconds_total * 1000)),
    ],
  });
}

/** 'logs' and 'query_log' of the server's answer, by the names of their tables. */
export const engines = all => Object.entries(all).filter(([, v]) => v && typeof v === 'object').map(([k, v]) => ({ table: k === 'query_log' ? 'system.query_log' : k, ...v }));

function snapshotsCard() {
  return tableCard({
    title: 'Snapshots', rowKey: s => `${s.table}/${s.id}`,
    columns: [
      text('id', 'Snapshot ID', 120), text('table', 'Table', 150), text('holder', 'Holder', 200), text('age_ms', 'Age', 100, s => fmt.age(s.age_ms)), count('segments', 'Segments', 100),
      text('obsolete_bytes_pinned', 'Retained bytes', 140, s => fmt.bytes(s.obsolete_bytes_pinned)),
    ],
  });
}

export const STATE = {
  id: 'state', label: 'State',
  create(ctx) {
    let activeOnly = false;
    const active = checkbox({ label: 'Active sessions only', onChange: on => { activeOnly = on; poller.now(); } });
    const auto = checkbox({ label: 'Auto refresh', checked: prefs.get('dashboard.autoRefresh'), onChange: on => prefs.set('dashboard.autoRefresh', on) });
    const sessions = sessionsCard(ctx.conn, [active.el, auto.el], () => poller.now());
    const classes = classesCard();
    const snapshots = snapshotsCard();
    const refresh = iconButton({ icon: 'renew', label: 'Refresh all state', onClick: () => poller.now() });

    const sessionRows = v => (v.queries || []).filter(q => !activeOnly || q.state === 'running')
      .map(q => ({ ...q, database: 'default', user: servers.tenant(ctx.conn) || '', started: new Date(Date.now() - q.elapsed_ms) }));
    const poller = ctx.poll('sessions', async alive => {
      const again = () => poller.now();
      const [q, w, s] = await Promise.all([ctx.source.queries(), ctx.source.workload(), ctx.source.snapshots()]);
      if (!alive()) return;
      sessions.settle(q, sessionRows, again);
      classes.settle(w, v => v.classes || [], again);
      snapshots.settle(s, v => engines(v).flatMap(e => (e.open || []).map(x => ({ ...x, table: e.table }))), again);
    });
    return {
      el: h('div', { class: 'dash-page' }, h('div', { class: 'dash-actions' }, refresh), sessions.el, classes.el, snapshots.el),
      start() { auto.input.checked = prefs.get('dashboard.autoRefresh'); poller.start(); },
      stop: poller.stop,
    };
  },
};
