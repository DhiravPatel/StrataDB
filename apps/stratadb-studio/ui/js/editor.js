// The SQL editor. What it knows about StrataQL is in js/sql.js.
//
//   const ed = createEditor({ value, label, gutter: true, onCursor: (line, col, selected) => {}, onChange: () => {} });
//   ed.el  ed.value  ed.focus()  ed.dispose()
//   ed.selection { from, to }   ed.select(from, to)   ed.slice(from, to)
//   ed.replaceRange(from, to, text, { select })   ed.insert(text)      undoable, as every edit here
//   ed.runnable                 the selection, or everything
//   ed.statementAt(pos)         { from, to } or null
//   ed.lineCount  ed.lineAt(pos) → { line, from, to }  ed.lineStart(line)   lines count from 0
//   ed.undo() redo() indent() outdent() toggleComment() toggleCase() format()
//   ed.setMarks(layer, [{ from, to, cls }])       text with a class on it
//   ed.coords(pos)              rectangle of a visible position, or null
//   ed.onKey(e => handled)      sees every key before the editor does
//   ed.onChange(fn)  ed.onMove(fn)
//
// A transparent <textarea> does the editing, so selection, input methods and
// assistive technology work as usual. The coloured text lies over it. Only
// the visible lines are drawn, which keeps long files fast. The browser's own
// undo does not survive edits made by script, so the editor keeps its own.

import { h } from './dom.js';
import { formatSql, statementAt, tokenNode, tokenize } from './sql.js';
import { matches } from './ui/keys.js';
import { IS_MAC, clamp } from './util.js';
import { prefs } from './shell/prefs.js';

const CASES = [['upper', 'Upper case'], ['lower', 'Lower case'], ['preserve', 'Preserve']];

prefs.define([
  { key: 'editor.fontSize', default: 1, type: 'number', min: 0.5, max: 3, step: 0.1, section: 'Editor', category: 'Options', label: 'Font size', help: 'The font size of the SQL editors, in "em" units: 1 is the normal size, 1.2 is 20 percent larger.' },
  { key: 'editor.autoIndent', default: true, type: 'switch', section: 'Editor', category: 'Options', label: 'Auto-indent new line?', help: 'A line added with the Enter key starts at the depth of the line before it.' },
  { key: 'editor.pairs', default: true, type: 'switch', section: 'Editor', category: 'Options', label: 'Insert bracket pairs?', help: 'Typing an opening bracket or a quote also inserts the closing one.' },
  { key: 'editor.matchBrackets', default: true, type: 'switch', section: 'Editor', category: 'Options', label: 'Brace matching?', help: 'Highlights the two brackets of a pair next to the cursor.' },
  { key: 'editor.matchSelection', default: true, type: 'switch', section: 'Editor', category: 'Options', label: 'Highlight selection matches?', help: 'Highlights the other places where the selected text occurs.' },
  { key: 'editor.tabSize', default: 4, type: 'number', min: 2, max: 8, section: 'Editor', category: 'SQL formatting', label: 'Tab size', help: 'The number of spaces per tab, from 2 to 8.' },
  { key: 'editor.useSpaces', default: false, type: 'switch', section: 'Editor', category: 'SQL formatting', label: 'Use spaces?', help: 'Inserts spaces instead of tabs when the Tab key or auto-indent is used.' },
  { key: 'editor.keywordCase', default: 'upper', type: 'select', options: CASES, section: 'Editor', category: 'SQL formatting', label: 'Keyword case' },
  { key: 'editor.functionCase', default: 'preserve', type: 'select', options: CASES, section: 'Editor', category: 'SQL formatting', label: 'Function case' },
  { key: 'editor.operatorSpaces', default: true, type: 'switch', section: 'Editor', category: 'SQL formatting', label: 'Spaces around operators?' },
  { key: 'editor.logicalNewline', default: 'before', type: 'select', options: [['before', 'Before'], ['after', 'After']], section: 'Editor', category: 'SQL formatting', label: 'Logical operator new line', help: 'Where a line breaks at AND and OR.' },
  { key: 'editor.expressionWidth', default: 50, type: 'number', min: 10, max: 200, section: 'Editor', category: 'SQL formatting', label: 'Expression width', help: 'Expressions in parentheses up to this many characters stay on one line.' },
  { key: 'editor.linesBetween', default: 1, type: 'number', min: 0, max: 5, section: 'Editor', category: 'SQL formatting', label: 'Lines between queries' },
]);

