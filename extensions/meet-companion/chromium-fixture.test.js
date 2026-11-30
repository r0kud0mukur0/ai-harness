'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');

const chromePath = process.env.CHROME_BIN || 'C:/Program Files/Google/Chrome/Application/chrome.exe';
const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'harness-meet-chrome-'));
const fixtureUrl = 'https://meet.google.com/abc-defg-hij';
const fixture = `<!doctype html><html><head><meta charset="utf-8"><style>
  body { margin: 0; width: 100vw; height: 100vh; }
  #page { width: 100vw; height: 100vh; }
  #caption-region { position: fixed; left: 20px; bottom: 100px; width: 500px; height: 160px; background: #eee; }
  #captions { width: 450px; height: 100px; overflow: hidden; background: white; }
  .line { width: 400px; min-height: 35px; }
</style></head><body><div id="page">Fixture, not Google Meet</div>
  <section id="caption-region"><div id="captions"><div class="line" data-caption-speaker="Ada"><span data-caption-text>Hello</span></div></div></section>
</body></html>`;

function launch() {
  return new Promise((resolve, reject) => {
    const child = spawn(chromePath, [
      '--headless=new', '--remote-debugging-port=0', `--user-data-dir=${profile}`,
      '--no-first-run', '--disable-background-networking', '--disable-component-update',
      '--disable-default-apps', '--disable-gpu', '--no-sandbox', 'about:blank',
    ], { stdio: ['ignore', 'ignore', 'pipe'], windowsHide: true });
    const timer = setTimeout(() => { child.kill(); reject(new Error('Chromium did not start')); }, 20_000);
    let stderr = '';
    child.stderr.on('data', (chunk) => {
      stderr += chunk.toString();
      const match = stderr.match(/DevTools listening on (ws:\/\/\S+)/);
      if (match) { clearTimeout(timer); resolve({ child, url: match[1] }); }
    });
    child.once('error', (error) => { clearTimeout(timer); reject(error); });
    child.once('exit', (code) => { clearTimeout(timer); reject(new Error(`Chromium exited early (${code})`)); });
  });
}

class Cdp {
  constructor(url) { this.ws = new WebSocket(url); this.id = 0; this.pending = new Map(); this.handlers = new Map(); }
  async open() {
    await new Promise((resolve, reject) => { this.ws.addEventListener('open', resolve, { once: true }); this.ws.addEventListener('error', reject, { once: true }); });
    this.ws.addEventListener('message', (event) => {
      const message = JSON.parse(event.data);
      if (message.id) {
        const pending = this.pending.get(message.id);
        if (!pending) return;
        this.pending.delete(message.id);
        if (message.error) pending.reject(new Error(`${pending.method}: ${message.error.message}`));
        else pending.resolve(message.result);
      } else {
        for (const handler of this.handlers.get(message.method) || []) handler(message.params, message.sessionId);
      }
    });
  }
  send(method, params = {}, sessionId) {
    const id = ++this.id;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.ws.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }));
    });
  }
  on(method, handler) {
    if (!this.handlers.has(method)) this.handlers.set(method, []);
    this.handlers.get(method).push(handler);
  }
}

