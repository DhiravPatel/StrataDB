// The Messages panel: what the server said about the last run.

import { h, append, clear } from '../dom.js';
import { fmt } from '../util.js';
import { retryOf } from '../ui/state.js';

const MAX_LINES = 200;
const MAX_LINE = 60; // characters of the statement on each side of an error

const known = v => v !== undefined && v !== null;

/** Where the time and the data went, from the answer's statistics. */
function details(resp) {
  const s = resp.stats || {};
  return [
    `Queue ${fmt.us(s.queue_us)}, parse ${fmt.us(s.parse_us)}, plan ${fmt.us(s.plan_us)}, execute ${fmt.us(s.exec_us)}${known(s.cpu_us) ? `, CPU ${fmt.us(s.cpu_us)}` : ''}.`,
    `Rows scanned ${fmt.num(s.rows_scanned)}, matched ${fmt.num(s.rows_matched)}.`,
    known(s.segments_total) ? `Segments scanned ${fmt.num(s.segments_scanned)} of ${fmt.num(s.segments_total)} (pruned ${fmt.num(s.segments_pruned)})${known(s.segment_bytes_read) ? `, read ${fmt.bytes(s.segment_bytes_read)}` : ''}.` : null,
    s.class ? `Work class ${s.final_class && s.final_class !== s.class ? `${s.class}, demoted to ${s.final_class}` : s.class}.` : null,
    resp.query_id ? `Query id ${resp.query_id}${resp.fingerprint ? `, fingerprint ${resp.fingerprint}` : ''}.` : null,
  ].filter(Boolean);
}

/** The server names a byte; the statement here is counted in characters. */
function charAt(sql, byte) {
  return new TextDecoder().decode(new TextEncoder().encode(sql).slice(0, byte)).length;
}

/** The line of the statement an error points at, with a caret below it. */
function pointer(sql, message) {
  const m = /\bat offset (\d+)/.exec(message);
  if (!m || !sql) return null;
  const at = Math.min(charAt(sql, Number(m[1])), sql.length);
  const start = sql.lastIndexOf('\n', at - 1) + 1;
  const end = sql.indexOf('\n', at) < 0 ? sql.length : sql.indexOf('\n', at);
  const from = Math.max(start, at - MAX_LINE), to = Math.min(end, at + MAX_LINE);
  const head = `LINE ${sql.slice(0, start).split('\n').length}: ${from > start ? '...' : ''}`;
  const line = `${head}${sql.slice(from, to).replace(/\t/g, ' ')}${to < end ? '...' : ''}`;
  return { text: `${line}\n${' '.repeat(head.length + at - from)}^`, character: at + 1 };
}

/**
 * What to do about a refused query, in words. Only a refusal by the queue has
 * a code; the other 429s are told apart by "retryable" (docs/api/http.md, Errors).
 */
function refusal(e) {
  const { code, message = '', retryable } = e.body || {};
  if (code === 'SERVER_OVERLOADED') return 'The server is under memory pressure and refuses non-interactive queries. Retry later or make the query cheaper.';
  if (code === 'TOO_MANY_QUERIES') return 'The server has no free query slot for this work class and its queue is full or the wait timed out.';
  if (e.status !== 429) return null;
  const memory = String(message).includes('MEMORY_LIMIT_EXCEEDED');
  if (retryable === false) return `This query is over a limit of the server by itself, so the same query will fail again.${memory ? ' Narrow the time range, add a filter, or sort or group fewer rows.' : ''}`;
  return memory ? 'Other queries hold the memory that this one needs. Retry once they have finished.' : null;
}

export function createMessages(host) {
  const el = h('div', { class: 'messages', tabindex: 0, role: 'log', 'aria-label': 'Messages' });

  function add(text, kind = '') {
    append(el, [h('div', { class: ['message', kind] }, text)]);
    while (el.childNodes.length > MAX_LINES) el.firstChild.remove();
    el.scrollTop = el.scrollHeight;
  }

  /** The messages of a script stand below each other, one block for each statement. */
  function begin({ part }) {
    if (el.firstChild) add('');
    if (part.count > 1) add(`Statement ${part.index + 1} of ${part.count}:`);
  }

  return {
    el, add,
    clear: () => clear(el),
    received(run) {
      const { resp } = run;
      const ms = known(resp.stats && resp.stats.elapsed_ms) ? resp.stats.elapsed_ms : run.ms;
      const n = (resp.rows || []).length;
      if (run.pages.length > 1) { add(`Page ${run.pages.length} fetched: ${n} rows in ${fmt.runtime(ms)} (round trip ${fmt.runtime(run.ms)}).`, 'detail'); return; }
      begin(run);
      add(`Successfully run. Total query runtime: ${fmt.runtime(ms)}.`);
      if (!run.explain) add(`${n} rows affected.`);
      if (run.pages.length && run.pages[0].next) add('This is the first page. The query has more rows.');
      if (resp.partial) add('WARNING:  the server stopped before the result was complete.');
      add('');
      for (const line of [`Round trip ${fmt.runtime(run.ms)}.`, ...details(resp)]) add(line, 'detail');
    },
    failed(run, e) {
      const b = e.body || {};
      const code = b.code || b.error || 'unknown';
      const message = String(b.message || e.message);
      const at = pointer(run.sql, message);
      begin(run);
      add(`ERROR:  ${message}`);
      if (at) add(at.text, 'code');
      add([
        '', `Code: ${code}`, at ? `Character: ${at.character}` : null, b.upstream_status || e.status ? `HTTP status: ${b.upstream_status || e.status}` : null,
        b.query_id ? `Query id: ${b.query_id}` : null, b.request_id ? `Request id: ${b.request_id}` : null,
      ].filter(x => x !== null).join('\n'));
      const hint = refusal(e);
      if (hint) add(`\n${hint}`);
      const retry = retryOf(b, host.rerun);
      if (retry) { append(el, [h('div', { class: 'messages-retry' }, retry)]); el.scrollTop = el.scrollHeight; }
    },
  };
}
