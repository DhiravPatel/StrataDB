// A toolbar made of groups of bordered buttons.
//
//   const bar = createToolbar({ label: 'Query Tool', groups: [
//     ['query.open', 'query.save'],                        command ids (js/shell/commands.js)
//     [{ command: 'query.execute', split: { label, menu } }],   a command with more
//     [{ icon: 'filter', label: 'Sort/Filter', onClick }], button specs
//     [selectElement],                                     any element
//   ] });
//   el.append(bar.el);  bar.update();    // re-reads what is enabled
//
// A button spec is { icon, label, shortcut, onClick, enabled, menu, pressed }.
// menu: items (or a function); the button gets a caret and opens the menu.
// split: { label, menu } adds a separate caret button after the main one.
// enabled and pressed may be functions; update() calls them again. Bars made
// of commands also update on the "commands" event, when connected.
// Keyboard: Tab enters the bar, left and right arrows move inside it.

import { h } from '../dom.js';
import { iconButton, buttonGroup, setEnabled, setPressed } from './button.js';
import { openMenu } from './menu.js';
import { commands } from '../shell/commands.js';
import { on } from '../shell/events.js';

const value = v => (typeof v === 'function' ? v() : v);

function specButton(spec, updates, small) {
  const btn = iconButton({
    icon: spec.icon, label: spec.label, shortcut: spec.shortcut, size: small ? 'small' : undefined, cls: spec.cls,
    caret: Boolean(spec.menu), pressed: spec.pressed === undefined ? undefined : value(spec.pressed),
    onClick: spec.menu ? () => openMenu(spec.menu, { anchor: btn }) : spec.onClick,
  });
  updates.push(() => {
    setEnabled(btn, spec.enabled === undefined ? true : value(spec.enabled));
    if (spec.pressed !== undefined) setPressed(btn, value(spec.pressed));
  });
  if (!spec.split) return [btn];
  const caret = iconButton({ label: spec.split.label, size: small ? 'small' : undefined, caret: true, cls: 'caret-only', onClick: () => openMenu(spec.split.menu, { anchor: caret }) });
  if (spec.split.enabled !== undefined) updates.push(() => setEnabled(caret, value(spec.split.enabled)));
  return [btn, caret];
}

/** The button spec of a command, read from the registry. */
function commandSpec(id, args) {
  return {
    icon: commands.get(id).icon, label: commands.label(id), shortcut: commands.shortcut(id),
    enabled: () => commands.enabled(id, args), onClick: () => commands.run(id, args),
  };
}

export function createToolbar({ groups, label, small = false, args }) {
  const updates = [];
  const el = h('div', { class: ['toolbar', small ? 'small' : ''], role: 'toolbar', 'aria-label': label });
  for (const group of groups) {
    const parts = group.filter(Boolean).flatMap(x => {
      if (x instanceof Node) return [x];
      const id = typeof x === 'string' ? x : x.command;
      return specButton(id ? { ...commandSpec(id, args), ...(id === x ? {} : x) } : x, updates, small);
    });
    if (!parts.length) continue;
    el.append(parts.every(p => p.classList.contains('icon-btn')) ? buttonGroup(parts) : h('div', { class: 'toolbar-item' }, parts));
  }
  const update = () => { for (const f of updates) f(); };
  el.addEventListener('keydown', e => {
    if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
    const all = [...el.querySelectorAll('.icon-btn')];
    const i = all.indexOf(document.activeElement);
    const next = all[i + (e.key === 'ArrowRight' ? 1 : -1)];
    if (i >= 0 && next) { e.preventDefault(); next.focus(); }
  });
  const off = on('commands', () => { if (el.isConnected) update(); });
  update();
  return { el, update, dispose: off };
}
