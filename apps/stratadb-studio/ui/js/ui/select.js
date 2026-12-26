// Select boxes.
//
//   const s = createSelect({ options: [['light', 'Light'], ['dark', 'Dark']], value: 'dark',
//                            label: 'Theme', onChange: v => {}, searchable: true, clearable: true });
//   s.el  s.value  s.value = 'light'  s.setOptions([...])  s.setEnabled(false)
//
// The form select of a desktop admin tool: 31px high, a separator before the
// arrow, a list with a filter box. An option is a value, [value, label], or
// { value, label, icon, note, disabled }.
//
//   nativeSelect({ options, value, label, onChange })  → <select>, for toolbars

import { h, replace, uid } from '../dom.js';
import { icon } from '../icons.js';
import { floatHost, placeNear } from './layers.js';

function norm(o) {
  if (Array.isArray(o)) return { value: o[0], label: o[1] ?? String(o[0]) };
  return typeof o === 'object' && o !== null ? o : { value: o, label: String(o) };
}

export function nativeSelect({ options, value, label, onChange, cls }) {
  const el = h('select', { class: ['native-select', cls], 'aria-label': label, 'data-tip': label }, options.map(norm).map(o => h('option', { value: o.value }, o.label)));
  if (value !== undefined) el.value = String(value);
  if (onChange) el.addEventListener('change', () => onChange(el.value));
  return el;
}

export function createSelect({ options, value = null, label, id = uid('sel'), placeholder = 'Select an item...', onChange, searchable = false, clearable = false, enabled = true }) {
  let list = options.map(norm);
  let current = value;
  let popup = null;
  const text = h('span', { class: 'select-text' });
  const clearBtn = clearable ? h('button', { class: 'select-clear', type: 'button', tabindex: -1, 'aria-label': `Clear ${label || ''}`.trim() }, icon('close', { size: 16 })) : null;
  const box = h('button', { class: 'select-box', type: 'button', id, role: 'combobox', 'aria-haspopup': 'listbox', 'aria-expanded': 'false', 'aria-label': label }, text, h('span', { class: 'select-sep' }), icon('caret-down', { size: 18 }));
  const el = h('div', { class: 'select' }, box, clearBtn);

  const paint = () => {
    const o = list.find(x => x.value === current);
    replace(text, o ? [o.icon ? icon(o.icon, { size: 18 }) : null, o.label] : placeholder);
    text.classList.toggle('placeholder', !o);
    if (clearBtn) clearBtn.hidden = !o || box.disabled;
  };
  const choose = v => {
    close();
    box.focus();
    if (v === current) return;
    current = v;
    paint();
    if (onChange) onChange(v);
  };

  function close() {
    if (!popup) return;
    popup.remove();
    popup = null;
    box.setAttribute('aria-expanded', 'false');
    document.removeEventListener('pointerdown', outside, true);
  }
  function outside(e) { if (popup && !popup.contains(e.target) && !el.contains(e.target)) close(); }

  function open() {
    if (popup || box.disabled) return;
    const ul = h('ul', { class: 'select-list', role: 'listbox', id: `${id}-list`, 'aria-label': label });
    const filter = searchable ? h('input', { class: 'input', type: 'text', placeholder: 'Search', 'aria-label': `Search ${label || 'options'}`, 'aria-controls': `${id}-list`, spellcheck: 'false' }) : null;
    let at = -1;
    let shown = [];
    const mark = i => {
      at = i;
      [...ul.children].forEach((li, k) => li.classList.toggle('active', k === i));
      const li = ul.children[i];
      if (li && li.id) { li.scrollIntoView({ block: 'nearest' }); (filter || ul).setAttribute('aria-activedescendant', li.id); }
    };
    const optionRow = (o, i) => {
      const li = h('li', { class: 'select-option', role: 'option', id: `${id}-o${i}`, 'aria-selected': String(o.value === current), 'aria-disabled': o.disabled ? 'true' : null },
        o.icon ? icon(o.icon, { size: 18 }) : null, h('span', {}, o.label), o.note ? h('span', { class: 'muted small' }, o.note) : null);
      li.addEventListener('pointermove', () => { if (at !== i) mark(i); });
      li.addEventListener('click', () => { if (!o.disabled) choose(o.value); });
      return li;
    };
    const fill = () => {
      const q = filter ? filter.value.trim().toLowerCase() : '';
      shown = list.filter(o => !q || o.label.toLowerCase().includes(q));
      replace(ul, shown.length ? shown.map(optionRow) : h('li', { class: 'select-none' }, 'No options'));
      mark(Math.max(0, shown.findIndex(o => o.value === current)));
    };
    popup = h('div', { class: 'select-popup' }, filter, ul);
    popup.addEventListener('keydown', e => {
      const last = shown.length - 1;
      if (e.key === 'ArrowDown') mark(Math.min(last, at + 1));
      else if (e.key === 'ArrowUp') mark(Math.max(0, at - 1));
      else if (e.key === 'Home' && !filter) mark(0);
      else if (e.key === 'End' && !filter) mark(last);
      else if (e.key === 'Enter' || (e.key === ' ' && !filter)) { if (shown[at] && !shown[at].disabled) choose(shown[at].value); }
      else if (e.key === 'Escape') { close(); box.focus(); }
      else if (e.key === 'Tab') { close(); box.focus(); return; }
      else return;
      e.preventDefault();
      e.stopPropagation();
    });
    floatHost(el).append(popup);
    popup.style.minWidth = `${el.offsetWidth}px`;
    placeNear(popup, el.getBoundingClientRect(), { gap: 2 });
    box.setAttribute('aria-expanded', 'true');
    document.addEventListener('pointerdown', outside, true);
    if (filter) filter.addEventListener('input', fill); else ul.tabIndex = -1;
    fill();
    (filter || ul).focus();
  }

  box.addEventListener('click', () => (popup ? close() : open()));
  box.addEventListener('keydown', e => { if (e.key === 'ArrowDown' || e.key === 'ArrowUp') { e.preventDefault(); open(); } });
  if (clearBtn) clearBtn.addEventListener('click', () => choose(null));
  const setEnabled = on => { box.disabled = !on; paint(); };
  setEnabled(enabled);
  return {
    el, input: box, setEnabled, close,
    get value() { return current; },
    set value(v) { current = v; paint(); },
    setOptions(o) { list = o.map(norm); paint(); },
  };
}
