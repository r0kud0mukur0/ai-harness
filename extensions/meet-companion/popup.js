'use strict';

const $ = (id) => document.getElementById(id);
const fields = { server: $('server'), meeting_id: $('meeting-id'), capture_token: $('capture-token') };
let busy = false;

function show(message, ok = false) {
  $('status').textContent = message || '';
  $('status').classList.toggle('ok', ok);
}

function send(message) {
  return chrome.runtime.sendMessage(message).then((result) => {
    if (!result?.ok) throw new Error(result?.error || 'Request failed.');
    return result;
  });
}

function origin(value) {
  const url = new URL(value);
  const loopback = ['localhost', '127.0.0.1', '[::1]'].includes(url.hostname);
  if ((url.protocol !== 'https:' && !(url.protocol === 'http:' && loopback))
      || url.username || url.password || url.search || url.hash || !['', '/'].includes(url.pathname)) {
    throw new Error('Use an HTTPS Harness origin, or HTTP on localhost.');
  }
  return url.origin;
}

function pairing() {
  let config = {
    server: fields.server.value.trim(),
    meeting_id: fields.meeting_id.value.trim(),
    capture_token: fields.capture_token.value.trim(),
    expires_at: new Date(Date.now() + 8 * 60 * 60 * 1000).toISOString(),
  };
  const text = $('pairing-json').value.trim();
  if (text) {
    const parsed = JSON.parse(text);
    config = { server: parsed.server, meeting_id: parsed.meeting_id, capture_token: parsed.capture_token, expires_at: parsed.expires_at };
  }
  config.server = origin(config.server);
  if (!/^[0-9a-f-]{36}$/i.test(config.meeting_id) || !/^hm_[A-Za-z0-9_-]{43}$/.test(config.capture_token)
      || !Number.isFinite(new Date(config.expires_at).getTime()) || new Date(config.expires_at).getTime() <= Date.now()) {
    throw new Error('Pairing is invalid or expired.');
  }
  return config;
}

async function refresh() {
  try {
    const result = await send({ type: 'status' });
    const paired = !!result.pairing;
    $('pair-section').hidden = paired;
    $('capture-section').hidden = !paired;
    if (paired) $('paired').textContent = `${result.pairing.server}\nMeeting ${result.pairing.meeting_id}\nExpires ${new Date(result.pairing.expires_at).toLocaleString()}\n${result.active ? 'Started in a Meet tab.' : 'Not started on a Meet tab.'}`;
  } catch (error) { show(error.message); }
}

$('pair').addEventListener('click', async () => {
  if (busy) return;
  let config;
  try { config = pairing(); } catch (error) { show(error.message); return; }
  busy = true;
  $('pair').disabled = true;
  try {
    const granted = await chrome.permissions.request({ origins: [`${config.server}/*`] });
    if (!granted) throw new Error('Harness origin access was not granted.');
    await send({ type: 'pair', config });
    $('pairing-json').value = '';
    fields.capture_token.value = '';
    show('Pairing saved in extension session storage. Now start on your Meet tab.', true);
    await refresh();
  } catch (error) { show(error.message); }
  finally { busy = false; $('pair').disabled = false; }
});

$('start').addEventListener('click', async () => {
  if (busy) return;
  busy = true;
  $('start').disabled = true;
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (!tab?.id) throw new Error('No active tab.');
    await send({ type: 'start', tabId: tab.id });
    show('Started. In the Meet page, select the live captions area and confirm it.', true);
    await refresh();
  } catch (error) { show(error.message); }
  finally { busy = false; $('start').disabled = false; }
});

$('stop').addEventListener('click', async () => {
  try {
    await send({ type: 'stop' });
    show('Stopped and local pairing cleared.', true);
  } catch (error) { show(`${error.message} Local pairing was cleared; use Harness Stop/revoke if the server was unreachable.`); }
  $('pairing-json').value = '';
  fields.capture_token.value = '';
  await refresh();
});

$('unpair').addEventListener('click', async () => {
  try { await send({ type: 'unpair' }); show('Local pairing cleared. This does not replace Stop/revoke in Harness.', true); }
  catch (error) { show(error.message); }
  await refresh();
});

refresh();
