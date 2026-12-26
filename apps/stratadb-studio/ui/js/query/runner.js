// Runs statements for one Query Tool: query ids, paging, cancelling and the
// state of the server's queue. No UI.
//
//   const r = createRunner({ server: () => 'local', options: () => ({ pageSize, timeout, workloadClass, limit }),
//                            events: { started, progress, received, failed, finished } });
//   r.execute([{ sql, from }], 'run' | 'explain' | 'analyze')   one after the other, until one fails
//   r.loadPage()   r.cancel()   r.running   r.dispose()
//
// Every event gets the run:
//   { id, server, source, sql, mode, explain, startedAt, paginate, columns, pages: [{ rows, next }],
//     resp, ms, error, from, prefix, part: { index, count } }
//   server where it runs, also its next pages after the tool changed its connection
//   source the statement as written; sql what is sent (EXPLAIN and LIMIT added)
//   from   where source stands in the editor; prefix: length of the added EXPLAIN
//   part   which statement of a script it is, from 0
//   resp   the last answer: columns, rows, stats, explain, query_id, fingerprint, next_cursor
//   ms     its round trip as seen here
// Events of a run that was replaced or of a closed tool are dropped.

import { server as api } from '../api.js';
import { randomId } from '../util.js';
import { tokenize } from '../sql.js';

const POLL_MS = 1000;
let nextRun = 0;

const cannotPaginate = e => e.status === 400 && /cannot be paginated/i.test((e.body && e.body.message) || '');
const isExplain = sql => tokenize(sql).find(([cls, s]) => s.trim() && cls !== 'tok-com')?.[1].toUpperCase() === 'EXPLAIN';
const hasLimit = sql => tokenize(sql).some(([cls, s]) => cls === 'tok-kw' && s.toUpperCase() === 'LIMIT');

function statementOf({ sql, from = 0 }, mode, limit) {
  const plan = isExplain(sql);
  const prefix = mode === 'run' || plan ? '' : mode === 'analyze' ? 'EXPLAIN ANALYZE ' : 'EXPLAIN ';
  const text = limit && !hasLimit(sql) ? `${sql}\nLIMIT ${limit}` : sql;
  return { source: sql, sql: prefix + text, mode, explain: plan || Boolean(prefix), from, prefix: prefix.length };
}

export function createRunner({ server, options, events }) {
  let run = null;       // the last run, kept for loadPage
  let running = false;  // from the first started to the last received or failed
  let inflight = null;  // { id, srv } of the request on the wire
  let stopped = false;  // Cancel was asked for: the rest of a script does not run
  let poll = 0;
  let disposed = false;

  function request(cursor) {
    const { pageSize, timeout, workloadClass } = options();
    const body = { query: run.sql, query_id: randomId() };
    if (timeout >= 1 && timeout <= 300) body.timeout_ms = Math.round(timeout) * 1000;
    if (workloadClass) body.workload_class = workloadClass;
    if (run.paginate && !run.explain) body.page_size = pageSize;
    if (cursor) body.cursor = cursor;
    return body;
  }

  /** Reads the queue state each second; 404 once the query has finished. */
  function watch(sent) {
    clearInterval(poll);
    poll = setInterval(async () => {
      if (document.hidden) return;
      try {
        const s = await sent.srv.queryStatus(sent.id);
        if (inflight === sent && !disposed) events.progress(run, s);
      } catch { /* finished meanwhile */ }
    }, POLL_MS);
  }

  async function send(cursor) {
    const body = request(cursor);
    const sent = { id: body.query_id, srv: api(run.server) };
    inflight = sent;
    watch(sent);
    const t0 = performance.now();
    try {
      const resp = await sent.srv.queryExact(body);
      Object.assign(run, { resp, ms: performance.now() - t0 });
      return resp;
    } finally {
      inflight = null;
      clearInterval(poll);
    }
  }

  /** Aggregates cannot be paginated: they run once more without a page size. */
  async function first() {
    try {
      return await send(null);
    } catch (e) {
      if (!cannotPaginate(e) || disposed || stopped) throw e;
      run.paginate = false;
      return send(null);
    }
  }

  /** Sends one request of the current run. last: nothing follows it. True when it worked. */
  async function attempt(work, last) {
    run.startedAt = performance.now();
    run.error = null;
    running = true;
    events.started(run);
    let failure = null;
    try { await work(); } catch (e) { failure = e; }
    running = !failure && !last && !stopped && !disposed;
    if (disposed) return false;
    events.finished(run);
    if (failure) { run.error = failure; events.failed(run, failure); } else events.received(run);
    return !failure;
  }

  async function firstPage() {
    const resp = await first();
    run.columns = resp.columns || [];
    if (resp.explain) run.paginate = false;
    else run.pages.push({ rows: resp.rows || [], next: resp.next_cursor || null });
  }

  return {
    get running() { return running; },
    get run() { return run; },
    async execute(list, mode = 'run') {
      if (running) return;
      stopped = false;
      for (let i = 0; i < list.length; i += 1) {
        nextRun += 1;
        run = { ...statementOf(list[i], mode, options().limit), id: nextRun, server: server(), part: { index: i, count: list.length }, paginate: true, columns: [], pages: [], resp: null, ms: 0, error: null };
        if (!(await attempt(firstPage, i === list.length - 1)) || stopped) return;
      }
    },
    async loadPage() {
      const last = run && run.pages[run.pages.length - 1];
      if (running || !last || !last.next) return;
      await attempt(async () => {
        const resp = await send(last.next);
        run.pages.push({ rows: resp.rows || [], next: resp.next_cursor || null });
      }, true);
    },
    /** Rejects with status 404 when the query already finished. */
    cancel() {
      stopped = true;
      return inflight ? inflight.srv.cancel(inflight.id) : Promise.resolve(null);
    },
    dispose() {
      disposed = true;
      clearInterval(poll);
      // Leaving a running query behind would hold a server slot: cancel it.
      if (inflight) inflight.srv.cancel(inflight.id).catch(() => {});
    },
  };
}
