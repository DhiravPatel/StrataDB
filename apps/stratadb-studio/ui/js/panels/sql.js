// The SQL panel, and the StrataQL of an object.
//
//   sqlFor(node)     what the panel shows: a comment header, then a query
//   selectFor(node)  only the query; also used by the Object Explorer
//
// StrataDB has no statements that create or drop objects. What an object is
// made of is therefore written as a comment, so that everything shown here
// can be run as it stands.

import { h, replace } from '../dom.js';
import { highlight } from '../sql.js';
import { hasEvents } from '../schema.js';
import { fmt, IS_MAC } from '../util.js';
import { openMenu } from '../ui/menu.js';
import { copyText } from '../ui/toast.js';
import { commands } from '../shell/commands.js';
import { on } from '../shell/events.js';
import { selection } from '../shell/selection.js';

const DAY_MS = 86400000;
const KEYS_SHOWN = 20;
const NO_SQL = '-- No SQL could be generated for the selected object.';
const SELECT_FIRST = '-- Please select an object in the tree view.';
const EVENTS_PER_MINUTE = "SELECT time_bucket(INTERVAL '1 minute', event_time) AS minute, service, count(*) AS events\nFROM logs\nGROUP BY time_bucket(INTERVAL '1 minute', event_time), service\nORDER BY minute DESC, events DESC\nLIMIT 100;";
const RECENT_QUERIES = "SELECT event_time, attributes['status'] AS status, attributes['elapsed_us'] AS elapsed_us, body\nFROM system.query_log\nORDER BY event_time DESC\nLIMIT 100;";

/** attributes['key'], quoted. The schema calls the scopes 'attributes' and 'resource'. */
export function keyExpression(data) {
  return `${data.scope === 'attributes' ? 'attributes' : 'resource_attributes'}['${String(data.key).replace(/'/g, "''")}']`;
}

export function selectFor(n) {
  // The columns of system tables without event_time have names of their own.
  const latest = columns => (hasEvents({ columns }) ? '\nORDER BY event_time DESC' : '');
  switch (n && n.kind) {
    case 'table': return `SELECT *\nFROM ${n.table}${latest(n.data.columns)}\nLIMIT 100;`;
    case 'columns': return `SELECT ${n.data.map(c => c.name).join(',\n       ')}\nFROM ${n.table}${latest(n.data)}\nLIMIT 100;`;
    case 'attributes': return `SELECT event_time, ${n.data.scope}\nFROM ${n.table}\nORDER BY event_time DESC\nLIMIT 100;`;
    case 'column': return n.data.type === 'map'
      ? `SELECT event_time, ${n.data.name}\nFROM ${n.table}\nORDER BY event_time DESC\nLIMIT 100;`
      // By position: system.parts has a column named rows, which a name would mean.
      : `SELECT ${n.data.name}, count(*) AS rows\nFROM ${n.table}\nGROUP BY ${n.data.name}\nORDER BY 2 DESC\nLIMIT 100;`;
    case 'attribute': {
      const e = keyExpression(n.data);
      return `SELECT ${e} AS value, count(*) AS rows\nFROM ${n.table}\nWHERE ${e} IS NOT MISSING\nGROUP BY ${e}\nORDER BY rows DESC\nLIMIT 100;`;
    }
    case 'querylog': return RECENT_QUERIES;
    case 'server':
    case 'database': return EVENTS_PER_MINUTE;
    default: return '';
  }
}

// ---------------------------------------------------------------------------
// The comment header of each kind of object

const comment = lines => lines.map(line => (line ? `-- ${line}` : '--')).join('\n');

function tableHeader(n) {
  const cols = n.data.columns || [];
  const keys = n.data.attribute_keys || [];
  const width = Math.max(8, ...cols.map(c => c.name.length));
  const parts = [
    comment([`Table: ${n.table}`]),
    comment(['StrataDB has no CREATE TABLE or DROP TABLE: its tables are fixed.', 'This definition is for reference only.']),
    comment([`CREATE TABLE ${n.table}`, '(', ...cols.map((c, i) => `    ${c.name.padEnd(width)} ${c.type}${i < cols.length - 1 ? ',' : ''}`), ');']),
  ];
  if (keys.length) {
    parts.push(comment([
      `${keys.length}${n.data.attribute_keys_truncated ? '+' : ''} attribute keys:`,
      ...keys.slice(0, KEYS_SHOWN).map(k => `    ${keyExpression(k)} (up to ${fmt.num(k.rows)} rows)`), ...(keys.length > KEYS_SHOWN ? [`    and ${keys.length - KEYS_SHOWN} more`] : []),
    ]));
  }
  return parts.join('\n\n');
}

