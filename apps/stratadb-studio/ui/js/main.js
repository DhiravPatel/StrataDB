// Starts StrataStudio: session, then the areas, then the shell around them.
//
// Every area registers its commands, preferences and panels in register();
// the shell (js/shell) builds menus, toolbars and docks from those. Nothing
// in here knows what an area does.

import { h, replace } from './dom.js';
import { studio } from './api.js';
import { initTooltips } from './ui/tooltip.js';
import { notice } from './ui/state.js';
import { toast } from './ui/toast.js';
import { commands } from './shell/commands.js';
import { buildContext } from './shell/context.js';
import { createAppbar } from './shell/appbar.js';
import { createBreadcrumbs } from './shell/breadcrumbs.js';
import { createLogin } from './shell/login.js';
import { initShortcuts } from './shell/shortcuts.js';
import { initTheme } from './shell/theme.js';
import { registerShellCommands } from './shell/actions.js';
import { servers } from './shell/servers.js';
import { workspace } from './shell/workspace.js';
import * as explorer from './explorer/index.js';
import * as dashboard from './dashboard/index.js';
import * as query from './query/index.js';
import * as results from './results/index.js';
import * as explain from './explain/index.js';
import * as dialogs from './dialogs/index.js';
import * as panels from './panels/index.js';

const AREAS = [explorer, dashboard, query, results, explain, dialogs, panels];

const root = document.getElementById('app');
const boot = document.getElementById('boot');

async function start(session) {
  commands.setContext(buildContext);
  registerShellCommands(session);
  for (const area of AREAS) area.register(session);
  const body = h('div', { class: 'app-body' });
  workspace.mount(body);
  root.append(createAppbar(session), body, createBreadcrumbs());
  initShortcuts();
  try {
    await servers.reload();
  } catch (e) {
    toast(`Could not load the servers: ${e.message}`, 'bad');
  }
  for (const area of AREAS) if (area.started) area.started();
}

async function main() {
  initTheme();
  initTooltips();
  let session = null;
  /** After a session expired: the tabs with their text are still there. */
  const login = createLogin({ signedIn: async () => {
    const now = await studio.session().catch(() => null);
    if (root.hidden || !now || now.version !== session.version) { window.location.reload(); return; }
    workspace.resume();
    servers.reload();
  } });
  document.body.append(login.el);
  const showLogin = () => {
    if (login.shown) return;
    workspace.suspend();
    login.show();
  };
  window.addEventListener('studio:unauthenticated', showLogin);
  try {
    session = await studio.session();
  } catch (e) {
    replace(boot, notice(`Cannot reach the studio backend: ${e.message}`, 'bad'));
    return;
  }
  boot.hidden = true;
  if (session.auth_required && !session.authenticated) { showLogin(); return; }
  root.hidden = false;
  await start(session);
}

main();
