// The Analysis, Statistics and Text tabs.
//
//   createAnalysis(plan)            one row per step, in the order of the plan
//   createStatistics(plan, stats)   per node type, phase, relation and pruning reason
//   createText(text, reason)        the plan as the server wrote it
//   phases(stats, analyzed)         [[name, milliseconds as text]] of the answer's stats
//
// Rows X is the server's q-error, the factor between estimated and actual
// rows; it is coloured from 10, 100 and 1000 on. Cells are "–" where the
// server reports nothing: StrataDB times the whole execution, not each step.

import { h, append } from '../dom.js';
import { iconButton } from '../ui/button.js';
import { copyText } from '../ui/toast.js';
import { notice } from '../ui/state.js';
import { describe } from './diagram.js';
import { millis } from './plan.js';

const NO_TIMES = 'StrataDB times the whole execution, not each step.';
const DETAILS = {
  Sort: ['Sort Key', 'Sort Method'], Aggregate: ['Group Key', 'Compute'], Project: ['Output'], Filter: ['Filter'],
  Scan: ['Columns Read', 'Read In Stages', 'Late Materialization'], Segments: ['Indexes Used'],
};

const none = () => h('span', { class: 'muted' }, '–');
const cell = (value, attrs) => h('td', { class: 'num', ...attrs }, value === undefined ? none() : value);

// ---------------------------------------------------------------------------
// Analysis

const level = x => (x >= 1000 ? 'hot' : x >= 100 ? 'warm' : x >= 10 ? 'mild' : '');

function rowsX({ x, plan, actual, unlike }) {
  if (x === undefined) return cell();
  const arrow = Number(plan) >= Number(actual) ? '↑' : '↓';
  const over = arrow === '↑' ? 'above' : 'below';
  const tip = unlike ? `Not an estimation error: ${unlike}.` : `The estimate is ${x} times ${over} the actual rows (q-error).`;
  return cell(`${arrow} ${x}`, { class: ['num', unlike ? 'muted' : level(Number(x))], 'data-tip': tip });
}

/** The condition, keys or columns of a step, below its name. */
function extras(node) {
  const names = DETAILS[node.type] || (node.props.length && !node.note ? [node.props[0][0]] : []);
  const list = node.props.filter(([k, v]) => names.includes(k) && v !== 'none' && v !== '');
  const pruned = node.type === 'Segments' ? node.props.filter(([k, v]) => k.startsWith('Pruned by ') && v !== '0') : [];
  return [...list, ...pruned].map(([k, v]) => h('div', { class: 'explain-extra' }, h('b', {}, k), `: ${v}`));
}

function analysisRow(plan, node, number, depth, marks) {
  const elapsed = node === plan.root ? plan.elapsed : undefined;
  const mark = h('td', { class: 'explain-mark' });
  marks.set(node, mark);
  const name = h('td', {}, h('div', { class: 'explain-step', 'data-tip': describe(node, elapsed) },
    h('span', { 'aria-hidden': 'true' }, '→'), h('div', {}, h('div', {}, describe(node, elapsed)), extras(node))));
  name.firstChild.style.paddingLeft = `${depth * 27}px`;
  const { rows } = node;
  const point = on => () => { for (const c of node.children) marks.get(c).classList.toggle('on', on); };
  return h('tr', { onpointerenter: point(true), onpointerleave: point(false) },
    mark, h('td', { class: 'num' }, `${number}.`), name,
    plan.analyzed ? [cell(undefined, { 'data-tip': NO_TIMES }), elapsed ? cell(millis(elapsed)) : cell(undefined, { 'data-tip': NO_TIMES }), rowsX(rows), cell(rows.actual)] : null,
    cell(rows.plan));
}

function head(plan) {
  const th = (label, attrs) => h('th', { scope: 'col', ...attrs }, label);
  const both = { rowspan: 2 };
  return h('thead', {},
    h('tr', {}, th(h('span', { class: 'visually-hidden' }, 'Input of the row'), { ...both, class: 'explain-mark' }), th('#', { ...both, class: 'explain-number' }), th('Node', { ...both, class: 'explain-name' }),
      plan.analyzed ? th('Timings', { colspan: 2, scope: 'colgroup', 'data-tip': NO_TIMES }) : null, th('Rows', { colspan: plan.analyzed ? 3 : 1, scope: 'colgroup' })),
    h('tr', {}, plan.analyzed ? ['Exclusive', 'Inclusive', 'Rows X', 'Actual'].map(x => th(x)) : null, th('Plan')));
}

export function createAnalysis(plan) {
  const marks = new Map();
  const rows = [];
  (function walk(node, depth) {
    rows.push(analysisRow(plan, node, rows.length + 1, depth, marks));
    for (const c of node.children) walk(c, depth + 1);
  }(plan.root, 0));
  return h('div', { class: 'explain-analysis' },
    h('table', { class: 'explain-table', 'aria-label': 'Analysis' }, head(plan), h('tbody', {}, rows)), otherLines(plan));
}

