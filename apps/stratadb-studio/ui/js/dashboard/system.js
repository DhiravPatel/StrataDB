// The System tab of the dashboard: Summary, CPU, Memory and Storage of the
// StrataDB process.

import { h } from '../dom.js';
import { fmt } from '../util.js';
import { badge } from '../ui/state.js';
import { prefs } from '../shell/prefs.js';
import { servers } from '../shell/servers.js';
import { barChart, lineChart, pieChart } from '../charts.js';
import { propertyCard, tableCard } from './cards.js';
import { cardRow, livePage } from './page.js';
import { engines } from './state.js';

const sum = o => Object.values(o || {}).reduce((a, b) => a + (b || 0), 0);

const column = (key, label, width, render) => ({ key, label, width, render });
const perSecond = v => (v ? `${fmt.bytes(v)}/s` : null);

function serverInformation(name, v) {
  const version = v.version || {};
  const formats = Object.entries(version.formats || {}).map(([k, n]) => `${k} ${n}`).join(', ');
  return [
    ['Name', name], ['State', v.reachable ? badge(v.ready ? 'Ready' : 'Not ready', v.ready ? 'ok' : 'warn') : badge('Unreachable', 'bad')], ['Engine', v.engine || v.state],
    ['Version', version.server ? `StrataDB ${version.server}` : ''], ['API version', version.api || ''], ['Format versions', formats], ['Address', v.url], ['Role', servers.tenant(name) || ''],
    ['Response time', fmt.ms(v.elapsed_ms)],
  ];
}

function cpuInformation(t) {
  const { scan, blocking } = t.pools || {};
  const cgroup = (t.cpu && t.cpu.cgroup) || {};
  return [
    ['Logical CPUs', fmt.num(t.logical_cpus)], ['Effective CPUs', fmt.num(t.effective_cpus ?? t.logical_cpus)], ['Limit set by', (t.cpu && t.cpu.source) || ''],
    ['CPU quota', cgroup.cpu_quota ?? ''], ['CPU set', cgroup.cpuset_cpus ?? ''],
    ['Threads', h('span', {}, `${fmt.num(t.registered)} of a budget of ${fmt.num(t.budget)} `, t.within_budget === false ? badge('over budget', 'bad') : null)],
    scan && ['Scan pool', `${fmt.num(scan.workers)} workers, ${fmt.num(scan.active_tasks)} active tasks`],
    blocking && ['Blocking pool', `${fmt.num(blocking.workers)} of ${fmt.num(blocking.max_workers)} workers, ${fmt.num(blocking.busy)} busy, ${fmt.num(blocking.queued)} queued`],
  ];
}

function memoryInformation(mem) {
  const pool = mem.cache_pool && mem.cache_pool.stats;
  const pressure = mem.pressure || {};
  return [
    ['Tracked', fmt.bytes(mem.tracked_bytes)], ['Budget', mem.plan ? `${fmt.bytes(mem.plan.budget)} (${mem.plan.source || 'unknown'})` : ''],
    pool && ['Caches hold', `${fmt.bytes(pool.held_bytes)}, at least ${fmt.bytes(pool.min_bytes)} under pressure`],
    ['Memory pressure', pressure.under_pressure ? badge('under pressure', 'bad') : 'none'],
  ];
}

const SUMMARY = {
  id: 'summary', label: 'Summary',
  create: ctx => livePage(ctx, add => {
    const server = propertyCard('Server information');
    const cpu = propertyCard('CPU information');
    const memory = propertyCard('Memory information');
    add.table('threads', 'status', server, v => serverInformation(ctx.conn, v));
    add.table('threads', 'threads', cpu, cpuInformation);
    add.table('threads', 'memory', memory, memoryInformation);
    const graph = add.graph({ title: 'Thread & snapshot count', series: ['Threads', 'Open snapshots'], rate: 'threads', source: 'metrics', read: m => [sum(m.threads_by_role), m.gauges && m.gauges.snapshots_open] });
    return h('div', { class: 'dash-row of-2 dash-top' }, h('div', { class: 'dash-column' }, server.el, cpu.el), h('div', { class: 'dash-column' }, graph, memory.el));
  }),
};

const CLASSES = ['interactive', 'normal', 'batch'];

const CPU = {
  id: 'cpu', label: 'CPU',
  create: ctx => livePage(ctx, add => {
    const table = tableCard({
      title: 'Thread CPU usage', inline: true, rowKey: t => t.id, sort: { key: 'cpu_seconds', dir: 'desc' },
      columns: [
        column('id', 'No.', 60), column('name', 'Name', 200), column('role', 'Role', 120), column('cpu_seconds', 'CPU time', 140, t => fmt.ms(t.cpu_seconds * 1000)),
        column('cpu_age_ms', 'Sampled', 140, t => `${fmt.age(t.cpu_age_ms)} ago`), column('affinity', 'Affinity', 140),
      ],
    });
    add.table('threadCpu', 'threads', table, v => (v.threads || []).map((t, i) => ({ id: i + 1, ...t })));
    const byClass = m => CLASSES.map(c => (m.workload && m.workload.running ? (m.workload.running[c] || 0) + (m.workload.queued[c] || 0) : null));
    return [
      cardRow(add.graph({ title: 'CPU usage', series: ['Used', 'Idle'], unit: 'percent', rate: 'cpu', source: 'workload', read: w => { const used = Math.min(100, w.cpu_utilization * 100); return [used, 100 - used]; }, tip: 'Of the CPUs that the server may use.' }),
        add.graph({ title: 'Load by work class', series: ['Interactive', 'Normal', 'Batch'], rate: 'load', source: 'metrics', read: byClass, tip: 'Queries that run or wait, by work class.' })),
      table.el,
    ];
  }),
};

