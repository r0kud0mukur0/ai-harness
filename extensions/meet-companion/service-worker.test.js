'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

function harness(fetchImpl) {
  const values = new Map();
  const listeners = [];
  const access = [];
  const sent = [];
  const storage = {
    session: {
      async setAccessLevel(value) { access.push(value); },
      async get(keys) { return Object.fromEntries((Array.isArray(keys) ? keys : [keys]).filter((key) => values.has(key)).map((key) => [key, values.get(key)])); },
      async set(entries) { for (const [key, value] of Object.entries(entries)) values.set(key, value); },
      async remove(keys) { for (const key of Array.isArray(keys) ? keys : [keys]) values.delete(key); },
    },
  };
  const chrome = {
    storage,
    runtime: {
      id: 'extension-id',
      onInstalled: { addListener() {} },
      onStartup: { addListener() {} },
      onMessage: { addListener(listener) { listeners.push(listener); } },
      getURL: (path) => `chrome-extension://extension-id/${path}`,
    },
    tabs: {
      onRemoved: { addListener() {} },
      async sendMessage(tabId, message) { sent.push({ tabId, message }); },
      async get(tabId) { return { id: tabId, url: 'https://meet.google.com/abc-defg-hij' }; },
    },
    scripting: { async executeScript() {} },
  };
  const context = vm.createContext({ chrome, fetch: fetchImpl, crypto: require('node:crypto').webcrypto, URL, Date, TextEncoder, AbortController, setTimeout, clearTimeout, console });
  vm.runInContext(fs.readFileSync(`${__dirname}/service-worker.js`, 'utf8'), context, { filename: 'service-worker.js' });
  const popup = { id: 'extension-id', url: 'chrome-extension://extension-id/popup.html' };
  const content = { id: 'extension-id', frameId: 0, tab: { id: 7 }, url: 'https://meet.google.com/abc-defg-hij' };
  const call = (message, sender = popup) => new Promise((resolve) => listeners[0]({
    ...(sender.tab ? { sessionId: values.get('harness.meet.active')?.sessionId } : {}), ...message,
  }, sender, resolve));
  return { call, popup, content, values, access, sent, storage };
}

const config = () => ({
  server: 'https://harness.example.test',
  meeting_id: '018f2f7a-7b7a-7abc-8def-1234567890ab',
  capture_token: `hm_${'a'.repeat(43)}`,
  expires_at: new Date(Date.now() + 60_000).toISOString(),
});
const segment = () => ({ client_id: 'session:1', revision: 1, text: 'Caption', speaker: null, captured_at: new Date().toISOString() });

test('worker restricts storage and never returns the plaintext token in status', async () => {
  const h = harness(async () => ({ ok: true, json: async () => ({}) }));
  const pairing = config();
  assert.equal((await h.call({ type: 'pair', config: pairing })).ok, true);
  assert.equal(h.access[0].accessLevel, 'TRUSTED_CONTEXTS');
  const status = await h.call({ type: 'status' });
  assert.equal(status.pairing.server, pairing.server);
  assert(!JSON.stringify(status).includes(pairing.capture_token));
  assert(!fs.readFileSync(`${__dirname}/content.js`, 'utf8').includes('capture_token'));
});

test('unauthorized tabs and changed Meet URLs cannot ingest', async () => {
  let calls = 0;
  const h = harness(async () => { calls++; return { ok: true, json: async () => ({}) }; });
  await h.call({ type: 'pair', config: config() });
  await h.call({ type: 'start', tabId: 7 });
  assert.equal((await h.call({ type: 'ingest', segments: [segment()] }, { ...h.content, tab: { id: 8 } })).code, 'revoked');
  assert.equal((await h.call({ type: 'ingest', segments: [segment()] }, { ...h.content, url: 'https://meet.google.com/zzz-yyyy-xxx' })).code, 'revoked');
  assert.equal((await h.call({ type: 'ingest', segments: [segment()] }, { ...h.content, frameId: 2 })).code, 'revoked');
  assert.equal(calls, 0);
});

