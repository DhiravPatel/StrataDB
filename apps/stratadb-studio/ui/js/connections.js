// The registered servers: the dialogs that register, edit, test and remove
// one, the New Connection dialog of the Query Tool, and the Servers tab.
//
// Tokens are write-only: the studio never sends a saved token back to the
// browser, and never sends it to another address than the one it was entered
// for. An edit that could do so needs the token again (tokenExposure).

import { h, replace } from './dom.js';
import { studio } from './api.js';
import { fmt } from './util.js';
import { iconButton, setEnabled } from './ui/button.js';
import { confirmDialog, infoDialog } from './ui/dialog.js';
import { searchBox, textInput } from './ui/field.js';
import { objectDialog } from './ui/object-dialog.js';
import { createSelect } from './ui/select.js';
import { badge, errorBox, kv, notice } from './ui/state.js';
import { createTable } from './ui/table.js';
import { toast } from './ui/toast.js';
import { createToolbar } from './ui/toolbar.js';
import { commands } from './shell/commands.js';
import { emit, on } from './shell/events.js';
import { servers } from './shell/servers.js';
import { workspace } from './shell/workspace.js';
import { showHelp } from './dialogs/help.js';

const NAME = /^[A-Za-z0-9_][A-Za-z0-9_-]{0,63}$/;
const HOST = /^(?:[A-Za-z0-9._-]+|\[[0-9A-Fa-f:.]+\])$/;
const DEFAULT_PORT = 7070;

// ---------------------------------------------------------------------------
// Addresses. The studio stores scheme://host:port and "verify the
// certificate?"; the dialog shows a host, a port and an SSL mode.

const SSL_MODES = [
  { value: 'disable', label: 'disable', note: 'plain HTTP' },
  { value: 'require', label: 'require', note: 'HTTPS, any certificate' },
  { value: 'verify-full', label: 'verify-full', note: 'HTTPS, verified certificate' },
];

/** { host, port, https } of a whole address, or null when it is none. */
function splitAddress(text) {
  let u;
  try { u = new URL(text.trim()); } catch { return null; }
  if (!/^https?:$/.test(u.protocol) || !u.hostname || u.pathname !== '/' || u.search || u.hash || u.username) return null;
  const https = u.protocol === 'https:';
  return { host: u.hostname, port: Number(u.port) || (https ? 443 : 80), https };
}

function addressOf(v) {
  const whole = splitAddress(v.host);
  if (whole) return `${whole.https ? 'https' : 'http'}://${whole.host}:${whole.port}`;
  const typed = v.host.trim();
  const host = typed.includes(':') && !typed.startsWith('[') ? `[${typed}]` : typed; // a bare IPv6 address
  return `${v.sslmode === 'disable' ? 'http' : 'https'}://${host}:${v.port}`;
}

function origin(url) {
  try { return new URL(url).origin; } catch { return null; }
}

function modeOf(c) {
  if (!c.url.startsWith('https:')) return 'disable';
  return c.tls_verify ? 'verify-full' : 'require';
}

/**
 * What in `v` needs the token of the saved connection `c` again, as text, or
 * null. It mirrors the studio's own check (src/registry.rs), which decides.
 */
function tokenExposure(c, v) {
  const next = addressOf(v);
  if (origin(next) !== origin(c.url)) {
    const { host, port } = splitAddress(c.url);
    return next.endsWith(`//${host}:${port}`) ? 'the SSL mode' : 'the server address';
  }
  if (!c.url.startsWith('https:') || !c.tls_verify) return null;
  if (v.sslmode !== 'verify-full') return 'the SSL mode';
  return v.ca_file.trim() !== (c.ca_file || '') ? 'the root certificate' : null;
}

function toBody(v, c) {
  const body = { url: addressOf(v), ca_file: v.ca_file.trim() };
  // Over plain HTTP the setting does nothing: a saved one stays as it is.
  body.tls_verify = v.sslmode === 'disable' ? (c ? c.tls_verify : true) : v.sslmode === 'verify-full';
  if (c && origin(body.url) === origin(c.url)) body.url = c.url;
  if (v.token) body.token = v.token;
  return body;
}

