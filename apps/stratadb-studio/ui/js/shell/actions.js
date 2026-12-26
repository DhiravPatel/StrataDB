// Commands of the shell itself: layout, tabs, session.

import { studio } from '../api.js';
import { confirmDialog } from '../ui/dialog.js';
import { commands } from './commands.js';
import { workspace } from './workspace.js';

async function logout() {
  try { await studio.logout(); } catch { /* the session may already be gone */ }
  window.location.reload();
}

async function resetLayout() {
  const ok = await confirmDialog({
    title: 'Reset Layout',
    message: 'Are you sure you want to reset the current layout? The panels go back to their default places; open tabs stay open.',
  });
  if (ok) workspace.resetLayout();
}

export function registerShellCommands(session) {
  const hasTab = ctx => Boolean(ctx.tab) || 'No tab is open.';
  commands.register(
    { id: 'layout.reset', label: 'Reset Layout', icon: 'reset', menu: { in: 'file', group: 10, order: 20 }, run: resetLayout },
    { id: 'session.logout', label: 'Logout', icon: 'logout', menu: { in: 'file', group: 20 }, visible: () => session.auth_required, run: logout },
    { id: 'tab.previous', label: 'Tabbed panel backward', shortcut: 'Alt+Shift+[', run: () => workspace.cycle(-1) },
    { id: 'tab.next', label: 'Tabbed panel forward', shortcut: 'Alt+Shift+]', run: () => workspace.cycle(1) },
    { id: 'tab.close', label: 'Close tab panel', shortcut: 'Ctrl+Shift+W', enabled: hasTab, run: ctx => workspace.close(ctx.tab.id) },
  );
}
