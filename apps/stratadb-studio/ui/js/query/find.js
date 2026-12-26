// Find, replace and go to line: small boxes at the top right of the editor.
//
//   const find = createFind(editor);
//   find.open()   find.open({ replacing: true })   find.goTo()   find.close()

import { h } from '../dom.js';
import { iconButton, button, setPressed } from '../ui/button.js';
import { textInput } from '../ui/field.js';

const MAX_MATCHES = 5000;

const escapeRegExp = s => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

export function createFind(editor) {
  let box = null;        // the open box: 'find' or 'goto' content
  let found = [];        // [{ from, to }]
  let at = -1;           // the current one
  const options = { matchCase: false, regexp: false };

  const query = textInput({ label: 'Find', onInput: () => search() });
  const other = textInput({ label: 'Replace with', placeholder: 'Replace' });
  const count = h('span', { class: 'find-count', role: 'status' });
  const toggle = (key, text, label) => {
    const b = h('button', { class: 'find-toggle', type: 'button', 'aria-label': label, 'aria-pressed': 'false', 'data-tip': label, onclick: () => { options[key] = !options[key]; setPressed(b, options[key]); search(); query.focus(); } }, text);
    return b;
  };
  const queryRow = h('div', { class: 'find-row' }, query, h('span', { class: 'find-toggles' }, toggle('matchCase', 'Aa', 'Match case'), toggle('regexp', '.*', 'Use regular expression')));
  const small = (icon, label, onClick) => iconButton({ icon, label, size: 'small', ghost: true, onClick });
  const step = [small('sort-asc', 'Previous match', () => go(-1)), small('sort-desc', 'Next match', () => go(1))];
  const replaceButtons = [button({ label: 'Replace', cls: 'find-replace', onClick: () => replaceOne() }), button({ label: 'Replace all', cls: 'find-replace', onClick: () => replaceAll() })];
  const closeButton = () => small('close', 'Close', close);

  function pattern() {
    if (!query.value) return null;
    try {
      return new RegExp(options.regexp ? query.value : escapeRegExp(query.value), options.matchCase ? 'gm' : 'gim');
    } catch {
      return undefined;  // not a valid expression yet
    }
  }

  function matchesIn(text, re) {
    const out = [];
    for (let m = re.exec(text); m && out.length < MAX_MATCHES; m = re.exec(text)) {
      if (!m[0]) { re.lastIndex += 1; if (re.lastIndex > text.length) break; continue; }
      out.push({ from: m.index, to: m.index + m[0].length });
    }
    return out;
  }

  /** Finds everything again; the current match is the first at or after `from`. */
  function search({ from = editor.selection.from, show = true } = {}) {
    const re = pattern();
    query.setAttribute('aria-invalid', String(re === undefined));
    found = re ? matchesIn(editor.value, re) : [];
    at = found.findIndex(m => m.from >= from);
    if (at < 0 && found.length) at = 0;
    paint(show);
  }

  function paint(show) {
    editor.setMarks('find', found.map((m, i) => ({ ...m, cls: i === at ? 'mark-found current' : 'mark-found' })));
    count.textContent = !query.value ? '' : found.length ? `${at + 1} of ${found.length}${found.length === MAX_MATCHES ? '+' : ''}` : 'No results';
    if (show && found[at]) editor.select(found[at].from, found[at].to);
  }

  function go(d) {
    if (!found.length) return;
    at = (at + d + found.length) % found.length;
    paint(true);
  }

  /** With an expression, $1 stands for its first group. */
  function replacement(m) {
    const text = editor.slice(m.from, m.to);
    return options.regexp ? text.replace(new RegExp(query.value, options.matchCase ? 'm' : 'im'), other.value) : other.value;
  }

  function replaceOne() {
    const m = found[at];
    if (!m) return;
    const text = replacement(m);
    editor.replaceRange(m.from, m.to, text);
    search({ from: m.from + text.length });
  }

  function replaceAll() {
    const re = pattern();
    if (!re || !found.length) return;
    const text = editor.value;
    const n = matchesIn(text, re).length;
    const next = options.regexp ? text.replace(re, other.value) : text.replace(re, () => other.value);
    editor.replaceRange(0, text.length, next, { select: { from: 0, to: 0 } });
    search({ show: false });
    count.textContent = `${n} replaced`;
  }

  function show(label, ...children) {
    if (box) box.remove();
    box = h('div', { class: 'find-box', role: 'search', 'aria-label': label }, children);
    box.addEventListener('keydown', e => {
      if (e.key === 'Escape') close();
      else if (e.key === 'Enter' && e.target === query) go(e.shiftKey ? -1 : 1);
      else if (e.key === 'Enter' && e.target === other) replaceOne();
      else return;
      e.preventDefault();
      e.stopPropagation();
    });
    editor.el.append(box);
  }

  function close() {
    if (!box) return;
    box.remove();
    box = null;
    editor.setMarks('find', []);
    editor.focus();
  }

  editor.onChange(() => { if (box && box.contains(query)) search({ show: false }); });

  return {
    close,
    open({ replacing = false } = {}) {
      const s = editor.selection;
      const chosen = editor.slice(s.from, s.to);
      if (chosen && !chosen.includes('\n')) query.value = options.regexp ? escapeRegExp(chosen) : chosen;
      show(replacing ? 'Find and replace' : 'Find', queryRow, replacing ? h('div', { class: 'find-row' }, other) : null,
        h('div', { class: 'find-buttons' }, step, replacing ? replaceButtons : null, count, h('span', { class: 'grow' }), closeButton()));
      search({ from: s.from });
      query.focus();
      query.select();
    },
    goTo() {
      const input = textInput({ label: 'Line, column' });
      input.addEventListener('keydown', e => {
        if (e.key !== 'Enter') return;
        e.preventDefault(); // the editor has the focus before the browser acts on the key
        const m = /^\s*(\d+)\s*(?:[,:]\s*(\d+))?\s*$/.exec(input.value);
        input.setAttribute('aria-invalid', String(!m));
        if (!m) return;
        const { from, to } = editor.lineAt(editor.lineStart(Number(m[1]) - 1));
        close();
        editor.select(Math.min(to, from + Math.max(0, Number(m[2] || 1) - 1)));
      });
      show('Go to Line/Column', h('div', { class: 'find-goto' }, h('span', { 'aria-hidden': 'true' }, 'Ln, [Col]'), input, closeButton()));
      input.focus();
    },
  };
}
