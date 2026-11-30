// Fetch wrapper and SSE reader for the Harness API. Same origin as the page.

const TOKEN_KEY = 'harness.token';
let unauthorizedHandler = () => {};
let accountToken;
let accountRequests = new AbortController();

function syncAccount(reason = 'changed') {
  const next = getToken();
  if (accountToken === undefined) { accountToken = next; return false; }
  if (next === accountToken) return false;
  accountToken = next;
  accountRequests.abort();
  accountRequests = new AbortController();
  window.dispatchEvent(new CustomEvent('harness-account-changed', { detail: { reason } }));
  return true;
}

function accountSignal(signal) {
  if (syncAccount()) throw new DOMException('Account changed', 'AbortError');
  return signal ? AbortSignal.any([signal, accountRequests.signal]) : accountRequests.signal;
}

globalThis.window?.addEventListener('storage', event => {
  if (event.key === TOKEN_KEY || event.key === null) syncAccount();
});

export class ApiError extends Error {
  constructor(message, status = 0, code = '') {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
  }
}

export function getToken() {
  return localStorage.getItem(TOKEN_KEY);
}

export function setToken(token) {
  syncAccount();
  localStorage.setItem(TOKEN_KEY, token);
  syncAccount();
}

export function clearToken(reason = 'changed') {
  syncAccount();
  localStorage.removeItem(TOKEN_KEY);
  syncAccount(reason);
}

export function onUnauthorized(handler) {
  unauthorizedHandler = handler;
}

function authHeaders() {
  const token = getToken();
  return token ? { Authorization: `Bearer ${token}` } : {};
}

function networkError() {
  return new ApiError("Can't reach the server", 0, 'network');
}

async function errorFromResponse(response) {
  const account = getToken();
  let message = '';
  let code = '';
  try {
    const data = await response.json();
    if (data && data.error) {
      message = data.error.message || '';
      code = data.error.code || '';
    }
  } catch {
    // Not JSON; fall back to the status text.
  }
  if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
  if (!message) message = response.statusText || `Request failed (${response.status})`;
  return new ApiError(message, response.status, code);
}

function signedOut() {
  clearToken('expired');
  unauthorizedHandler();
  return new ApiError('You were signed out. Sign in again.', 401, 'unauthorized');
}

function withQuery(path, query) {
  if (!query) return path;
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(query)) {
    if (value !== undefined && value !== null && value !== '') params.set(key, String(value));
  }
  const qs = params.toString();
  if (!qs) return path;
  return path + (path.includes('?') ? '&' : '?') + qs;
}

export async function request(path, options = {}) {
  const account = getToken();
  const { method = 'GET', body, query, headers = {}, signal } = options;
  const init = {
    method,
    headers: { Accept: 'application/json', ...authHeaders(), ...headers },
    signal: accountSignal(signal),
  };
  if (body !== undefined) {
    init.headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(body);
  }

  let response;
  try {
    response = await fetch(withQuery(path, query), init);
  } catch (error) {
    if (error && error.name === 'AbortError') throw error;
    throw networkError();
  }

  if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
  if (response.status === 401) throw signedOut();
  if (!response.ok) throw await errorFromResponse(response);
  if (response.status === 204) return null;
  const text = await response.text();
  if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

/**
 * Read an SSE response. Calls onEvent({ id, event, data, raw }) for each event.
 * `id` is the last event id seen, as a string. Resolves after the body ends.
 */
export async function stream(path, options = {}) {
  const account = getToken();
  const { method = 'GET', body, headers = {}, signal, onEvent } = options;
  const init = {
    method,
    headers: { Accept: 'text/event-stream', ...authHeaders(), ...headers },
    signal: accountSignal(signal),
  };
  if (body !== undefined) {
    init.headers['Content-Type'] = 'application/json';
    init.body = JSON.stringify(body);
  }

  let response;
  try {
    response = await fetch(path, init);
  } catch (error) {
    if (error && error.name === 'AbortError') throw error;
    throw networkError();
  }

  if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
  if (response.status === 401) throw signedOut();
  if (!response.ok) throw await errorFromResponse(response);
  if (!response.body) throw new ApiError('The server sent no stream.', response.status, 'stream');

  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let eventName = '';
  let dataLines = [];
  let lastId = null;

  const dispatch = () => {
    if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
    if (!dataLines.length) {
      eventName = '';
      return;
    }
    const name = eventName || 'message';
    const raw = dataLines.join('\n');
    eventName = '';
    dataLines = [];
    let data = {};
    try {
      data = raw ? JSON.parse(raw) : {};
    } catch {
      data = {};
    }
    onEvent({ id: lastId, event: name, data, raw });
  };

  const feedLine = (line) => {
    if (line === '') {
      dispatch();
      return;
    }
    if (line.startsWith(':')) return; // comment / keep-alive
    const colon = line.indexOf(':');
    let field;
    let value;
    if (colon === -1) {
      field = line;
      value = '';
    } else {
      field = line.slice(0, colon);
      value = line.slice(colon + 1);
      if (value.startsWith(' ')) value = value.slice(1);
    }
    if (field === 'event') eventName = value;
    else if (field === 'data') dataLines.push(value);
    else if (field === 'id') lastId = value;
  };

  try {
    while (true) {
      const { value, done } = await reader.read();
      if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let newline;
      while ((newline = buffer.indexOf('\n')) !== -1) {
        let line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        if (line.endsWith('\r')) line = line.slice(0, -1);
        feedLine(line);
      }
    }
    buffer += decoder.decode();
    if (buffer.length) {
      let line = buffer;
      if (line.endsWith('\r')) line = line.slice(0, -1);
      feedLine(line);
    }
    if (dataLines.length) dispatch();
  } finally {
    try {
      reader.releaseLock();
    } catch {
      // Already released.
    }
  }

  return { lastId };
}

/** Upload one file (multipart). Returns the created file record. */
export async function uploadFile(file, { knowledgeId, signal, opaque = false } = {}) {
  const account = getToken();
  if (opaque && file.size > 25 * 1024 * 1024) throw new ApiError('Files can be at most 25 MiB.');
  const form = new FormData();
  form.append('file', file, file.name || 'upload');
  if (knowledgeId) form.append('knowledge_id', knowledgeId);
  let response;
  try {
    response = await fetch(opaque ? '/v1/mcp/files' : '/v1/files', {
      method: 'POST', headers: { Accept: 'application/json', ...authHeaders() }, body: form, signal: accountSignal(signal),
    });
  } catch (error) {
    if (error && error.name === 'AbortError') throw error;
    throw networkError();
  }
  if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
  if (response.status === 401) throw signedOut();
  if (!response.ok) throw await errorFromResponse(response);
  const data = await response.json();
  if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
  return data;
}

/** Bounded authenticated download; never follow storage/provider URLs. */
export async function downloadFile(id, { signal } = {}) {
  const account = getToken();
  const response = await fetch(`/v1/files/${encodeURIComponent(id)}/content`, { headers: authHeaders(), signal: accountSignal(signal), redirect: 'error' });
  if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
  if (response.status === 401) throw signedOut();
  if (!response.ok) throw await errorFromResponse(response);
  const reader = response.body.getReader(), chunks = [];
  let size = 0;
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (account !== getToken()) throw new DOMException('Account changed', 'AbortError');
      if (done) break;
      size += value.byteLength;
      if (size > 25 * 1024 * 1024) throw new ApiError('Download exceeds 25 MiB.');
      chunks.push(value);
    }
    return new Blob(chunks, { type: 'application/octet-stream' });
  } finally { await reader.cancel().catch(() => {}); reader.releaseLock(); }
}
