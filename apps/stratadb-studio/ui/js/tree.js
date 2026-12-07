// The Object Explorer: a tree of servers and their objects, in the layout of
// desktop database administration tools.
//
//   Servers (n)
//     <server>                       status dot
//       Databases (1) › default
//         Tables (2) › logs | system.query_log
//           Columns (14) › event_time …
//           Attribute keys (n) › attributes['k'] …      (GET /schema)
//           Resource attribute keys (n)
//       Login Roles (1) › <tenant>                       (GET /whoami)
//       Retention                                        (GET /retention)
//       Backups (n) › <backup>                           (admin backup list)
//       Query Log
//       Administration
//
// One node is selected at a time (Properties, SQL and Statistics follow it).
// Keyboard: the ARIA tree pattern (arrows, Home/End, Enter, context menu
// key or Shift+F10). Server objects load when the server is expanded.

import { h, replace, storageGet, storageSet } from './dom.js';
import { server } from './api.js';
import { icon } from './icons.js';
import { openMenuAt } from './menu.js';

const OPEN_KEY = 'strata-studio:tree-open';
const MAX_KEYS_SHOWN = 500;

/** Built-in column docs (the schema endpoint gives names and types). */
export const COLUMN_DOCS = {
  event_time: 'Event time (ns, UTC)',
  ingest_time: 'When the server accepted the event',
  service: 'Emitting service (or missing)',
  severity: 'UNSPECIFIED TRACE DEBUG INFO WARN ERROR FATAL',
  severity_number: '0, 1, 5, 9, 13, 17, 21',
  severity_text: 'Original severity text',
  body: 'Message body: any value or missing',
  trace_id: 'Trace id (hex)',
  span_id: 'Span id (hex)',
  event_id: 'Event id',
  tenant_id: "Constant: the caller's tenant",
  schema_version: 'Event schema version',
  attributes: "attributes['key'] selects one value",
  resource_attributes: "resource_attributes['key'] selects one value",
};

