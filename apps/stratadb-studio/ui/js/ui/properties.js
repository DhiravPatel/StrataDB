// Property groups: collapsible cards of labels and read-only values, as in
// the Properties panel.
//
//   propertyGroups([
//     ['General', [['Name', 'logs'], ['Enabled?', true], ['Permissions', node]]],
//     ['Storage', [...]],
//   ])  → element
//
// A value is text, a number, a boolean (shown as a switch), an element, or
// null (empty). Rows with an undefined value are left out.

import { h, uid } from '../dom.js';
import { icon } from '../icons.js';
import { switchControl } from './field.js';
import { markOrder } from '../util.js';

function valueView(v, id) {
  if (v instanceof Node) return h('div', { class: 'prop-node' }, v);
  if (typeof v === 'boolean') {
    const s = switchControl({ checked: v, id });
    s.input.disabled = true;
    return s.el;
  }
  const text = v === null ? '' : markOrder(String(v));
  if (text.includes('\n')) return h('textarea', { class: 'input', id, readonly: true, rows: Math.min(8, text.split('\n').length), value: text });
  return h('input', { class: 'input', type: 'text', id, readonly: true, value: text });
}

export function group(title, content, { open = true } = {}) {
  return h('details', { class: 'group', open },
    h('summary', { class: 'group-head' }, icon('caret-up', { size: 18, cls: 'group-caret' }), title),
    h('div', { class: 'group-body' }, content));
}

export function propertyGroups(groups) {
  return h('div', { class: 'groups' }, groups.map(([title, rows]) => {
    const shown = rows.filter(r => r && r[1] !== undefined);
    return shown.length ? group(title, shown.map(([label, v]) => {
      const id = uid('p');
      return h('div', { class: 'form-row' }, h('div', { class: 'form-label' }, h('label', { for: id }, label)), h('div', { class: 'form-control' }, valueView(v, id)));
    })) : null;
  }));
}