test('content cannot choose URL, headers, credentials, or redirect behavior', async () => {
  let request;
  const h = harness(async (url, options) => { request = { url, options }; return { ok: true, json: async () => ({ accepted: 1 }) }; });
  const pairing = config();
  await h.call({ type: 'pair', config: pairing });
  await h.call({ type: 'start', tabId: 7 });
  const result = await h.call({
    type: 'ingest', segments: [segment()], url: 'https://evil.test/', server: 'https://evil.test',
    capture_token: 'hm_attacker', headers: { Authorization: 'Bearer attacker' },
  }, h.content);
  assert.equal(result.ok, true);
  assert.equal(request.url, `${pairing.server}/v1/meetings/${pairing.meeting_id}/ingest`);
  assert.equal(request.options.headers.Authorization, `Bearer ${pairing.capture_token}`);
  assert.equal(request.options.credentials, 'include');
  assert.equal(request.options.redirect, 'error');
  assert(!JSON.stringify(request.options.body).includes('evil.test'));
});

test('malformed payloads fail before fetch and stop/expiry clear session pairing', async () => {
  let calls = 0;
  const h = harness(async () => { calls++; return { ok: true, json: async () => ({}) }; });
  const pairing = config();
  await h.call({ type: 'pair', config: pairing });
  await h.call({ type: 'start', tabId: 7 });
  const bad = { ...segment(), text: '' };
  assert.equal((await h.call({ type: 'ingest', segments: [bad] }, h.content)).ok, false);
  assert.equal(calls, 0);
  assert.equal((await h.call({ type: 'stop' }, h.content)).ok, true);
  assert.equal(calls, 1);
  assert.equal((await h.call({ type: 'status' })).pairing, null);
  assert(!JSON.stringify([...h.values.values()]).includes(pairing.capture_token));

  await h.call({ type: 'pair', config: pairing });
  h.values.set('harness.meet.pairing', { ...pairing, expires_at: new Date(Date.now() - 1000).toISOString() });
  assert.equal((await h.call({ type: 'status' })).pairing, null);
  assert(!JSON.stringify([...h.values.values()]).includes(pairing.capture_token));
});

test('revoked ingestion clears credentials and network failure is visible', async () => {
  const h = harness(async () => ({ ok: false, status: 403 }));
  const pairing = config();
  await h.call({ type: 'pair', config: pairing });
  await h.call({ type: 'start', tabId: 7 });
  const denied = await h.call({ type: 'ingest', segments: [segment()] }, h.content);
  assert.equal(denied.code, 'revoked');
  assert.match(denied.error, /Access denied/);
  assert.equal((await h.call({ type: 'status' })).pairing, null);

  const network = harness(async () => { throw new TypeError('redirect blocked'); });
  await network.call({ type: 'pair', config: config() });
  await network.call({ type: 'start', tabId: 7 });
  const failed = await network.call({ type: 'ingest', segments: [segment()] }, network.content);
  assert.equal(failed.code, 'network');
  assert.match(failed.error, /Cannot reach Harness/);
});

test('manifest has no Meet host, cookies, external messaging, or all-sites grant', () => {
  const manifest = JSON.parse(fs.readFileSync(`${__dirname}/manifest.json`, 'utf8'));
  assert.deepEqual(manifest.permissions, ['activeTab', 'scripting', 'storage']);
  assert.equal(manifest.host_permissions, undefined);
  assert.equal(manifest.externally_connectable, undefined);
  assert.equal(manifest.content_scripts, undefined);
  const worker = fs.readFileSync(`${__dirname}/service-worker.js`, 'utf8');
  assert(!worker.includes('onMessageExternal'));
  assert(!worker.includes('postMessage'));
});

