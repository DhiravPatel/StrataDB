// The dialog of an object: Register - Server, Backup, Maintenance, …
//
//   const saved = await objectDialog({ title: 'Register - Server', icon: 'server',
//     help: () => {},                       the "?" button
//     info: 'text' or null,                 what the dialog sends; null: button off
//     tabs: [{ id: 'general', label: 'General', fields }],     js/ui/field.js; one tab
//            without a label is shown without a tab strip; or with
//            form: changed => ({ el, names, values, set, field, validate, dirty, reset }),
//            a form of its own that calls changed(name, value)
//     looks: values => ({ token: { label, placeholder, help, required } }),
//                                           how fields read while the values are these
//     onChange: (name, value, form) => {},  ready: form => {},
//                                           form: values(), set(name, value), field(name), update()
//     extra: [{ label, icon, enabled, onClick: async (values, finish) => {} }],
//                                           finish(result) closes the dialog
//     confirm: async values => bool,        asked before onSave
//     onSave: async values => result });    null when it was closed

import { h, replace } from '../dom.js';
import { button, iconButton, setEnabled } from './button.js';
import { confirmDialog, infoDialog, openDialog } from './dialog.js';
import { createForm } from './field.js';
import { createTabs } from './tabs.js';
import { prefs } from '../shell/prefs.js';

prefs.define([{
  key: 'dialogs.confirmClose', default: true, type: 'switch', section: 'Browser', category: 'Display',
  label: 'Confirm before Close/Reset in object properties dialog?', help: 'Asks before a dialog with changes is closed or reset.',
}]);

const NO_INFO = 'StrataDB has no SQL statement for this object.';
const UNCHANGED = 'Nothing was changed.';
const WORKING = 'Please wait.';

const discard = what => !prefs.get('dialogs.confirmClose')
  || confirmDialog({ title: 'Warning', message: `Changes will be lost. Are you sure you want to ${what}?` });

const rowOf = control => (control.el || control.input).closest('.form-row');

/** Applies { label, placeholder, help, required } to the row of a field. */
function dress({ input }, look) {
  const row = rowOf({ input });
  replace(row.querySelector('.form-label label'), look.label, look.required ? h('span', { class: 'visually-hidden' }, ' (required)') : null);
  const help = row.querySelector('.form-help');
  help.setAttribute('aria-live', 'polite');
  if (help.textContent !== look.help) help.textContent = look.help; // only on a change: announced once
  input.placeholder = look.placeholder;
  input.setAttribute('aria-required', String(look.required));
}

/** Marks a field that was not edited yet: the first one in error, as only that one is named below. */
function markInvalid(control) {
  const row = rowOf(control);
  if (row) {
    row.classList.add('invalid');
    row.querySelector('.form-mark').hidden = false;
  }
  if (control.input) control.input.setAttribute('aria-invalid', 'true');
}

export function objectDialog({ title, icon, tabs, help, info = null, looks, onChange, ready, extra = [], confirm, onSave, saveText = 'Save', saveIcon = 'save', requireChange = true, width = 700, height = 550, maximise = true }) {
  return new Promise(resolve => {
    let result = null;
    const changed = (name, value) => { if (onChange) onChange(name, value, form); update(); };
    const pages = tabs.map(t => ({ ...t, form: t.form ? t.form(changed) : createForm({ fields: t.fields, onChange: changed }) }));
    const pageOf = name => pages.find(p => (p.form.names || p.fields.map(f => f.name)).includes(name)).form;
    const form = {
      values: () => Object.assign({}, ...pages.map(p => p.form.values())),
      set: (name, value) => pageOf(name).set(name, value),
      field: name => pageOf(name).field(name),
      update,
    };
    const dirty = () => pages.some(p => p.form.dirty());
    const content = pages[0].label ? createTabs({ label: title, tabs: pages.map(p => ({ id: p.id, label: p.label, el: p.form.el })) }).el : pages[0].form.el;

    const save = button({ label: saveText, icon: saveIcon, kind: 'primary', onClick: submit });
    const reset = button({ label: 'Reset', icon: 'reset', onClick: async () => {
      if (!(await discard('reset'))) return;
      for (const p of pages) p.form.reset();
      update();
    } });
    const finish = r => { result = r; dlg.close({ force: true }); };
    const more = extra.map(x => button({ label: x.label, icon: x.icon, enabled: x.enabled, onClick: async e => {
      const b = e.currentTarget;
      setEnabled(b, WORKING);
      dlg.setError(null);
      try { await x.onClick(form.values(), finish); } catch (err) { dlg.setError(err.message || String(err)); }
      setEnabled(b, true);
    } }));
    const dlg = openDialog({
      title, icon, modal: false, width, height, maximise, cls: 'form-dialog dialog-object',
      body: h('form', { class: 'dialog-form', novalidate: true, onsubmit: e => e.preventDefault(), onkeydown: enter }, content),
      left: [
        iconButton({ icon: 'info', label: 'SQL help for this object type.', enabled: info ? true : NO_INFO, onClick: () => infoDialog({ title: `${title}: what it does`, message: info, width: 700 }) }),
        iconButton({ icon: 'help', label: 'Help for this dialog.', onClick: help }),
      ],
      right: [...more, button({ label: 'Close', icon: 'close', onClick: () => dlg.close() }), reset, save],
      onBeforeClose: async () => result !== null || !dirty() || discard('close the dialog'),
      onClosed: () => resolve(result),
    });

    function update() {
      const v = form.values();
      for (const [name, look] of Object.entries(looks ? looks(v) : {})) dress(form.field(name), look);
      const errors = pages.flatMap(p => p.form.validate());
      if (errors.length) markInvalid(form.field(errors[0].name));
      dlg.setError(errors.length ? errors[0].message : null);
      setEnabled(reset, dirty() || UNCHANGED);
      setEnabled(save, errors.length ? errors[0].message : dirty() || !requireChange || UNCHANGED);
    }

    /** Enter in a text field saves: the browser does that only for a form with one field. */
    function enter(e) {
      if (e.key !== 'Enter' || e.isComposing || !e.target.matches('input:not([type=checkbox])')) return;
      e.preventDefault();
      e.target.dispatchEvent(new Event('change', { bubbles: true })); // as when the field is left
      save.click();
    }

    async function submit() {
      if (confirm && !(await confirm(form.values()))) return;
      dlg.setError(null);
      const done = dlg.busy('Saving...');
      setEnabled(save, WORKING);
      try {
        const r = await onSave(form.values());
        done();
        finish(r === undefined ? form.values() : r);
      } catch (e) {
        done();
        update();
        dlg.setError(e.message || String(e));
      }
    }

    if (ready) ready(form);
    update();
  });
}