// ---------------------------------------------------------------------------
// Testing a connection

/** What a connection test found, permission by permission. */
function testReport(r) {
  const perms = r.permissions || {};
  const yn = v => (v === true ? badge('yes', 'ok') : v === false ? badge('no', 'warn') : badge('unknown'));
  const v = r.version || {};
  const state = r.ready && r.ready.state;
  const ready = r.ready_status === 200 ? `yes${state ? ` (${state})` : ''}` : r.ready_status ? `no (HTTP ${r.ready_status}${state ? `, ${state}` : ''})` : null;
  return h('div', { class: 'dialog-report' },
    notice(r.ok ? `Connected to ${r.url} in ${fmt.ms(r.elapsed_ms)}.` : [r.token_valid === false ? `The server at ${r.url} did not accept the token.` : `Could not connect to ${r.url}.`, r.error ? h('div', { class: 'error-text' }, r.error) : null], r.ok ? 'ok' : 'bad'),
    kv([
      ['Reachable', r.reachable ? 'yes' : 'no'],
      ['Token accepted', r.token_valid === true ? 'yes' : r.token_valid === false ? 'no: the server rejected it (401)' : 'unknown'],
      ['Ready', ready],
      ['Server version', v.server ? `${v.server} (API ${v.api})` : null],
    ]),
    h('h3', { class: 'dialog-heading' }, 'Token permissions (probed without side effects)'),
    kv([['query', yn(perms.query)], ['cluster.read', yn(perms['cluster.read'])], ['retention.manage', yn(perms['retention.manage'])]]),
    h('p', { class: 'muted small' }, 'cluster.admin (maintenance) and backup.create cannot be probed without acting; Login Roles in the Object Explorer lists all permissions of a connected server.'));
}

const showReport = r => infoDialog({ title: 'Test Connection', details: testReport(r) });

export async function testServer(name) {
  try { await showReport(await studio.testConnection(name)); } catch (e) { await infoDialog({ title: 'Test Connection', details: errorBox(e) }); }
}

/** Tests what the dialog holds; the saved token only serves the saved settings. */
async function testValues(v, c) {
  const exposed = c && tokenExposure(c, v);
  if (c && !v.token && !exposed) return showReport(await studio.testConnection(c.name));
  if (!v.token) throw new Error(c ? 'Enter the API token to test the new settings.' : 'Enter the API token to test the connection.');
  return showReport(await studio.testUnsaved({ ...toBody(v, c), token: v.token, name: (c && c.name) || v.name.trim() || 'unsaved' }));
}

/** Throws when a server that is about to be registered cannot be used: { name, url, token, tls_verify, ca_file? }. */
export async function mustConnect(body) {
  const r = await studio.testUnsaved(body);
  if (r.reachable && r.token_valid !== false) return;
  const why = r.token_valid === false ? 'the server rejected the API token' : r.error || 'no answer';
  throw new Error(`Unable to connect to server: ${why}.`);
}

// ---------------------------------------------------------------------------
// Register - Server, and the properties of a registered one

/**
 * The Connection Parameters grid: the SSL mode, and a root certificate when
 * one was added with "+". It is a tab of objectDialog with its own form.
 */
