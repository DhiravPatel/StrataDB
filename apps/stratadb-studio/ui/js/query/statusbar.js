// The status bar of the Query Tool:
// Total rows: 5 | Query complete 00:00:00.123 | Rows selected: 1        LF | Ln 1, Col 1

import { h, replace } from '../dom.js';
import { fmt } from '../util.js';
import { openMenu } from '../ui/menu.js';
import { spinner } from '../ui/state.js';

const TICK_MS = 100;
const EOLS = ['LF', 'CRLF'];

/** onEol(name): another end of line was chosen, for saving. */
export function createStatusBar({ onEol }) {
  const rows = h('span', { class: 'status-item' }, 'Total rows: 0');
  const state = h('span', { class: 'status-item', role: 'status', 'aria-live': 'polite', hidden: true });
  const time = h('span', { class: 'status-item', hidden: true });
  const selected = h('span', { class: 'status-item', hidden: true });
  const eol = h('button', { class: 'status-item', type: 'button', 'data-tip': 'End of line sequence of the saved file', 'aria-haspopup': 'menu', onclick: () => openMenu(EOLS.map(name => ({ label: name, checked: name === eol.textContent, onClick: () => onEol(name) })), { anchor: eol }) }, 'LF');
  const cursor = h('span', { class: 'status-item' }, 'Ln 1, Col 1');
  let timer = 0;
  const stop = () => clearInterval(timer);
  return {
    el: h('div', { class: 'statusbar' }, rows, state, time, selected, h('span', { class: 'grow' }), eol, cursor),
    cursor(line, col, chars) { cursor.textContent = `Ln ${line}, Col ${col}${chars ? ` (${fmt.num(chars)} selected)` : ''}`; },
    set eol(name) { eol.textContent = name; eol.setAttribute('aria-label', `End of line: ${name}`); },
    /** How many rows are selected in Data Output. */
    selected(n) { selected.hidden = !n; selected.textContent = `Rows selected: ${fmt.num(n)}`; },
    running(run, text = 'Waiting for the query to complete...') {
      stop();
      state.hidden = time.hidden = false;
      replace(state, spinner(), run.part.count > 1 ? `Query ${run.part.index + 1} of ${run.part.count}: ${text}` : text);
      const tick = () => { time.textContent = fmt.clock(performance.now() - run.startedAt); };
      tick();
      timer = setInterval(tick, TICK_MS);
    },
    /** text: 'Query complete', 'Query failed', … ms: how long it took. total: rows, or null when Data Output keeps what it had. */
    done(text, ms, total = null) {
      stop();
      state.hidden = false;
      time.hidden = true;
      replace(state, `${text} ${fmt.clock(ms)}`);
      if (total !== null) rows.textContent = `Total rows: ${total}`;
    },
    dispose: stop,
  };
}
