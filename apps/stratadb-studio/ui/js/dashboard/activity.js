// The Activity tab of the dashboard: sessions, throughput, I/O and latency.

import { cardRow, livePage } from './page.js';

const rate = key => m => m.rates && m.rates[key];
const rates = (...keys) => m => keys.map(k => rate(k)(m));
const latency = (kind, q) => m => m.latency && m.latency.interval && m.latency.interval[kind] && m.latency.interval[kind][q];
/** The query counter of the server has six outcomes: ok, invalid, timeout, error, rejected and cancelled. */
const OUTCOMES = {
  Queries: 'All queries that ended, whatever came of them.',
  Errors: 'Invalid queries, timeouts, and queries that a failure or an overload of the server stopped.',
  Refused: 'Queries over a limit: rows, memory or query slots.',
  Cancelled: 'Queries that somebody stopped.',
};
const WIDE = 'The whole server: StrataDB has one database per server.';

function sessionGraph(add, database) {
  const ofTenant = v => { const list = v.queries || []; const active = list.filter(q => q.state === 'running').length; return [list.length, active, list.length - active]; };
  return add.graph(database
    ? { title: 'Database sessions', series: ['Total', 'Active', 'Queued'], rate: 'sessions', source: 'queries', read: ofTenant, tip: "The queries of this connection's role." }
    : { title: 'Server sessions', series: ['Total', 'Active', 'Queued'], rate: 'sessions', source: 'workload', read: w => [w.running + w.queued, w.running, w.queued], tip: 'Queries of all roles: active ones, and those that wait for a slot.' });
}

export const ACTIVITY = {
  id: 'activity', label: 'Activity',
  create: ctx => livePage(ctx, add => {
    const metrics = options => add.graph({ source: 'metrics', tip: ctx.scope === 'database' ? WIDE : undefined, ...options });
    return [
      cardRow(sessionGraph(add, ctx.scope === 'database'),
        metrics({ title: 'Queries per second', series: Object.keys(OUTCOMES), about: Object.values(OUTCOMES), rate: 'queries', read: rates('queries_per_s', 'query_errors_per_s', 'query_rejections_per_s', 'query_cancellations_per_s') })),
      cardRow(metrics({ title: 'Events in', series: ['Events', 'Batches'], rate: 'events', read: rates('ingest_events_per_s', 'ingest_batches_per_s'), tip: 'Events and batches written per second.' }),
        metrics({ title: 'Rows out', series: ['Scanned'], rate: 'rows', read: rates('rows_scanned_per_s'), tip: 'Rows that queries scanned per second.' }),
        metrics({ title: 'Block I/O', series: ['Segment reads', 'WAL writes'], unit: 'bytes', rate: 'io', read: rates('segment_bytes_read_per_s', 'wal_bytes_per_s'), tip: 'Bytes per second.' })),
      cardRow(metrics({ title: 'Query latency', series: ['p50', 'p95', 'p99'], unit: 'ms', rate: 'latency', read: m => ['p50_ms', 'p95_ms', 'p99_ms'].map(q => latency('query', q)(m)), tip: 'Of the queries that ended since the sample before.' }),
        metrics({ title: 'Write latency (p95)', series: ['Ingest', 'WAL sync', 'Flush'], unit: 'ms', rate: 'latency', read: m => ['ingest', 'wal_sync', 'flush'].map(k => latency(k, 'p95_ms')(m)), tip: 'Ingest: until the write is acknowledged.' })),
    ];
  }),
};
