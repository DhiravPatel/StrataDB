// The filters of the Query Log.
//
//   const f = createFilters(() => load());    called when a filter was changed
//   f.el   f.values()   f.set({ mode: 'recent', fingerprint: '…' })   f.clear()
//   f.problem()   why the filters cannot be used, or null
//
// values(): { mode: 'recent' | 'top', window (ms), status, text, fingerprint,
// minMs, limit }. Lists apply at once, text fields with Enter or Apply.

import { h } from '../dom.js';
import { button } from '../ui/button.js';
import { textInput } from '../ui/field.js';
import { nativeSelect } from '../ui/select.js';

const HOUR_MS = 3600000;
const WINDOWS = [[HOUR_MS / 4, 'Last 15 minutes'], [HOUR_MS, 'Last hour'], [6 * HOUR_MS, 'Last 6 hours'], [24 * HOUR_MS, 'Last 24 hours'], [168 * HOUR_MS, 'Last 7 days']];
const DEFAULTS = { mode: 'recent', window: String(HOUR_MS), status: '', text: '', fingerprint: '', minMs: '', limit: '100' };

const labelled = (text, control) => h('label', { class: 'querylog-filter' }, h('span', {}, text), control);

export function createFilters(onChange) {
  const c = {
    mode: nativeSelect({ label: 'Show', options: [['recent', 'Queries'], ['top', 'Top queries by CPU time']], onChange }),
    window: nativeSelect({ label: 'Time window', options: WINDOWS, onChange }),
    status: nativeSelect({ label: 'Status', options: [['', 'Any'], ['ok', 'Completed'], ['failed', 'Failed']], onChange }),
    text: textInput({ type: 'search', label: 'Text in the normalized query', placeholder: 'Text in the query', cls: 'wide' }),
    fingerprint: textInput({ label: 'Fingerprint', placeholder: '16 hex digits', maxlength: 16, cls: 'mono' }),
    minMs: textInput({ type: 'number', label: 'Minimum duration in milliseconds', placeholder: '0', min: 0, step: 1 }),
    limit: nativeSelect({ label: 'Row limit', options: ['100', '500', '1000'], onChange }),
  };
  const set = values => { for (const [k, v] of Object.entries(values)) c[k].value = v; };
  const text = k => c[k].value.trim();
  const clear = () => { set({ ...DEFAULTS, mode: c.mode.value }); onChange(); };
  set(DEFAULTS);
  return {
    set, clear,
    el: h('form', { class: 'querylog-filters', role: 'search', 'aria-label': 'Filters', onsubmit: e => { e.preventDefault(); onChange(); } },
      labelled('Show', c.mode), labelled('Time', c.window), labelled('Status', c.status), labelled('Query', c.text), labelled('Fingerprint', c.fingerprint),
      labelled('Min. ms', c.minMs), labelled('Rows', c.limit), button({ label: 'Apply', icon: 'filter', type: 'submit' }), button({ label: 'Clear Filter', icon: 'close', onClick: clear })),
    values: () => ({ mode: c.mode.value, window: c.window.value, status: c.status.value, text: text('text'), fingerprint: text('fingerprint').toLowerCase(), minMs: Number(c.minMs.value) || 0, limit: c.limit.value }),
    problem: () => (text('fingerprint') && !/^[0-9a-f]{16}$/i.test(text('fingerprint')) ? 'A fingerprint is 16 hexadecimal digits.' : null),
  };
}
