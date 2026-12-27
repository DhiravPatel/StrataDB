// The registered servers, their health and their objects: one store shared by
// the Object Explorer, the panels, the Query Tool and the dialogs.
//
//   servers.list()                 [{ name, url, tls_verify, ca_file?, token_set }]
//   servers.get(name)
//   servers.status(name)           last health check, or undefined
//   servers.state(name)            'connected' | 'connecting' | 'disconnected' | 'failed'
//   servers.isLoading(name)        its objects are being read, also by a refresh
//   servers.data(name)             { who, schema, backups, retention }, each
//                                  { ok: true, v } or { ok: false, e }; {} before connect
//   servers.columnTypes(name)      Map column of an event → declared type
//   servers.tenant(name)           tenant of the token, or null
//   await servers.reload()         read the registry again
//   await servers.connect(name)    load the objects (once; refresh() forces it)
//   await servers.refresh(name)    without a name: every connected server
//   servers.heard(name, answered)  a query was answered, or the studio could not
//                                  reach the server: status() follows at once
//   servers.disconnect(name)       forget the objects; closes the server's tabs
//
// "Connected" means that the studio has reached the server with the saved
// token and loaded its objects. StrataDB itself keeps no session.
// Emits: connections, status, server, commands (js/shell/events.js).

import { studio, server } from '../api.js';
import { settle } from '../util.js';
import { hasEvents } from '../schema.js';
import { emit } from './events.js';

const CHECK_MS = 30000;
let list = [];
let timer = 0;
const health = new Map();
const objects = new Map(); // name → { state, loading, data, error }

const entry = name => objects.get(name) || { state: 'disconnected', data: {} };

function changed(name, next) {
  objects.set(name, next);
  emit('server', { name });
  emit('commands');
}

async function load(name) {
  const before = entry(name);
  changed(name, { ...before, loading: true, state: before.state === 'connected' ? 'connected' : 'connecting' });
  const srv = server(name);
  const [who, schema, backups, retention] = await Promise.all([srv.whoami(), srv.schema(), srv.admin('backup'), srv.retention()].map(settle));
  if (!objects.has(name)) return entry(name); // disconnected meanwhile
  // A token without "query" still connects; no answer or a refused token does not.
  const refused = !who.ok && (who.e.status === 0 || who.e.status === 401 || who.e.status >= 502);
  const error = refused ? who.e : null;
  changed(name, { state: refused ? 'failed' : 'connected', data: { who, schema, backups, retention }, error });
  return entry(name);
}

function setHealth(name, status) {
  health.set(name, status);
  emit('status', { name, status });
}

async function check(name) {
  const r = await settle(server(name).status());
  setHealth(name, r.ok ? r.v : { reachable: false });
}

async function checkAll() {
  clearTimeout(timer);
  if (!document.hidden) await Promise.all(list.map(c => check(c.name)));
  clearTimeout(timer);
  timer = setTimeout(checkAll, CHECK_MS);
}

export const servers = {
  list: () => list,
  get: name => list.find(c => c.name === name) || null,
  status: name => health.get(name),
  state: name => entry(name).state,
  error: name => entry(name).error || null,
  data: name => entry(name).data,
  isConnected: name => entry(name).state === 'connected',
  isLoading: name => Boolean(entry(name).loading),
  tenant(name) {
    const { who } = entry(name).data;
    return who && who.ok ? who.v.tenant : null;
  },
  columnTypes(name) {
    const { schema } = entry(name).data;
    const out = new Map();
    for (const t of (schema && schema.ok && schema.v.tables) || []) if (hasEvents(t)) for (const c of t.columns) if (!out.has(c.name)) out.set(c.name, c.type);
    return out;
  },
  async reload() {
    list = (await studio.connections()).connections;
    for (const name of [...objects.keys()]) if (!servers.get(name)) servers.disconnect(name);
    emit('connections', list);
    emit('commands');
    checkAll();
    return list;
  },
  checkHealth: checkAll,
  heard(name, answered) {
    const lost = (health.get(name) || {}).reachable === false;
    if (answered && lost) check(name);
    if (!answered && !lost) setHealth(name, { reachable: false });
  },
  async connect(name) {
    const e = entry(name);
    return e.state === 'connected' || e.state === 'connecting' ? e : load(name);
  },
  async refresh(name) {
    const names = name ? [name] : [...objects.keys()].filter(servers.isConnected);
    await Promise.all(names.map(load));
  },
  disconnect(name) {
    if (!objects.delete(name)) return;
    emit('disconnect', { name });
    emit('server', { name });
    emit('commands');
  },
};
