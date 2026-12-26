// The Configuration tab of the dashboard: the settings the server reports.
//
// StrataDB has no list of its settings. The table shows the ones that its
// administration endpoints and metrics tell, under the names of the
// configuration file (docs/operations/configuration.md).

import { h, replace } from '../dom.js';
import { fmt } from '../util.js';
import { errorBox } from '../ui/state.js';
import { servers } from '../shell/servers.js';
import { tableCard } from './cards.js';

const DAY_MS = 86400000;

/** [name, category, value, unit, description]; a row without a value is left out. */
const size = (v, per = '') => { if (typeof v !== 'number') return [undefined, '']; const [n, unit] = fmt.bytes(v).split(' '); return [n, unit + per]; };
const share = (part, whole) => (whole > 0 && typeof part === 'number' ? String(Math.round((part / whole) * 100) / 100) : undefined);

function workloadRows(w) {
  const slots = c => ((w.classes || []).find(x => x.class === c) || {}).configured_slots;
  return [
    ['max_concurrent_queries', 'Limits', w.max_concurrent_queries, '', 'Queries that may run at the same time, all work classes together.'],
    ['queue_max', 'Workload', w.queue_max, '', 'Queries that may wait for a slot; beyond it they are refused.'],
    ...['interactive', 'normal', 'batch'].map(c => [`${c}_slots`, 'Workload', slots(c), '', `Queries of the class "${c}" that may run at the same time.`]),
  ];
}

function memoryRows(m) {
  const plan = m.plan || {};
  return [
    ['max_server_memory_bytes', 'Memory', ...size(plan.budget), `Memory budget of the process (from: ${plan.source || 'unknown'}).`],
    ['max_query_memory_bytes', 'Memory', ...size(plan.per_query), 'The most memory that one query may use.'],
    ['ingest_memory_ratio', 'Memory', share(plan.ingest, plan.budget), '', `Share of the budget for memtables: ${fmt.bytes(plan.ingest)}.`],
    ['cache_memory_ratio', 'Memory', share(plan.cache, plan.budget), '', `Share of the budget for caches: ${fmt.bytes(plan.cache)}.`],
    ['cache_min_ratio', 'Memory', share(plan.cache_min, plan.cache), '', `Share of the caches that stays under memory pressure: ${fmt.bytes(plan.cache_min)}.`],
    ['merge_memory_ratio', 'Memory', share(plan.background, plan.budget), '', `Share of the budget for compaction and retention: ${fmt.bytes(plan.background)}.`],
    ['memory_pressure_watermark', 'Memory', plan.pressure_watermark, '', 'Share of the cgroup limit at which the caches shrink.'],
    ['untracked_warn_ratio', 'Memory', plan.untracked_warn_ratio, '', 'Warn when this share of the resident memory is not tracked.'],
  ];
}

function threadRows(t) {
  const pools = t.pools || {};
  const scan = pools.scan || {};
  const blocking = pools.blocking || {};
  return [
    ['scan_threads', 'Limits', scan.workers, '', 'Threads of the shared scan pool.'],
    ['blocking_threads', 'Limits', blocking.max_workers, '', 'The most threads for commits, queries and administration.'],
    ['blocking_queue', 'Limits', blocking.queue_capacity, '', 'Jobs that may wait for such a thread (read only).'],
    ['thread_budget', 'Limits', t.budget, '', 'Threads that the engine may have: 2 for each effective CPU, and 32 (read only).'],
    ['effective_cpus', 'Limits', t.effective_cpus ?? t.logical_cpus, '', `CPUs that the thread pools are sized for, out of ${fmt.num(t.logical_cpus)} (read only).`],
  ];
}

function throttleRows(t) {
  const automatic = t.configured === null || t.configured === undefined;
  return [
    ['merge_max_write_bytes_per_sec', 'Storage', ...(automatic ? ['automatic', ''] : t.configured === 0 ? ['unlimited', ''] : size(t.configured, '/s')), 'Write rate limit of compaction and other background work.'],
    ['merge_write_rate', 'Storage', ...(t.rate === 0 ? ['unlimited', ''] : size(t.rate, '/s')), 'The limit that applies now; it is higher while the server is idle (read only).'],
  ];
}

