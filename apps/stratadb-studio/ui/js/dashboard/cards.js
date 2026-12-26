// The cards of the dashboard, with a title and mostly with a table.
//
//   card(title, ...content)
//   const t = tableCard({ title, columns, rowKey, search, controls, rowClass, sort });
//   t.el  t.show(rows)  t.settle(result, answer => rows, retry)
//   const p = propertyCard('CPU information');  p.show([['Logical CPUs', '10'], …])

import { h, replace } from '../dom.js';
import { textInput } from '../ui/field.js';
import { errorBox } from '../ui/state.js';
import { createTable } from '../ui/table.js';

export function card(title, ...content) {
  return h('section', { class: 'dash-card' }, title ? h('div', { class: 'dash-card-head' }, h('h3', {}, title)) : null, content);
}

/** inline: the search box stands beside the title. */
export function tableCard({ title, label = title, search = true, inline = false, controls, ...options }) {
  const table = createTable({ label, ...options });
  const body = h('div', { class: 'dash-table' }, table.el);
  const find = search ? textInput({ type: 'search', placeholder: 'Search', label: `Search ${label}`, cls: 'dash-search', onInput: table.filter }) : null;
  const bar = search || controls || inline ? h('div', { class: 'dash-tools' }, inline ? h('h3', {}, title) : controls, h('span', { class: 'grow' }), find) : null;
  return {
    el: card(inline ? '' : title, bar, body),
    show(rows) { if (body.firstChild !== table.el) replace(body, table.el); table.setRows(rows); },
    /** Rows of a settled read, or its error. */
    settle(res, rows, retry) { if (res.ok) this.show(rows(res.v)); else replace(body, errorBox(res.e, { onRetry: retry })); },
  };
}

export function propertyCard(title) {
  const t = tableCard({ title, search: false, rowKey: r => r.k, columns: [{ key: 'k', label: 'Property', width: 190, sort: false }, { key: 'v', label: 'Value', width: 220, sort: false }] });
  return { el: t.el, show: rows => t.show(rows.filter(Boolean).filter(r => r[1] !== undefined).map(([k, v]) => ({ k, v }))) };
}