/** Lines of the plan that belong to no step. */
function otherLines(plan) {
  if (!plan.other.length) return null;
  return h('section', { class: 'explain-other' }, h('h3', {}, 'Other lines of the plan'), h('pre', {}, plan.other.join('\n')));
}

// ---------------------------------------------------------------------------
// Statistics

const ms = us => `${(us / 1000).toFixed(3)} ms`;

export function phases(stats, analyzed) {
  if (!stats) return [];
  const list = [['Queue', stats.queue_us], ['Parse', stats.parse_us], ['Plan', stats.plan_us], ['Estimate', stats.estimate_us]];
  if (analyzed) list.push(['Execute', stats.exec_us]);
  list.push(['Total', stats.elapsed_ms === undefined ? undefined : stats.elapsed_ms * 1000]);
  return list.filter(([, v]) => typeof v === 'number').map(([k, v]) => [k, ms(v)]);
}

/** heads: one or two rows of labels. rows: arrays of cells, or { group: cells }. */
function statistics(title, heads, rows) {
  const line = r => {
    const cells = r.group || r;
    return h('tr', { class: r.group ? 'explain-group' : heads.length > 1 ? 'explain-sub' : null }, cells.map((c, j) => (j === 0 ? h('th', { scope: 'row' }, c) : h('td', {}, c === undefined ? none() : c))));
  };
  return h('section', {}, h('h3', {}, title), h('table', { class: 'explain-table', 'aria-label': title },
    h('thead', {}, heads.map(labels => h('tr', {}, labels.map(l => h('th', { scope: 'col' }, l))))), h('tbody', {}, rows.map(line))));
}

function perNodeType(plan) {
  const types = new Map();
  for (const n of plan.nodes) types.set(n.type, [...(types.get(n.type) || []), n]);
  const values = (list, get) => { const v = list.map(get).filter(x => x !== undefined); return v.length ? v.join(', ') : undefined; };
  const rows = [...types].sort(([a], [b]) => a.localeCompare(b)).map(([type, list]) => [
    type, String(list.length), values(list, n => n.rows.plan), ...(plan.analyzed ? [values(list, n => n.rows.actual)] : []),
  ]);
  return statistics('Statistics per Node Type', [['Node type', 'Count', 'Plan rows', ...(plan.analyzed ? ['Actual rows'] : [])]], rows);
}

function perRelation(plan) {
  const find = type => plan.nodes.find(n => n.type === type);
  const row = (name, sources, rows, bytes) => (plan.analyzed ? [name, sources, rows, bytes] : [name, sources, rows]);
  const scans = plan.nodes.filter(n => n.type === 'Scan');
  const [segments, memtable, metadata] = ['Segments', 'Memtable', 'Metadata'].map(find);
  return statistics('Statistics per Relation', [
    row('Relation name', 'Scan count', plan.analyzed ? 'Rows scanned' : 'Plan rows', 'Bytes read'), row('Node type', 'Sources', 'Rows held', 'Bytes read'),
  ], [
    { group: row(plan.relation, String(scans.length), plan.analyzed ? plan.scanned : scans[0].rows.plan, plan.bytes) },
    segments && row('Segments', plan.segments.scan, undefined, plan.bytes),
    memtable && row('Memtable', undefined, memtable.rows.held),
    metadata && row('Metadata', metadata.props[0][1]),
  ].filter(Boolean));
}

const REASONS = { time: 'Time range', keys: 'Attribute keys', severity: 'Severity', bloom: 'Bloom filter', ngram: 'N-gram filter', 'column stats': 'Column statistics' };

function pruning(plan) {
  const { total, scan, pruned } = plan.segments;
  return statistics('Pruning per Relation', [['Relation name', 'Segments'], ['Reason', 'Segments pruned']], [
    { group: [plan.relation, total] },
    ...pruned.map(([why, n]) => [REASONS[why] || why, n]),
    { group: ['Segments to scan', scan] },
    ...plan.skipped,
  ]);
}

export function createStatistics(plan, stats) {
  const times = phases(stats, plan.analyzed);
  return h('div', { class: 'explain-statistics' },
    h('div', {}, perNodeType(plan), times.length ? statistics('Statistics per Phase', [['Phase', 'Time spent']], times) : null),
    h('div', {}, perRelation(plan), pruning(plan)));
}

// ---------------------------------------------------------------------------
// Text

export function createText(text, reason) {
  const copy = iconButton({ icon: 'copy', label: 'Copy', size: 'small', onClick: () => copyText(text) });
  return append(h('div', { class: 'explain-text' }), [
    reason ? notice(reason, 'warn') : null,
    h('div', { class: 'explain-text-body' }, h('pre', { class: 'plan-text', tabindex: 0, 'aria-label': 'Query plan' }, text), copy),
  ]);
}
