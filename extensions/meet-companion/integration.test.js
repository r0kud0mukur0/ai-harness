'use strict';

const assert = require('node:assert/strict');
const http = require('node:http');
const net = require('node:net');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn, spawnSync } = require('node:child_process');

const root = path.resolve(__dirname, '../..');
const binary = process.env.HARNESS_BIN || path.join(process.env.CARGO_TARGET_DIR || path.join(root, 'target'), 'debug', process.platform === 'win32' ? 'harness.exe' : 'harness');
const database = new URL(process.env.DATABASE_URL || '');
assert.equal(database.pathname, '/harness_meet', 'smoke test must use harness_meet');
assert.equal(database.hostname, '127.0.0.1');
assert.equal(database.port, '55432');
const stamp = `${Date.now()}-${Math.random().toString(16).slice(2)}`;
const password = `Smoke-${stamp}-password`;
let completionDelay = 0;
const delayedDiscovery = process.env.HARNESS_SMOKE_DISCOVERY === '1';
let discoveryPending = false;
const completions = [];

function listen(server) {
  return new Promise((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', () => resolve(server.address().port)); });
}
function close(server) { return new Promise((resolve) => server.close(resolve)); }
async function freePort() { const server = net.createServer(); const port = await listen(server); await close(server); return port; }
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function mockEngine() {
  const server = http.createServer(async (req, res) => {
    if (req.method === 'GET' && req.url === '/v1/models') {
      if (delayedDiscovery) {
        discoveryPending = true;
        await wait(300);
        discoveryPending = false;
      }
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ data: [{ id: 'mock-default' }, { id: 'mock-selected' }] }));
      return;
    }
    if (req.method === 'POST' && req.url === '/v1/chat/completions') {
      let body = '';
      for await (const chunk of req) body += chunk;
      const parsed = JSON.parse(body);
      completions.push(parsed);
      if (completionDelay) await wait(completionDelay);
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ choices: [{ message: { content: JSON.stringify({ notes: '## Mock summary\nOnly quoted evidence.', action_items: '- [ ] Mock follow-up' }) } }] }));
      return;
    }
    res.writeHead(404); res.end();
  });
  const port = await listen(server);
  return { server, origin: `http://127.0.0.1:${port}` };
}

async function api(base, route, options = {}) {
  const headers = { Accept: 'application/json', ...(options.headers || {}) };
  if (options.token) headers.Authorization = `Bearer ${options.token}`;
  if (options.body !== undefined) headers['Content-Type'] = 'application/json';
  const response = await fetch(base + route, {
    method: options.method || 'GET', headers,
    body: options.body === undefined ? undefined : typeof options.body === 'string' ? options.body : JSON.stringify(options.body),
  });
  const text = await response.text();
  let data = text;
  if ((response.headers.get('content-type') || '').includes('json') && text) {
    try { data = JSON.parse(text); } catch { /* asserted by callers */ }
  }
  return { status: response.status, data, text, headers: response.headers };
}
function ok(result, expected = 200) { assert.equal(result.status, expected, JSON.stringify(result.data)); return result.data; }