test('delayed old failures and messages cannot clear or upload to a new account/server pairing', async () => {
  let finishOld;
  const requests = [];
  const h = harness((url, options) => {
    requests.push({ url, options });
    if (requests.length === 1) return new Promise((resolve) => { finishOld = resolve; });
    return Promise.resolve({ ok: true, json: async () => ({ accepted: 1 }) });
  });
  await h.call({ type: 'pair', config: config() });
  await h.call({ type: 'start', tabId: 7 });
  const oldSession = h.values.get('harness.meet.active').sessionId;
  const pending = h.call({ type: 'ingest', segments: [segment()] }, h.content);
  while (!finishOld) await new Promise((resolve) => setImmediate(resolve));
  await h.call({ type: 'unpair' });
  const next = { ...config(), server: 'https://other.example.test', meeting_id: '018f2f7a-7b7a-7abc-8def-1234567890ac', capture_token: `hm_${'b'.repeat(43)}` };
  await h.call({ type: 'pair', config: next });
  await h.call({ type: 'start', tabId: 7 });
  finishOld({ ok: false, status: 403 });
  assert.equal((await pending).code, 'revoked');
  assert.equal((await h.call({ type: 'status' })).pairing.server, next.server);
  assert.equal((await h.call({ type: 'ingest', sessionId: oldSession, segments: [segment()] }, h.content)).code, 'revoked');
  assert.equal((await h.call({ type: 'ingest', sessionId: undefined, segments: [segment()] }, h.content)).code, 'revoked');
  assert.equal((await h.call({ type: 'expire', sessionId: oldSession }, h.content)).ok, false);
  assert.equal((await h.call({ type: 'stop', sessionId: oldSession }, h.content)).ok, false);
  assert.equal((await h.call({ type: 'ingest', segments: [{ ...segment(), text: 'Only B caption' }] }, h.content)).ok, true);
  assert.equal(requests.length, 2);
  assert.equal(requests[1].url, `${next.server}/v1/meetings/${next.meeting_id}/ingest`);
  assert.equal(JSON.parse(requests[1].options.body).segments[0].text, 'Only B caption');
});

test('a delayed Stop response cannot clear a newer pairing', async () => {
  let finishStop;
  const h = harness(() => new Promise((resolve) => { finishStop = resolve; }));
  await h.call({ type: 'pair', config: config() });
  await h.call({ type: 'start', tabId: 7 });
  const stopping = h.call({ type: 'stop' }, h.content);
  while (!finishStop) await new Promise((resolve) => setImmediate(resolve));
  const next = { ...config(), server: 'https://next.example.test' };
  await h.call({ type: 'pair', config: next });
  await h.call({ type: 'start', tabId: 7 });
  const newSession = h.values.get('harness.meet.active').sessionId;
  finishStop({ ok: true, json: async () => ({ stopped: true }) });
  assert.equal((await stopping).ok, true);
  assert.equal((await h.call({ type: 'status' })).pairing.server, next.server);
  assert.equal(h.values.get('harness.meet.active').sessionId, newSession);
  assert(!h.sent.some((entry) => entry.message.type === 'stopped' && entry.message.sessionId === newSession));
});

test('pairing mutations serialize across an in-flight storage remove', async () => {
  const h = harness(async () => ({ ok: true, json: async () => ({}) }));
  await h.call({ type: 'pair', config: config() });
  await h.call({ type: 'start', tabId: 7 });
  const remove = h.storage.session.remove;
  let releaseRemove;
  let hold = true;
  h.storage.session.remove = async (keys) => {
    if (hold) {
      hold = false;
      await new Promise((resolve) => { releaseRemove = resolve; });
    }
    return remove(keys);
  };
  const clearing = h.call({ type: 'unpair' });
  while (!releaseRemove) await new Promise((resolve) => setImmediate(resolve));
  const next = { ...config(), server: 'https://serialized.example.test' };
  let paired = false;
  const pairing = h.call({ type: 'pair', config: next }).then((result) => { paired = true; return result; });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(paired, false, 'new pairing cannot overtake a checked but unfinished removal');
  releaseRemove();
  assert.equal((await clearing).ok, true);
  assert.equal((await pairing).ok, true);
  assert.equal((await h.call({ type: 'start', tabId: 7 })).ok, true);
  const status = await h.call({ type: 'status' });
  assert.equal(status.pairing.server, next.server);
  assert.equal(status.active, true);
});
