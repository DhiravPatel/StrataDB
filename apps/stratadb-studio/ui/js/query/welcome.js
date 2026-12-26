// The Welcome tab of the Query Tool workspace: connect to a registered server,
// or register one, and open a Query Tool.

import { h, svg } from '../dom.js';
import { studio } from '../api.js';
import { icon } from '../icons.js';
import { button, setEnabled } from '../ui/button.js';
import { createForm, formError } from '../ui/field.js';
import { mustConnect } from '../connections.js';
import { commands } from '../shell/commands.js';
import { on } from '../shell/events.js';
import { servers } from '../shell/servers.js';

const NAME = /^[A-Za-z0-9_][A-Za-z0-9_-]{0,63}$/;
const URL_DEFAULT = 'http://127.0.0.1:7070';

/** Layers of rock, folded and broken by two faults: the background. */
function strataArt() {
  const WIDTH = 1600, HEIGHT = 900, LAYERS = 46, STEP = 20;
  const faults = [{ x: 430, slip: 74 }, { x: 1190, slip: -58 }];
  const fold = (x, t) => 90 * Math.sin(x / 260 + t * 1.5) * (0.35 + t) + 34 * Math.sin(x / 97 + t * 4);
  const slip = (x, y) => faults.reduce((sum, f) => sum + (x > f.x + (y - HEIGHT / 2) * 0.35 ? f.slip : 0), 0);
  const lines = Array.from({ length: LAYERS }, (_, i) => {
    const t = i / LAYERS;
    let d = '';
    let last = 0;
    for (let x = 0; x <= WIDTH; x += STEP) {
      const base = 250 + 400 * t ** 1.25 + fold(x, t);
      const shift = slip(x, base);
      d += `${x && shift === last ? 'L' : 'M'}${x} ${(base + shift).toFixed(1)}`;
      last = shift;
    }
    return svg('path', { d, class: i % 9 === 0 ? 'thick' : null });
  });
  return svg('svg', { class: 'query-welcome-art', viewBox: `0 0 ${WIDTH} ${HEIGHT}`, preserveAspectRatio: 'xMidYMid slice', 'aria-hidden': 'true' }, ...lines);
}

export function createQueryWelcome() {
  const names = () => servers.list().map(c => c.name);
  const isNew = v => !v.server;
  const error = h('div', { class: 'query-welcome-error' });
  const form = createForm({
    fields: [
      { name: 'server', label: 'Existing Server (Optional)', type: 'select', options: names(), placeholder: 'Select an item...', clearable: true },
      { name: 'name', label: 'Server Name', required: true, enabled: isNew, maxlength: 64, validate: (v, all) => (isNew(all) && names().includes(v.trim()) ? `A server named "${v.trim()}" is registered already.` : NAME.test(v.trim()) ? null : "'Server Name' may contain letters, digits, _ and -, up to 64 characters.") },
      { name: 'url', label: 'Server URL', type: 'url', required: true, enabled: isNew, value: URL_DEFAULT },
      { name: 'database', label: 'Database', type: 'static', value: 'default' },
      { name: 'token', label: 'API token', type: 'password', autocomplete: 'new-password', enabled: isNew, validate: (v, all) => (isNew(all) && !v ? "'API token' cannot be empty." : null) },
      { name: 'tls_verify', label: 'Verify certificate?', type: 'switch', value: true, enabled: isNew },
    ],
    onChange: (name, value) => { if (name === 'server') take(value); update(); },
  });
  const reset = button({ label: 'Reset', icon: 'reset', onClick: () => { form.reset(); take(null); update(); } });
  const connect = button({ label: 'Connect & Open Query Tool', icon: 'query-tool', kind: 'primary', onClick: open });
  let busy = false;

  /** Shows the settings of a registered server; its token is never known here. */
  function take(name) {
    const c = name ? servers.get(name) : null;
    form.set('name', c ? c.name : '');
    form.set('url', c ? c.url : URL_DEFAULT);
    form.set('tls_verify', c ? c.tls_verify : true);
    form.set('token', '');
    form.field('token').input.placeholder = c && c.token_set ? 'Saved' : '';
    formError(error, null);
  }

  function update() {
    const [first] = form.validate();
    setEnabled(connect, busy ? 'Connecting to the server...' : first ? first.message : true);
    setEnabled(reset, !busy && form.dirty());
  }

  /** Registers what was typed, if the server accepts it. The token is then forgotten here. */
  async function register(v) {
    const body = { name: v.name.trim(), url: v.url.trim(), token: v.token, tls_verify: v.tls_verify };
    await mustConnect(body);
    const saved = await studio.addConnection(body);
    form.set('token', '');
    await servers.reload();
    form.set('server', saved.name);
    take(saved.name);
    return saved.name;
  }

  async function open() {
    const v = form.values();
    busy = true;
    update();
    formError(error, null);
    try {
      const server = v.server || await register(v);
      const r = await servers.connect(server);
      if (r.state === 'failed') throw new Error(`Could not connect to ${server}: ${r.error.message}`);
      commands.run('query.open', { server });
    } catch (e) {
      formError(error, e.message);
    } finally {
      busy = false;
      update();
    }
  }

  form.el.addEventListener('keydown', e => { if (e.key === 'Enter' && e.target.matches('input') && connect.getAttribute('aria-disabled') !== 'true') { e.preventDefault(); open(); } });
  const off = on('connections', () => {
    const list = names();
    form.field('server').setOptions(list);
    if (form.values().server && !list.includes(form.values().server)) { form.set('server', null); take(null); }
    update();
  });
  update();

  return {
    el: h('div', { class: 'query-welcome' }, strataArt(), h('div', { class: 'query-welcome-card' },
      h('section', { class: 'query-welcome-text' }, icon('query-tool', { size: 24 }),
        h('h2', {}, 'Welcome to the Query Tool Workspace!'),
        h('p', {}, 'The Query Tool is where you write StrataQL, run it, page through the results and read query plans.'),
        h('p', {}, 'In this workspace you can keep many query tabs open, away from the Object Explorer. Choose a registered server, or enter a new one: the studio registers it, and it then appears in the Object Explorer too.')),
      h('section', { class: 'query-welcome-form', 'aria-label': 'Connect to a server' }, h('h2', {}, "Let's connect to the server"), form.el, h('span', { class: 'grow' }), error,
        h('div', { class: 'query-welcome-actions' }, reset, connect)))),
    focus: form.focusFirst,
    dispose: off,
  };
}
