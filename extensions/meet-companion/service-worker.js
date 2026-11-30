'use strict';

const PAIRING_KEY = 'harness.meet.pairing';
const ACTIVE_KEY = 'harness.meet.active';
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
const TOKEN = /^hm_[A-Za-z0-9_-]{43}$/;
let stateChanges = Promise.resolve();

function changeState(work) {
  const result = stateChanges.then(work);
  stateChanges = result.catch(() => {});
  return result;
}

function lockStorage() {
  return chrome.storage.session.setAccessLevel({ accessLevel: 'TRUSTED_CONTEXTS' }).catch(() => {});
}
chrome.runtime.onInstalled.addListener(lockStorage);
chrome.runtime.onStartup.addListener(lockStorage);
lockStorage();

function serverOrigin(value) {
  const url = new URL(String(value || ''));
  const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
  if ((url.protocol !== 'https:' && !(url.protocol === 'http:' && loopback))
      || url.username || url.password || url.search || url.hash || !['', '/'].includes(url.pathname)) {
    throw new Error('Use an HTTPS Harness origin, or HTTP on localhost.');
  }
  return url.origin;
}

function meetUrl(value) {
  const url = new URL(String(value || ''));
  const path = url.pathname.replace(/\/$/, '');
  if (url.protocol !== 'https:' || url.hostname !== 'meet.google.com' || url.port
      || !/^\/[a-z]{3}-[a-z]{4}-[a-z]{3}$/.test(path)) throw new Error('Open a Google Meet meeting tab.');
  return `${url.origin}${path}`;
}

function validatePairing(value) {
  const origin = serverOrigin(value.server);
  const meetingId = String(value.meeting_id || '');
  const token = String(value.capture_token || '');
  const expiresAt = new Date(value.expires_at).getTime();
  if (!UUID.test(meetingId) || !TOKEN.test(token) || !Number.isFinite(expiresAt)
      || expiresAt <= Date.now() || expiresAt > Date.now() + 8 * 60 * 60 * 1000 + 60_000) {
    throw new Error('Pairing is invalid or expired. Start again in Harness.');
  }
  return { server: origin, meeting_id: meetingId, capture_token: token, expires_at: new Date(expiresAt).toISOString() };
}

async function pairing() {
  const data = await chrome.storage.session.get(PAIRING_KEY);
  const value = data[PAIRING_KEY];
  if (!value) return null;
  if (new Date(value.expires_at).getTime() <= Date.now()) {
    await clearPairing(value);
    return null;
  }
  return value;
}

async function active() {
  const data = await chrome.storage.session.get(ACTIVE_KEY);
  return data[ACTIVE_KEY] || null;
}

function clearPairing(expectedConfig, expectedSession) {
  return changeState(() => clearPairingState(expectedConfig, expectedSession));
}

async function clearPairingState(expectedConfig, expectedSession) {
  const data = await chrome.storage.session.get([PAIRING_KEY, ACTIVE_KEY]);
  const current = data[ACTIVE_KEY];
  if (expectedConfig && data[PAIRING_KEY]?.pairingId !== expectedConfig.pairingId) return;
  if (expectedSession && current?.sessionId !== expectedSession.sessionId) return;
  await chrome.storage.session.remove([PAIRING_KEY, ACTIVE_KEY]);
  if (current?.tabId) await chrome.tabs.sendMessage(current.tabId, { type: 'stopped', sessionId: current.sessionId }).catch(() => {});
}

function trustedPopup(sender) {
  return sender.id === chrome.runtime.id && sender.url === chrome.runtime.getURL('popup.html');
}

function trustedContent(sender, current, message) {
  if (!current || message.sessionId !== current.sessionId || sender.id !== chrome.runtime.id
      || sender.frameId !== 0 || sender.tab?.id !== current.tabId) return false;
  try { return meetUrl(sender.url) === current.meetUrl; } catch { return false; }
}

