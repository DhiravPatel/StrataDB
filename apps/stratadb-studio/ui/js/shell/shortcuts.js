// Runs the command of a keyboard shortcut (js/shell/commands.js). Off while
// a modal dialog is open; a component that handled the key itself calls
// preventDefault, and is left alone.

import { topModal } from '../ui/layers.js';
import { closeMenus } from '../ui/menu.js';
import { commands } from './commands.js';
import { focusScope } from './context.js';

export function initShortcuts() {
  document.addEventListener('keydown', e => {
    if (e.defaultPrevented || e.repeat || topModal()) return;
    const c = commands.forKey(e, focusScope());
    if (!c) return;
    e.preventDefault();
    closeMenus();
    commands.run(c.id);
  });
}
