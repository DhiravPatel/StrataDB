// The Dependencies and Dependents panels: what an object needs, and what
// needs it. The relations follow from StrataDB's fixed catalogue; the
// restriction says how closely they are tied, in the words of such tools:
//   internal  part of the parent, and gone with it
//   auto      comes with the data of the parent, and goes with it
//   normal    uses the parent, which can change without it

import { h } from '../dom.js';
import { icon } from '../icons.js';
import { servers } from '../shell/servers.js';
import { gridPage, nothing, SELECT_FIRST } from './form.js';
import { keyExpression } from './sql.js';

const row = (type, name, restriction, iconName = type.toLowerCase()) => ({ type, name, restriction, icon: iconName });
const tenantOf = n => servers.tenant(n.server);
const tablesOf = n => { const { schema } = servers.data(n.server); return (schema && schema.ok && schema.v.tables) || []; };
const tableRow = (name, restriction) => row('Table', name, restriction, name.startsWith('system.') ? 'table-system' : 'table');
const roleRow = n => (tenantOf(n) ? [row('Role', tenantOf(n), 'normal')] : []);

const DEPENDENCIES = {
  database: roleRow,
  table: n => [row('Database', 'default', 'internal'), ...roleRow(n)],
  column: n => [tableRow(n.table, 'internal')],
  attribute: n => [tableRow(n.table, 'auto'), row('Column', n.data.scope === 'attributes' ? 'attributes' : 'resource_attributes', 'auto')],
  retention: n => [...roleRow(n), tableRow('logs', 'normal')],
  querylog: () => [tableRow('system.query_log', 'normal')],
};

const DEPENDENTS = {
  database: n => tablesOf(n).map(t => tableRow(t.name, 'internal')),
  table: n => [
    ...(n.data.columns || []).map(c => row('Column', c.name, 'internal')),
    ...(n.data.attribute_keys || []).map(k => row('Attribute key', keyExpression(k), 'auto', 'key')),
    ...(n.table === 'logs' ? [row('Retention', tenantOf(n) || '', 'normal')] : []),
  ],
  column: n => (n.data.type !== 'map' ? [] : tablesOf(n).filter(t => t.name === n.table)
    .flatMap(t => (t.attribute_keys || []).filter(k => (k.scope === 'attributes') === (n.data.name === 'attributes')).map(k => row('Attribute key', keyExpression(k), 'auto', 'key')))),
  role: n => [row('Database', 'default', 'normal'), ...tablesOf(n).map(t => tableRow(t.name, 'normal')), row('Retention', n.data.tenant, 'normal')],
};

/** which: 'dependencies' or 'dependents'. */
export async function renderDependencies(n, which) {
  if (!n) return nothing(SELECT_FIRST);
  const find = (which === 'dependencies' ? DEPENDENCIES : DEPENDENTS)[n.kind];
  const rows = find ? find(n) : [];
  if (!rows.length) return nothing(`No ${which === 'dependencies' ? 'dependency' : 'dependent'} information is available for the selected object.`);
  return gridPage({
    label: which === 'dependencies' ? 'Dependencies' : 'Dependents', rows,
    columns: [
      { key: 'type', label: 'Type', render: r => h('span', { class: 'object-cell' }, icon(r.icon, { width: 18 }), r.type) },
      { key: 'name', label: 'Name', width: 300 }, { key: 'restriction', label: 'Restriction' },
    ],
  });
}
