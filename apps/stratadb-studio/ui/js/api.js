// Client for the studio's JSON API. State-changing requests carry the CSRF
// header; a studio 401 (session expired) raises an app-wide event.

import { parse, plain } from './json.js';

/** StrataDB puts the kind of an error in front of the message too: "not_found: no such query". */
function withoutKind(body) {
  const { error, message } = body || {};
  const kind = `${error}: `;
  return typeof message === 'string' && message.startsWith(kind) ? { ...body, message: message.slice(kind.length) } : body || {};
}

export class ApiError extends Error {
  constructor(status, answer) {
    const body = withoutKind(answer);
    super(body.message || `HTTP ${status}`);
    this.name = body.code || body.error || 'error';
    this.status = status;
    this.body = body;
  }
}

const CSRF = { 'X-Strata-Studio': '1' };

/** read: how the text of an answer becomes data. */
export async function request(method, path, body, { signal, read = JSON.parse } = {}) {
  const headers = { Accept: 'application/json' };
  const init = { method, headers, credentials: 'same-origin', signal, cache: 'no-store' };
  if (method !== 'GET' && method !== 'HEAD') {
    Object.assign(headers, CSRF);
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
  }
  let resp;
  try {
    resp = await fetch(path, init);
  } catch (e) {
    if (e && e.name === 'AbortError') throw e;
    throw new ApiError(0, { error: 'unavailable', message: 'Cannot reach the studio backend. Is strata-studio still running?', source: 'studio' });
  }
  let data = null;
  let readable = true;
  const text = await resp.text();
  if (text) {
    try { data = read(text); readable = data !== null && typeof data === 'object'; } catch { readable = false; }
    if (!readable) data = { error: 'internal', message: text.slice(0, 500) };
  }
  if (!resp.ok) {
    if (resp.status === 401 && data && data.source === 'studio') {
      window.dispatchEvent(new CustomEvent('studio:unauthenticated'));
    }
    throw new ApiError(resp.status, data);
  }
  if (!readable) throw new ApiError(502, { error: 'bad_gateway', message: 'The server sent an answer that the studio cannot read.', source: 'studio' });
  return data;
}

const enc = encodeURIComponent;

export const studio = {
  session: () => request('GET', '/api/session'),
  login: password => request('POST', '/api/auth/login', { password }),
  logout: () => request('POST', '/api/auth/logout'),
  connections: () => request('GET', '/api/connections'),
  addConnection: c => request('POST', '/api/connections', c),
  updateConnection: (name, patch) => request('PUT', `/api/connections/${enc(name)}`, patch),
  removeConnection: name => request('DELETE', `/api/connections/${enc(name)}`),
  testConnection: name => request('POST', `/api/connections/${enc(name)}/test`),
  testUnsaved: c => request('POST', '/api/connection-test', c),
};

/** An answer whose rows keep every digit of their numbers (js/json.js). */
function exactRows(text) {
  const { rows, ...rest } = parse(text);
  return { ...plain(rest), rows };
}

export function server(name) {
  const base = `/api/servers/${enc(name)}`;
  return {
    status: () => request('GET', `${base}/status`),
    ready: () => request('GET', `${base}/ready`),
    version: () => request('GET', `${base}/version`),
    whoami: () => request('GET', `${base}/whoami`),
    schema: () => request('GET', `${base}/schema`),
    queries: () => request('GET', `${base}/queries`),
    query: (body, opts) => request('POST', `${base}/query`, body, opts),
    /** For rows that are shown or saved, not computed with. */
    queryExact: (body, opts) => request('POST', `${base}/query`, body, { ...opts, read: exactRows }),
    queryStatus: id => request('GET', `${base}/query/${enc(id)}`),
    cancel: id => request('DELETE', `${base}/query/${enc(id)}`),
    metrics: () => request('GET', `${base}/metrics`),
    families: () => request('GET', `${base}/metrics/families`),
    admin: which => request('GET', `${base}/admin/${enc(which)}`),
    compaction: () => request('POST', `${base}/admin/compaction`),
    backup: backupName => request('POST', `${base}/admin/backup`, { name: backupName }),
    retention: () => request('GET', `${base}/retention`),
    setRetention: (days, hold) => request('PUT', `${base}/retention`, { max_age_days: days, hold }),
    clearRetention: () => request('DELETE', `${base}/retention`),
  };
}