function meter(r) {
  if (!(r.limit > 0)) return '';
  const share = Math.min(1, r.used / r.limit);
  const fill = h('span', { class: 'meter-fill' });
  fill.style.width = `${(share * 100).toFixed(1)}%`;
  return h('span', { class: 'meter-row' }, h('span', { class: ['meter', share > 0.9 ? 'bad' : share > 0.7 ? 'warn' : ''] }, fill), fmt.pct(r.used / r.limit));
}

/** The memory tree as rows: "query", "query / tenant:demo". */
function regionRows(node, path = '') {
  return (node.children || []).flatMap(c => {
    const name = path ? `${path} / ${c.name}` : c.name;
    return [{ name, used: c.used, limit: c.limit, peak: c.peak }, ...regionRows(c, name)];
  });
}

const MEMORY = {
  id: 'memory', label: 'Memory',
  create: ctx => livePage(ctx, add => {
    const table = tableCard({
      title: 'Region memory usage', inline: true, rowKey: r => r.name,
      columns: [
        column('name', 'Name', 260), column('used', 'Memory usage', 140, r => fmt.bytes(r.used)), column('limit', 'Limit', 140, r => (r.limit > 0 ? fmt.bytes(r.limit) : 'none')),
        column('peak', 'Peak', 140, r => fmt.bytes(r.peak)), { ...column('share', 'Used of limit', 200, meter), sortValue: r => (r.limit > 0 ? r.used / r.limit : null) },
      ],
    });
    add.table('regions', 'memory', table, v => regionRows(v.tree || {}));
    const pool = v => (v.cache_pool && v.cache_pool.stats) || {};
    return [
      cardRow(add.graph({ title: 'Memory', series: ['Budget', 'Resident', 'Untracked'], unit: 'bytes', rate: 'memory', source: 'metrics', read: m => ['memory_budget_bytes', 'memory_resident_bytes', 'memory_untracked_bytes'].map(k => m.gauges && m.gauges[k]) }),
        add.graph({ title: 'Cache memory', series: ['Capacity', 'Budget', 'Held'], unit: 'bytes', rate: 'cache', source: 'memory', read: v => [pool(v).capacity_bytes, pool(v).budget_bytes, pool(v).held_bytes] })),
      table.el,
    ];
  }),
};

// ---------------------------------------------------------------------------
// System > Storage

function engineInformation(g, throttle) {
  const limit = g.merge_write_rate_bytes;
  return [
    ['Engine state', g.engine_failed ? badge('failed', 'bad') : 'healthy'], ['Memtable', `${fmt.bytes(g.memtable_bytes)}, ${fmt.num(g.memtable_rows)} rows`],
    ['Compactions', fmt.num(g.compactions_total)], ['Compaction write limit', limit === 0 ? 'unlimited' : perSecond(limit) || ''],
    throttle && ['Compaction waited', `${fmt.ms(throttle.wait_seconds * 1000)} in ${fmt.num(throttle.waits)} waits`],
    ['Device write bandwidth', perSecond(g.device_write_bandwidth_bytes) || 'not measured yet'], ['Write stalls', fmt.num(g.write_stalls_total)], ['Write rejections', fmt.num(g.write_rejections_total)],
    ['Quota rejections', fmt.num(g.quota_rejections_total)], ['Flush failures', fmt.num(g.flush_failures_total)], ['WAL durable sequence', fmt.num(g.wal_durable_seq)], ['Query log entries dropped', fmt.num(g.query_log_dropped_total)],
  ];
}

function diskRows(all, g) {
  const free = g.disk_free_bytes;
  return engines(all).map(e => ({
    table: e.table, total: e.disk_total_bytes, used: e.disk_total_bytes - free, free,
    segments: e.table === 'logs' ? g.segments : null, bytes: e.table === 'logs' ? g.segment_bytes : null,
    replaced: e.obsolete_segments, retained: e.obsolete_bytes, ratio: e.obsolete_ratio, warn: e.warn,
  }));
}

const orNone = render => (v => (v === null || v === undefined || !isFinite(v) ? '' : render(v)));
const bytes = orNone(fmt.bytes);
const number = orNone(fmt.num);

/** What snapshots and grace periods keep on disk, and its share of the disk. */
function retained(r) {
  const text = `${bytes(r.retained)} (${fmt.pct(r.ratio)})`;
  return r.warn ? h('span', {}, `${text} `, badge('above 10% of disk', 'warn')) : text;
}

