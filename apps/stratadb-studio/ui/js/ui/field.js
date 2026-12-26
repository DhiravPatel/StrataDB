// Form controls and forms, one label column and one control column.
//
//   const f = createForm({ fields: [
//     { name: 'name', label: 'Name', required: true, help: 'Letters and digits.' },
//     { name: 'port', label: 'Port', type: 'number', value: 7070, min: 1, max: 65535 },
//     { name: 'tls', label: 'Verify TLS?', type: 'switch', value: true },
//     { name: 'mode', label: 'Mode', type: 'select', options: [['a', 'A']], value: 'a' },
//   ], onChange: (name, value) => {} });
//   el.append(f.el);
//   f.values()  f.set('port', 1)  f.validate() → [{ name, message }]  f.dirty()  f.reset()
//
// types: text, password, url, search, number, textarea, select, switch,
// checkbox, static (read-only text) and custom: control is { el, get(), set(v),
// input?, setEnabled?(on) }, and calls its onChange() after a change by the user.
// A field may have validate(value, values) → message, visible(values) and
// enabled(values). Single controls: textInput, switchControl, checkbox,
// searchBox, formRow.

import { h, replace, uid } from '../dom.js';
import { icon } from '../icons.js';
import { iconButton } from './button.js';
import { createSelect } from './select.js';

export function textInput({ type = 'text', value = '', label, readonly = false, onInput, cls, ...attrs }) {
  const el = h(type === 'textarea' ? 'textarea' : 'input', {
    class: ['input', cls], type: type === 'textarea' ? null : type, value: value ?? '', 'aria-label': label,
    readonly, autocomplete: 'off', spellcheck: 'false', ...attrs,
  });
  if (onInput) el.addEventListener('input', () => onInput(el.value));
  return el;
}

/** An on/off switch: a checkbox with role "switch". */
export function switchControl({ checked = false, label, id, onChange }) {
  const input = h('input', { type: 'checkbox', role: 'switch', id, checked, 'aria-label': label });
  if (onChange) input.addEventListener('change', () => onChange(input.checked));
  return { el: h('span', { class: 'switch' }, input, h('span', { class: 'switch-track' }), h('span', { class: 'switch-thumb' })), input };
}

export function checkbox({ checked = false, label, onChange, hideLabel = false }) {
  const input = h('input', { type: 'checkbox', checked, 'aria-label': hideLabel ? label : null });
  if (onChange) input.addEventListener('change', () => onChange(input.checked));
  return { el: h('label', { class: 'checkbox' }, input, hideLabel ? null : h('span', {}, label)), input };
}

/** A filter box with a magnifier. */
export function searchBox({ placeholder = 'Search', label = placeholder, onInput, value }) {
  const input = textInput({ type: 'search', placeholder, label, onInput, value });
  return { el: h('div', { class: 'search-box' }, icon('search', { size: 22 }), input), input };
}

/** A label, a control and a help text below it. */
export function formRow({ label, control, id, help, required = false }) {
  const mark = h('span', { class: 'form-mark', hidden: true }, icon('error', { size: 20 }));
  const helpId = help ? uid('help') : null;
  const el = h('div', { class: 'form-row' },
    h('div', { class: 'form-label' }, h('label', { for: id }, label, required ? h('span', { class: 'visually-hidden' }, ' (required)') : null), mark),
    h('div', { class: 'form-control' }, control, help ? h('div', { class: 'form-help', id: helpId }, help) : null));
  return { el, mark, helpId };
}

