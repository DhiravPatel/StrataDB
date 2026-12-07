// The Query Tool, laid out like desktop database query tools:
//
//   toolbar   Open · Save | Execute (F5) · Explain (F7) · Explain Analyze
//             (Shift+F7) · Stop (Esc) | row limit | Download (F8) | Clear
//             … execute options: work class, timeout
//   top       [Query] [Query History]           editor with line numbers
//   ─ splitter ─
//   bottom    [Data Output] [Messages] [Explain] paged grid with typed
//             column headers, server messages, plans
//   status    Total rows · Query complete 00:00:00.123 · Ln 1, Col 1
//
// Queries run through the studio proxy with a query id (cancellable),
// are paged when the server allows it, and are kept in a per-server
// history.

import { h, replace, clear, fmt, errorBox, empty, toast, randomId, storageGet, storageSet, badge } from './dom.js';
import { server } from './api.js';
import { createEditor } from './editor.js';
import { toCSV, toJSON, download, stamp } from './export.js';
import { icon } from './icons.js';
import { openMenuAt } from './menu.js';

const HISTORY_MAX = 100;
const HISTORY_SQL_MAX = 16 * 1024;
const CELL_PREVIEW = 200;
const MESSAGES_MAX = 200;
const FILE_MAX_BYTES = 1 << 20;
const SPLIT_KEY = 'strata-studio:qt-split';

function historyKey(conn) {
  return `strata-studio:history:${conn}`;
}

export function loadHistory(conn) {
  const v = storageGet(historyKey(conn), []);
  return Array.isArray(v) ? v.slice(0, HISTORY_MAX) : [];
}

function pushHistory(conn, entry) {
  const sql = entry.sql.slice(0, HISTORY_SQL_MAX);
  const list = loadHistory(conn).filter(e => e.sql !== sql);
  list.unshift({ ...entry, sql });
  storageSet(historyKey(conn), list.slice(0, HISTORY_MAX));
}

function cellView(v) {
  if (v === undefined) return { text: '', cls: 'missing', title: 'missing' };
  if (v === null) return { text: '[null]', cls: 'null', title: 'null' };
  if (typeof v === 'object') {
    const s = JSON.stringify(v);
    return { text: s.length > CELL_PREVIEW ? `${s.slice(0, CELL_PREVIEW)}…` : s, cls: 'obj' };
  }
  if (typeof v === 'number') return { text: String(v), cls: 'num' };
  if (typeof v === 'boolean') return { text: String(v), cls: 'bool' };
  const s = String(v);
  return { text: s.length > CELL_PREVIEW ? `${s.slice(0, CELL_PREVIEW)}…` : s, cls: '' };
}

/** The type label under a column name, from the first non-empty value. */
export function columnType(rows, c) {
  for (const r of rows) {
    const v = r[c];
    if (v === undefined || v === null) continue;
    if (typeof v === 'number') return Number.isInteger(v) ? 'integer' : 'double';
    if (typeof v === 'boolean') return 'boolean';
    if (typeof v === 'object') return Array.isArray(v) ? 'list' : 'map';
    if (/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d/.test(v)) return 'timestamp';
    return 'string';
  }
  return 'unknown';
}

/** 00:00:00.123 */
function clock(ms) {
  if (!isFinite(ms)) return '–';
  const t = Math.max(0, Math.round(ms));
  const p = (n, w = 2) => String(n).padStart(w, '0');
  return `${p(Math.floor(t / 3600000))}:${p(Math.floor(t / 60000) % 60)}:${p(Math.floor(t / 1000) % 60)}.${p(t % 1000, 3)}`;
}

/**
 * `columnTypes`: a function returning declared types by column name (from
 * the server's schema), used before inferring a type from the values.
 */