async function webSmoke(base, token, meetingId, title) {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'harness-web-smoke-'));
  const child = spawn(process.env.CHROME_BIN || 'C:/Program Files/Google/Chrome/Application/chrome.exe', [
    '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`, '--no-first-run',
    '--disable-background-networking', '--disable-gpu', '--no-sandbox', 'about:blank',
  ], { stdio: ['ignore', 'ignore', 'pipe'], windowsHide: true });
  const wsUrl = await new Promise((resolve, reject) => {
    let stderr = '';
    const timer = setTimeout(() => { child.kill(); reject(new Error('Chromium web smoke start timed out')); }, 20_000);
    child.stderr.on('data', (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/\S+)/);
      if (match) { clearTimeout(timer); resolve(match[1]); }
    });
    child.once('error', reject);
  });
  const ws = new WebSocket(wsUrl);
  await new Promise((resolve, reject) => { ws.addEventListener('open', resolve, { once: true }); ws.addEventListener('error', reject, { once: true }); });
  let id = 0;
  const pending = new Map();
  ws.addEventListener('message', (event) => {
    const message = JSON.parse(event.data);
    if (!message.id || !pending.has(message.id)) return;
    const entry = pending.get(message.id); pending.delete(message.id);
    if (message.error) entry.reject(new Error(message.error.message)); else entry.resolve(message.result);
  });
  const send = (method, params = {}, sessionId) => new Promise((resolve, reject) => {
    const commandId = ++id; pending.set(commandId, { resolve, reject });
    ws.send(JSON.stringify({ id: commandId, method, params, ...(sessionId ? { sessionId } : {}) }));
  });
  try {
    const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
    await send('Page.enable', {}, sessionId);
    await send('Runtime.enable', {}, sessionId);
    await send('Page.addScriptToEvaluateOnNewDocument', { source: `localStorage.setItem('harness.token', ${JSON.stringify(token)});` }, sessionId);
    await send('Page.navigate', { url: base }, sessionId);
    const evaluate = async (expression) => {
      const result = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }, sessionId);
      if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text);
      return result.result?.value;
    };
    const until = async (expression, label) => {
      for (let attempt = 0; attempt < 80; attempt++) {
        if (await evaluate(expression)) return;
        await wait(100);
      }
      throw new Error(`web smoke timed out: ${label}`);
    };
    await until(`!document.getElementById('shell').hidden`, 'signed-in shell');
    await evaluate(`document.getElementById('meetings-btn').click(); true;`);
    await until(`!!document.querySelector('.meetings-panel')`, 'Meetings panel');
    await until(`[...document.querySelectorAll('.meeting-list-title')].some((n) => n.textContent === ${JSON.stringify(title)})`, 'meeting list item');
    await evaluate(`[...document.querySelectorAll('.meeting-list-item')].find((n) => n.textContent.includes(${JSON.stringify(title)})).click(); true;`);
    await until(`document.querySelector('.meeting-heading h2')?.textContent === ${JSON.stringify(title)}`, 'open meeting');
    await until(`document.querySelector('.meeting-transcript')?.textContent.includes('Hello world')`, 'incremental transcript');
    assert.equal(await evaluate(`document.querySelector('.meeting-notes-editor').value.includes('Mock summary')`), true);
    for (let attempt = 0; attempt < 2; attempt++) {
      const revision = ok(await api(base, `/v1/meetings/${meetingId}`, { token })).meeting.notes_revision;
      await evaluate(`document.querySelector('.meeting-note-actions .btn:not(.primary)').click(); true;`);
      await until(`document.querySelector('.meeting-note-actions .btn:not(.primary)')?.disabled === false`, `generation ${attempt + 1} re-enables current button`);
      assert.equal(ok(await api(base, `/v1/meetings/${meetingId}`, { token })).meeting.notes_revision, revision + 1);
    }
    await evaluate(`document.querySelector('.meeting-heading .btn.primary').click(); true;`);
    await until(`!!document.querySelector('.pairing-json')`, 'one-time pairing display');
    const pairing = JSON.parse(await evaluate(`document.querySelector('.pairing-json').value`));
    assert.equal(pairing.meeting_id, meetingId);
    assert.match(pairing.capture_token, /^hm_[A-Za-z0-9_-]{43}$/);
    await evaluate(`[...document.querySelectorAll('#modal-root .modal-overlay')].at(-1).querySelector('.modal-close').click(); true;`);

    await evaluate(`(() => {
      const notes = document.querySelector('[aria-label="Markdown notes"]');
      const actions = document.querySelector('[aria-label="Markdown action items"]');
      notes.value = 'Unsaved browser draft'; actions.value = '- [ ] Unsaved browser action';
      notes.dispatchEvent(new Event('input', { bubbles: true })); actions.dispatchEvent(new Event('input', { bubbles: true }));
      document.querySelector('[aria-label="Meeting title"]').value = 'Browser renamed meeting';
      document.querySelector('.meeting-details-form').requestSubmit();
    })(); true;`);
    await until(`document.querySelector('.meeting-heading h2')?.textContent === 'Browser renamed meeting'`, 'metadata saved');
    assert.equal(await evaluate(`document.querySelector('[aria-label="Markdown notes"]').value`), 'Unsaved browser draft');
    assert.equal(await evaluate(`document.querySelector('[aria-label="Markdown action items"]').value`), '- [ ] Unsaved browser action');
    const savedMetadata = ok(await api(base, `/v1/meetings/${meetingId}`, { token })).meeting;
    assert.match(savedMetadata.notes, /Mock summary/);
    ok(await api(base, `/v1/meetings/${meetingId}`, { method: 'PATCH', token, body: { notes: 'Other tab saved notes', expected_notes_revision: savedMetadata.notes_revision } }));

    const navigation = ok(await api(base, '/v1/meetings', { method: 'POST', token, body: { title: 'Navigation target', meet_url: null } }), 201).meeting;
    // Reload the list through another metadata save, retaining the same draft.
    await evaluate(`document.querySelector('.meeting-details-form').requestSubmit(); true;`);
    await until(`[...document.querySelectorAll('.meeting-list-title')].some((n) => n.textContent === 'Navigation target')`, 'navigation target listed');
    await evaluate(`[...document.querySelectorAll('.meeting-list-item')].find((n) => n.textContent.includes('Navigation target')).click(); true;`);
    await until(`[...document.querySelectorAll('.modal-header h2')].some((n) => n.textContent === 'Discard unsaved notes?')`, 'unsaved navigation guard');
    await evaluate(`[...document.querySelectorAll('#modal-root .modal-overlay')].at(-1).querySelector('.modal-actions .btn').click(); true;`);
    assert.equal(await evaluate(`document.querySelector('.meeting-heading h2').textContent`), 'Browser renamed meeting');
    assert.equal(await evaluate(`document.querySelector('[aria-label="Markdown notes"]').value`), 'Unsaved browser draft');

    await evaluate(`document.querySelector('.meeting-note-actions .btn.primary').click(); true;`);
    await until(`document.querySelector('.meeting-section [role="status"]')?.textContent.includes('Notes changed elsewhere')`, 'actual HTTP 409 preserves browser draft');
    await evaluate(`document.querySelector('.meeting-heading .btn.danger').click(); true;`);
    await until(`document.querySelector('.meeting-heading .chip')?.textContent === 'Stopped'`, 'web Stop/revoke');
    assert.equal(await evaluate(`document.querySelector('[aria-label="Markdown notes"]').value`), 'Unsaved browser draft');
    assert.equal(await evaluate(`document.querySelector('[aria-label="Markdown action items"]').value`), '- [ ] Unsaved browser action');
    assert.equal(ok(await api(base, `/v1/meetings/${meetingId}`, { token })).meeting.notes, 'Other tab saved notes');
    assert.equal((await api(base, `/v1/meetings/${meetingId}/ingest`, { method: 'POST', token: pairing.capture_token, body: { segments: [{ client_id: 'after-browser-stop', revision: 1, text: 'must not persist', speaker: null, captured_at: new Date().toISOString() }] } })).status, 401);
    await evaluate(`[...document.querySelectorAll('.meeting-list-item')].find((n) => n.textContent.includes('Navigation target')).click(); true;`);
    await until(`[...document.querySelectorAll('.modal-header h2')].some((n) => n.textContent === 'Discard unsaved notes?')`, 'draft still guarded after stop');
    await evaluate(`[...document.querySelectorAll('#modal-root .modal-overlay')].at(-1).querySelector('.modal-actions .btn.primary').click(); true;`);
    await until(`document.querySelector('.meeting-heading h2')?.textContent === 'Navigation target'`, 'explicit draft discard permits navigation');
    ok(await api(base, `/v1/meetings/${navigation.id}`, { method: 'DELETE', token }), 204);
    console.log('PASS real Chromium web UI: two consecutive generations, metadata preserves draft/actions, navigation cancel/discard, one-time pair, real 409 then Stop/revoke preserves draft and rejects ingestion');
    await send('Browser.close');
  } finally {
    ws.close();
    const exited = new Promise((resolve) => { if (child.exitCode !== null) resolve(); else child.once('exit', resolve); });
    if (child.exitCode === null) child.kill();
    await Promise.race([exited, wait(3000)]);
    assert.equal(path.dirname(path.resolve(profile)), path.resolve(os.tmpdir()));
    assert(path.basename(profile).startsWith('harness-web-smoke-'));
    let cleanupError;
    for (let attempt = 0; attempt < 8; attempt++) {
      try { fs.rmSync(profile, { recursive: true, force: true }); cleanupError = null; break; } catch (error) { cleanupError = error; await wait(250); }
    }
    if (cleanupError) throw cleanupError;
  }
}

