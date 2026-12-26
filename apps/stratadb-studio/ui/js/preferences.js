// The Preferences tab: what the areas declared with prefs.define(), and the
// keyboard shortcuts, by section and category. Edits apply when saved.
//
//   const view = createPreferences();  view.open('Browser', 'Keyboard shortcuts');

import { h, replace } from './dom.js';
import { icon } from './icons.js';
import { createForm, formError, searchBox } from './ui/field.js';
import { createSplit } from './ui/split.js';
import { createToolbar } from './ui/toolbar.js';
import { confirmDialog } from './ui/dialog.js';
import { emptyState } from './ui/state.js';
import { toast } from './ui/toast.js';
import { createToggles } from './ui/toggles.js';
import { emit } from './shell/events.js';
import { prefs } from './shell/prefs.js';
import { workspace } from './shell/workspace.js';
import { commands } from './shell/commands.js';
import { showHelp } from './dialogs/help.js';
import { saveShortcuts, shortcutDefs, shortcutField, shortcutProblems } from './dialogs/shortcut-editor.js';

prefs.define([{
  key: 'dialogs.layout', default: 'workspace', type: 'select', section: 'Miscellaneous', category: 'User Interface', label: 'Layout', options: [['classic', 'Classic'], ['workspace', 'Workspace']],
  help: 'Workspace shows the bar at the left edge, with a workspace of its own for the Query Tool. Classic has one workspace and no bar; Preferences are then in the File menu.',
}]);

/** Classic: one workspace. The rail is hidden by css/dialogs.css. */
export function applyLayout() {
  const layout = prefs.get('dialogs.layout');
  document.documentElement.dataset.layout = layout;
  if (layout !== 'classic') return;
  if (prefs.get('ui.queryWorkspace')) prefs.set('ui.queryWorkspace', false);
  if (workspace.current !== 'default') workspace.show('default');
}

/** Settings with a few short options read better as buttons. */
const AS_BUTTONS = /^(Keyword|Identifier|Function|Data type) case$|^Columns sized by$|^Logical operator new line$/;

const byText = (a, b) => a.localeCompare(b, undefined, { sensitivity: 'base' });

/** [[section, [[category, definitions]]]] of what contains `text`, in alphabetical order. */
function grouped(text) {
  const hit = d => [d.label, d.help, d.section, d.category].some(x => x && x.toLowerCase().includes(text));
  const sections = new Map();
  for (const d of [...prefs.definitions(), ...shortcutDefs()].filter(x => !text || hit(x))) {
    if (!sections.has(d.section)) sections.set(d.section, new Map());
    const cats = sections.get(d.section);
    if (!cats.has(d.category)) cats.set(d.category, []);
    cats.get(d.category).push(d);
  }
  return [...sections].sort((a, b) => byText(a[0], b[0]))
    .map(([section, cats]) => [section, [...cats].sort((a, b) => byText(a[0], b[0])).map(([c, defs]) => [c, defs.sort((a, b) => byText(a.label, b.label))])]);
}

const savedValue = def => (def.type === 'shortcut' ? commands.shortcut(def.id) || '' : prefs.get(def.key));

function fieldOf(def, value) {
  if (def.type === 'shortcut') return shortcutField(def, value);
  const f = { ...def, name: def.key, value, required: def.type === 'number' };
  if (def.key === 'ui.queryWorkspace') f.enabled = v => v['dialogs.layout'] !== 'classic';
  if (def.type !== 'select' || !AS_BUTTONS.test(def.label)) return f;
  return { ...f, type: 'custom', control: createToggles({ options: def.options, value, label: def.label }) };
}

/** The tree of categories: onOpen(section, category, definitions). */
function createCategories(onOpen) {
  const el = h('div', { class: 'prefs-tree', role: 'tree', 'aria-label': 'Preference categories' });
  const closed = new Set();
  let groups = [];
  let current = '';
  const idOf = (section, category) => `${section}/${category}`;

  const row = (attrs, ...content) => h('div', { role: 'treeitem', tabindex: -1, ...attrs }, content);
  function draw() {
    replace(el, groups.map(([section, cats]) => [
      row({ class: 'prefs-section', 'aria-level': 1, 'aria-expanded': String(!closed.has(section)), 'data-id': section, onclick: () => toggle(section) }, icon(closed.has(section) ? 'caret-right' : 'caret-down', { size: 24 }), section),
      closed.has(section) ? null : cats.map(([category, defs]) => row({
        class: 'prefs-category', 'aria-level': 2, 'aria-selected': String(current === idOf(section, category)), 'data-id': idOf(section, category), onclick: () => pick(section, category, defs),
      }, category)),
    ]));
    const stop = el.querySelector('[aria-selected="true"]') || el.firstChild;
    if (stop) stop.tabIndex = 0;
  }
  function keepFocus(work) {
    const id = el.contains(document.activeElement) ? document.activeElement.dataset.id : null;
    work();
    const again = id && [...el.children].find(x => x.dataset.id === id);
    if (again) again.focus();
  }
  function toggle(section) {
    keepFocus(() => { if (!closed.delete(section)) closed.add(section); draw(); });
  }
  function pick(section, category, defs) {
    current = idOf(section, category);
    keepFocus(draw);
    onOpen(section, category, defs);
  }
  el.addEventListener('keydown', e => {
    const rows = [...el.children];
    const i = rows.indexOf(document.activeElement);
    if (i < 0) return;
    const at = rows[i];
    const open = at.getAttribute('aria-expanded');
    const parent = rows.slice(0, i).reverse().find(r => r.classList.contains('prefs-section'));
    const go = { ArrowDown: rows[i + 1], ArrowUp: rows[i - 1], Home: rows[0], End: rows[rows.length - 1], ArrowLeft: open === null ? parent : null, ArrowRight: open === 'true' ? rows[i + 1] : null }[e.key];
    if (go) go.focus();
    else if (e.key === 'Enter' || e.key === ' ' || (e.key === 'ArrowLeft' && open === 'true') || (e.key === 'ArrowRight' && open === 'false')) at.click();
    else return;
    e.preventDefault();
  });
  return {
    el,
    /** Shows these groups, and opens the current category or the first one. */
    setGroups(next) {
      groups = next;
      const all = groups.flatMap(([s, cats]) => cats.map(([c, defs]) => [s, c, defs]));
      const same = all.find(([s, c]) => idOf(s, c) === current) || all[0];
      if (same) pick(...same); else { draw(); onOpen(null); }
    },
    select(section, category) { closed.delete(section); current = idOf(section, category); },
  };
}