export function createTree(host, { onSelect, onActivate, menuFor }) {
  const openSet = new Set(storageGet(OPEN_KEY, ['servers']));
  let connections = [];
  const statuses = new Map();
  const data = new Map(); // server → {whoami, schema, backups, retention, loading, error}
  let selectedId = null;
  let nodesById = new Map();
  let order = [];

  const save = () => storageSet(OPEN_KEY, [...openSet].slice(0, 500));

  // -------------------------------------------------------------------------
  // Model

  function serverData(name) {
    if (!data.has(name)) data.set(name, { loading: false, loaded: false });
    return data.get(name);
  }

  async function load(name, force = false) {
    const d = serverData(name);
    if (d.loading || (d.loaded && !force)) return;
    d.loading = true;
    render();
    const srv = server(name);
    const settle = p => p.then(v => ({ ok: true, v }), e => ({ ok: false, e }));
    const [who, schema, backups, retention] = await Promise.all([
      settle(srv.whoami()), settle(srv.schema()), settle(srv.admin('backup')), settle(srv.retention()),
    ]);
    Object.assign(d, { loading: false, loaded: true, who, schema, backups, retention });
    render();
    if (selectedId && nodesById.has(selectedId)) onSelect(nodesById.get(selectedId));
  }

  function statusDot(name) {
    const s = statuses.get(name);
    let kind = '', label = 'status unknown';
    if (s) {
      if (!s.reachable) { kind = 'bad'; label = 'unreachable'; }
      else if (s.ready && s.state !== 'DEGRADED') { kind = 'ok'; label = `ready${s.state ? ` (${s.state})` : ''}`; }
      else { kind = 'warn'; label = s.state ? `not ready (${s.state})` : 'not ready'; }
    }
    return h('span', { class: ['dot', kind], role: 'img', 'aria-label': label, title: label });
  }

  function tableNodes(srvName, base, t) {
    const id = `${base}/t:${t.name}`;
    const cols = t.columns || [];
    const keys = t.attribute_keys || [];
    const attrs = keys.filter(k => k.scope === 'attributes');
    const res = keys.filter(k => k.scope !== 'attributes');
    const keyNode = (scope, k) => ({
      id: `${id}/key:${scope}:${k.key}`, kind: 'attribute', icon: 'attribute', server: srvName, table: t.name,
      label: `${scope}['${k.key}']`, extra: `${k.rows.toLocaleString()} rows`, data: { ...k, scope },
    });
    const children = [
      { id: `${id}/cols`, kind: 'columns', icon: 'folder', server: srvName, table: t.name, label: `Columns (${cols.length})`,
        children: () => cols.map(c => ({ id: `${id}/col:${c.name}`, kind: 'column', icon: 'column', server: srvName, table: t.name, label: c.name, extra: c.type, data: { ...c, doc: COLUMN_DOCS[c.name] } })) },
    ];
    if (t.enabled !== false) {
      children.push({ id: `${id}/attrs`, kind: 'attributes', icon: 'folder', server: srvName, table: t.name,
        label: `Attribute keys (${attrs.length}${t.attribute_keys_truncated ? '+' : ''})`, data: { scope: 'attributes', keys: attrs },
        children: () => attrs.slice(0, MAX_KEYS_SHOWN).map(k => keyNode('attributes', k)) });
      children.push({ id: `${id}/rattrs`, kind: 'attributes', icon: 'folder', server: srvName, table: t.name,
        label: `Resource attribute keys (${res.length})`, data: { scope: 'resource_attributes', keys: res },
        children: () => res.slice(0, MAX_KEYS_SHOWN).map(k => keyNode('resource_attributes', k)) });
    }
    return {
      id, kind: 'table', icon: t.name.startsWith('system.') ? 'systable' : 'table', server: srvName, table: t.name,
      label: t.name, extra: t.enabled === false ? 'disabled' : null, data: t, children: () => children,
    };
  }

  function serverChildren(c) {
    const d = serverData(c.name);
    const base = `srv:${c.name}`;
    if (d.loading && !d.loaded) return [{ id: `${base}/loading`, kind: 'placeholder', label: 'Loading…' }];
    const tables = d.schema && d.schema.ok ? d.schema.v.tables || [] : [];
    const out = [
      { id: `${base}/dbs`, kind: 'databases', icon: 'folder', server: c.name, label: 'Databases (1)', children: () => [
        { id: `${base}/db`, kind: 'database', icon: 'database', server: c.name, label: 'default', children: () => [
          d.schema && !d.schema.ok
            ? { id: `${base}/db/tables`, kind: 'tables', icon: 'folder', server: c.name, label: 'Tables', error: d.schema.e, children: () => [{ id: `${base}/db/tables/err`, kind: 'placeholder', label: `Unavailable: ${d.schema.e.message}` }] }
            : { id: `${base}/db/tables`, kind: 'tables', icon: 'folder', server: c.name, label: `Tables (${tables.length})`, data: tables, children: () => tables.map(t => tableNodes(c.name, `${base}/db`, t)) },
        ] },
      ] },
    ];
    if (d.who && d.who.ok) {
      const w = d.who.v;
      out.push({ id: `${base}/roles`, kind: 'roles', icon: 'folder', server: c.name, label: 'Login Roles (1)', children: () => [
        { id: `${base}/role`, kind: 'role', icon: 'role', server: c.name, label: w.tenant, extra: `token ${w.token_id}`, data: w },
      ] });
    }
    out.push({ id: `${base}/retention`, kind: 'retention', icon: 'clock', server: c.name, label: 'Retention', data: d.retention });
    if (d.backups && d.backups.ok) {
      const list = d.backups.v.backups || [];
      out.push({ id: `${base}/backups`, kind: 'backups', icon: 'folder', server: c.name, label: `Backups (${list.length})`, data: d.backups.v,
        children: () => list.map(b => ({ id: `${base}/backup:${b.name}`, kind: 'backup', icon: 'archive', server: c.name, label: b.name, data: b })) });
    } else {
      out.push({ id: `${base}/backups`, kind: 'backups', icon: 'archive', server: c.name, label: 'Backups', data: d.backups });
    }
    out.push({ id: `${base}/qlog`, kind: 'querylog', icon: 'log', server: c.name, label: 'Query Log' });
    out.push({ id: `${base}/admin`, kind: 'admin', icon: 'gear', server: c.name, label: 'Administration' });
    return out;
  }

  function roots() {
    return [{
      id: 'servers', kind: 'servers', icon: 'servers', label: `Servers (${connections.length})`,
      children: () => connections.length
        ? connections.map(c => ({ id: `srv:${c.name}`, kind: 'server', icon: 'server', server: c.name, label: c.name, data: c, dot: true, children: () => serverChildren(c) }))
        : [{ id: 'servers/none', kind: 'placeholder', label: 'No servers. Use Object › Register › Server…' }],
    }];
  }

  // -------------------------------------------------------------------------
  // View

  function row(n, level) {
    const expandable = Boolean(n.children);
    const expanded = expandable && openSet.has(n.id);
    const selected = n.id === selectedId;
    const el = h('div', {
      class: ['tree-row', selected ? 'selected' : '', n.kind === 'placeholder' ? 'placeholder' : ''],
      role: 'treeitem',
      'aria-level': level,
      'aria-expanded': expandable ? String(expanded) : null,
      'aria-selected': String(selected),
      tabindex: selected || (!selectedId && n.id === 'servers') ? 0 : -1,
      title: n.data && n.data.doc ? n.data.doc : (n.data && n.data.url) || null,
    },
    h('span', { class: 'indent', dataset: { level: String(Math.min(level, 12)) } }),
    h('span', { class: 'twisty', 'aria-hidden': 'true' }, expandable ? icon('caret', { cls: expanded ? 'open' : '' }) : null),
    n.icon ? icon(n.icon) : null,
    h('span', { class: 'label' }, n.label),
    n.extra ? h('span', { class: 'extra' }, n.extra) : null,
    n.dot ? statusDot(n.server) : null);
    el.addEventListener('click', e => {
      if (e.target.closest('.twisty') && expandable) toggle(n);
      select(n.id);
    });
    el.addEventListener('dblclick', () => {
      if (expandable) toggle(n); else onActivate(n);
    });
    el.addEventListener('contextmenu', e => {
      e.preventDefault();
      select(n.id);
      showMenu(n, { x: e.clientX, y: e.clientY });
    });
    return el;
  }

  function toggle(n, open) {
    const now = openSet.has(n.id);
    const want = open === undefined ? !now : open;
    if (want === now) return;
    if (want) {
      openSet.add(n.id);
      if (n.kind === 'server') load(n.server);
    } else {
      openSet.delete(n.id);
    }
    save();
    render();
  }

  function showMenu(n, at) {
    const items = menuFor(n);
    if (!items || !items.length) return;
    const rowEl = host.querySelector('.tree-row.selected');
    openMenuAt(items, at || { anchor: rowEl, onClose: () => rowEl && rowEl.focus() });
  }

  function walkInto(nodes, level, out) {
    for (const n of nodes) {
      nodesById.set(n.id, n);
      order.push(n.id);
      out.push(row(n, level));
      if (n.children && openSet.has(n.id)) {
        const kids = n.children();
        for (const k of kids) k.parentId = n.id;
        const group = h('div', { role: 'group' });
        const sub = [];
        walkInto(kids, level + 1, sub);
        group.append(...sub);
        out.push(group);
      }
    }
  }

  function render() {
    const hadFocus = host.contains(document.activeElement);
    nodesById = new Map();
    order = [];
    const out = [];
    walkInto(roots(), 1, out);
    if (selectedId && !nodesById.has(selectedId)) selectedId = null;
    replace(host, out);
    host.setAttribute('role', 'tree');
    host.setAttribute('aria-label', 'Object Explorer');
    if (hadFocus) focusSelected();
  }

  function focusSelected() {
    const el = host.querySelector('.tree-row.selected') || host.querySelector('.tree-row');
    if (el) el.focus();
  }

  function select(id, { focus = true } = {}) {
    if (!nodesById.has(id)) return;
    const changed = id !== selectedId;
    selectedId = id;
    render();
    if (focus) focusSelected();
    if (changed) onSelect(nodesById.get(id));
  }

  host.addEventListener('keydown', e => {
    if (!selectedId && order.length) { selectedId = order[0]; }
    const n = nodesById.get(selectedId);
    if (!n) return;
    const i = order.indexOf(n.id);
    const visible = order.filter(id => {
      // Visible: every ancestor open.
      let p = nodesById.get(id).parentId;
      while (p) { if (!openSet.has(p)) return false; p = nodesById.get(p).parentId; }
      return true;
    });
    const vi = visible.indexOf(n.id);
    switch (e.key) {
      case 'ArrowDown': e.preventDefault(); if (visible[vi + 1]) select(visible[vi + 1]); break;
      case 'ArrowUp': e.preventDefault(); if (visible[vi - 1]) select(visible[vi - 1]); break;
      case 'Home': e.preventDefault(); select(visible[0]); break;
      case 'End': e.preventDefault(); select(visible[visible.length - 1]); break;
      case 'ArrowRight':
        e.preventDefault();
        if (n.children && !openSet.has(n.id)) toggle(n, true);
        else if (n.children && order[i + 1]) select(order[i + 1]);
        break;
      case 'ArrowLeft':
        e.preventDefault();
        if (n.children && openSet.has(n.id)) toggle(n, false);
        else if (n.parentId) select(n.parentId);
        break;
      case 'Enter':
        e.preventDefault();
        if (n.children) toggle(n); else onActivate(n);
        break;
      case 'ContextMenu':
        e.preventDefault(); showMenu(n); break;
      case 'F10':
        if (e.shiftKey) { e.preventDefault(); showMenu(n); }
        break;
      default:
    }
  });

  render();

  return {
    setConnections(list) {
      connections = list;
      for (const name of [...statuses.keys()]) if (!list.some(c => c.name === name)) { statuses.delete(name); data.delete(name); }
      render();
      for (const c of list) if (openSet.has(`srv:${c.name}`)) load(c.name);
    },
    setStatus(name, s) {
      statuses.set(name, s);
      render();
    },
    expandServer(name) {
      openSet.add('servers');
      openSet.add(`srv:${name}`);
      save();
      load(name);
      render();
    },
    refresh(name) {
      if (name) load(name, true);
      else for (const c of connections) if (data.has(c.name)) load(c.name, true);
    },
    select(id) { select(id); },
    selected: () => (selectedId ? nodesById.get(selectedId) : null),
    serverData: name => serverData(name),
    showMenu: () => { const n = selectedId && nodesById.get(selectedId); if (n) showMenu(n); },
    focus: focusSelected,
  };
}