export function createQueryTool(conn, { sql = '', columnTypes = () => new Map() } = {}) {
  const srv = server(conn);
  const st = {
    running: false, queryId: null, startedAt: 0, timer: null, poll: null,
    sql: '', paginate: true, explain: false, pages: [], pageIndex: 0, columns: [],
    last: null, disposed: false, lastMode: 'run',
  };

  // ---------------------------------------------------------------------------
  // Toolbar

  const tb = (ic, label, onClick, cls) => h('button', { class: ['tool-btn', cls], type: 'button', title: label, 'aria-label': label, onclick: onClick }, icon(ic));
  const fileInput = h('input', { type: 'file', accept: '.sql,.txt,text/plain', class: 'visually-hidden', tabindex: -1, 'aria-hidden': 'true' });
  const openBtn = tb('open', 'Open File', () => fileInput.click());
  const saveBtn = tb('save', 'Save File', saveFile);
  const runBtn = tb('play', 'Execute query (F5); runs the selection if any', () => run('run'), 'run');
  const explainBtn = tb('explain', 'Explain (F7)', () => run('explain'));
  const analyzeBtn = tb('analyze', 'Explain Analyze (Shift+F7)', () => run('analyze'));
  const cancelBtn = tb('stop', 'Cancel query (Esc)', cancel, 'stop');
  cancelBtn.disabled = true;
  const limit = h('select', { class: 'tool-select', title: 'Rows per page', 'aria-label': 'Rows per page' },
    [['100', '100 rows'], ['500', '500 rows'], ['1000', '1000 rows'], ['5000', '5000 rows'], ['50', '50 rows']].map(([v, l]) => h('option', { value: v }, l)));
  limit.value = String(storageGet('strata-studio:qt-limit', '1000'));
  limit.addEventListener('change', () => storageSet('strata-studio:qt-limit', limit.value));
  const dlBtn = tb('download', 'Download results (F8 for CSV)', e => openMenuAt([
    { label: 'Download as CSV', shortcut: 'F8', onClick: () => exportRows('csv') },
    { label: 'Download as JSON', onClick: () => exportRows('json') },
  ], { anchor: e.currentTarget }));
  dlBtn.disabled = true;
  const clearBtn = tb('clear', 'Clear Query', () => { editor.value = ''; editor.focus(); });
  const klass = h('select', { class: 'tool-select', title: 'Work class (a request can lower it, never raise it)', 'aria-label': 'Work class' },
    h('option', { value: '' }, 'class: auto'), h('option', { value: 'normal' }, 'class: normal'), h('option', { value: 'batch' }, 'class: batch'));
  const timeout = h('input', { class: 'tool-input', type: 'number', min: 1, max: 300, step: 1, value: 60, title: 'Timeout (seconds)', 'aria-label': 'Timeout in seconds' });
  const toolbar = h('div', { class: 'qt-toolbar', role: 'toolbar', 'aria-label': 'Query Tool' },
    h('div', { class: 'tool-group' }, openBtn, saveBtn),
    h('div', { class: 'tool-group' }, runBtn, explainBtn, analyzeBtn, cancelBtn),
    h('div', { class: 'tool-group' }, limit),
    h('div', { class: 'tool-group' }, dlBtn, clearBtn),
    h('div', { class: 'grow' }),
    h('div', { class: 'tool-group' }, klass, h('label', { class: 'tool-label' }, 'timeout (s)', timeout)),
    fileInput);

  // ---------------------------------------------------------------------------
  // Panes

  const lnCol = h('span', { class: 'sb-item' }, 'Ln 1, Col 1');
  const editor = createEditor({
    value: sql,
    onRun: () => run('run'),
    onCursor: (ln, col, sel) => { lnCol.textContent = `Ln ${ln}, Col ${col}${sel ? ` (${sel} selected)` : ''}`; },
  });
  const historyBox = h('div', { class: 'qt-history' });
  const topTabs = paneTabs([['query', 'Query'], ['history', 'Query History']], which => {
    editorBox.hidden = which !== 'query';
    historyBox.hidden = which !== 'history';
    if (which === 'history') renderHistory(); else editor.focus();
  });
  const editorBox = h('div', { class: 'qt-editor' }, editor.el);
  historyBox.hidden = true;
  const top = h('div', { class: 'qt-top' }, topTabs.el, editorBox, historyBox);

  const grid = h('div', { class: 'qt-grid' }, empty('Run a query to see results here.'));
  const messages = h('pre', { class: 'qt-messages', tabindex: 0, 'aria-label': 'Messages' });
  const explainBox = h('div', { class: 'qt-explain' }, empty('Use Explain (F7) or Explain Analyze (Shift+F7) to see the plan.'));
  const prevBtn = h('button', { class: 'tool-btn small', type: 'button', disabled: true, title: 'Previous page', 'aria-label': 'Previous page', onclick: () => gotoPage(st.pageIndex - 1) }, '◀');
  const nextBtn = h('button', { class: 'tool-btn small', type: 'button', disabled: true, title: 'Next page', 'aria-label': 'Next page', onclick: nextPage }, '▶');
  const pageInfo = h('span', { class: 'muted small' });
  const pager = h('div', { class: 'qt-pager', hidden: true }, prevBtn, pageInfo, nextBtn);
  const bottomTabs = paneTabs([['data', 'Data Output'], ['messages', 'Messages'], ['explain', 'Explain']], which => {
    grid.hidden = which !== 'data';
    messages.hidden = which !== 'messages';
    explainBox.hidden = which !== 'explain';
  }, pager);
  messages.hidden = true;
  explainBox.hidden = true;
  const detail = h('div', { class: 'qt-detail', hidden: true });
  const bottom = h('div', { class: 'qt-bottom' }, bottomTabs.el, grid, messages, explainBox, detail);

  const splitter = h('div', { class: 'hsplitter', role: 'separator', 'aria-orientation': 'horizontal', 'aria-label': 'Resize the editor', tabindex: 0 });
  const body = h('div', { class: 'qt-body' }, top, splitter, bottom);

  const sbRows = h('span', { class: 'sb-item' }, 'Total rows: 0');
  const sbState = h('span', { class: 'sb-item' });
  const sbTime = h('span', { class: 'sb-item' });
  const statusBar = h('div', { class: 'qt-statusbar', role: 'status', 'aria-live': 'polite' },
    sbRows, sbState, sbTime, h('span', { class: 'grow' }), h('span', { class: 'sb-item muted' }, conn), lnCol);

  const el = h('div', { class: 'qt' }, toolbar, body, statusBar);

  // Split between the editor and the results (fraction of the height).
  const setSplit = f => {
    const v = Math.min(0.85, Math.max(0.15, f));
    top.style.flexBasis = `${(v * 100).toFixed(1)}%`;
    return v;
  };
  setSplit(storageGet(SPLIT_KEY, 0.45));
  splitter.addEventListener('pointerdown', e => {
    e.preventDefault();
    splitter.setPointerCapture(e.pointerId);
    const r = body.getBoundingClientRect();
    const move = ev => setSplit((ev.clientY - r.top) / r.height);
    const up = ev => {
      splitter.releasePointerCapture(ev.pointerId);
      splitter.removeEventListener('pointermove', move);
      splitter.removeEventListener('pointerup', up);
      storageSet(SPLIT_KEY, top.getBoundingClientRect().height / r.height);
    };
    splitter.addEventListener('pointermove', move);
    splitter.addEventListener('pointerup', up);
  });
  splitter.addEventListener('keydown', e => {
    if (e.key !== 'ArrowUp' && e.key !== 'ArrowDown') return;
    e.preventDefault();
    const r = body.getBoundingClientRect();
    const f = top.getBoundingClientRect().height / r.height + (e.key === 'ArrowUp' ? -0.05 : 0.05);
    storageSet(SPLIT_KEY, setSplit(f));
  });

  // ---------------------------------------------------------------------------

  function message(text, kind = '') {
    const line = h('div', { class: ['msg-line', kind] }, text);
    messages.append(line);
    while (messages.childNodes.length > MESSAGES_MAX) messages.firstChild.remove();
  }

  function setRunning(on, id) {
    st.running = on;
    st.queryId = on ? id : null;
    runBtn.disabled = explainBtn.disabled = analyzeBtn.disabled = on;
    cancelBtn.disabled = !on;
    clearInterval(st.timer);
    clearInterval(st.poll);
    if (on) {
      st.startedAt = performance.now();
      replace(sbState, h('span', { class: 'spinner', 'aria-hidden': 'true' }), ' Waiting for the query to complete…');
      const tick = () => { sbTime.textContent = clock(performance.now() - st.startedAt); };
      tick();
      st.timer = setInterval(tick, 100);
      st.poll = setInterval(async () => {
        if (!st.running || st.queryId !== id) return;
        try {
          const s = await srv.queryStatus(id);
          if (st.queryId !== id) return;
          replace(sbState, h('span', { class: 'spinner', 'aria-hidden': 'true' }), ` ${s.state === 'queued'
            ? `Queued (${s.class}${s.queue_position !== null && s.queue_position !== undefined ? `, position ${s.queue_position}` : ''})`
            : `Running (${s.class})${s.cancel_requested ? ', cancelling' : ''}`}…`);
        } catch {
          // 404 once it has finished: nothing to show.
        }
      }, 1000);
    }
  }

  async function cancel() {
    const id = st.queryId;
    if (!id) return;
    cancelBtn.disabled = true;
    try {
      await srv.cancel(id);
      message('Cancellation requested.', 'warn');
      toast('Cancellation requested.');
    } catch (e) {
      if (e.status === 404) toast('The query had already finished (or not started yet).');
      else toast(`Cancel failed: ${e.message}`, 'bad');
      if (st.running && st.queryId === id) cancelBtn.disabled = false;
    }
  }

  function reportStats(resp, ms) {
    const s = resp.stats || {};
    const rows = (resp.rows || []).length;
    const fetched = st.pages.reduce((n, p) => n + p.rows.length, 0);
    sbRows.textContent = resp.explain ? 'Plan' : `Total rows: ${fmt.num(fetched)}${st.paginate && st.pages.length && st.pages[st.pages.length - 1].next ? '+' : ''}`;
    sbState.textContent = 'Query complete';
    sbTime.textContent = clock(s.elapsed_ms !== undefined ? s.elapsed_ms : ms);
    message(`${resp.explain ? 'Explain' : `${fmt.num(rows)} row${rows === 1 ? '' : 's'} returned`}. Query returned successfully in ${fmt.ms(s.elapsed_ms)} (round trip ${fmt.ms(ms)}).`, 'ok');
    const detailParts = [
      `queue ${fmt.us(s.queue_us)}`, `parse ${fmt.us(s.parse_us)}`, `plan ${fmt.us(s.plan_us)}`, `exec ${fmt.us(s.exec_us)}`,
      s.cpu_us !== undefined ? `cpu ${fmt.us(s.cpu_us)}` : null,
      `scanned ${fmt.num(s.rows_scanned)}`, `matched ${fmt.num(s.rows_matched)}`,
      s.segments_total !== undefined ? `segments ${fmt.num(s.segments_scanned)}/${fmt.num(s.segments_total)} (pruned ${fmt.num(s.segments_pruned)})` : null,
      s.segment_bytes_read !== undefined ? `read ${fmt.bytes(s.segment_bytes_read)}` : null,
      s.class ? `class ${s.final_class && s.final_class !== s.class ? `${s.class} → ${s.final_class}` : s.class}` : null,
      resp.query_id ? `query id ${resp.query_id}` : null,
      resp.fingerprint ? `fingerprint ${resp.fingerprint}` : null,
    ].filter(Boolean);
    message(detailParts.join(' · '), 'muted');
  }

  function renderGrid() {
    clear(detail);
    detail.hidden = true;
    const page = st.pages[st.pageIndex];
    if (!page) return;
    if (page.rows.length === 0) {
      replace(grid, empty('The query returned no rows.'));
    } else {
      const base = st.pages.slice(0, st.pageIndex).reduce((n, p) => n + p.rows.length, 0);
      const all = st.pages.flatMap(p => p.rows);
      const declared = columnTypes();
      const thead = h('thead', {}, h('tr', {},
        h('th', { class: 'grid-rownum', scope: 'col' }, ''),
        st.columns.map(c => h('th', { scope: 'col' }, h('div', { class: 'col-name' }, c), h('div', { class: 'col-type' }, declared.get(c) || columnType(all, c))))));
      const tbody = h('tbody');
      page.rows.forEach((r, i) => {
        const tr = h('tr', {}, h('th', { class: 'grid-rownum', scope: 'row' }, String(base + i + 1)));
        for (const c of st.columns) {
          const v = cellView(r[c]);
          const td = h('td', { class: ['grid-cell', v.cls], title: v.title || null, tabindex: -1 }, v.text);
          td.addEventListener('click', () => selectCell(td));
          td.addEventListener('dblclick', () => showDetail(c, r[c]));
          td.addEventListener('keydown', e => gridKey(e, td, c, r[c]));
          tr.append(td);
        }
        tbody.append(tr);
      });
      replace(grid, h('div', { class: 'table-wrap' }, h('table', { class: 'data grid' }, thead, tbody)));
      const first = grid.querySelector('td.grid-cell');
      if (first) first.tabIndex = 0;
    }
    renderPager();
  }

  function selectCell(td) {
    for (const x of grid.querySelectorAll('td.selected')) { x.classList.remove('selected'); x.tabIndex = -1; }
    td.classList.add('selected');
    td.tabIndex = 0;
    td.focus();
  }

  function gridKey(e, td, col, value) {
    const tr = td.parentElement;
    const idx = [...tr.children].indexOf(td);
    let target = null;
    if (e.key === 'ArrowRight') target = td.nextElementSibling;
    else if (e.key === 'ArrowLeft') target = td.previousElementSibling && td.previousElementSibling.tagName === 'TD' ? td.previousElementSibling : null;
    else if (e.key === 'ArrowDown') target = tr.nextElementSibling && tr.nextElementSibling.children[idx];
    else if (e.key === 'ArrowUp') target = tr.previousElementSibling && tr.previousElementSibling.children[idx];
    else if (e.key === 'Enter') { e.preventDefault(); showDetail(col, value); return; }
    else if ((e.ctrlKey || e.metaKey) && e.key === 'c') {
      e.preventDefault();
      const text = value === undefined ? '' : typeof value === 'string' ? value : JSON.stringify(value);
      if (navigator.clipboard) navigator.clipboard.writeText(text).then(() => toast('Copied.'), () => toast('Copy failed', 'bad'));
      return;
    }
    if (target) { e.preventDefault(); selectCell(target); }
  }

  function renderPager() {
    const page = st.pages[st.pageIndex];
    pager.hidden = !st.paginate || !page;
    if (pager.hidden) return;
    const base = st.pages.slice(0, st.pageIndex).reduce((n, p) => n + p.rows.length, 0);
    pageInfo.textContent = page.rows.length
      ? `rows ${fmt.num(base + 1)}–${fmt.num(base + page.rows.length)}${st.pages[st.pages.length - 1].next ? '' : ' (all)'}`
      : `page ${st.pageIndex + 1}`;
    prevBtn.disabled = st.running || st.pageIndex === 0;
    nextBtn.disabled = st.running || !(st.pageIndex < st.pages.length - 1 || st.pages[st.pages.length - 1].next);
  }

  function showDetail(col, v) {
    const text = v === undefined ? '(missing)' : JSON.stringify(v, null, 2);
    replace(detail,
      h('div', { class: 'detail-head' },
        h('strong', {}, col),
        h('span', { class: 'grow' }),
        h('button', { class: 'btn small', type: 'button', onclick: () => navigator.clipboard && navigator.clipboard.writeText(typeof v === 'string' ? v : text).then(() => toast('Copied.'), () => toast('Copy failed', 'bad')) }, 'Copy'),
        h('button', { class: 'btn small ghost', type: 'button', onclick: () => { detail.hidden = true; } }, 'Close')),
      h('pre', {}, text));
    detail.hidden = false;
  }

  function showExplain(resp) {
    replace(explainBox, h('pre', { class: 'explain', tabindex: 0, 'aria-label': 'Query plan' }, resp.explain));
    bottomTabs.select('explain');
  }

  function showError(e) {
    const b = e.body || {};
    const refused = e.status === 429 || b.code === 'TOO_MANY_QUERIES' || b.code === 'SERVER_OVERLOADED';
    sbState.textContent = refused ? 'Query refused' : 'Query failed';
    sbTime.textContent = clock(performance.now() - st.startedAt);
    message(`ERROR: ${b.code || b.error || 'error'}: ${b.message || e.message}`, 'bad');
    if (b.query_id) message(`query id ${b.query_id}`, 'muted');
    const box = errorBox(e, { onRetry: () => run(st.lastMode || 'run') });
    if (refused) {
      box.append(h('div', { class: 'emeta' }, b.code === 'SERVER_OVERLOADED'
        ? 'The server is under memory pressure and refuses non-interactive queries. Retry later or make the query cheaper.'
        : 'The server has no free query slot for this work class and its queue is full or the wait timed out.'));
    }
    replace(grid, box);
    bottomTabs.select('messages');
  }

  function updateExportButtons() {
    dlBtn.disabled = !st.pages.some(p => p.rows.length);
  }

  async function send(cursor) {
    const id = randomId();
    const body = { query: st.sql, query_id: id };
    const t = Math.round(Number(timeout.value));
    if (t >= 1 && t <= 300) body.timeout_ms = t * 1000;
    if (klass.value) body.workload_class = klass.value;
    if (st.paginate && !st.explain) body.page_size = Number(limit.value);
    if (cursor) body.cursor = cursor;
    setRunning(true, id);
    const t0 = performance.now();
    try {
      const resp = await srv.query(body);
      return { resp, ms: performance.now() - t0 };
    } finally {
      if (!st.disposed) setRunning(false);
    }
  }

  async function run(mode) {
    if (st.running) return;
    let text = editor.runnable.trim().replace(/;\s*$/, '');
    if (!text) {
      toast('Nothing to run.');
      return;
    }
    if (mode !== 'run' && !/^explain\b/i.test(text)) text = `${mode === 'analyze' ? 'EXPLAIN ANALYZE' : 'EXPLAIN'} ${text}`;
    Object.assign(st, { sql: text, explain: /^explain\b/i.test(text), paginate: true, pages: [], pageIndex: 0, columns: [], lastMode: mode });
    pager.hidden = true;
    detail.hidden = true;
    updateExportButtons();
    clear(messages);
    message(text, 'sql');
    if (!st.explain) {
      replace(grid, h('div', { class: 'state' }, h('span', { class: 'spinner', 'aria-hidden': 'true' }), 'Waiting for the query to complete…'));
      bottomTabs.select('data');
    }
    let out;
    try {
      try {
        out = await send(null);
      } catch (e) {
        // Aggregates cannot be paginated: run once more without page_size.
        if (e.status === 400 && /cannot be paginated/i.test((e.body && e.body.message) || '')) {
          st.paginate = false;
          out = await send(null);
        } else {
          throw e;
        }
      }
    } catch (e) {
      if (st.disposed) return;
      pushHistory(conn, { sql: st.sql, at: Date.now(), ok: false, error: (e.body && (e.body.code || e.body.error)) || e.message });
      showError(e);
      return;
    }
    if (st.disposed) return;
    const { resp, ms } = out;
    pushHistory(conn, { sql: st.sql, at: Date.now(), ok: true, rows: (resp.rows || []).length, ms: resp.stats && resp.stats.elapsed_ms });
    st.columns = resp.columns || [];
    st.last = resp;
    if (resp.explain) {
      st.paginate = false;
      st.pages = [];
      showExplain(resp);
    } else {
      st.pages = [{ rows: resp.rows || [], next: resp.next_cursor || null }];
      st.pageIndex = 0;
      renderGrid();
      bottomTabs.select('data');
    }
    reportStats(resp, ms);
    updateExportButtons();
  }

  async function nextPage() {
    if (st.running) return;
    if (st.pageIndex < st.pages.length - 1) {
      gotoPage(st.pageIndex + 1);
      return;
    }
    const last = st.pages[st.pages.length - 1];
    if (!last || !last.next) return;
    nextBtn.disabled = prevBtn.disabled = true;
    try {
      const { resp, ms } = await send(last.next);
      if (st.disposed) return;
      st.pages.push({ rows: resp.rows || [], next: resp.next_cursor || null });
      st.pageIndex = st.pages.length - 1;
      renderGrid();
      reportStats(resp, ms);
      updateExportButtons();
    } catch (e) {
      if (st.disposed) return;
      showError(e);
    }
  }

  function gotoPage(i) {
    if (i < 0 || i >= st.pages.length) return;
    st.pageIndex = i;
    renderGrid();
  }

  function exportRows(kind) {
    const rows = st.pages.flatMap(p => p.rows);
    if (!rows.length) { toast('No rows to download.'); return; }
    const name = `strata-${conn}-${stamp()}`;
    if (kind === 'csv') download(`${name}.csv`, toCSV(st.columns, rows), 'text/csv;charset=utf-8');
    else download(`${name}.json`, toJSON(st.columns, rows), 'application/json');
    toast(`Downloaded ${fmt.num(rows.length)} fetched row${rows.length === 1 ? '' : 's'}.`);
  }

  function saveFile() {
    download(`query-${conn}-${stamp()}.sql`, editor.value, 'text/plain;charset=utf-8');
  }

  fileInput.addEventListener('change', async () => {
    const f = fileInput.files && fileInput.files[0];
    fileInput.value = '';
    if (!f) return;
    if (f.size > FILE_MAX_BYTES) { toast('The file is larger than 1 MiB.', 'bad'); return; }
    editor.value = await f.text();
    topTabs.select('query');
    toast(`Opened ${f.name}.`);
  });

  function renderHistory() {
    const list = loadHistory(conn);
    const head = h('div', { class: 'history-head' },
      h('strong', {}, `Query History · ${conn}`),
      h('span', { class: 'grow' }),
      h('button', { class: 'btn small', type: 'button', disabled: !list.length, onclick: () => { storageSet(historyKey(conn), []); renderHistory(); toast('History cleared.'); } }, 'Clear'));
    const ul = h('ul', { class: 'history-list' });
    for (const e of list) {
      ul.append(h('li', {}, h('button', {
        type: 'button', class: ['history-item', e.ok ? '' : 'failed'],
        title: 'Copy to the query editor',
        onclick: () => { editor.value = e.sql; topTabs.select('query'); },
      },
      h('span', { class: 'hmeta' }, `${fmt.time(e.at)} · ${e.ok ? `${fmt.num(e.rows)} rows · ${fmt.ms(e.ms)}` : `failed: ${e.error}`}`),
      h('span', { class: 'hsql' }, e.sql))));
    }
    replace(historyBox, head, list.length ? ul : h('div', { class: 'state' }, 'No queries yet for this server.'));
  }

  el.addEventListener('keydown', e => {
    if (e.key === 'F5') { e.preventDefault(); run('run'); }
    else if (e.key === 'F7') { e.preventDefault(); run(e.shiftKey ? 'analyze' : 'explain'); }
    else if (e.key === 'F8') { e.preventDefault(); exportRows('csv'); }
    else if (e.key === 'Escape' && st.running) { e.preventDefault(); cancel(); }
  });

  return {
    el,
    focus: () => editor.focus(),
    setSql(text) { editor.value = text; },
    run: () => run('run'),
    dispose() {
      st.disposed = true;
      clearInterval(st.timer);
      clearInterval(st.poll);
      // Leaving a running query behind would hold a server slot: cancel it.
      if (st.queryId) srv.cancel(st.queryId).catch(() => {});
    },
  };
}