const pref = name => prefs.get(`editor.${name}`);
const indentText = () => (pref('useSpaces') ? ' '.repeat(pref('tabSize')) : '\t');

// ---------------------------------------------------------------------------
// Lines and edits

/** Where each line starts, and the quote that is open there. */
function scan(text) {
  const starts = [0], open = [''];
  const next = /\n|--[^\n]*|['"]/g;
  let line = -1; // the last newline looked up, so that no part is searched twice
  for (let m = next.exec(text); m; m = next.exec(text)) {
    const c = m[0];
    if (c === '\n') { starts.push(m.index + 1); open.push(''); continue; }
    if (c.length > 1) continue;
    const close = text.indexOf(c, m.index + 1);
    const stop = close < 0 ? text.length : close;
    if (line < m.index) line = text.indexOf('\n', m.index);
    while (line >= 0 && line < stop) { starts.push(line + 1); open.push(c); line = text.indexOf('\n', line + 1); }
    if (line < 0) line = text.length;
    if (close < 0) break;
    next.lastIndex = close + 1;
  }
  return { starts, open };
}

/** The one replacement that turns a into b. */
function difference(a, b) {
  const max = Math.min(a.length, b.length);
  let from = 0, tail = 0;
  while (from < max && a.charCodeAt(from) === b.charCodeAt(from)) from += 1;
  while (tail < max - from && a.charCodeAt(a.length - 1 - tail) === b.charCodeAt(b.length - 1 - tail)) tail += 1;
  return { from, removed: a.slice(from, a.length - tail), inserted: b.slice(from, b.length - tail) };
}

const UNDO_STEPS = 500;
const UNDO_CHARS = 8 << 20;
const TYPING_MS = 1000;

/** Undo steps: { from, removed, inserted, before, after }; before and after are selections. */
function createUndo() {
  let done = [], undone = [], size = 0;
  const cost = s => s.removed.length + s.inserted.length;

  /** Letters typed, or deleted, one after the other are one step. */
  function joins(last, s) {
    if (!last || s.at - last.at > TYPING_MS || /\n/.test(s.inserted + s.removed)) return false;
    if (!s.removed && s.inserted.length === 1) return !last.removed && last.from + last.inserted.length === s.from && !/\s\S$/.test(last.inserted.slice(-1) + s.inserted);
    return !s.inserted && s.removed.length === 1 && !last.inserted && (s.from + 1 === last.from || s.from === last.from);
  }

  return {
    add(step) {
      const s = { ...step, at: Date.now() };
      const last = done[done.length - 1];
      undone = [];
      size += cost(s);
      if (joins(last, s)) {
        if (s.inserted) last.inserted += s.inserted;
        else if (s.from < last.from) { last.from = s.from; last.removed = s.removed + last.removed; } else last.removed += s.removed;
        Object.assign(last, { after: s.after, at: s.at });
        return;
      }
      done.push(s);
      while (done.length > UNDO_STEPS || (size > UNDO_CHARS && done.length > 1)) size -= cost(done.shift());
    },
    undo() { const s = done.pop(); if (s) { undone.push(s); s.at = 0; } return s; },
    redo() { const s = undone.pop(); if (s) { done.push(s); s.at = 0; } return s; },
  };
}

// ---------------------------------------------------------------------------
// The editor

const unix = s => s.replace(/\r\n?/g, '\n'); // as a textarea stores it
const PAIRS = { '(': ')', '[': ']', "'": "'", '"': '"' };
const CLOSERS = new Set(Object.values(PAIRS));
const OVERSCAN = 12;            // lines drawn above and below the visible ones
const PAD = 4;                  // px above the first line, as in css/query.css
const BRACKET_LINES = 1000;     // how far the partner of a bracket is searched
const SELECTION_MATCH_MAX = 200;
const SMALL_EDIT = 1000;        // characters

/** Calls add(cls, text) for each piece of a line that has one set of classes. */
function pieces(text, base, open, marks, add) {
  let at = base;
  for (const [cls, s] of tokenize(text, open)) {
    const end = at + s.length;
    const here = marks.filter(m => m.from < end && m.to > at);
    if (!here.length) add(cls, s);
    else {
      const cuts = [...new Set([at, end, ...here.flatMap(m => [m.from, m.to])])].filter(p => p >= at && p <= end).sort((a, b) => a - b);
      for (let i = 1; i < cuts.length; i += 1) {
        const on = here.filter(m => m.from < cuts[i] && m.to > cuts[i - 1]).map(m => m.cls);
        add([cls, ...on].filter(Boolean).join(' '), s.slice(cuts[i - 1] - at, cuts[i] - at));
      }
    }
    at = end;
  }
}

export function createEditor({ value = '', label = 'SQL editor', gutter = true, onCursor, onChange } = {}) {
  const numbers = h('div', { class: 'editor-numbers' });
  const active = h('div', { class: 'editor-active', hidden: true });
  const front = h('div', { class: 'editor-lines' });
  const ta = h('textarea', {
    spellcheck: 'false', autocapitalize: 'off', autocomplete: 'off', autocorrect: 'off', wrap: 'off', 'aria-label': label,
  });
  const side = gutter ? h('div', { class: 'editor-gutter', 'aria-hidden': 'true' }, numbers) : null;
  const el = h('div', { class: ['editor', gutter ? '' : 'bare'] }, side,
    h('div', { class: 'editor-body' }, h('div', { class: 'editor-layer', 'aria-hidden': 'true' }, active), ta, h('div', { class: 'editor-layer', 'aria-hidden': 'true' }, front)));

  let text = '';
  let lines = scan('');
  let before = { from: 0, to: 0 };  // the selection before the edit in progress
  let drawn = { first: 0, last: -1 };
  let rowHeight = 19.6;
  let caret = '';                   // the selection last reported
  let composing = false;
  let putting = false;              // the editor itself changes the textarea
  const undo = createUndo();
  const layers = new Map();         // name → [{ from, to, cls }]
  const keys = [], changes = onChange ? [onChange] : [], moves = [];

  const selection = () => ({ from: ta.selectionStart, to: ta.selectionEnd });
  const lineEnd = i => (i + 1 < lines.starts.length ? lines.starts[i + 1] - 1 : text.length);
  const lineText = i => text.slice(lines.starts[i], lineEnd(i));

  function lineOf(pos) {
    let lo = 0, hi = lines.starts.length - 1;
    while (lo < hi) { const mid = (lo + hi + 1) >> 1; if (lines.starts[mid] <= pos) lo = mid; else hi = mid - 1; }
    return lo;
  }

  // -- Drawing

  /** The other places on screen where the selected text stands. */
  function selectionMatches(from, to) {
    const s = selection();
    const word = pref('matchSelection') && s.to - s.from <= SELECTION_MATCH_MAX ? text.slice(s.from, s.to) : '';
    if (!word.trim() || word.includes('\n')) return [];
    const out = [];
    for (let i = text.indexOf(word, from); i >= 0 && i < to; i = text.indexOf(word, i + word.length)) if (i !== s.from) out.push({ from: i, to: i + word.length, cls: 'mark-same' });
    return out;
  }

  function drawLines(first, last) {
    const from = lines.starts[first], to = lineEnd(last);
    const marks = [...layers.values()].flat().filter(m => m.to > from && m.from < to).concat(selectionMatches(from, to));
    const rows = [], count = [];
    for (let i = first; i <= last; i += 1) {
      const row = h('div', { class: 'editor-line' });
      const start = lines.starts[i], end = lineEnd(i);
      pieces(text.slice(start, end), start, lines.open[i], marks.length ? marks.filter(m => m.to > start && m.from < end) : marks, (cls, s) => row.append(tokenNode(cls, s)));
      rows.push(row);
      if (gutter) count.push(h('div', { class: 'editor-number' }, String(i + 1)));
    }
    front.replaceChildren(...rows);
    if (gutter) { numbers.replaceChildren(...count); numbers.style.minWidth = `max(20px, calc(${String(lines.starts.length).length}ch + 8px))`; }
    drawn = { first, last };
  }

  /** Draws the visible lines when they changed, and moves the layers to the scroll position. */
  function draw(changed) {
    if (!ta.clientHeight) return;
    const top = Math.max(0, Math.floor((ta.scrollTop - PAD) / rowHeight));
    const bottom = Math.min(lines.starts.length - 1, Math.ceil((ta.scrollTop + ta.clientHeight) / rowHeight));
    if (changed || top < drawn.first || bottom > drawn.last) {
      drawLines(Math.max(0, top - OVERSCAN), Math.min(lines.starts.length - 1, bottom + OVERSCAN));
      measure();
    }
    const y = PAD + drawn.first * rowHeight - ta.scrollTop;
    front.style.transform = `translate(${-ta.scrollLeft}px, ${y}px)`;
    numbers.style.transform = `translateY(${y}px)`;
    drawActive();
  }

  /** Browsers round a line's height; over thousands of lines the difference shows. */
  function measure() {
    const height = front.firstChild ? front.firstChild.getBoundingClientRect().height : 0;
    if (!height || Math.abs(height - rowHeight) < 0.0001) return;
    rowHeight = height;
    active.style.height = `${rowHeight}px`;
  }

  function drawActive() {
    const s = selection();
    active.hidden = s.from !== s.to || document.activeElement !== ta;
    if (!active.hidden) active.style.transform = `translateY(${PAD + lineOf(s.from) * rowHeight - ta.scrollTop}px)`;
  }

  /** Brackets of a line, outside of text and comments: { pos, c }. */
  function bracketsIn(i) {
    const out = [];
    let at = lines.starts[i];
    for (const [cls, s] of tokenize(lineText(i), lines.open[i])) {
      if (cls === 'tok-op') for (let k = 0; k < s.length; k += 1) if ('()[]'.includes(s[k])) out.push({ pos: at + k, c: s[k] });
      at += s.length;
    }
    return out;
  }

  function bracketMarks() {
    const s = selection();
    if (!pref('matchBrackets') || s.from !== s.to) return [];
    const i = lineOf(s.from);
    const near = bracketsIn(i);
    const one = near.find(b => b.pos === s.from - 1) || near.find(b => b.pos === s.from);
    if (!one) return [];
    const step = '(['.includes(one.c) ? 1 : -1;
    const waiting = [];
    for (let line = i; line >= 0 && line < lines.starts.length && Math.abs(line - i) < BRACKET_LINES; line += step) {
      const list = line === i ? near.filter(b => (b.pos - one.pos) * step >= 0) : bracketsIn(line);
      for (const b of step > 0 ? list : list.reverse()) {
        const opens = '(['.includes(b.c) === (step > 0);
        if (opens) { waiting.push(b.c); continue; }
        const partner = waiting.pop();
        if (waiting.length) continue;
        const cls = PAIRS[partner] === b.c || PAIRS[b.c] === partner ? 'mark-bracket' : 'mark-bracket-bad';
        return [one, b].map(x => ({ from: x.pos, to: x.pos + 1, cls }));
      }
    }
    return [{ from: one.pos, to: one.pos + 1, cls: 'mark-bracket-bad' }];
  }

  // -- Edits

  /** After the text changed: lines, marks, the drawing, and whoever listens. */
  function changed() {
    text = ta.value;
    lines = scan(text);
    layers.clear();
    caret = '';
    for (const f of changes) f();
    moved();
  }

  /** After the cursor may have moved. */
  function moved() {
    const s = selection();
    before = s;
    const now = `${s.from}:${s.to}`;
    if (now === caret) return;
    caret = now;
    layers.set('brackets', bracketMarks());
    for (const f of moves) f(s);
    draw(true);
    if (!onCursor) return;
    const line = lineOf(s.from);
    onCursor(line + 1, s.from - lines.starts[line] + 1, s.to - s.from);
  }

  /** What the browser did to the text becomes an undo step. */
  function typed() {
    if (putting || ta.value === text) return;
    const d = difference(text, ta.value);
    undo.add({ ...d, before, after: selection() });
    changed();
  }

  /**
   * Changes the textarea. The browser's own command redraws only the lines it
   * touches; setRangeText lays out the whole text again, which is slow after
   * thousands of lines.
   */
  function put(from, to, insert) {
    const expected = text.slice(0, from) + insert + text.slice(to);
    if (document.activeElement === ta && to - from + insert.length <= SMALL_EDIT) {
      putting = true;
      ta.setSelectionRange(from, to);
      document.execCommand(insert ? 'insertText' : 'delete', false, insert);
      putting = false;
      if (ta.value === expected) return;
      ta.value = text;
    }
    ta.setRangeText(insert, from, to, 'end');
  }

  function replaceRange(from, to, insert, { select } = {}) {
    const old = text.slice(from, to);
    const after = select || { from: from + insert.length, to: from + insert.length };
    const was = selection();
    if (old !== insert) put(from, to, insert);
    ta.setSelectionRange(after.from, after.to);
    if (old !== insert) { undo.add({ from, removed: old, inserted: insert, before: was, after }); changed(); } else moved();
    reveal();
  }

  function step(s, back) {
    if (!s) return;
    const [gone, lost, sel] = back ? [s.inserted, s.removed, s.before] : [s.removed, s.inserted, s.after];
    put(s.from, s.from + gone.length, lost);
    ta.setSelectionRange(sel.from, sel.to);
    changed();
    reveal();
  }

  /** The rectangle of a position whose line is drawn. */
  function coords(pos) {
    const line = lineOf(pos);
    const row = front.children[line - drawn.first];
    if (!row || line > drawn.last) return null;
    let left = pos - lines.starts[line];
    const box = row.getBoundingClientRect();
    const walk = document.createTreeWalker(row, NodeFilter.SHOW_TEXT);
    let x = box.left + parseFloat(getComputedStyle(row).paddingLeft);
    for (let n = walk.nextNode(); n; n = walk.nextNode()) {
      const range = document.createRange();
      range.setStart(n, 0);
      range.setEnd(n, Math.min(left, n.length));
      x = left ? range.getBoundingClientRect().right : x;
      if (left <= n.length) break;
      left -= n.length;
    }
    return new DOMRect(x, box.top, 0, box.height);
  }

  /** Scrolls so that the cursor is visible. */
  function reveal() {
    const pos = ta.selectionDirection === 'backward' ? ta.selectionStart : ta.selectionEnd;
    const y = PAD + lineOf(pos) * rowHeight;
    if (y < ta.scrollTop) ta.scrollTop = Math.max(0, y - PAD);
    else if (y + rowHeight > ta.scrollTop + ta.clientHeight) ta.scrollTop = y + rowHeight * 2 - ta.clientHeight;
    draw(false);
    const at = coords(pos);
    if (!at) return;
    const box = ta.getBoundingClientRect();
    if (at.x > box.left + ta.clientWidth - 12) ta.scrollLeft += at.x - box.left - ta.clientWidth + 60;
    else if (at.x < box.left + 2) ta.scrollLeft = Math.max(0, ta.scrollLeft + at.x - box.left - 60);
    draw(false);
  }

  /** The lines the selection touches; a selection that ends at a line start leaves that line out. */
  function touched() {
    const s = selection();
    const first = lineOf(s.from);
    const last = Math.max(first, lineOf(s.to > s.from ? s.to - 1 : s.to));
    return { first, last, from: lines.starts[first], to: lineEnd(last) };
  }

  /** Changes each line the selection touches, as one step, and keeps it selected. */
  function eachLine(change) {
    const s = selection(), t = touched();
    const rows = text.slice(t.from, t.to).split('\n').map(change);
    const out = rows.join('\n');
    const grown = out.length - (t.to - t.from);
    const at = clamp(s.from + rows[0].length - lineText(t.first).length, t.from, t.from + rows[0].length);
    replaceRange(t.from, t.to, out, { select: s.from === s.to ? { from: at, to: at } : { from: t.from, to: Math.max(t.from, Math.max(s.to, t.to) + grown) } });
  }

  function indent() {
    const s = selection();
    if (text.slice(s.from, s.to).includes('\n')) eachLine(l => (l ? indentText() + l : l));
    else replaceRange(s.from, s.to, indentText());
  }

  const outdent = () => eachLine(l => l.replace(new RegExp(`^(\\t| {1,${pref('tabSize')}})`), ''));

  function toggleComment() {
    const t = touched();
    const rows = text.slice(t.from, t.to).split('\n').filter(l => l.trim());
    if (rows.length && rows.every(l => /^\s*--/.test(l))) { eachLine(l => l.replace(/^(\s*)-- ?/, '$1')); return; }
    const depth = Math.min(...(rows.length ? rows : ['']).map(l => l.length - l.trimStart().length));
    eachLine(l => (l.trim() || !rows.length ? `${l.slice(0, depth)}-- ${l.slice(depth)}` : l));
  }

  function changeSelected(change) {
    const s = selection();
    const next = change(text.slice(s.from, s.to));
    replaceRange(s.from, s.to, next, { select: { from: s.from, to: s.from + next.length } });
  }

  function format() {
    const s = selection();
    const options = Object.fromEntries(prefs.definitions().filter(d => d.key.startsWith('editor.')).map(d => [d.key.slice(7), prefs.get(d.key)]));
    if (s.from !== s.to) { changeSelected(t => formatSql(t, options)); return; }
    const next = formatSql(text, options);
    replaceRange(0, text.length, next, { select: { from: Math.min(s.from, next.length), to: Math.min(s.from, next.length) } });
  }

  /** Moves or copies the touched lines up (-1) or down (+1). */
  function moveLines(d, copy) {
    const s = selection(), t = touched();
    const block = text.slice(t.from, t.to);
    const shift = by => ({ select: { from: s.from + by, to: s.to + by } });
    if (copy) { replaceRange(t.to, t.to, `\n${block}`, shift(d > 0 ? block.length + 1 : 0)); return; }
    if (d < 0 ? !t.first : t.last === lines.starts.length - 1) return;
    const other = lineText(d < 0 ? t.first - 1 : t.last + 1);
    if (d < 0) replaceRange(lines.starts[t.first - 1], t.to, `${block}\n${other}`, shift(-other.length - 1));
    else replaceRange(t.from, lineEnd(t.last + 1), `${other}\n${block}`, shift(other.length + 1));
  }

  function newLine() {
    const s = selection();
    const start = lines.starts[lineOf(s.from)];
    const depth = pref('autoIndent') ? /^[ \t]*/.exec(text.slice(start, s.from))[0] : '';
    replaceRange(s.from, s.to, `\n${depth}`);
  }

  const inString = pos => {
    const i = lineOf(pos);
    let at = lines.starts[i];
    for (const [cls, s] of tokenize(lineText(i), lines.open[i])) {
      if (pos > at && pos < at + s.length) return cls === 'tok-str' || cls === 'tok-com';
      at += s.length;
    }
    return false;
  };

  /** Closing brackets and quotes: true when it handled the character. */
  function pair(c) {
    if (!pref('pairs') || composing) return false;
    const { from, to } = selection();
    const next = text[to] || '';
    if (from !== to) {
      if (!PAIRS[c]) return false;
      const inner = text.slice(from, to);
      replaceRange(from, to, c + inner + PAIRS[c], { select: { from: from + 1, to: to + 1 } });
      return true;
    }
    if (CLOSERS.has(c) && next === c) { ta.setSelectionRange(from + 1, from + 1); moved(); return true; }
    const quote = PAIRS[c] === c;
    if (!PAIRS[c] || (next && !/[\s)\],;]/.test(next)) || inString(from) || (quote && /['"\w]/.test(text[from - 1] || ''))) return false;
    replaceRange(from, from, c + PAIRS[c], { select: { from: from + 1, to: from + 1 } });
    return true;
  }

  function deletePair() {
    const { from, to } = selection();
    if (from !== to || !from || !pref('pairs') || PAIRS[text[from - 1]] !== text[from]) return false;
    replaceRange(from - 1, from + 1, '');
    return true;
  }

  const actions = [
    ['Mod+Z', () => step(undo.undo(), true)], ['Mod+Shift+Z', () => step(undo.redo(), false)], ['Ctrl+Y', () => step(undo.redo(), false)],
    ['Enter', newLine], ['Tab', indent], ['Shift+Tab', outdent], ['Mod+]', indent], ['Mod+[', outdent],
    ['Alt+Up', () => moveLines(-1)], ['Alt+Down', () => moveLines(1)], ['Alt+Shift+Up', () => moveLines(-1, true)], ['Alt+Shift+Down', () => moveLines(1, true)],
  ];

  function onKey(e) {
    if (composing || e.isComposing) return;
    if (keys.some(f => f(e))) { e.preventDefault(); e.stopPropagation(); return; }
    // Escape, then Tab, leaves the editor: keyboard users are not trapped.
    const leave = e.key === 'Tab' && ta.dataset.escaped === '1';
    ta.dataset.escaped = e.key === 'Escape' ? '1' : '';
    if (leave) return;
    if (e.key === 'Backspace' && !e.metaKey && !e.ctrlKey && !e.altKey && deletePair()) { e.preventDefault(); return; }
    const hit = actions.find(([k]) => matches(k, e));
    if (hit && !(IS_MAC && hit[0] === 'Ctrl+Y')) { e.preventDefault(); hit[1](); }
  }

  ta.addEventListener('keydown', onKey);
  ta.addEventListener('beforeinput', e => {
    if (putting) return;
    before = selection();
    if (e.inputType === 'historyUndo' || e.inputType === 'historyRedo') { e.preventDefault(); if (e.inputType === 'historyUndo') step(undo.undo(), true); else step(undo.redo(), false); }
    else if (e.inputType === 'insertText' && e.data && e.data.length === 1 && pair(e.data)) e.preventDefault();
  });
  ta.addEventListener('input', typed);
  ta.addEventListener('compositionstart', () => { composing = true; });
  ta.addEventListener('compositionend', () => { composing = false; });
  ta.addEventListener('scroll', () => draw(false));
  for (const ev of ['selectionchange', 'keyup', 'pointerup', 'select']) ta.addEventListener(ev, moved);
  // Chromium forgets the cursor when a click closes a modal dialog above the editor.
  ta.addEventListener('focus', () => { const { from, to } = before; if (ta.selectionStart !== from || ta.selectionEnd !== to) ta.setSelectionRange(from, to); });
  for (const ev of ['focus', 'blur']) ta.addEventListener(ev, drawActive);
  const watch = new ResizeObserver(() => draw(true));
  watch.observe(ta);

  function style() {
    el.style.setProperty('--ed-size', `${14 * pref('fontSize')}px`);
    el.style.setProperty('--ed-tab', String(pref('tabSize')));
    draw(true);
  }
  const off = prefs.subscribe('editor.', style);
  ta.value = value;
  ta.setSelectionRange(0, 0);
  text = ta.value;
  lines = scan(text);
  style();

  return {
    el, input: ta, undo: () => step(undo.undo(), true), redo: () => step(undo.redo(), false),
    focus: () => ta.focus({ preventScroll: true }),
    get value() { return text; },
    /** Undoable, like every other edit. */
    set value(v) { replaceRange(0, text.length, unix(v), { select: { from: 0, to: 0 } }); },
    get selection() { return selection(); },
    select(from, to = from) { ta.setSelectionRange(from, to); moved(); reveal(); },
    slice: (from, to) => text.slice(from, to),
    replaceRange, coords, indent, outdent, toggleComment, format,
    toggleCase: () => changeSelected(t => (t === t.toUpperCase() ? t.toLowerCase() : t.toUpperCase())),
    /** The selected text, or the whole text when nothing is selected. */
    get runnable() {
      const s = selection();
      const chosen = text.slice(s.from, s.to);
      return chosen.trim() ? chosen : text;
    },
    insert(s) { const { from, to } = selection(); replaceRange(from, to, unix(s)); ta.focus(); },
    statementAt: pos => statementAt(text, pos),
    get lineCount() { return lines.starts.length; },
    lineStart: i => lines.starts[clamp(i, 0, lines.starts.length - 1)],
    lineAt(pos) { const line = lineOf(pos); return { line, from: lines.starts[line], to: lineEnd(line) }; },
    setMarks(layer, list) { if (list.length || layers.has(layer)) { layers.set(layer, list); draw(true); } },
    onKey: f => keys.push(f),
    onChange: f => changes.push(f),
    onMove: f => moves.push(f),
    dispose() { watch.disconnect(); off(); },
  };
}