function diskTable() {
  return tableCard({
    title: 'Disk information', search: false, rowKey: r => r.table,
    columns: [
      column('table', 'Table', 140), column('total', 'Total space', 100, r => bytes(r.total)), column('used', 'Used space', 100, r => bytes(r.used)), column('free', 'Free space', 100, r => bytes(r.free)),
      column('segments', 'Segments', 90, r => number(r.segments)), column('bytes', 'Segment bytes', 110, r => bytes(r.bytes)), column('replaced', 'Replaced segments', 146, r => number(r.replaced)),
      column('retained', 'Retained bytes', 140, retained),
    ],
  });
}

/** Counters of each device, from the metric families. */
function deviceCounters(families) {
  const latency = families.find(f => f.name === 'strata_io_latency_seconds');
  const out = {};
  for (const s of (latency && latency.samples) || []) {
    const { device, op } = s.labels;
    const kind = s.name.endsWith('_count') ? 'count' : s.name.endsWith('_sum') ? 'sum' : null;
    if (!kind || !device) continue;
    out[device] = out[device] || {};
    out[device][`${op}_${kind}`] = s.value;
  }
  return out;
}

const totalOf = (families, name) => { const f = families.find(x => x.name === name); return f ? f.samples.reduce((n, s) => n + s.value, 0) : null; };

/** Turns counters into rates per second between two calls; the first call gives gaps. */
function rateOf() {
  let before = null;
  return values => {
    const now = Date.now();
    const last = before;
    before = { now, values };
    return values.map((v, i) => (last && typeof v === 'number' && v >= last.values[i] ? ((v - last.values[i]) * 1000) / (now - last.now) : null));
  };
}

/** The graphs of the devices, made when the metrics name them. */
function deviceCards(add) {
  const host = h('div', { class: 'dash-devices' });
  const every = () => prefs.get('dashboard.rate.device');
  const graph = options => add.chart(lineChart({ every, ...options }));
  const transfer = graph({ title: 'Data transfer', series: ['Read', 'WAL write'], unit: 'bytes', tip: 'Bytes per second, all devices.' });
  const moved = rateOf();
  const devices = new Map();
  const make = (name, first) => {
    const d = {
      count: graph({ title: 'I/O operations count', series: ['Read', 'Write', 'Flush'], tip: 'Operations per second.' }), countRate: rateOf(),
      time: graph({ title: 'Time spent in I/O', series: ['Read', 'Write', 'Flush'], unit: 'ms', tip: 'Milliseconds of I/O calls per second; calls run side by side.' }), timeRate: rateOf(),
    };
    host.append(h('section', { class: 'dash-card' }, h('div', { class: 'dash-card-head' }, h('h3', {}, `Device ${name}`)),
      h('div', { class: 'dash-inner' }, first ? cardRow(d.count.el, transfer.el, d.time.el) : cardRow(d.count.el, d.time.el))));
    devices.set(name, d);
    return d;
  };
  const ops = ['read', 'write', 'flush'];
  add.reader('device', 'families', r => {
    if (!r.ok) { for (const d of devices.values()) { d.count.push(null); d.time.push(null); } return; }
    const list = r.v.families;
    for (const [name, c] of Object.entries(deviceCounters(list))) {
      const d = devices.get(name) || make(name, !devices.size);
      d.count.push(d.countRate(ops.map(o => c[`${o}_count`])));
      d.time.push(d.timeRate(ops.map(o => c[`${o}_sum`] * 1000)));
    }
    if (!devices.size && !host.firstChild) host.append(cardRow(transfer.el));
    transfer.push(moved([totalOf(list, 'strata_io_read_bytes_total'), totalOf(list, 'strata_wal_bytes_total')]));
  });
  return host;
}

const STORAGE = {
  id: 'storage', label: 'Storage',
  create: ctx => livePage(ctx, add => {
    const disk = diskTable();
    const engine = propertyCard('Storage engine');
    const pie = pieChart({ label: 'Disk space' });
    const bars = add.chart(barChart({ label: 'Disk usage', series: ['Used space', 'Available space'] }));
    add.reader('device', 'metrics', async m => {
      const [files, throttle] = await Promise.all([ctx.source.snapshots(), ctx.source.throttle()]);
      if (!m.ok) return;
      const g = m.v.gauges || {};
      engine.show(engineInformation(g, throttle.ok ? throttle.v : null));
      disk.settle(files, v => diskRows(v, g));
      if (!files.ok) return;
      const rows = diskRows(files.v, g);
      bars.set(rows.map(x => [x.table, [x.used, x.free]]));
      const [first] = rows;
      const ours = (g.segment_bytes || 0) + (g.obsolete_retained_bytes || 0);
      if (first) pie.set([['Segments', g.segment_bytes || 0], ['Replaced segments', g.obsolete_retained_bytes || 0], ['Other files', Math.max(0, first.used - ours)], ['Free space', first.free]]);
    });
    return [disk.el, cardRow(pie.el, bars.el), engine.el, deviceCards(add)];
  }),
};

export const SYSTEM = { id: 'system', label: 'System', create: ctx => ctx.tabbed('System', [SUMMARY, CPU, MEMORY, STORAGE]) };