function parametersForm(c, changed) {
  const start = { sslmode: c ? modeOf(c) : 'disable', ca_file: (c && c.ca_file) || '' };
  const mode = createSelect({ options: SSL_MODES, value: start.sslmode, label: 'SSL mode', onChange: v => { draw(); changed('sslmode', v); } });
  const file = textInput({ value: start.ca_file, label: 'Root certificate', placeholder: '/etc/strata/ca.pem', onInput: v => changed('ca_file', v) });
  const rows = h('tbody');
  const note = h('p', { class: 'form-help dialog-grid-note' });
  const add = iconButton({ icon: 'add', label: 'Add row', size: 'small', onClick: () => { hasFile = true; draw(); file.focus(); } });
  let hasFile = Boolean(start.ca_file);

  const row = (name, keyword, control, remove) => h('tr', {},
    h('td', { class: 'dialog-grid-act' }, iconButton({ icon: 'trash', label: `Delete ${name}`, size: 'small', ghost: true, ...remove })),
    h('th', { scope: 'row' }, name), h('td', {}, keyword), h('td', {}, control));
  function draw() {
    setEnabled(add, hasFile ? 'All parameters that a connection can have are listed.' : true);
    replace(rows,
      row('SSL mode', 'sslmode', mode.el, { enabled: 'Every connection has an SSL mode.' }),
      hasFile ? row('Root certificate', 'sslrootcert', file, { onClick: () => { hasFile = false; file.value = ''; draw(); add.focus(); changed('ca_file', ''); } }) : null);
    note.textContent = hasFile
      ? `Root certificate: the absolute path, on the machine the studio runs on, of a PEM file to trust instead of the public roots.${mode.value === 'disable' ? ' It is not used while the SSL mode is disable.' : ''}`
      : 'disable: plain HTTP. require: HTTPS with any certificate, for test servers. verify-full: HTTPS, and the certificate must be valid.';
  }
  draw();

  const values = () => ({ sslmode: mode.value, ca_file: file.value });
  const set = (name, v) => { if (name === 'sslmode') mode.value = v; else { file.value = v; hasFile = Boolean(v); } draw(); };
  return {
    el: h('div', { class: 'dialog-grid' },
      h('div', { class: 'dialog-grid-head' }, h('span', { class: 'grow' }, 'Connection Parameters'), add),
      h('table', { class: 'table', 'aria-label': 'Connection parameters' },
        h('thead', {}, h('tr', {}, h('th', { class: 'dialog-grid-act' }), h('th', { scope: 'col' }, 'Name'), h('th', { scope: 'col' }, 'Keyword'), h('th', { scope: 'col' }, 'Value'))), rows),
      note),
    names: ['sslmode', 'ca_file'], values, set,
    field: name => (name === 'sslmode' ? mode : { el: file, input: file }),
    validate() {
      const ok = !file.value.trim() || file.value.trim().startsWith('/');
      file.setAttribute('aria-invalid', String(!ok));
      return ok ? [] : [{ name: 'ca_file', message: "'Root certificate' must be an absolute path." }];
    },
    dirty: () => mode.value !== start.sslmode || file.value !== start.ca_file,
    reset() { set('sslmode', start.sslmode); set('ca_file', start.ca_file); },
  };
}

const TOKEN_HELP = 'Stored by the studio, in a file only its user can read, and never shown again. Create one with: strata-server token create.';

/** How the token field reads now, and whether it must be filled in. */
function tokenLook(c, changed) {
  if (changed) {
    return {
      label: 'API token (enter it again)', placeholder: 'sdb_…', required: true,
      help: `You changed ${changed}. The saved token is only sent to ${c.url} as it is set up now, so enter the token to use with the new settings.`,
    };
  }
  return c ? { label: 'API token', placeholder: '•••••••• (saved)', required: false, help: `Leave it empty to keep the saved one. ${TOKEN_HELP}` }
    : { label: 'API token', placeholder: 'sdb_…', required: true, help: TOKEN_HELP };
}

function nameProblem(v) {
  if (!NAME.test(v.trim())) return "'Name' may contain letters, digits, _ and -, up to 64 characters.";
  return servers.list().some(c => c.name === v.trim()) ? `A server named '${v.trim()}' is already registered.` : null;
}

function hostProblem(v) {
  const typed = v.trim();
  return HOST.test(typed) || splitAddress(typed) || splitAddress(`http://[${typed}]`) ? null
    : "'Host name/address' must be a host name, an IP address, or an address such as https://db.example:7070.";
}