export function createPreferences() {
  const edits = new Map();    // key → value, not saved yet
  const problems = new Map(); // key → message
  const page = h('div', { class: 'prefs-page' });
  const error = h('div', { class: 'prefs-error' });
  const valueOf = def => (edits.has(def.key) ? edits.get(def.key) : savedValue(def));

  const bar = createToolbar({ label: 'Preferences', groups: [
    [{ icon: 'save', label: 'Save', onClick: save, enabled: () => (problems.size ? 'Correct the setting in error first.' : edits.size > 0 || 'There are no changes to save.') }],
    [{ icon: 'reset', label: 'Reset all preferences', onClick: resetAll }, { icon: 'help', label: 'Help', onClick: () => showHelp('preferences') }],
  ] });
  const categories = createCategories((section, category, defs) => (section ? showPage(defs) : replace(page, emptyState('No preferences found.'))));
  const search = searchBox({ placeholder: 'Search', label: 'Search preferences', onInput: draw });

  function draw() {
    categories.setGroups(grouped(search.input.value.trim().toLowerCase()));
  }

  function showPage(defs) {
    const form = createForm({ fields: defs.map(d => fieldOf(d, valueOf(d))), onChange: (key, value) => {
      if (value === savedValue(defs.find(d => d.key === key))) edits.delete(key); else edits.set(key, value);
      check(form, defs);
    } });
    replace(page, form.el);
    page.scrollTop = 0;
    check(form, defs);
  }

  /** Settings of this page are checked by the form; shortcuts all together. */
  function check(form, defs) {
    for (const d of defs) problems.delete(d.key);
    for (const { name, message } of form.validate()) problems.set(name, message);
    for (const key of [...problems.keys()]) if (key.startsWith('keys:')) problems.delete(key);
    for (const [key, message] of shortcutProblems(id => valueOf({ key: `keys:${id}`, id, type: 'shortcut' }))) problems.set(key, message);
    for (const d of defs.filter(x => x.type === 'shortcut')) {
      const { el, input } = form.field(d.key);
      el.closest('.form-row').classList.toggle('invalid', problems.has(d.key));
      input.setAttribute('aria-invalid', String(problems.has(d.key)));
    }
    formError(error, [...problems.values()][0]);
    workspace.update('preferences', { dirty: edits.size > 0 });
    bar.update();
  }

  function save() {
    const keys = [...edits].filter(([key]) => key.startsWith('keys:'));
    try {
      if (keys.length) saveShortcuts(new Map(keys.map(([key, v]) => [key.slice('keys:'.length), v])));
      for (const [key, value] of edits) if (!key.startsWith('keys:')) prefs.set(key, value);
      edits.clear();
      toast('Preferences saved.', 'ok');
    } catch (e) {
      toast(`Preferences were not saved: ${e.message}`, 'bad');
    }
    draw();
  }

  async function resetAll() {
    const ok = await confirmDialog({ title: 'Reset all preferences', confirmText: 'Reset', cancelText: 'Cancel', message: 'All preferences and keyboard shortcuts will be reset to their default values.\n\nDo you want to proceed?' });
    if (!ok) return;
    edits.clear();
    problems.clear();
    prefs.reset();
    emit('commands');
    draw();
  }

  draw();
  return {
    el: h('div', { class: 'prefs' }, h('div', { class: 'prefs-bar' }, bar.el, h('span', { class: 'grow' }), search.el),
      h('div', { class: 'prefs-body' }, createSplit({ first: categories.el, second: h('div', { class: 'prefs-side' }, page, error), size: 276, min: 160, key: 'preferences', label: 'Resize the categories' }).el)),
    open(section, category) { search.input.value = ''; categories.select(section, category); draw(); },
    shown() { if (!edits.size) draw(); }, // a setting may have changed elsewhere
    canClose: async () => !edits.size || confirmDialog({ title: 'Warning', message: 'Changes will be lost. Are you sure you want to close the tab?' }),
    dispose: bar.dispose,
  };
}
