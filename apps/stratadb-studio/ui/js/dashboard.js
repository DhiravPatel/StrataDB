// The server dashboard, laid out like the dashboards of desktop database
// admin tools: line graphs of activity (queries, throughput, rows, I/O,
// latency) over the last samples, then "Server activity" tabs with the
// running queries (cancellable), workload classes, memory, storage,
// snapshots and threads.

import { h, replace, fmt, kv, table, loading, badge, errorBox, storageGet, storageSet, toast } from './dom.js';
import { server } from './api.js';
import { lineChart } from './charts.js';
import { confirmDialog } from './modal.js';

const HISTORY = 60;

function meterRow(used, limit) {
  const pct = limit > 0 ? Math.min(1, used / limit) : 0;
  const bar = h('span', { class: ['meter', pct > 0.9 ? 'bad' : pct > 0.7 ? 'warn' : ''] }, h('span', { class: 'meter-fill' }));
  bar.firstChild.style.width = `${(pct * 100).toFixed(1)}%`;
  return h('span', { class: 'meter-row' }, bar, `${fmt.bytes(used)}${limit > 0 ? ` / ${fmt.bytes(limit)}` : ''}`);
}

export function createDashboard(conn) {
  const srv = server(conn);
  const prefKey = 'strata-studio:dashboard-interval';
  const s = { running: [], queued: [], qps: [], qerr: [], qrej: [], ingest: [], batches: [], scanned: [], readB: [], walB: [], p50: [], p95: [] };
  let timer = null;
  let disposed = false;
  let inflight = false;
  let activityTab = storageGet('strata-studio:dashboard-tab', 'sessions');

  const interval = h('select', { class: 'tool-select', 'aria-label': 'Refresh interval' },
    [['1000', '1 s'], ['2000', '2 s'], ['5000', '5 s'], ['10000', '10 s'], ['30000', '30 s'], ['0', 'Paused']].map(([v, l]) => h('option', { value: v }, l)));
  interval.value = String(storageGet(prefKey, '2000'));
  interval.addEventListener('change', () => { storageSet(prefKey, interval.value); schedule(); });
  const updated = h('span', { class: 'muted small' });
  const statusLine = h('div', { class: 'dash-status' });
  const graphs = h('div', { class: 'dash-graphs' }, loading('Loading dashboard…'));
  const activity = h('div', { class: 'dash-activity' });
  const el = h('div', { class: 'dashboard' },
    h('div', { class: 'dash-head' }, statusLine, h('span', { class: 'grow' }), updated, h('label', { class: 'tool-label' }, 'Refresh', interval)),
    graphs, activity);

  const push = (arr, v) => {
    arr.push(typeof v === 'number' && isFinite(v) ? v : null);
    if (arr.length > HISTORY) arr.shift();
  };

  function schedule() {
    clearTimeout(timer);
    const ms = Number(interval.value);
    if (!disposed && ms > 0) timer = setTimeout(refresh, ms);
  }

  const settle = p => p.then(v => ({ ok: true, v }), e => ({ ok: false, e }));

  async function refresh() {
    if (disposed || inflight) return;
    if (document.hidden) { schedule(); return; }
    inflight = true;
    const [status, metrics, workload, queries] = await Promise.all([
      settle(srv.status()), settle(srv.metrics()), settle(srv.admin('workload')), settle(srv.queries()),
    ]);
    inflight = false;
    if (disposed) return;
    if (metrics.ok) {
      const r = metrics.v.rates || {};
      const lat = (metrics.v.latency && metrics.v.latency.interval && metrics.v.latency.interval.query) || null;
      push(s.qps, r.queries_per_s); push(s.qerr, r.query_errors_per_s); push(s.qrej, r.query_rejections_per_s);
      push(s.ingest, r.ingest_events_per_s); push(s.batches, r.ingest_batches_per_s);
      push(s.scanned, r.rows_scanned_per_s);
      push(s.readB, r.segment_bytes_read_per_s); push(s.walB, r.wal_bytes_per_s);
      push(s.p50, lat ? lat.p50_ms : null); push(s.p95, lat ? lat.p95_ms : null);
    }
    if (workload.ok) { push(s.running, workload.v.running); push(s.queued, workload.v.queued); }
    renderStatus(status);
    renderGraphs(metrics);
    renderActivity({ workload, queries, metrics });
    updated.textContent = `Updated ${new Date().toLocaleTimeString()}`;
    schedule();
  }

  function renderStatus(res) {
    if (!res.ok) { replace(statusLine, badge('error', 'bad'), ` ${res.e.message}`); return; }
    const st = res.v;
    const v = st.version || {};
    replace(statusLine,
      badge(st.reachable ? (st.ready ? 'Ready' : 'Not ready') : 'Unreachable', st.reachable ? (st.ready ? 'ok' : 'warn') : 'bad'),
      st.state ? h('span', { class: 'muted' }, ` ${st.state}`) : null,
      h('span', { class: 'muted' }, ` · ${v.server ? `StrataDB ${v.server}` : 'version unknown'}${v.api ? ` · API ${v.api}` : ''}`));
  }

  function renderGraphs(metrics) {
    const label = `${Number(interval.value) / 1000 || '–'} s samples`;
    if (!metrics.ok) {
      replace(graphs, errorBox(metrics.e));
      return;
    }
    replace(graphs,
      lineChart({ title: 'Server queries', series: [{ label: 'Running', values: s.running }, { label: 'Queued', values: s.queued }], samples: HISTORY, intervalLabel: label }),
      lineChart({ title: 'Queries per second', series: [{ label: 'Total', values: s.qps }, { label: 'Errors', values: s.qerr }, { label: 'Refused', values: s.qrej }], samples: HISTORY, intervalLabel: label }),
      lineChart({ title: 'Events in', series: [{ label: 'Events/s', values: s.ingest }, { label: 'Batches/s', values: s.batches }], samples: HISTORY, intervalLabel: label }),
      lineChart({ title: 'Rows out', series: [{ label: 'Rows scanned/s', values: s.scanned }], samples: HISTORY, intervalLabel: label }),
      lineChart({ title: 'Storage I/O', unit: 'bytes', series: [{ label: 'Segment reads/s', values: s.readB }, { label: 'WAL writes/s', values: s.walB }], samples: HISTORY, intervalLabel: label }),
      lineChart({ title: 'Query latency', unit: 'ms', series: [{ label: 'p50', values: s.p50 }, { label: 'p95', values: s.p95 }], samples: HISTORY, intervalLabel: label }));
  }

  async function cancelQuery(q) {
    const ok = await confirmDialog({ title: 'Cancel the active query?', message: `Query ${q.query_id} (${q.state}, ${q.class}) will be cancelled.`, confirmText: 'Cancel query', danger: true });
    if (!ok) return;
    try {
      await srv.cancel(q.query_id);
      toast('Cancellation requested.', 'ok');
      refresh();
    } catch (e) {
      toast(e.status === 404 ? 'The query has already finished.' : `Cancel failed: ${e.message}`, e.status === 404 ? '' : 'bad');
    }
  }

  const TABS = [['sessions', 'Sessions'], ['workload', 'Workload'], ['memory', 'Memory'], ['storage', 'Storage'], ['snapshots', 'Snapshots'], ['threads', 'Threads']];

  async function renderActivity({ workload, queries, metrics }) {
    const strip = h('div', { class: 'pane-tabs', role: 'tablist' }, TABS.map(([id, label]) => {
      const b = h('button', { class: ['pane-tab', id === activityTab ? 'active' : ''], type: 'button', role: 'tab', 'aria-selected': String(id === activityTab) }, label);
      b.addEventListener('click', () => { activityTab = id; storageSet('strata-studio:dashboard-tab', id); renderActivity({ workload, queries, metrics }); });
      return b;
    }));
    const body = h('div', { class: 'activity-body' }, loading());
    replace(activity, h('h2', { class: 'section-title' }, 'Server activity'), strip, body);
    try {
      replace(body, await activityBody({ workload, queries, metrics }));
    } catch (e) {
      replace(body, errorBox(e));
    }
  }

  async function activityBody({ workload, queries, metrics }) {
    switch (activityTab) {
      case 'sessions': {
        if (!queries.ok) return errorBox(queries.e);
        return table([
          { key: 'cancel', label: '', render: q => h('button', { class: 'tool-btn small danger', type: 'button', title: 'Cancel the query', 'aria-label': `Cancel query ${q.query_id}`, onclick: () => cancelQuery(q) }, '■') },
          { key: 'query_id', label: 'Query id' },
          { key: 'state', label: 'State', render: q => badge(q.state, q.state === 'running' ? 'ok' : 'warn') },
          { key: 'class', label: 'Class' },
          { key: 'elapsed_ms', label: 'Elapsed', num: true, render: q => fmt.ms(q.elapsed_ms) },
          { key: 'queue_position', label: 'Queue position', num: true, render: q => (q.queue_position === undefined || q.queue_position === null ? '' : fmt.num(q.queue_position)) },
          { key: 'fingerprint', label: 'Fingerprint', render: q => h('span', { class: 'mono' }, q.fingerprint || '') },
        ], queries.v.queries || [], { emptyText: 'No active queries for this tenant.' });
      }
      case 'workload': {
        if (!workload.ok) return errorBox(workload.e);
        const w = workload.v;
        return [
          h('p', { class: 'muted small' }, `${fmt.num(w.running)} running · ${fmt.num(w.queued)} queued (queue max ${fmt.num(w.queue_max)}) · max concurrent ${fmt.num(w.max_concurrent_queries)} · CPU ${fmt.pct(w.cpu_utilization)}`),
          table([
            { key: 'class', label: 'Class' },
            { key: 'slots', label: 'Slots', num: true, render: c => (c.slots === c.configured_slots ? fmt.num(c.slots) : `${fmt.num(c.slots)} (of ${fmt.num(c.configured_slots)})`) },
            { key: 'running', label: 'Running', num: true },
            { key: 'queued', label: 'Queued', num: true },
            { key: 'admitted_total', label: 'Admitted', num: true, render: c => fmt.num(c.admitted_total) },
            { key: 'rej', label: 'Refused', num: true, render: c => fmt.num((c.rejected_queue_full_total || 0) + (c.rejected_overloaded_total || 0) + (c.queue_timeouts_total || 0)) },
            { key: 'demoted_total', label: 'Demoted', num: true },
            { key: 'utilization', label: 'Utilization', num: true, render: c => (c.utilization >= 0.9 ? badge(fmt.pct(c.utilization), 'bad') : fmt.pct(c.utilization)) },
            { key: 'queue_wait_p99_ms', label: 'Wait p99', num: true, render: c => fmt.ms(c.queue_wait_p99_ms) },
          ], w.classes || []),
        ];
      }
      case 'memory': {
        const mem = await srv.admin('memory');
        const plan = mem.plan || {};
        const g = (metrics.ok && metrics.v.gauges) || {};
        const pool = mem.cache_pool && mem.cache_pool.stats;
        return [
          kv([
            ['Budget', `${fmt.bytes(plan.budget)} (${plan.source || '?'})`],
            ['Tracked', fmt.bytes(mem.tracked_bytes)],
            ['Resident', fmt.bytes(g.memory_resident_bytes)],
            ['Untracked', fmt.bytes(g.memory_untracked_bytes)],
            ['Per-query limit', fmt.bytes(plan.per_query)],
            pool ? ['Cache pool', `${fmt.bytes(pool.held_bytes)} held · budget ${fmt.bytes(pool.budget_bytes)} of ${fmt.bytes(pool.capacity_bytes)} · minimum ${fmt.bytes(pool.min_bytes)}`] : undefined,
            mem.pressure ? ['Memory pressure', mem.pressure.under_pressure ? badge('under pressure', 'bad') : 'none'] : undefined,
          ]),
          table([
            { key: 'name', label: 'Region' },
            { key: 'used', label: 'Used / limit', render: r => meterRow(r.used, r.limit) },
            { key: 'peak', label: 'Peak', num: true, render: r => fmt.bytes(r.peak) },
          ], ((mem.tree || {}).children || []).map(c => ({ name: c.name, used: c.used, peak: c.peak, limit: c.limit })), { emptyText: 'No memory regions reported.' }),
        ];
      }
      case 'storage': {
        const g = (metrics.ok && metrics.v.gauges) || {};
        return table([{ key: 'k', label: 'Statistic' }, { key: 'v', label: 'Value', num: true }], [
          { k: 'Segments', v: fmt.num(g.segments) },
          { k: 'Segment bytes', v: fmt.bytes(g.segment_bytes) },
          { k: 'Memtable', v: `${fmt.bytes(g.memtable_bytes)} · ${fmt.num(g.memtable_rows)} rows` },
          { k: 'Disk free', v: fmt.bytes(g.disk_free_bytes) },
          { k: 'Compactions', v: fmt.num(g.compactions_total) },
          { k: 'Compaction write limit', v: g.merge_write_rate_bytes === 0 ? 'unlimited' : (g.merge_write_rate_bytes !== undefined ? `${fmt.bytes(g.merge_write_rate_bytes)}/s` : '–') },
          { k: 'Device write bandwidth', v: g.device_write_bandwidth_bytes ? `${fmt.bytes(g.device_write_bandwidth_bytes)}/s` : 'not measured yet' },
          { k: 'Write stalls / rejections', v: `${fmt.num(g.write_stalls_total)} / ${fmt.num(g.write_rejections_total)}` },
          { k: 'Flush failures', v: fmt.num(g.flush_failures_total) },
          { k: 'WAL durable sequence', v: fmt.num(g.wal_durable_seq) },
          { k: 'Query log drops', v: fmt.num(g.query_log_dropped_total) },
          { k: 'Engine state', v: g.engine_failed ? badge('failed', 'bad') : 'healthy' },
        ]);
      }
      case 'snapshots': {
        const snaps = await srv.admin('snapshots');
        const engines = Object.entries(snaps).filter(([, v]) => v && typeof v === 'object');
        return engines.map(([name, e]) => h('div', { class: 'section' },
          h('h3', {}, name === 'query_log' ? 'system.query_log' : name, ' ', e.warn ? badge('retained data above 10% of disk', 'warn') : null),
          h('p', { class: 'muted small' }, `${fmt.num((e.open || []).length)} open · ${fmt.num(e.obsolete_segments)} obsolete segments retained (${fmt.bytes(e.obsolete_bytes)}, ${fmt.pct(e.obsolete_ratio)} of ${fmt.bytes(e.disk_total_bytes)})`),
          table([
            { key: 'id', label: 'Id' },
            { key: 'holder', label: 'Holder' },
            { key: 'age_ms', label: 'Age', num: true, render: x => fmt.age(x.age_ms) },
            { key: 'segments', label: 'Segments', num: true },
            { key: 'obsolete_bytes_pinned', label: 'Retained bytes', num: true, render: x => fmt.bytes(x.obsolete_bytes_pinned) },
          ], e.open || [], { emptyText: 'No open snapshots.' })));
      }
      case 'threads': {
        const t = await srv.admin('threads');
        const pools = t.pools || {};
        return [
          h('p', { class: 'muted small' },
            `${fmt.num(t.registered)} registered of a budget of ${fmt.num(t.budget)} (${fmt.num(t.effective_cpus ?? t.logical_cpus)} effective of ${fmt.num(t.logical_cpus)} logical CPUs${t.cpu && t.cpu.source ? `, from ${t.cpu.source}` : ''})`,
            ' ', t.within_budget === false ? badge('over budget', 'bad') : badge('within budget', 'ok')),
          kv([
            ['Scan pool', pools.scan ? `${fmt.num(pools.scan.workers)} workers · ${fmt.num(pools.scan.active_tasks)} active tasks` : '–'],
            ['Blocking pool', pools.blocking ? `${fmt.num(pools.blocking.workers)}/${fmt.num(pools.blocking.max_workers)} workers · ${fmt.num(pools.blocking.busy)} busy · ${fmt.num(pools.blocking.queued)} queued` : '–'],
          ]),
          table([
            { key: 'name', label: 'Name' },
            { key: 'role', label: 'Role' },
            { key: 'cpu_seconds', label: 'CPU', num: true, render: x => fmt.ms(x.cpu_seconds * 1000) },
            { key: 'cpu_age_ms', label: 'Sampled', num: true, render: x => `${fmt.age(x.cpu_age_ms)} ago` },
          ], t.threads || []),
        ];
      }
      default:
        return null;
    }
  }

  const onVisible = () => { if (!document.hidden) refresh(); };
  document.addEventListener('visibilitychange', onVisible);
  refresh();

  return {
    el,
    dispose() {
      disposed = true;
      clearTimeout(timer);
      document.removeEventListener('visibilitychange', onVisible);
    },
  };
}