/** The tabs of the dialog, and how the token field follows the other fields. */
function serverForm(c) {
  const at = c ? splitAddress(c.url) : { host: '127.0.0.1', port: DEFAULT_PORT };
  let exposed = null; // what was changed that needs the token again
  const tokenProblem = v => {
    if (v) return /^[\x21-\x7e]+$/.test(v) ? null : "'API token' may contain visible ASCII characters only.";
    if (exposed) return `You changed ${exposed}: enter the API token again.`;
    return c ? null : "'API token' cannot be empty.";
  };
  const general = c ? [{ name: 'name', label: 'Name', type: 'static', value: c.name, help: 'The name of a registered server cannot be changed.' }] : [
    { name: 'name', label: 'Name', required: true, maxlength: 64, validate: nameProblem },
    { name: 'connect_now', label: 'Connect now?', type: 'switch', value: true },
  ];
  const connection = [
    { name: 'host', label: 'Host name/address', required: true, value: at.host, validate: hostProblem },
    { name: 'port', label: 'Port', type: 'number', required: true, value: at.port, min: 1, max: 65535, step: 1, validate: v => (Number.isInteger(v) ? null : "'Port' must be a whole number.") },
    { name: 'token', label: 'API token', type: 'password', autocomplete: 'new-password', help: TOKEN_HELP, validate: tokenProblem },
  ];
  return {
    tabs: [
      { id: 'general', label: 'General', fields: general },
      { id: 'connection', label: 'Connection', fields: connection },
      { id: 'parameters', label: 'Parameters', form: changed => parametersForm(c, changed) },
    ],
    looks: v => {
      exposed = c && tokenExposure(c, v);
      return { token: tokenLook(c, exposed) };
    },
  };
}

/** A whole address in the host field fills in the port and the SSL mode too. */
function spreadAddress(form) {
  const { input } = form.field('host');
  input.addEventListener('change', () => {
    const whole = splitAddress(input.value);
    if (!whole) return;
    form.set('host', whole.host);
    form.set('port', whole.port);
    if (whole.https !== (form.values().sslmode !== 'disable')) form.set('sslmode', whole.https ? 'verify-full' : 'disable');
    form.update();
  });
}

/** Registers a server (name null) or edits one; reloads the list when saved. */
export async function connectionDialog(name) {
  const c = name ? servers.get(name) : null;
  const saved = await objectDialog({
    title: c ? c.name : 'Register - Server', icon: 'server', help: () => showHelp('server'), maximise: false, ...serverForm(c), ready: spreadAddress,
    extra: [{ label: 'Test', icon: 'connect', onClick: v => testValues(v, c) }],
    onSave: async v => {
      const body = toBody(v, c);
      if (c) return studio.updateConnection(c.name, body);
      body.name = v.name.trim();
      if (v.connect_now) await mustConnect(body).catch(e => { throw new Error(`${e.message} To save it without connecting, turn off 'Connect now?'.`); });
      return { ...(await studio.addConnection(body)), connect: v.connect_now };
    },
  });
  if (!saved) return null;
  toast(c ? `Server ${saved.name} saved.` : `Server ${saved.name} registered.`, 'ok');
  await servers.reload();
  if (c && servers.isConnected(saved.name)) servers.refresh(saved.name);
  if (saved.connect) emit('registered', { name: saved.name });
  return saved;
}

export async function removeServer(name) {
  const queries = workspace.tabs('query').some(t => t.server === name);
  const ok = await confirmDialog({
    title: 'Remove server?',
    message: `Are you sure you want to remove the server "${name}"?\n\nIts address and API token are deleted from the studio. Nothing changes on the server itself.${queries ? '\n\nQuery Tool tabs that use it stay open; choose another connection there to run queries.' : ''}`,
  });
  if (!ok) return false;
  await studio.removeConnection(name);
  toast(`Server ${name} removed.`, 'ok');
  await servers.reload();
  return true;
}

