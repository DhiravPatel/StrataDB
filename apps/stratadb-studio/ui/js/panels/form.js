// What the browser panels are made of: a white bar with tools and a search
// box, and below it a table that fills the panel, or the properties of one
// object.
//
//   gridPage({ label, groups, columns, rows, … })  → [bar, table], with .bar to update
//   objectPage({ node, about, edit, groups })      → [bar, property groups]
//   panelBar({ label, groups, note, search })      → { el, update(), search }
//   followPanel((node, refresh) => nodes)          a view that follows the Object Explorer
//   nothing('No …')                                a sentence in an empty panel
//
// groups are those of createToolbar (js/ui/toolbar.js), columns and the other
// options of a grid those of createTable (js/ui/table.js).

import { h } from '../dom.js';
import { infoDialog } from '../ui/dialog.js';
import { searchBox } from '../ui/field.js';
import { propertyGroups } from '../ui/properties.js';
import { emptyState } from '../ui/state.js';
import { createTable } from '../ui/table.js';
import { createToolbar } from '../ui/toolbar.js';
import { selectionPanel } from '../shell/selection.js';
import { markOrder } from '../util.js';

export const SELECT_FIRST = 'Please select an object in the tree view.';

export const nothing = text => emptyState(text);

export function followPanel(render, options) {
  const view = selectionPanel(node => render(node, () => view.refresh()), options);
  return view;
}

/** note: a muted text after the tools. search: called with the text typed. */
export function panelBar({ label, groups = [], note, search }) {
  const bar = createToolbar({ label, groups });
  bar.dispose(); // its owner updates it; panels are drawn anew too often to listen
  const box = search ? searchBox({ placeholder: 'Search', label: `Search in ${label}`, onInput: search }) : null;
  return {
    el: h('div', { class: 'panel-bar' }, bar.el, h('div', { class: 'panel-note muted' }, note), box ? h('div', { class: 'panel-search' }, box.el) : null),
    update: bar.update, search: box && box.input,
  };
}

/** Two buttons for what other databases offer here; reason says why not in StrataDB. */
export const dropButtons = reason => [{ icon: 'trash', label: 'Delete', enabled: reason }, { icon: 'trash-cascade', label: 'Delete (Cascade)', enabled: reason }];

// ---------------------------------------------------------------------------
// Pages

export function gridPage({ label, groups, note, ...grid }) {
  const t = createTable({ label, ...grid });
  const bar = panelBar({ label, groups, note, search: t.filter });
  return Object.assign([bar.el, h('div', { class: 'panel-canvas' }, t.el)], { bar });
}

/** A Statistics table: rows of [name, value]; undefined values are left out. */
export function statisticsPage(rows, options) {
  return gridPage({
    label: 'Statistics', ...options,
    columns: [{ key: 'name', label: 'Statistics' }, { key: 'value', label: 'Value' }],
    rows: rows.filter(r => r && r[1] !== undefined).map(([name, value]) => ({ name, value })),
  });
}

// ---------------------------------------------------------------------------
// The properties of one object

/** about: what the object is. edit: a function, or why it cannot be edited. */
export function objectPage({ node, about, edit, groups, extra = [] }) {
  const bar = panelBar({ label: 'Properties', groups: [[
    { icon: 'info', label: 'Object help', enabled: Boolean(about) || 'There is no help for this object.', onClick: () => infoDialog({ title: `Help: ${markOrder(node.label)}`, message: about }) },
    { icon: 'edit', label: 'Edit object...', enabled: typeof edit === 'function' || edit, onClick: edit },
  ], ...extra] });
  bar.el.classList.add('lined');
  return [bar.el, h('div', { class: 'panel-canvas form' }, propertyGroups(groups))];
}
