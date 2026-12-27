// Parses the text of EXPLAIN and EXPLAIN ANALYZE into a tree of steps. No DOM.
//
//   const plan = parsePlan(text, sql, stats);     null when the text is not a plan
//   plan = { root, nodes, analyzed, relation, segments, skipped, summary, other }
//
//   node      { id, type, label, icon, note, props: [[name, value]], rows, children, parent }
//   rows      { plan, actual, x, unlike, held }: rows leaving the step. x is the server's q-error;
//             unlike says why plan and actual do not count the same rows; held: rows in memory
//   nodes     every node, in the order of the Analysis table
//   segments  { total, pruned: [[reason, n]], scan }
//   skipped   [[what, n]]: sources left out while the query ran
//   summary   [[name, value]] about the whole plan
//   other     lines that no rule here knows; they are shown as they are
//
// Every value is a piece of the server's text; nothing is computed. millis()
// writes a duration in another unit. stats, of the same answer, adds the one
// thing the text lacks: the estimate of the rows to scan. The text
// (explain_text in crates/stratadb-query/src/exec.rs) lists the steps from the
// last to the first, then "Scan:" with indented details, then facts about the
// run, each a "Label: text" line that belongs to one of the steps. A line, or
// a phrase in a line, that is new to this parser is kept on the step it names.

const ORDER = ['Limit', 'Sort', 'Having', 'Aggregate', 'Project', 'Filter'];
const ICONS = { Limit: 'limit', Sort: 'sort', Having: 'filter', Aggregate: 'aggregate', Project: 'project', Filter: 'filter', Scan: 'scan' };
const MAIN = { Limit: 'Limit', Sort: 'Sort Key', Project: 'Output', Having: 'Filter', Filter: 'Filter' };
const LABEL = /^([A-Z][A-Za-z][A-Za-z -]{0,40}): ?([\s\S]*)$/;
const DETAIL = /^([A-Za-z][^:]{0,60}): ?([\s\S]*)$/;

const titleCase = s => s.replace(/(^|[\s(])([a-z])/g, (_, a, b) => a + b.toUpperCase());
const unlist = s => s.replace(/^\[([\s\S]*)\]$/, '$1') || 'none';

const oddQuotes = s => (s.match(/'/g) || []).length % 2 === 1;

/** A duration as the server writes it (82.291µs, 7.687792ms, 1.2s) in milliseconds. */
export function millis(text) {
  const m = /^([\d.]+)(ns|µs|ms|s)$/.exec(text);
  return m ? `${(Number(m[1]) * { ns: 1e-6, 'µs': 1e-3, ms: 1, s: 1000 }[m[2]]).toFixed(3)} ms` : text;
}

/** Splits "a, b (c, d), 'e, f'" at the commas outside brackets and strings. */
function splitList(text) {
  const out = [];
  let depth = 0, quoted = false, from = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "'") quoted = !quoted;
    else if (quoted) continue;
    else if ('([{'.includes(c)) depth++;
    else if (')]}'.includes(c)) depth--;
    else if (c === ',' && depth <= 0) { out.push(text.slice(from, i).trim()); from = i + 1; }
  }
  out.push(text.slice(from).trim());
  return out.filter(Boolean);
}

/** Runs the first matching rule for each phrase; the others go to `unknown`. */
function phrases(text, rules, unknown) {
  for (const p of splitList(text)) {
    const rule = rules.find(([re]) => re.test(p));
    if (rule) rule[1](...rule[0].exec(p).slice(1)); else unknown(p);
  }
}

/**
 * The lines above "Scan:", one entry per step. Names and string literals are
 * the user's: they can hold line breaks and text that looks like a label.
 */
function splitSteps(lines, other) {
  const steps = [];
  let rank = -1;
  let open = false; // a string literal goes on in the next line
  for (const line of lines) {
    const last = steps[steps.length - 1];
    const m = LABEL.exec(line);
    const at = m ? ORDER.indexOf(m[1]) : -1;
    if (m && (!open || at > rank)) {
      steps.push({ type: m[1], text: m[2], details: [] });
      rank = Math.max(rank, at);
      open = oddQuotes(m[2]);
    } else if (!last) other.push(line);
    else if (!open && /^\s+\S/.test(line)) last.details.push(line.trim());
    else {
      last.text += `\n${line}`;
      if (oddQuotes(line)) open = !open;
    }
  }
  return steps;
}

/** The table in FROM: the text of an older server says "logs" for system.query_log too. */
function readsQueryLog(sql) {
  const code = String(sql || '').replace(/'(?:[^']|'')*'|"(?:[^"]|"")*"|--.*/g, ' ');
  return /\bfrom\s+system\s*\.\s*query_log\b/i.test(code);
}