function cleanSegments(values) {
  if (!Array.isArray(values) || values.length < 1 || values.length > 50) throw new Error('Invalid caption batch.');
  return values.map((value) => {
    if (!value || typeof value.client_id !== 'string' || value.client_id.length > 128
        || !/^[A-Za-z0-9_.:#-]+$/.test(value.client_id) || !Number.isSafeInteger(value.revision)
        || value.revision < 1 || typeof value.text !== 'string' || !value.text.trim()
        || new TextEncoder().encode(value.text).length > 8000
        || (value.speaker != null && (typeof value.speaker !== 'string' || new TextEncoder().encode(value.speaker).length > 200))
        || !Number.isFinite(new Date(value.captured_at).getTime())) throw new Error('Invalid caption segment.');
    return {
      client_id: value.client_id,
      revision: value.revision,
      text: value.text,
      speaker: value.speaker || null,
      captured_at: new Date(value.captured_at).toISOString(),
    };
  });
}

async function post(config, path, body) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 20_000);
  try {
    const response = await fetch(`${config.server}/v1/meetings/${config.meeting_id}/${path}`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${config.capture_token}`, Accept: 'application/json', 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      credentials: 'include',
      redirect: 'error',
      referrerPolicy: 'no-referrer',
      signal: controller.signal,
    });
    if (!response.ok) {
      const error = new Error(response.status === 401 || response.status === 403
        ? 'Access denied, or capture stopped/expired. Check Harness/Access sign-in and pair again.'
        : `Harness rejected the request (HTTP ${response.status}).`);
      error.code = response.status === 401 || response.status === 403 ? 'revoked' : 'http';
      throw error;
    }
    return await response.json();
  } catch (error) {
    if (error.code === 'revoked' || error.code === 'http') throw error;
    const wrapped = new Error('Cannot reach Harness. Check the server URL, network, and Cloudflare Access session.');
    wrapped.code = 'network';
    throw wrapped;
  } finally {
    clearTimeout(timer);
  }
}

async function start(tabId) {
  const config = await pairing();
  if (!config) throw new Error('Pair with Harness first.');
  const tab = await chrome.tabs.get(tabId);
  const url = meetUrl(tab.url);
  const session = { tabId, meetUrl: url, sessionId: crypto.randomUUID(), pairingId: config.pairingId };
  await changeState(async () => {
    const data = await chrome.storage.session.get(PAIRING_KEY);
    if (data[PAIRING_KEY]?.pairingId !== config.pairingId || new Date(config.expires_at).getTime() <= Date.now()) throw new Error('Pairing changed. Start again.');
    await chrome.storage.session.set({ [ACTIVE_KEY]: session });
  });
  try {
    await chrome.scripting.executeScript({ target: { tabId }, files: ['caption-reducer.js', 'content.js'] });
    await changeState(async () => {
      if ((await active())?.sessionId !== session.sessionId) throw new Error('Capture changed. Start again.');
      await chrome.tabs.sendMessage(tabId, { type: 'start', sessionId: session.sessionId, expiresAt: config.expires_at, meetUrl: url });
    });
    return { ok: true };
  } catch (error) {
    await changeState(async () => {
      if ((await active())?.sessionId === session.sessionId) await chrome.storage.session.remove(ACTIVE_KEY);
    });
    throw new Error(`Could not start on this Meet tab: ${error.message}`);
  }
}

async function stop(sender, message) {
  const config = await pairing();
  const current = await active();
  if (!config) return { ok: true };
  if (!trustedPopup(sender) && (!trustedContent(sender, current, message) || current.pairingId !== config.pairingId)) return { ok: false, error: 'Unauthorized sender.' };
  let result = { ok: true };
  try { await post(config, 'stop', {}); }
  catch (error) { result = { ok: false, error: error.message, code: error.code }; }
  finally { await clearPairing(config, current); }
  return result;
}

async function handle(message, sender) {
  if (!message || typeof message.type !== 'string') return { ok: false, error: 'Invalid message.' };
  if (message.type === 'status' && trustedPopup(sender)) {
    const config = await pairing();
    const current = await active();
    return { ok: true, pairing: config && { server: config.server, meeting_id: config.meeting_id, expires_at: config.expires_at }, active: !!current };
  }
  if (message.type === 'pair' && trustedPopup(sender)) {
    const config = validatePairing(message.config);
    config.pairingId = crypto.randomUUID();
    await changeState(async () => {
      await clearPairingState();
      await chrome.storage.session.set({ [PAIRING_KEY]: config });
    });
    return { ok: true };
  }
  if (message.type === 'start' && trustedPopup(sender)) return start(Number(message.tabId));
  if (message.type === 'stop') return stop(sender, message);
  if (message.type === 'unpair' && trustedPopup(sender)) {
    await clearPairing();
    return { ok: true };
  }
  if (message.type === 'expire') {
    const current = await active();
    if (!trustedContent(sender, current, message)) return { ok: false, error: 'Unauthorized sender.' };
    await clearPairing(undefined, current);
    return { ok: true };
  }
  if (message.type === 'paused') {
    return changeState(async () => {
      const current = await active();
      if (!trustedContent(sender, current, message)) return { ok: false, error: 'Unauthorized sender.' };
      await chrome.storage.session.remove(ACTIVE_KEY);
      return { ok: true };
    });
  }
  if (message.type === 'ingest') {
    const [config, current] = await Promise.all([pairing(), active()]);
    if (!config || !trustedContent(sender, current, message) || current.pairingId !== config.pairingId) return { ok: false, error: 'Capture is stopped or expired.', code: 'revoked' };
    try {
      const segments = cleanSegments(message.segments);
      const result = await post(config, 'ingest', { segments });
      return { ok: true, result };
    } catch (error) {
      if (error.code === 'revoked') await clearPairing(config, current);
      throw error;
    }
  }
  return { ok: false, error: 'Unknown message.' };
}

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  handle(message, sender).then(sendResponse).catch((error) => sendResponse({ ok: false, error: error.message || 'Request failed.', code: error.code || 'error' }));
  return true;
});

chrome.tabs.onRemoved.addListener((tabId) => {
  changeState(async () => {
    const current = await active();
    if (current?.tabId === tabId) await chrome.storage.session.remove(ACTIVE_KEY);
  }).catch(() => {});
});