/** Builds the control of a field: { el, input, get(), set(v), setEnabled(on) }. */
function control(f, id, changed) {
  if (f.type === 'custom') {
    f.control.onChange = changed;
    return { input: null, setEnabled() {}, ...f.control };
  }
  if (f.type === 'select') {
    const s = createSelect({ id, label: f.label, options: f.options || [], value: f.value ?? null, placeholder: f.placeholder, searchable: f.searchable, clearable: f.clearable, onChange: changed });
    return { el: s.el, input: s.input, get: () => s.value, set: v => { s.value = v; }, setEnabled: s.setEnabled, setOptions: s.setOptions };
  }
  if (f.type === 'switch' || f.type === 'checkbox') {
    const c = f.type === 'switch' ? switchControl({ checked: f.value, id, onChange: changed }) : checkbox({ checked: f.value, label: f.label, hideLabel: true, onChange: changed });
    c.input.id = id;
    return { el: c.el, input: c.input, get: () => c.input.checked, set: v => { c.input.checked = Boolean(v); }, setEnabled: on => { c.input.disabled = !on; } };
  }
  const number = f.type === 'number';
  const input = textInput({
    type: f.type === 'static' ? 'text' : f.type || 'text', value: f.value, readonly: f.type === 'static' || f.readonly, onInput: () => changed(),
    id, name: f.name, placeholder: f.placeholder, min: f.min, max: f.max, step: f.step, rows: f.rows, autocomplete: f.autocomplete || 'off', maxlength: f.maxlength,
  });
  input.removeAttribute('aria-label');
  return {
    el: input, input,
    get: () => (number ? (input.value === '' ? null : Number(input.value)) : input.value),
    set: v => { input.value = v ?? ''; },
    setEnabled: on => { input.disabled = !on; },
  };
}

function problem(f, value, values) {
  if (f.required && (value === null || value === undefined || value === '')) return `'${f.label}' cannot be empty.`;
  if (f.type === 'number' && value !== null) {
    if (!isFinite(value)) return `'${f.label}' must be a number.`;
    if (f.min !== undefined && value < f.min) return `'${f.label}' must be greater than or equal to ${f.min}.`;
    if (f.max !== undefined && value > f.max) return `'${f.label}' must be less than or equal to ${f.max}.`;
  }
  return f.validate ? f.validate(value, values) || null : null;
}

export function createForm({ fields, onChange }) {
  const items = new Map();
  const el = h('div', { class: 'form' });
  const values = () => Object.fromEntries([...items].map(([k, x]) => [k, x.c.get()]));

  // Rows and controls whose visibility or state depends on other fields.
  const refresh = () => {
    const v = values();
    for (const { f, c, row } of items.values()) {
      if (f.visible) row.el.hidden = !f.visible(v);
      if (f.enabled !== undefined) c.setEnabled(typeof f.enabled === 'function' ? f.enabled(v) : f.enabled);
    }
  };

  for (const f of fields) {
    const id = uid('f');
    const item = { f, touched: false };
    const c = control(f, id, () => {
      item.touched = true;
      refresh();
      validate();
      if (onChange) onChange(f.name, c.get());
    });
    const row = formRow({ label: f.label, control: c.el, id, help: f.help, required: f.required });
    if (c.input && row.helpId) c.input.setAttribute('aria-describedby', row.helpId);
    if (c.input && f.required) c.input.setAttribute('aria-required', 'true');
    Object.assign(item, { c, row, initial: c.get() });
    items.set(f.name, item);
    el.append(row.el);
  }

  /** Marks the fields in error and returns them. all: also the untouched ones. */
  function validate({ all = false } = {}) {
    const v = values();
    const out = [];
    for (const [name, x] of items) {
      const message = x.row.el.hidden ? null : problem(x.f, v[name], v);
      if (message) out.push({ name, message });
      const show = Boolean(message) && (all || x.touched);
      x.row.el.classList.toggle('invalid', show);
      x.row.mark.hidden = !show;
      if (x.c.input) x.c.input.setAttribute('aria-invalid', String(show));
    }
    return out;
  }

  refresh();
  return {
    el, values, validate,
    set(name, v) { items.get(name).c.set(v); refresh(); validate(); },
    field: name => items.get(name).c,
    dirty: () => [...items.values()].some(x => x.f.type !== 'static' && x.c.get() !== x.initial),
    reset() { for (const x of items.values()) { x.c.set(x.initial); x.touched = false; } refresh(); validate(); },
    focusFirst() { const x = [...items.values()].find(i => i.c.input && !i.c.input.disabled); if (x) x.c.input.focus(); },
  };
}

/** Shows an error bar with a close button in `host`, or removes it (no text). */
export function formError(host, text) {
  if (!text) { replace(host); return; }
  const close = iconButton({ icon: 'close', label: 'Close', size: 'small', ghost: true, onClick: () => replace(host) });
  replace(host, h('div', { class: 'form-error', role: 'alert' }, icon('error', { size: 20 }), h('span', {}, text), close));
}