export function parsePlan(text, sql, stats) {
  if (typeof text !== 'string') return null;
  const lines = text.split('\n');
  // The last one: an earlier "Scan:" can only be part of a string literal.
  const at = lines.reduce((found, l, i) => (/^Scan: \S/.test(l) ? i : found), -1);
  if (at < 0) return null;

  const plan = { root: null, nodes: [], analyzed: false, relation: '', segments: { pruned: [] }, skipped: [], summary: [], other: [] };
  const steps = {};
  let tail = null;

  function add(type, parent, spec = {}) {
    const node = { id: plan.nodes.length, type, label: type, icon: ICONS[type] || 'step', note: '', props: [], rows: {}, children: [], parent, ...spec };
    plan.nodes.push(node);
    if (parent) parent.children.push(node); else plan.root = node;
    if (!steps[type]) steps[type] = node;
    return node;
  }

  /** A property of the first of these steps that the plan has. */
  function put(name, value, ...types) {
    const node = types.map(t => steps[t]).find(Boolean);
    (node ? node.props : plan.summary).push([name, value]);
  }

  // ---------------------------------------------------------------------------
  // Steps

  for (const s of splitSteps(lines.slice(0, at), plan.other)) {
    tail = add(s.type, tail);
    if (s.type === 'Aggregate') readAggregate(tail, s.text);
    else if (s.type === 'Sort' && s.text.endsWith(' (top-k)')) tail.props.push(['Sort Key', s.text.slice(0, -8)], ['Sort Method', 'top-k']);
    else tail.props.push([MAIN[s.type] || s.type, s.text]);
    for (const d of s.details) keepDetail(tail, d);
  }

  function readAggregate(node, value) {
    const m = /^group by \[([\s\S]*)\] compute \[([\s\S]*)\]$/.exec(value);
    if (!m) { node.props.push(['Aggregate', value]); return; }
    if (m[1]) node.props.push(['Group Key', m[1]]);
    if (m[2]) node.props.push(['Compute', m[2]]);
  }

  function keepDetail(node, line) {
    const m = DETAIL.exec(line);
    node.props.push(m ? [titleCase(m[1]), m[2]] : ['Detail', line]);
  }

  const [, table, note] = /^Scan: ([^\s(]+)\s*([\s\S]*)$/.exec(lines[at]) || [null, lines[at].slice(6), ''];
  plan.relation = readsQueryLog(sql) ? 'system.query_log' : table;
  const scan = tail = add('Scan', tail, { label: plan.relation });
  scan.props.push(['Relation Name', plan.relation]);
  if (note) scan.props.push(['Scope', note.replace(/^\(([\s\S]*)\)$/, '$1')]);
  /** Rows that pass the filter leave this step. */
  const matcher = steps.Filter || scan;

  // ---------------------------------------------------------------------------
  // Indented details of the scan

  function readSegments(value) {
    const node = add('Segments', scan, { icon: 'segments' });
    phrases(value, [
      [/^(\d+) total$/, n => { plan.segments.total = n; node.props.push(['Segments Total', n]); }],
      [/^(?:pruned )?(\d+) by (.+)$/, (n, why) => { plan.segments.pruned.push([why, n]); node.props.push([`Pruned by ${titleCase(why)}`, n]); }],
      [/^(\d+) to scan$/, n => { plan.segments.scan = n; node.props.push(['Segments to Scan', n]); }],
    ], p => node.props.push(['Segments', p]));
    const { total, scan: left } = plan.segments;
    node.note = [total !== undefined && `total=${total}`, left !== undefined && `to scan=${left}`].filter(Boolean).join(' ');
  }

  function readMemtable(value) {
    const node = add('Memtable', scan, { icon: 'memtable' });
    phrases(`rows: ${value}`, [
      [/^rows: (\d+)$/, n => { node.rows.held = n; node.note = `rows=${n}`; node.props.push(['Memtable Rows', n]); }],
      [/^chunk windows pruned: (\d+)$/, n => { plan.skipped.push(['Memtable windows pruned', n]); node.props.push(['Chunk Windows Pruned', n]); }],
    ], p => node.props.push(['Memtable', p]));
  }

  function readMetadata(value) {
    const n = (/^(\d+) source\(s\)$/.exec(value) || [])[1];
    const node = add('Metadata', scan, { icon: 'metadata', note: `sources=${n || value}` });
    node.props.push(['Sources Answered', n || value], ['Columns Read', 'none']);
    plan.skipped.push(['Answered from metadata', n || value]);
  }

  const scanRules = {
    'columns read': v => scan.props.push(['Columns Read', unlist(v)]),
    segments: readSegments,
    'memtable rows': readMemtable,
    'answered from metadata (no columns read)': readMetadata,
    'index candidates': v => scan.props.push(['Index Candidates', unlist(v)]),
    'indexes used': v => {
      const node = steps.Segments || scan;
      node.props.push(['Indexes Used', v]);
      if (v !== 'none' && node !== scan) node.icon = 'index';
    },
  };

  // ---------------------------------------------------------------------------
  // Facts about the plan and the run

  function readEstimate(value) {
    const m = /^([\s\S]*?) \(([\d.]+% of rows from their own statistics), ([^()]+)\)$/.exec(value);
    if (m) { matcher.props.push(['Estimate Source', m[2]]); plan.summary.push(['Estimate Time', m[3]]); }
    phrases(m ? m[1] : value, [
      [/^rows matched (\d+)$/, n => { matcher.rows.plan = n; }],
      [/^groups (\d+)$/, n => { (steps.Aggregate || matcher).rows.plan = n; }],
    ], p => plan.summary.push(['Estimate', p]));
  }

  function readComparison(value) {
    const m = /^([\s\S]*?) \[([^\]]+)\]$/.exec(value);
    const cut = m ? m[2] : '';
    const compare = node => (est, act, x) => { Object.assign(node.rows, { plan: est, actual: act, x, unlike: cut }); };
    phrases(m ? m[1] : value, [
      [/^rows matched (\d+) vs (\d+) \(q-error ([\d.]+)\)$/, compare(matcher)],
      [/^groups (\d+) vs (\d+) \(q-error ([\d.]+)\)$/, compare(steps.Aggregate || matcher)],
    ], p => plan.summary.push(['Estimate vs Actual', p]));
    if (cut) matcher.props.push(['Actual Rows Note', cut]);
  }

  function readActual(value) {
    phrases(value, [
      [/^rows scanned (\d+)$/, n => { plan.scanned = n; scan.props.push(['Rows Scanned', n]); if (matcher !== scan) scan.rows.actual = n; }],
      [/^matched (\d+)$/, n => { plan.matched = n; matcher.rows.actual = n; }],
      [/^segment bytes read (\d+)$/, n => { plan.bytes = n; put('Segment Bytes Read', n, 'Segments', 'Scan'); }],
      [/^peak memory (.+)$/, v => plan.summary.push(['Peak Memory', v])],
      [/^early stop (.+)$/, v => plan.summary.push(['Early Stop', v])],
      [/^elapsed (.+)$/, v => { plan.elapsed = v; plan.summary.unshift(['Execution Time', v]); }],
    ], p => plan.summary.push(['Actual', p]));
  }

  const readParallelism = value => phrases(value, [
    [/^estimated scan CPU (.+)$/, v => scan.props.push(['Estimated Scan CPU', v])],
    [/^(\d+) scan worker\(s\)$/, n => scan.props.push(['Scan Workers', n])],
    [/^(\d+) pool task\(s\) requested$/, n => scan.props.push(['Pool Tasks Requested', n])],
  ], p => scan.props.push(['Parallelism', p]));

  const readSortRun = value => phrases(value, [
    [/^(\d+) sorted segment run\(s\) merged$/, n => put('Segment Runs Merged', n, 'Sort')],
    [/^(\d+) row\(s\) and (\d+) source\(s\) skipped by the top-k bound$/, (rows, sources) => {
      put('Rows Skipped by Top-K Bound', rows, 'Sort');
      put('Sources Skipped by Top-K Bound', sources, 'Sort');
      plan.skipped.push(['Sources skipped by the top-k bound', sources]);
    }],
  ], p => put('Sort Run', p, 'Sort'));

  const readHashTable = value => phrases(value, [
    [/^(\d+) group\(s\)$/, n => { put('Hash Table Groups', n, 'Aggregate'); if (steps.Aggregate) steps.Aggregate.rows.actual = n; }],
    [/^capacity (\d+)$/, n => put('Hash Table Capacity', n, 'Aggregate')],
    [/^(\d+) resize\(s\)$/, n => put('Hash Table Resizes', n, 'Aggregate')],
    [/^(~?\d+ B)$/, v => put('Hash Table Memory', v, 'Aggregate')],
    [/^(\d+) dense batch\(es\)$/, n => put('Dense Batches', n, 'Aggregate')],
    [/^(\d+) spilled partitions$/, n => put('Spilled Partitions', n, 'Aggregate')],
  ], p => put('Hash Table', p, 'Aggregate'));

  const planRules = {
    Approximate: v => put('Approximation', v, 'Aggregate'),
    Exact: v => put('Exact', v, 'Aggregate'),
    approx_top_k: v => put('Approximate Top-K', v, 'Aggregate'),
    Estimate: readEstimate,
    'Estimate vs actual': readComparison,
    Actual: readActual,
    Parallelism: readParallelism,
    'Ordered scan': v => {
      const m = /^(\d+) source\(s\) skipped\b/.exec(v);
      scan.props.push(['Ordered Scan', v]);
      if (m) plan.skipped.push(['Sources skipped by the ordered scan', m[1]]);
    },
    Sort: readSortRun,
    Filter: v => put('Filter Order', v, 'Filter'),
    'Hash table': readHashTable,
    Presized: v => put('Presized', v, 'Aggregate'),
    Spill: v => put('Spilled to Disk', v, 'Aggregate', 'Sort'),
    'Late materialization': v => scan.props.push(['Late Materialization', v]),
  };

  for (const line of lines.slice(at + 1)) {
    if (!line.trim()) continue;
    const nested = /^\s/.test(line);
    const m = DETAIL.exec(line.trim());
    const rules = nested ? scanRules : planRules;
    if (m && Object.hasOwn(rules, m[1])) rules[m[1]](m[2]);
    else if (nested) keepDetail(scan, line.trim());
    else plan.other.push(line);
  }
  plan.analyzed = plan.scanned !== undefined || plan.elapsed !== undefined;
  if (matcher !== scan && stats && typeof stats.est_rows === 'number') {
    scan.rows.plan = String(stats.est_rows);
    if (plan.analyzed && typeof stats.q_error === 'number') Object.assign(scan.rows, { x: stats.q_error.toFixed(2), unlike: matcher.rows.unlike });
  }
  // Their rows are in the estimate of the scan and in the matched rows only.
  if (steps.Metadata) for (const n of [scan, matcher]) n.rows.unlike = n.rows.unlike || 'some sources were answered from metadata';
  return plan;
}