function familyRows({ families }) {
  const value = name => { const f = (families || []).find(x => x.name === name); const s = f && (f.samples || [])[0]; return s ? s.value : undefined; };
  return [
    ['max_open_files', 'Storage', value('strata_io_max_open_files'), '', 'Segment files that may be open at the same time.'],
    ['io_max_inflight_per_device', 'Storage', value('strata_io_max_inflight_per_device'), '', 'I/O calls that may run at the same time on one device.'],
  ];
}

function versionRows(v) {
  const version = v.version || {};
  return [
    ['server_version', 'Version', version.server, '', 'Version of the server (read only).'], ['api_version', 'Version', version.api, '', 'Version of the HTTP API (read only).'],
    ...Object.entries(version.formats || {}).map(([k, n]) => [`${k}_format`, 'Version', n, '', `Version of the ${k.replace('_', ' ')} format that the server writes (read only).`]),
  ];
}

/** What the studio read when it connected. */
function objectRows(conn) {
  const { who, schema, backups, retention } = servers.data(conn);
  const log = schema && schema.ok && (schema.v.tables || []).find(t => t.name === 'system.query_log');
  const policy = retention && retention.ok ? retention.v.policy : undefined;
  return [
    ['query_log', 'Observability', log ? (log.enabled === false ? 'off' : 'on') : undefined, '', 'Record every query in system.query_log.'],
    ['backup_dir', 'Backup', backups && backups.ok ? (backups.v.enabled ? 'set' : 'not set') : undefined, '', 'Directory for the backups that the API starts.'],
    ['retention_max_age', 'Retention', policy === undefined ? undefined : policy ? fmt.num(policy.max_age_ms / DAY_MS, 2) : 'keep forever', policy ? 'd' : '', "Older events of the token's role are deleted."],
    ['retention_hold', 'Retention', policy === undefined ? undefined : policy && policy.hold ? 'on' : 'off', '', 'While it is on, retention deletes nothing.'],
    ...(who && who.ok ? [
      ['role', 'Authentication', who.v.tenant, '', "The role (tenant) of the connection's token."], ['permissions', 'Authentication', (who.v.permissions || []).join(', '), '', 'What the token may do.'],
      ['token_expires', 'Authentication', who.v.expires_ms ? fmt.time(who.v.expires_ms) : 'never', '', 'When the token stops working.'],
    ] : []),
  ];
}

const asObjects = rows => rows.filter(r => r[2] !== undefined && r[2] !== null && r[2] !== '')
  .map(([name, category, value, unit, description]) => ({ name, category, value: typeof value === 'number' ? fmt.num(value, 2) : String(value), unit, description }))
  .sort((a, b) => a.category.localeCompare(b.category));

export const CONFIGURATION = {
  id: 'configuration', label: 'Configuration',
  create(ctx) {
    const table = tableCard({
      rowKey: r => `${r.category}/${r.name}`, title: '', label: 'Configuration',
      columns: [{ key: 'name', label: 'Name', width: 240 }, { key: 'category', label: 'Category', width: 130 }, { key: 'value', label: 'Value', width: 240 }, { key: 'unit', label: 'Unit', width: 70 }, { key: 'description', label: 'Description' }],
    });
    const problem = h('div', { class: 'dash-problem' });
    const PARTS = [['status', versionRows], ['workload', workloadRows], ['memory', memoryRows], ['threads', threadRows], ['throttle', throttleRows], ['families', familyRows]];
    let turn = 0;
    async function load() {
      turn += 1;
      const mine = turn;
      const answers = await Promise.all(PARTS.map(([read]) => ctx.source[read]()));
      if (mine !== turn) return;
      table.show(asObjects([...objectRows(ctx.conn), ...answers.flatMap((r, i) => (r.ok ? PARTS[i][1](r.v) : []))]));
      const bad = answers.find(r => !r.ok);
      replace(problem, bad ? errorBox(bad.e, { onRetry: load }) : null);
    }
    return { el: h('div', { class: 'dash-page dash-fill' }, problem, table.el), start: load, stop() { turn += 1; } };
  },
};
