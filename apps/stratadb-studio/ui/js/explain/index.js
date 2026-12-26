// The Explain panel of the Query Tool: the plan of an EXPLAIN or EXPLAIN
// ANALYZE as a diagram, a table, statistics and the server's own text. It is
// a "result view"; the interface is in js/results/index.js.

import { h, replace } from '../dom.js';
import { createTabs } from '../ui/tabs.js';
import { emptyState, overlay } from '../ui/state.js';
import { createAnalysis, createStatistics, createText, phases } from './analysis.js';
import { createDiagram } from './diagram.js';
import { parsePlan } from './plan.js';
import { markOrder } from '../util.js';

const HINT = 'Use Explain or Explain Analyze to see the plan of a query.';
const NOT_READ = 'This plan has a form that this version of StrataStudio cannot read as steps. Here is the text of the server.';

/** What the button of the diagram shows: facts about the whole plan. */
function summaryOf(plan, resp) {
  const stats = resp.stats || {};
  return [
    ...plan.summary,
    ...phases(resp.stats, plan.analyzed).filter(([k]) => k !== 'Execute' && k !== 'Estimate').map(([k, v]) => [`${k} Time`, v]),
    stats.plan_cache && ['Plan Cache', stats.plan_cache],
    stats.final_class && ['Work Class', stats.final_class],
    resp.fingerprint && ['Fingerprint', resp.fingerprint],
    resp.query_id && ['Query ID', resp.query_id],
    ...plan.other.map(line => ['Other', line]),
  ].filter(Boolean);
}

export function createExplain(host) {
  const body = h('div', { class: 'explain-body' }, emptyState(HINT));
  const el = h('div', { class: 'explain' }, body);
  let tab = 'graphical'; // stays from one plan to the next
  let diagram = null;
  let busy = null;

  const stop = () => { if (busy) busy(); busy = null; };

  function show(...content) {
    if (diagram) diagram.dispose();
    diagram = null;
    replace(body, ...content);
  }

  function draw(run) {
    const text = markOrder(run.resp.explain || '');
    const plan = parsePlan(text, run.sql, run.resp.stats);
    if (!plan) { show(text ? createText(text, NOT_READ) : emptyState('The server returned no plan.')); return; }
    show();
    body.append(createTabs({
      label: 'Explain', active: tab, onSelect: id => { tab = id; },
      tabs: [
        { id: 'graphical', label: 'Graphical', render: () => { diagram = createDiagram(plan, { summary: summaryOf(plan, run.resp) }); return diagram.el; } },
        { id: 'analysis', label: 'Analysis', render: () => createAnalysis(plan) },
        { id: 'statistics', label: 'Statistics', render: () => createStatistics(plan, run.resp.stats) },
        { id: 'text', label: 'Text', render: () => createText(text) },
      ],
    }).el);
  }

  return {
    panels: [{ id: 'explain', title: 'Explain', transient: true, create: () => ({ el }) }],
    started(run) {
      stop();
      if (!run.explain) return;
      show();
      busy = overlay(el, 'Waiting for the query to complete...');
      host.show('explain');
    },
    received(run) {
      stop();
      if (run.explain) draw(run);
    },
    failed(run) {
      stop();
      if (run.explain) show(emptyState('The query failed; see Messages.'));
    },
    dispose: () => show(),
  };
}

export function register() {}
