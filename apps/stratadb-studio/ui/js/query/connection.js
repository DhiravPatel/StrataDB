// The connection bar of a Query Tool: status, the connection in use, another
// Query Tool, and Reset layout.
//
//   connectionLabel(name)     default/tenant@server
//   createConnectionBar({ current: () => name, running: () => bool, onSelect: name => {}, onReset })
//     → { el, update(), dispose() }
//
// A connection is a registered server; the token saved with it decides the
// tenant. The list holds the connected servers, as the Object Explorer does.

import { h, replace } from '../dom.js';
import { icon } from '../icons.js';
import { iconButton, setEnabled } from '../ui/button.js';
import { openMenu } from '../ui/menu.js';
import { commands } from '../shell/commands.js';
import { on } from '../shell/events.js';
import { servers } from '../shell/servers.js';

const tenants = new Map(); // the last known one of each server: titles stay the same after Disconnect

/** default/tenant@server, or the server's name before it was ever connected. */
export function connectionLabel(name) {
  if (servers.tenant(name)) tenants.set(name, servers.tenant(name));
  const tenant = tenants.get(name);
  return tenant ? `default/${tenant}@${name}` : name;
}

/** [icon, text] of the state of a connection. */
function statusOf(name, running) {
  if (running) return ['busy', 'A query is currently in progress.'];
  const state = servers.state(name);
  if (state === 'connected' && (servers.status(name) || {}).reachable === false) return ['disconnect', 'The server does not answer.'];
  if (state === 'connected') return ['connect', 'The connection is idle; no query is running.'];
  if (state === 'connecting') return ['busy', 'Connecting to the server...'];
  if (state === 'failed') return ['disconnect', `The connection failed: ${servers.error(name).message}`];
  return ['disconnect', 'Not connected to the server.'];
}

export function createConnectionBar({ current, running, onSelect, onReset }) {
  const status = iconButton({ icon: 'connect', label: 'Connection status', onClick: () => commands.run('server.test', { server: current() }) });
  const text = h('span', { class: 'connection-name' });
  const pick = h('button', { class: 'connection-select', type: 'button', 'aria-haspopup': 'menu', 'aria-expanded': 'false' }, text, icon('caret-down', { size: 18 }));
  const another = iconButton({ icon: 'query-tool', label: 'New query tool for current connection', onClick: () => commands.run('query.open', { server: current() }) });
  const el = h('div', { class: 'connection-bar' }, h('div', { class: 'btn-group' }, status, pick, another), h('span', { class: 'grow' }), iconButton({ icon: 'reset', label: 'Reset layout', onClick: onReset }));

  pick.addEventListener('click', () => {
    if (pick.getAttribute('aria-disabled') === 'true') return;
    const names = servers.list().map(c => c.name).filter(n => n === current() || servers.isConnected(n));
    openMenu([
      ...names.map(n => ({ label: connectionLabel(n), checked: n === current(), onClick: () => onSelect(n) })),
      { label: '< New Connection... >', onClick: async () => { const n = await commands.run('server.newConnection', { server: current() }); if (n) onSelect(n); } },
    ], { anchor: pick });
  });

  function update() {
    const [name, label] = statusOf(current(), running());
    replace(status, icon(name));
    status.dataset.tip = label;
    status.dataset.tipNote = 'Click to test the connection.';
    status.setAttribute('aria-label', `Connection status: ${label}`);
    status.classList.toggle('offline', name === 'disconnect');
    text.textContent = connectionLabel(current());
    pick.setAttribute('aria-label', `Connection: ${text.textContent}`);
    setEnabled(pick, !running());
  }

  const offs = [on('server', update), on('connections', update), on('status', ({ name }) => { if (name === current()) update(); })];
  update();
  return { el, update, dispose() { for (const off of offs) off(); } };
}