// ---------------------------------------------------------------------------
// New Connection

/** Lets a Query Tool choose another server. Resolves with its name, or null. */
export async function newConnectionDialog(current) {
  const user = name => servers.tenant(name) || '';
  const chosen = await objectDialog({
    title: 'Add New Connection', help: () => showHelp('connection'), maximise: false, width: 600, height: 330,
    tabs: [{ fields: [
      { name: 'server', label: 'Server', type: 'select', required: true, searchable: true, value: current, options: servers.list().map(c => ({ value: c.name, label: c.name, icon: servers.isConnected(c.name) ? 'server' : 'server-off', note: c.url })) },
      { name: 'database', label: 'Database', type: 'static', value: 'default' },
      { name: 'user', label: 'User', type: 'static', value: user(current), placeholder: 'the tenant of the API token' },
    ] }],
    onChange: async (field, name, form) => {
      if (field !== 'server') return;
      form.set('user', user(name));
      await servers.connect(name);
      if (form.values().server === name) form.set('user', user(name));
    },
    onSave: async v => {
      const state = await servers.connect(v.server);
      if (state.state === 'failed') throw new Error(`Unable to connect to server: ${state.error.message}`);
      return v.server;
    },
  });
  return chosen;
}

// ---------------------------------------------------------------------------
// The Servers tab

function rowAction(c, icon, label, id) {
  return iconButton({ icon, label: `${label} ${c.name}`, size: 'small', ghost: true, onClick: () => commands.run(id, { server: c.name }) });
}

function stateBadge(c) {
  const s = servers.status(c.name);
  if (!s) return badge('not checked');
  if (!s.reachable) return badge('unreachable', 'bad');
  return s.ready ? badge('ready', 'ok') : badge(s.state || 'not ready', 'warn');
}

export function createServersPanel() {
  const removeChosen = async () => { for (const { name } of list.selected()) if (!(await removeServer(name))) break; };
  const list = createTable({
    label: 'Servers', rowKey: c => c.name, sort: { key: 'name', dir: 'asc' }, emptyText: 'No servers are registered.', select: { onChange: () => bar.update() },
    onRowOpen: c => commands.run('server.edit', { server: c.name }),
    columns: [
      { fixed: 35, render: c => rowAction(c, 'connect', 'Test', 'server.test') },
      { fixed: 35, render: c => rowAction(c, 'edit', 'Edit', 'server.edit') },
      { key: 'name', label: 'Name' }, { key: 'url', label: 'Address' },
      { key: 'sslmode', label: 'SSL mode', sortValue: modeOf, render: modeOf }, { key: 'ca_file', label: 'Root certificate' },
      { key: 'token_set', label: 'API token', render: c => (c.token_set ? 'saved' : badge('missing', 'bad')) },
      { key: 'state', label: 'Status', sortValue: c => stateBadge(c).textContent, render: stateBadge },
    ],
    rows: servers.list(),
  });
  const bar = createToolbar({ label: 'Servers', groups: [
    [{ icon: 'add', label: 'Register a server', onClick: () => commands.run('server.register') },
      { icon: 'trash', label: 'Remove', onClick: removeChosen, enabled: () => list.selected().length > 0 || 'Select a server in the list first.' }],
    [{ icon: 'refresh', label: 'Refresh', onClick: () => servers.reload() }, { icon: 'help', label: 'Help', onClick: () => showHelp('server') }],
  ] });
  const search = searchBox({ placeholder: 'Search', label: 'Search servers', onInput: v => list.filter(v) });
  const draw = () => { list.setRows(servers.list()); bar.update(); };
  const offs = [on('connections', draw), on('status', draw)];
  return {
    el: h('div', { class: 'dialog-servers' }, h('div', { class: 'dialog-bar-row' }, bar.el, h('span', { class: 'grow' }), search.el), h('div', { class: 'dialog-servers-body' }, list.el)),
    dispose() { for (const off of offs) off(); bar.dispose(); },
  };
}