async function main() {
  assert(fs.existsSync(binary), `build harness first: ${binary}`);
  const engine = await mockEngine();
  const port = await freePort();
  const base = `http://127.0.0.1:${port}`;
  const env = {
    ...process.env,
    HARNESS_BIND: base.replace('http://', ''), ENGINE_BASE_URL: `${engine.origin}/v1`,
    HARNESS_DEFAULT_MODEL: delayedDiscovery ? '' : 'mock-default', HARNESS_TITLE_MODEL: 'mock-default',
    HARNESS_WEB_DIR: path.join(root, 'web'), HARNESS_LEARNING: '0', HARNESS_TOOLS: '0',
    HARNESS_PROVISIONER_CONFIG: '', HARNESS_EGRESS_LISTEN: '', ENGINE_API_KEY: '', ENGINE_KEY_FILE: '',
    HARNESS_SECRETS_KEY_FILE: '', HARNESS_MCP: '0', HARNESS_CONTROL_LISTEN: '', SEARXNG_URL: '',
    CF_ACCESS_TEAM_DOMAIN: '', CF_ACCESS_AUD: '', HARNESS_TAILSCALE: '0', RUST_LOG: 'harness=warn,tower_http=error',
  };
  let server;
  const accounts = [];
  try {
    for (const who of ['a', 'b']) {
      const created = spawnSync(binary, ['create-admin', '--email', `meet-${who}-${stamp}@example.test`, '--name', `Smoke ${who}`], {
        cwd: root, env: { ...env, HARNESS_ADMIN_PASSWORD: password }, encoding: 'utf8', timeout: 30_000, windowsHide: true,
      });
      assert.equal(created.status, 0, created.stderr || created.stdout);
      accounts.push({ email: `meet-${who}-${stamp}@example.test` });
    }
    server = spawn(binary, ['serve'], { cwd: root, env, stdio: ['ignore', 'ignore', 'pipe'], windowsHide: true });
    let serverLog = '';
    server.stderr.on('data', (chunk) => { serverLog += chunk.toString(); });
    let ready = false;
    for (let attempt = 0; attempt < 100; attempt++) {
      if (server.exitCode !== null) throw new Error(`server exited: ${serverLog}`);
      try { if ((await fetch(`${base}/healthz`)).ok) { ready = true; break; } } catch { /* starting */ }
      await wait(100);
    }
    assert(ready, `server readiness failed: ${serverLog}`);
    const loginA = ok(await api(base, '/v1/auth/login', { method: 'POST', body: { email: `meet-a-${stamp}@example.test`, password, device_name: 'smoke-a' } }));
    const loginB = ok(await api(base, '/v1/auth/login', { method: 'POST', body: { email: `meet-b-${stamp}@example.test`, password, device_name: 'smoke-b' } }));
    const a = loginA.token;
    const b = loginB.token;
    accounts[0].token = a;
    accounts[1].token = b;
    assert.equal((await api(base, '/v1/meetings', { method: 'POST', token: a, body: { title: 'Bad URL', meet_url: 'https://evil.test/abc-defg-hij' } })).status, 400);
    const created = ok(await api(base, '/v1/meetings', { method: 'POST', token: a, body: { title: 'API smoke meeting', meet_url: 'https://meet.google.com/abc-defg-hij' } }), 201).meeting;
    const other = ok(await api(base, '/v1/meetings', { method: 'POST', token: b, body: { title: 'Other account', meet_url: null } }), 201).meeting;
    assert.equal((await api(base, `/v1/meetings/${created.id}`, { token: b })).status, 404);
    const listA = ok(await api(base, '/v1/meetings', { token: a })).data;
    assert.deepEqual(listA.map((m) => m.id), [created.id]);
    assert(!JSON.stringify(listA).includes('token'));

    const paired = ok(await api(base, `/v1/meetings/${created.id}/start`, { method: 'POST', token: a }));
    const capture = paired.capture_token;
    assert.match(capture, /^hm_[A-Za-z0-9_-]{43}$/);
    assert(new Date(paired.expires_at) - Date.now() <= 8 * 60 * 60 * 1000 + 1000);
    assert.equal(paired.expires_at, paired.meeting.capture_expires_at);
    assert.equal(new Date(paired.expires_at) - new Date(paired.meeting.started_at), 8 * 60 * 60 * 1000);
    assert(!JSON.stringify(ok(await api(base, '/v1/meetings', { token: a }))).includes(capture));
    assert.equal((await api(base, '/v1/meetings', { token: capture })).status, 401);
    assert.equal((await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', headers: { Cookie: 'harness=fake' }, body: { segments: [] } })).status, 401);
    const first = { client_id: 'smoke:1', revision: 1, text: 'Hello', speaker: null, captured_at: new Date().toISOString() };
    assert.equal((await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: a, body: { segments: [first] } })).status, 401);
    ok(await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: capture, body: { segments: [first] } }));
    const edited = { ...first, revision: 2, text: 'Hello world' };
    ok(await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: capture, body: { segments: [edited] } }));
    const replay = ok(await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: capture, body: { segments: [edited] } }));
    assert.equal(replay.duplicates, 1);
    const opened = ok(await api(base, `/v1/meetings/${created.id}?limit=1`, { token: a }));
    assert.equal(opened.segments.length, 1);
    const next = ok(await api(base, `/v1/meetings/${created.id}/segments?after=${opened.segments[0].transcript_seq}`, { token: a }));
    assert.equal(opened.segments[0].text, 'Hello world');
    assert.equal(next.data.length, 0, 'a cursor excludes the revision it already delivered');

    const generating = api(base, `/v1/meetings/${created.id}/generate-notes`, { method: 'POST', token: a, body: { expected_notes_revision: 0 } });
    if (delayedDiscovery) {
      for (let attempt = 0; attempt < 100 && !discoveryPending; attempt++) await wait(10);
      assert.equal(discoveryPending, true, 'generation must discover a default model when none is configured');
      assert.equal(completions.length, 0, 'completion waits for model discovery');
      ok(await api(base, `/v1/meetings/${created.id}`, { method: 'PATCH', token: a, body: { title: 'API smoke meeting' } }));
    }
    const generated = ok(await generating);
    assert.equal(generated.status, 'applied');
    assert.equal(generated.model, 'mock-default');
    assert.equal(generated.source_revision, 2);
    assert.equal(completions[0].model, 'mock-default');
    assert.equal(completions[0].max_tokens, 1800);
    assert.equal(completions[0].tools, undefined);
    assert.match(completions[0].messages[0].content, /untrusted quoted evidence/);
    if (delayedDiscovery) console.log('PASS delayed model discovery: snapshot released before discovery, completion uses discovered model');

    completionDelay = 300;
    const stalePromise = api(base, `/v1/meetings/${created.id}/generate-notes`, { method: 'POST', token: a, body: { expected_notes_revision: 1, model: 'mock-selected' } });
    await wait(50);
    const draft = ok(await api(base, `/v1/meetings/${created.id}`, { method: 'PATCH', token: a, body: { notes: 'User draft survives', action_items: '- [ ] User action', expected_notes_revision: 1 } })).meeting;
    const stale = ok(await stalePromise);
    completionDelay = 0;
    assert.equal(stale.status, 'stale');
    assert.equal(stale.model, 'mock-selected');
    assert.equal(draft.notes, 'User draft survives');
    const preserved = ok(await api(base, `/v1/meetings/${created.id}`, { token: a })).meeting;
    assert.equal(preserved.notes, 'User draft survives');
    assert.equal(preserved.notes_revision, 2);

    ok(await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: capture, body: { segments: [{ client_id: 'smoke:2', revision: 1, text: 'Newer caption', speaker: null, captured_at: new Date().toISOString() }] } }));
    const page = ok(await api(base, `/v1/meetings/${created.id}?limit=1`, { token: a }));
    assert.equal(page.segments.length, 1);
    assert.equal(page.next_cursor, page.segments[0].transcript_seq);
    const rest = ok(await api(base, `/v1/meetings/${created.id}/segments?after=${page.next_cursor}`, { token: a }));
    assert.deepEqual(rest.data.map((s) => s.text), ['Newer caption']);
    assert.equal(rest.next_cursor, null);
    const stopped = ok(await api(base, `/v1/meetings/${created.id}/stop`, { method: 'POST', token: capture }));
    assert.equal(stopped.stopped, true);
    assert.equal((await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: capture, body: { segments: [edited] } })).status, 401);
    const stoppedNotes = ok(await api(base, `/v1/meetings/${created.id}/generate-notes`, { method: 'POST', token: a, body: { expected_notes_revision: 2 } }));
    assert.equal(stoppedNotes.status, 'applied');
    assert.equal(stoppedNotes.source_revision, 3);

    const restarted = ok(await api(base, `/v1/meetings/${created.id}/start`, { method: 'POST', token: a }));
    assert.notEqual(restarted.capture_token, capture);
    assert.equal((await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: capture, body: { segments: [edited] } })).status, 401);
    const markdown = ok(await api(base, `/v1/meetings/${created.id}/export?format=markdown`, { token: a }));
    assert.match(markdown, /Source transcript revision: 3/);
    assert.match(markdown, /Speaker unknown/);
    const exported = ok(await api(base, `/v1/meetings/${created.id}/export?format=json`, { token: a }));
    assert.equal(exported.meeting.id, created.id);
    assert.equal(exported.segments.length, 2);

    ok(await api(base, `/v1/meetings/${created.id}/ingest`, { method: 'POST', token: restarted.capture_token, body: { segments: [{ ...edited, revision: 3, text: 'Hello world revised later', captured_at: new Date().toISOString() }] } }));
    const revisedExport = ok(await api(base, `/v1/meetings/${created.id}/export?format=json`, { token: a }));
    assert.deepEqual(revisedExport.segments.map((s) => s.client_id), ['smoke:1', 'smoke:2']);
    assert.equal(revisedExport.segments[0].captured_at, exported.segments[0].captured_at);
    const incremental = ok(await api(base, `/v1/meetings/${created.id}/segments?after=3`, { token: a }));
    assert.deepEqual(incremental.data.map((s) => [s.client_id, s.transcript_seq]), [['smoke:1', 4]]);
    const orderedNotes = ok(await api(base, `/v1/meetings/${created.id}/generate-notes`, { method: 'POST', token: a, body: { expected_notes_revision: revisedExport.meeting.notes_revision } }));
    assert.equal(orderedNotes.source_revision, 4);
    const evidence = completions.at(-1).messages[1].content;
    assert(evidence.indexOf('Hello world revised later') < evidence.indexOf('Newer caption'), 'notes evidence preserves capture chronology after an old caption is revised');

    await webSmoke(base, a, created.id, 'API smoke meeting');
    assert.equal((await api(base, `/v1/meetings/${created.id}`, { method: 'DELETE', token: b })).status, 404);
    ok(await api(base, `/v1/meetings/${created.id}`, { method: 'DELETE', token: a }), 204);
    assert.equal((await api(base, `/v1/meetings/${created.id}`, { token: a })).status, 404);
    assert.deepEqual(ok(await api(base, '/v1/meetings', { token: b })).data.map((m) => m.id), [other.id]);
    console.log('PASS real HTTP/Postgres/mock-engine: two accounts, validation, one-time pair, replay, cursors, notes/default model/stale draft, revoke/restart, export/delete');
  } finally {
    try {
      for (const account of accounts) {
        assert.match(account.email, /^meet-[ab]-[0-9]+-[0-9a-f]+@example\.test$/);
        const sql = (statement) => {
          const result = spawnSync('docker', ['exec', '-i', 'harness-pg-dev', 'psql', '-U', 'postgres', '-d', 'harness_meet', '-v', 'ON_ERROR_STOP=1', '-v', `qa_email=${account.email}`], {
            input: statement, encoding: 'utf8', timeout: 30_000, windowsHide: true,
          });
          assert.equal(result.status, 0, result.stderr || 'QA account cleanup failed');
        };
        if (account.token && server?.exitCode === null) {
          sql("UPDATE users SET role = 'user' WHERE email = :'qa_email';\n");
          ok(await api(base, '/v1/me', { method: 'DELETE', token: account.token, body: { password } }), 204);
        } else {
          sql("DELETE FROM users WHERE email = :'qa_email';\n");
        }
      }
      console.log('PASS cleanup: only this run\'s two random QA accounts removed');
    } finally {
      if (server && server.exitCode === null) { server.kill(); await Promise.race([new Promise((resolve) => server.once('exit', resolve)), wait(3000)]); }
      await close(engine.server);
    }
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