/** Small tab strip for panes: [[id, label]]; returns {el, select(id)}. */
function paneTabs(defs, onSelect, extra) {
  const btns = new Map();
  const select = id => {
    for (const [k, b] of btns) {
      const on = k === id;
      b.classList.toggle('active', on);
      b.setAttribute('aria-selected', String(on));
      b.tabIndex = on ? 0 : -1;
    }
    onSelect(id);
  };
  const strip = h('div', { class: 'pane-tabs', role: 'tablist' }, defs.map(([id, label], i) => {
    const b = h('button', { class: ['pane-tab', i === 0 ? 'active' : ''], type: 'button', role: 'tab', 'aria-selected': String(i === 0), tabindex: i === 0 ? 0 : -1 }, label);
    b.addEventListener('click', () => select(id));
    b.addEventListener('keydown', e => {
      const ids = defs.map(d => d[0]);
      const j = ids.indexOf(id);
      if (e.key === 'ArrowRight') { e.preventDefault(); const n = ids[(j + 1) % ids.length]; select(n); btns.get(n).focus(); }
      if (e.key === 'ArrowLeft') { e.preventDefault(); const n = ids[(j - 1 + ids.length) % ids.length]; select(n); btns.get(n).focus(); }
    });
    btns.set(id, b);
    return b;
  }), h('span', { class: 'grow' }), extra || null);
  return { el: strip, select };
}