function retentionSql(n) {
  const policy = n.data && n.data.ok ? n.data.v.policy : null;
  const head = comment(['Retention']);
  if (!policy) return `${head}\n\n${comment([n.data && !n.data.ok ? `The policy could not be read: ${n.data.e.message}` : 'No policy is set; the default of the server applies.'])}`;
  return `${head}\n\n${comment(['Set with the HTTP API, not with SQL:', `PUT /api/v1/retention {"max_age_days": ${policy.max_age_ms / DAY_MS}, "hold": ${policy.hold}}`])}`;
}

const roleSql = n => [
  comment([`Role: ${n.data.tenant}`]),
  comment(['Tokens are made on the server, not with SQL:', `strata-server token create --data-dir DIR --tenant ${n.data.tenant} \\`, `    --permissions ${n.data.permissions.join(',')}`]),
  comment([`strata-server token revoke --data-dir DIR --id ${n.data.token_id}`]),
].join('\n\n');

const backupSql = n => [
  comment([`Backup: ${n.data.name}`]),
  comment(['Restored offline, not with SQL. DIR is the backup directory of the server,', 'NEW an empty directory:', `strata backup restore DIR/${n.data.name} --data-dir NEW`]),
].join('\n\n');

const HEADERS = {
  server: n => `${comment([`Server: ${n.label}`])}\n\n${comment(['Events per minute and service'])}`,
  database: () => `${comment(['Database: default'])}\n\n${comment(['Events per minute and service'])}`,
  table: tableHeader,
  columns: n => comment([`Columns of ${n.table}`]),
  attributes: n => comment([`Keys of ${n.table}.${n.data.scope}`]),
  column: n => `${comment([`Column: ${n.table}.${n.data.name}`])}\n\n${comment([`Data type: ${n.data.type}`])}`,
  attribute: n => comment([`Attribute key: ${n.table}.${keyExpression(n.data)}`]),
  querylog: () => comment(['Table: system.query_log', 'The latest queries of this tenant']),
};

function sqlFor(n) {
  if (!n) return '';
  if (n.kind === 'retention') return retentionSql(n);
  if (n.kind === 'role') return roleSql(n);
  if (n.kind === 'backup') return backupSql(n);
  const query = selectFor(n);
  return query ? `${HEADERS[n.kind](n)}\n\n${query}` : '';
}

// ---------------------------------------------------------------------------
// The panel

export function createSqlPanel() {
  const gutter = h('div', { class: 'sql-gutter', 'aria-hidden': 'true' });
  const code = h('code');
  const pre = h('pre', { class: 'sql-view', tabindex: 0, 'aria-label': 'SQL of the selected object' }, code);
  let text = '';

  const render = () => {
    const n = selection.get();
    text = sqlFor(n);
    const shown = text || (n ? NO_SQL : SELECT_FIRST);
    replace(code, highlight(shown));
    replace(gutter, shown.split('\n').map((_, i) => h('div', {}, String(i + 1))));
  };
  const selectAll = () => { const range = document.createRange(); range.selectNodeContents(code); const s = getSelection(); s.removeAllRanges(); s.addRange(range); };
  const openInTool = () => commands.run('query.open', { server: selection.get().server, sql: text });
  const toolItem = () => ({ label: 'Open in Query Tool', enabled: Boolean(selectFor(selection.get())) || 'There is no query for the selected object.', onClick: openInTool });

  pre.addEventListener('keydown', e => {
    if (e.key.toLowerCase() === 'a' && (IS_MAC ? e.metaKey : e.ctrlKey) && !e.shiftKey && !e.altKey) { e.preventDefault(); selectAll(); }
  });
  pre.addEventListener('contextmenu', e => {
    e.preventDefault();
    const picked = String(getSelection());
    openMenu([
      { label: 'Copy', enabled: Boolean(picked || text) || 'There is no text to copy.', onClick: () => copyText(picked || text) },
      { label: 'Select All', onClick: selectAll }, { separator: true }, toolItem(),
    ], { x: e.clientX, y: e.clientY, returnFocus: pre });
  });

  render();
  const off = on('selection', render);
  return { el: h('div', { class: 'sql-panel' }, gutter, pre), focus: () => pre.focus(), tabMenu: () => [toolItem()], dispose: off };
}
