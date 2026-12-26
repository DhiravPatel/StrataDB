// What a panel shows when there is no data yet, none at all, or an error.
//
//   replace(el, loading('Reading the query log…'))    spinner with text, inline
//   const off = overlay(el, 'Running…');  off()       loader over existing content
//   replace(el, emptyState('Please select an object in the tree view.'))
//   replace(el, errorBox(error, { onRetry }))         ApiError with its details
//   badge('ready', 'ok')   kv([['Name', 'x'], ...])   notice('text', 'warn')

import { h } from '../dom.js';
import { icon } from '../icons.js';
import { button, setEnabled } from './button.js';

export function spinner() {
  return h('span', { class: 'spinner', 'aria-hidden': 'true' });
}

export function loading(text = 'Loading…') {
  return h('div', { class: 'state', role: 'status' }, spinner(), h('span', {}, text));
}

/** Covers `host` (which must be positioned) until the returned function is called. */
export function overlay(host, text = 'Loading…') {
  const label = h('span', {}, text);
  const el = h('div', { class: 'overlay', role: 'status' }, spinner(), label);
  host.append(el);
  const off = () => el.remove();
  off.text = t => { label.textContent = t; };
  return off;
}

/** An empty panel: an icon, a sentence, and optional elements such as a button. */
export function emptyState(text, ...extra) {
  return h('div', { class: 'state' }, icon('info'), h('span', {}, text), extra);
}

const NOTICE_ICONS = { info: 'info', warn: 'warning', bad: 'error', ok: 'success' };

/** kind: 'info', 'ok', 'warn' or 'bad'. */
export function notice(text, kind = 'info') {
  return h('div', { class: ['notice', kind], role: kind === 'bad' ? 'alert' : null }, icon(NOTICE_ICONS[kind]), h('div', { class: 'notice-body' }, text));
}

/** An error with its code, origin and a retry button that respects retry_after_ms. */
export function errorBox(err, { onRetry } = {}) {
  const b = (err && err.body) || {};
  const kind = b.code || b.error || (err && err.name) || 'error';
  const meta = [];
  if (b.upstream_status) meta.push(`HTTP ${b.upstream_status} from server`);
  else if (err && err.status) meta.push(`HTTP ${err.status}`);
  if (b.source) meta.push(b.source === 'studio' ? 'raised by the studio' : 'raised by StrataDB');
  if (b.query_id) meta.push(`query ${b.query_id}`);
  if (b.request_id) meta.push(`request ${b.request_id}`);
  const box = notice([
    h('div', { class: 'error-kind' }, kind),
    h('div', { class: 'error-text' }, b.message || (err && err.message) || 'Unknown error'),
    meta.length ? h('div', { class: 'error-meta' }, meta.join(' · ')) : null,
  ], 'bad');
  const retry = retryOf(b, onRetry);
  if (retry) box.lastChild.append(retry);
  return box;
}

/** Retry for what the server or the studio calls worth repeating (the body of an error), else null. */
export function retryOf(b, onRetry) {
  if (typeof b.retry_after_ms === 'number') return countdown(b.retry_after_ms, onRetry);
  return onRetry && b.retryable ? h('div', {}, button({ label: 'Retry', icon: 'refresh', onClick: onRetry })) : null;
}

/** Counts the server's retry_after_ms down, then enables Retry. */
function countdown(ms, onRetry) {
  const hint = h('div', { class: 'error-meta' });
  const retry = onRetry ? button({ label: 'Retry', icon: 'refresh', onClick: onRetry, enabled: 'The server asked to wait.' }) : null;
  const until = Date.now() + ms;
  let shown = false;
  const tick = () => {
    shown = shown || hint.isConnected;
    if (shown && !hint.isConnected) return; // removed from the page
    const left = until - Date.now();
    if (left <= 0) {
      hint.textContent = 'The server suggests retrying now.';
      if (retry) setEnabled(retry, true);
      return;
    }
    hint.textContent = `The server asks to retry after ${(left / 1000).toFixed(1)} s.`;
    setTimeout(tick, 100);
  };
  tick();
  return h('div', {}, hint, retry);
}

/** kind: '', 'ok', 'warn' or 'bad'. */
export function badge(text, kind = '') {
  return h('span', { class: ['badge', kind] }, text);
}

/** A compact two-column list; pairs with an undefined value are left out. */
export function kv(pairs) {
  const rows = pairs.filter(p => p && p[1] !== undefined);
  return h('dl', { class: 'kv' }, rows.map(([k, v]) => [h('dt', {}, k), h('dd', {}, v === null ? '–' : v)]));
}