async function main() {
  const { child, url } = await launch();
  const cdp = new Cdp(url);
  await cdp.open();
  let fulfilled = 0;
  try {
    const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true });
    cdp.on('Fetch.requestPaused', async (params, eventSession) => {
      if (eventSession !== sessionId) return;
      fulfilled++;
      assert.match(params.request.url, /^https:\/\/meet\.google\.com\//);
      await cdp.send('Fetch.fulfillRequest', {
        requestId: params.requestId,
        responseCode: 200,
        responseHeaders: [{ name: 'Content-Type', value: 'text/html; charset=utf-8' }, { name: 'Cache-Control', value: 'no-store' }],
        body: Buffer.from(fixture).toString('base64'),
      }, sessionId).catch(() => {});
    });
    await cdp.send('Page.enable', {}, sessionId);
    await cdp.send('Runtime.enable', {}, sessionId);
    await cdp.send('Fetch.enable', { patterns: [{ urlPattern: 'https://meet.google.com/*', requestStage: 'Request' }] }, sessionId);
    await cdp.send('Page.navigate', { url: fixtureUrl }, sessionId);
    await new Promise((resolve) => setTimeout(resolve, 250));

    const evaluate = async (expression) => {
      const result = await cdp.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }, sessionId);
      if (result.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text || 'Browser evaluation failed');
      return result.result?.value;
    };
    await evaluate(`window.__messages = []; window.__listeners = []; window.__sessionCounter = 0;
      window.chrome = { runtime: {
        onMessage: { addListener(fn) { window.__listeners.push(fn); } },
        async sendMessage(message) {
          window.__messages.push(JSON.parse(JSON.stringify(message)));
          if (message.type === 'ingest' && window.__delayUpload) {
            window.__delayUpload = false;
            return new Promise((resolve, reject) => { window.__resolveUpload = resolve; window.__rejectUpload = reject; });
          }
          if (message.type === 'stop' && window.__failStop) {
            window.__failStop = false;
            window.__listeners[0]({ type: 'stopped', sessionId: message.sessionId });
            return { ok: false, code: 'network', error: 'Network unavailable' };
          }
          if (message.type === 'ingest') return { ok: true, result: { accepted: message.segments.length } };
          return { ok: true };
        }
      } }; true;`);
    await evaluate(fs.readFileSync(path.join(__dirname, 'caption-reducer.js'), 'utf8'));
    await evaluate(fs.readFileSync(path.join(__dirname, 'content.js'), 'utf8'));
    const start = () => evaluate(`window.__listeners[0]({ type: 'start', sessionId: 'fixture-' + ++window.__sessionCounter, meetUrl: '${fixtureUrl}', expiresAt: new Date(Date.now() + 60000).toISOString() }); true;`);
    await start();
    assert.equal(await evaluate(`document.body.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      document.querySelector('[data-harness-meet-companion]').shadowRoot.querySelector('.status').textContent.includes('body/html');`), true);

    const select = (confirm = true) => evaluate(`(() => {
      const captions = document.querySelector('#captions');
      captions.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
      captions.dispatchEvent(new MouseEvent('click', { bubbles: true }));
      const root = document.querySelector('[data-harness-meet-companion]').shadowRoot;
      const click = (label) => [...root.querySelectorAll('button')].find((b) => b.textContent === label).click();
      ${confirm ? "click('Parent'); click('Back'); click('Confirm captions');" : ''}
      return root.querySelector('.status').textContent;
    })()`);
    const status = await select();
    assert.match(status, /Harness capturing captions|Capturing only displayed captions/);
    await new Promise((resolve) => setTimeout(resolve, 200));
    let uploads = await evaluate(`window.__messages.filter((m) => m.type === 'ingest')`);
    assert.equal(uploads.length, 1);
    assert.equal(uploads[0].segments[0].text, 'Hello');
    assert.equal(uploads[0].segments[0].speaker, 'Ada');
    const clientId = uploads[0].segments[0].client_id;

    await evaluate(`document.querySelector('[data-caption-text]').textContent = 'Hello world'; true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    uploads = await evaluate(`window.__messages.filter((m) => m.type === 'ingest')`);
    assert.equal(uploads.length, 2);
    assert.equal(uploads[1].segments[0].client_id, clientId);
    assert.equal(uploads[1].segments[0].revision, 2);
    assert.equal(uploads[1].segments[0].text, 'Hello world');
    assert(!uploads[1].segments[0].text.includes('HelloHello'));

    await evaluate(`const old = document.querySelector('.line'); old.replaceWith(old.cloneNode(true)); true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(await evaluate(`window.__messages.filter((m) => m.type === 'ingest').length`), 2);

    await evaluate(`(() => {
      const line = (speaker) => {
        const element = document.createElement('div'); element.className = 'line';
        element.setAttribute('data-caption-speaker', speaker);
        const text = document.createElement('span'); text.setAttribute('data-caption-text', '');
        text.textContent = 'Same words'; element.append(text); return element;
      };
      document.querySelector('#captions').replaceChildren(line('Ada'), line('Grace'));
    })(); true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    uploads = await evaluate(`window.__messages.filter((m) => m.type === 'ingest')`);
    const repeated = uploads.at(-1).segments;
    assert.equal(repeated.length, 2);
    assert.deepEqual(repeated.map((s) => s.speaker), ['Ada', 'Grace']);
    assert.equal(new Set(repeated.map((s) => s.client_id)).size, 2);

    await evaluate(`document.querySelector('#captions').innerHTML = '<div class="line" data-caption-speaker="Ada"><span data-caption-text>Approved</span></div>'; true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    const approved = await evaluate(`window.__messages.at(-1).segments[0]`);
    await evaluate(`document.querySelector('.line').setAttribute('data-caption-speaker', 'Grace'); document.querySelector('[data-caption-text]').textContent = 'Rejected'; true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    const rejected = await evaluate(`window.__messages.at(-1).segments[0]`);
    assert.notEqual(rejected.client_id, approved.client_id);
    assert.equal(rejected.speaker, 'Grace');

    await evaluate(`document.querySelector('[data-caption-text]').innerHTML = 'Visible caption<span style="display:none">secret hidden</span><span aria-hidden="true">hidden label</span><span style="visibility:hidden">hidden visibility</span><span style="opacity:0">hidden opacity</span><span style="position:fixed;left:-10000px">offscreen label</span><span style="display:inline-block;width:0;height:0;overflow:hidden"><span>clipped label</span></span>'; true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(await evaluate(`window.__messages.at(-1).segments[0].text`), 'Visible caption');
    await evaluate(`document.querySelector('#captions').innerHTML = 'Visible root<span style="display:none">root hidden</span><span aria-hidden="true">root hidden label</span>'; true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(await evaluate(`window.__messages.at(-1).segments[0].text`), 'Visible root');
    await evaluate(`document.querySelector('#captions').innerHTML = '<div class="line"><span data-caption-text>Before stop</span></div>'; true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    uploads = await evaluate(`window.__messages.filter((m) => m.type === 'ingest')`);

    const beforeStop = uploads.length;
    await evaluate(`[...document.querySelector('[data-harness-meet-companion]').shadowRoot.querySelectorAll('button')].find((b) => b.textContent === 'Stop').click(); true;`);
    await new Promise((resolve) => setTimeout(resolve, 100));
    await evaluate(`document.querySelector('[data-caption-text]').textContent = 'After stop'; true;`);
    await new Promise((resolve) => setTimeout(resolve, 200));
    assert.equal(await evaluate(`window.__messages.filter((m) => m.type === 'ingest').length`), beforeStop);
    assert.equal(await evaluate(`window.__messages.at(-1).type`), 'stop');
    assert.match(await evaluate(`document.querySelector('[data-harness-meet-companion]').shadowRoot.querySelector('.status').textContent`), /Stopped and revoked/);

    await start();
    await select();
    await evaluate(`window.__failStop = true; [...document.querySelector('[data-harness-meet-companion]').shadowRoot.querySelectorAll('button')].find((b) => b.textContent === 'Stop').click(); true;`);
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.match(await evaluate(`document.querySelector('[data-harness-meet-companion]').shadowRoot.querySelector('.status').textContent`), /could not confirm revocation: Network unavailable/);

    for (const rejectAfterRestart of [false, true]) {
      await evaluate(`window.__delayUpload = true; document.querySelector('[data-caption-text]').textContent = 'Account A private caption'; true;`);
      await start();
      await select();
      const oldSession = await evaluate(`window.__messages.at(-1).sessionId`);
      await evaluate(`window.__listeners[0]({ type: 'stopped', sessionId: ${JSON.stringify(oldSession)} }); true;`);
      if (!rejectAfterRestart) await evaluate(`window.__rejectUpload(new Error('delayed A network failure')); true;`);
      await evaluate(`document.querySelector('[data-caption-text]').textContent = 'Account B caption'; true;`);
      await start();
      await select();
      const newSession = await evaluate(`window.__messages.at(-1).sessionId`);
      if (rejectAfterRestart) await evaluate(`window.__resolveUpload({ ok: false, code: 'revoked', error: 'Delayed A revoked' }); true;`);
      await new Promise((resolve) => setTimeout(resolve, 1200));
      const bUploads = await evaluate(`window.__messages.filter((m) => m.type === 'ingest' && m.sessionId === ${JSON.stringify(newSession)})`);
      assert.equal(bUploads.length, 1);
      assert.deepEqual(bUploads.flatMap((m) => m.segments.map((s) => s.text)), ['Account B caption']);
      assert.notEqual(bUploads[0].segments[0].client_id, clientId);
      assert.equal(await evaluate(`window.__messages.some((m) => m.type === 'expire' && m.sessionId === ${JSON.stringify(newSession)})`), false);
      assert.match(await evaluate(`document.querySelector('[data-harness-meet-companion]').shadowRoot.querySelector('.title').textContent`), /capturing/);
      await evaluate(`window.__listeners[0]({ type: 'stopped', sessionId: ${JSON.stringify(newSession)} }); true;`);
    }

    const beforeRestart = await evaluate(`window.__messages.filter((m) => m.type === 'ingest').at(-1).segments[0]`);
    await start();
    await select();
    const afterRestart = await evaluate(`window.__messages.filter((m) => m.type === 'ingest').at(-1).segments[0]`);
    assert.equal(afterRestart.text, beforeRestart.text);
    assert.notEqual(afterRestart.client_id, beforeRestart.client_id, 'fresh Start resets reducer even for unchanged visible text');
    assert.equal(afterRestart.revision, 1);
    await evaluate(`document.querySelector('#captions').remove(); true;`);
    await new Promise((resolve) => setTimeout(resolve, 1200));
    assert.match(await evaluate(`document.querySelector('[data-harness-meet-companion]').shadowRoot.querySelector('.status').textContent`), /disappeared/);
    assert(await evaluate(`window.__messages.some((m) => m.type === 'paused')`));
    assert(fulfilled >= 1, 'the Meet URL was fulfilled locally');
    console.log('PASS Chromium fixture: selection, parent/back, body rejection, capture edits, rerender, reused nodes/speakers, hidden/root/offscreen text exclusion, delayed upload session isolation, stop, disappearance');
    console.log(`PASS ${fulfilled} Meet URL request(s) intercepted and fulfilled locally; no real meeting contacted`);
    await cdp.send('Browser.close');
  } finally {
    cdp.ws.close();
    const exited = new Promise((resolve) => {
      if (child.exitCode !== null || child.signalCode) resolve();
      else child.once('exit', resolve);
    });
    if (child.exitCode === null && !child.signalCode) child.kill();
    await Promise.race([exited, new Promise((resolve) => setTimeout(resolve, 3000))]);
    let cleanupError;
    assert.equal(path.dirname(path.resolve(profile)), path.resolve(os.tmpdir()));
    assert(path.basename(profile).startsWith('harness-meet-chrome-'));
    for (let attempt = 0; attempt < 8; attempt++) {
      try { fs.rmSync(profile, { recursive: true, force: true }); cleanupError = null; break; }
      catch (error) { cleanupError = error; await new Promise((resolve) => setTimeout(resolve, 250)); }
    }
    if (cleanupError) throw cleanupError;
  }
}

main().catch((error) => { console.error(error); process.exitCode = 1; });
