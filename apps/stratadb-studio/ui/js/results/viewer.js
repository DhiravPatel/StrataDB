// The popup that shows one value in full, over its cell. Text appears in a
// box, maps and lists (also inside text) as indented JSON.
//
//   const close = openViewer({ column, value, rect, onClosed });
//
// Escape, a click outside and Close end it; onClosed gets the focus back.

import { h, replace } from '../dom.js';
import { Exact, parse, stringify } from '../json.js';
import { button } from '../ui/button.js';
import { floatHost, placeNear } from '../ui/layers.js';
import { copyText } from '../ui/toast.js';
import { createToolbar } from '../ui/toolbar.js';
import { fmt, plural } from '../util.js';
import { valueText } from './cells.js';

const COPIED_MS = 2000;
const MAX_COLOURED = 200000; // characters; longer JSON is shown without colours
const TOKENS = /("(?:[^"\\]|\\.)*")(\s*:)?|\b(true|false|null)\b|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g;

/** JSON text as nodes: names, strings, numbers and keywords have colours. */
function coloured(text) {
  if (text.length > MAX_COLOURED) return text;
  const out = [];
  let at = 0;
  for (const m of text.matchAll(TOKENS)) {
    out.push(text.slice(at, m.index));
    const [all, string, colon, word] = m;
    const cls = string ? (colon ? 'tok-fn' : 'tok-str') : word ? 'tok-kw' : 'tok-num';
    out.push(h('span', { class: cls }, string || all), colon || '');
    at = m.index + all.length;
  }
  return [...out, text.slice(at)];
}

/** The map or list a value is, or that its text holds; null for others. */
function structure(value) {
  if (value instanceof Exact) return null;
  if (typeof value === 'object') return value;
  if (typeof value !== 'string' || !/^\s*[[{]/.test(value)) return null;
  try {
    const v = parse(value);
    return typeof v === 'object' ? v : null;
  } catch {
    return null;
  }
}

function jsonBody(column, value, original) {
  const pre = h('pre', { class: 'viewer-text', tabindex: 0, role: 'group', 'aria-label': `Value of ${column}` });
  const show = text => { replace(pre, coloured(text)); };
  const bar = createToolbar({ label: 'JSON', groups: [[
    { icon: 'format', label: 'Format JSON data, with proper indentation', onClick: () => show(stringify(value, 2)) },
    { icon: 'compact', label: 'Compact JSON data, remove all whitespace', onClick: () => show(stringify(value)) },
  ]] });
  show(stringify(value, 2));
  const entries = Array.isArray(value) ? plural(value.length, 'item') : plural(Object.keys(value).length, 'field');
  bar.el.append(h('span', { class: 'viewer-size' }, `${entries}, ${fmt.bytes(new Blob([original]).size)}`));
  return { el: h('div', { class: 'viewer-json' }, bar.el, pre), focus: pre, dispose: bar.dispose };
}

function textBody(column, value) {
  const area = h('textarea', { class: 'viewer-text', readonly: true, spellcheck: 'false', 'aria-label': `Value of ${column}`, value: valueText(value) });
  return { el: area, focus: area, dispose() {} };
}

const NOTHING = { missing: 'This event has no value here (missing).', null: 'The value is null.' };

/** Says on the button that it worked: a notification would cover the popup. */
function copyButton(text) {
  const b = button({ label: 'Copy', icon: 'copy', onClick: async () => {
    if (!(await copyText(text, null))) return;
    label.textContent = 'Copied';
    setTimeout(() => { label.textContent = 'Copy'; }, COPIED_MS);
  } });
  const label = b.querySelector('.btn-label');
  label.setAttribute('aria-live', 'polite');
  return b;
}

export function openViewer({ column, value, rect, onClosed }) {
  const none = value === undefined || value === null;
  const data = none ? null : structure(value);
  const text = valueText(value);
  const main = none ? { el: h('p', { class: 'viewer-none', tabindex: 0, role: 'group', 'aria-label': `Value of ${column}` }, NOTHING[value === null ? 'null' : 'missing']), dispose() {} }
    : data ? jsonBody(column, data, text) : textBody(column, value);
  const el = h('div', { class: ['value-viewer', data ? 'json' : ''], role: 'dialog', 'aria-label': `Value of ${column}` }, main.el,
    h('footer', { class: 'viewer-foot' },
      none ? null : copyButton(text),
      button({ label: 'Close', icon: 'close', kind: 'primary', onClick: () => close() })));

  let open = true;
  function close({ focus = true } = {}) {
    if (!open) return;
    open = false;
    document.removeEventListener('pointerdown', outside, true);
    window.removeEventListener('resize', close);
    main.dispose();
    el.remove();
    if (focus) onClosed();
  }
  const outside = e => { if (!el.contains(e.target) && !e.target.closest('.toasts, .tooltip')) close({ focus: false }); };

  el.addEventListener('keydown', e => {
    if (e.key === 'Escape') { e.preventDefault(); close(); }
    if (e.key !== 'Tab') return;
    // Tab stays inside, as Escape works only here.
    e.preventDefault();
    const stops = [...el.querySelectorAll('button, textarea, [tabindex]')];
    stops[(stops.indexOf(document.activeElement) + (e.shiftKey ? -1 : 1) + stops.length) % stops.length].focus();
  });
  document.addEventListener('pointerdown', outside, true);
  window.addEventListener('resize', close);
  floatHost(document.activeElement).append(el);
  // Over the cell, from its top left corner.
  el.style.minWidth = `${Math.min(Math.round(rect.width), 600)}px`;
  placeNear(el, { left: rect.left, right: rect.left, top: rect.top, bottom: rect.top, width: 0, height: 0 });
  (main.focus || el.querySelector('.btn')).focus();
  return close;
}
