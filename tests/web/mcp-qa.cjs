// Opt-in fixture launched by Rust with ephemeral local accounts and loopback MCP.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const { chromium } = require(process.env.QA_PLAYWRIGHT_MODULE || 'playwright');
const qa = JSON.parse(process.env.MCP_QA);
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'harness-mcp-client-'));
const reports = [];
const wait = ms => new Promise(r => setTimeout(r, ms));
async function until(fn) { for (let n = 0; n < 80; n++) { if (await fn()) return; await wait(100); } throw Error('Fixture condition timed out'); }
let page = null; const pageErrors = [];
async function test(name, fn) {
  try { await fn(); } catch (error) {
    if (page) try { console.error(`MODAL-DUMP: ${(await page.locator('#modal-root').innerText()).slice(0, 2000)}`); console.error(`PAGE-ERRORS: ${JSON.stringify(pageErrors)}`); } catch {}
    throw error;
  }
  reports.push(name); console.log(`PASS ${name}`);
}
async function api(route, body, method = body === undefined ? 'GET' : 'POST', token = qa.token) {
  const response = await fetch(qa.base + route, { method, headers: { Authorization: `Bearer ${token}`, 'Content-Type': 'application/json' }, body: body === undefined ? undefined : JSON.stringify(body) });
  const bytes = await response.text(); return { status: response.status, data: bytes ? JSON.parse(bytes) : null };
}
async function cli(args, { input, good = true, token = qa.token } = {}) {
  const child = spawn(process.env.HARNESS_CLI_QA_EXE, ['mcp', ...args, '--json'], {
    env: { ...process.env, HARNESS_URL: qa.base, HARNESS_TOKEN: token, CF_ACCESS_CLIENT_ID: 'fixture', CF_ACCESS_CLIENT_SECRET: 'fixture', APPDATA: scratch, XDG_CONFIG_HOME: scratch, NO_COLOR: '1' },
    stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
  });
  let stdout = '', stderr = ''; child.stdout.on('data', b => stdout += b); child.stderr.on('data', b => stderr += b); child.stdin.end(input);
  const timer = setTimeout(() => child.kill(), 15000);
  const code = await new Promise((r, j) => { child.on('close', r); child.on('error', j); }); clearTimeout(timer);
  assert.equal(code === 0, good, `${args.join(' ')}: ${stderr} ${stdout}`);
  assert(!stdout.includes('\x1b') && !stderr.includes('\x1b'));
  return { data: stdout.trim() ? JSON.parse(stdout) : null, stderr };
}
(async () => {
  const browser = await chromium.launch({ headless: true, ...(process.env.QA_CHROME_EXECUTABLE ? { executablePath: process.env.QA_CHROME_EXECUTABLE } : {}) });
  try {
    await test('CLI exact task cursor, result preview, cancellation and owner isolation', async () => {
      const first = (await cli(['task', 'list', '--limit', '1'])).data;
      const next = (await cli(['task', 'list', '--limit', '1', '--before', first.next_cursor.before, '--before-id', first.next_cursor.before_id])).data;
      assert.notEqual(first.data[0].id, next.data[0].id); assert.equal(first.data[0].updated_at, next.data[0].updated_at);
      const preview = (await cli(['task', 'result', first.data[0].id])).data; assert(preview.result_truncated); assert.equal(preview.result, null); assert.equal(preview.result_preview, 'TRUNCATED_PUBLIC_PREVIEW');
      await cli(['task', 'get', qa.task], { good: false, token: qa.otherToken });
      const cancel = (await cli(['task', 'cancel', qa.task])).data; assert.equal(cancel.status, 'cancel_requested');
      await until(async () => (await api(`/v1/mcp/tasks/${qa.task}`)).data.status === 'cancelled');
    });
    await test('CLI typed false and zero, missing field rejection, expiry, duplicate and non-TTY safety', async () => {
      await cli(['elicitation', 'answer', qa.forms.cli, '--action', 'accept', '--body', '{"count":0}'], { good: false });
      await cli(['elicitation', 'interact', qa.forms.cli], { good: false, input: '' });
      await cli(['elicitation', 'get', qa.forms.cli], { good: false, token: qa.otherToken });
      await cli(['elicitation', 'answer', qa.forms.cli, '--action', 'accept', '--body-file', '-'], { input: '{"confirm":false,"count":0,"choice":"a"}' });
      await cli(['elicitation', 'answer', qa.forms.cli, '--action', 'decline'], { good: false });
      await cli(['elicitation', 'answer', qa.forms.expired, '--action', 'accept', '--body', '{}'], { good: false });
      await cli(['elicitation', 'answer', qa.forms.cancel, '--action', 'cancel']);
      assert.equal((await api(`/v1/mcp/elicitations/${qa.forms.cancel}`)).data.status, 'cancelled');
    });
    await test('CLI skills verified read, unsupported distinction and safe connector status', async () => {
      const skills = (await cli(['skill', 'list', qa.skills])).data; assert(skills.supported);
      const read = (await cli(['skill', 'read', qa.skills, '--uri', skills.data[0].uri, '--resource', skills.data[0].resources[0].uri])).data; assert.equal(read.content, 'expected'); assert(read.untrusted);
      assert.equal((await cli(['skill', 'list', qa.unsupported])).data.supported, false);
      const servers = (await cli(['server', 'list'])).data.servers;
      assert(servers.every(s => s.url === undefined && s.command === undefined));
      await cli(['server', 'disable', qa.server], { good: false, token: qa.otherToken });
    });
    let uploaded;
    await test('CLI opaque file upload, bounded explicit download, no overwrite and owner checks', async () => {
      const source = path.join(scratch, 'public.bin'), output = path.join(scratch, 'chosen.bin'); fs.writeFileSync(source, Buffer.from([0, 1, 2, 3]));
      uploaded = (await cli(['file', 'upload', source])).data; assert.equal(uploaded.kind, 'file'); assert.equal(uploaded.status, 'ready');
      await cli(['file', 'get', uploaded.id], { good: false, token: qa.otherToken });
      await cli(['file', 'download', uploaded.id, '--output', output]); assert.deepEqual(fs.readFileSync(output), Buffer.from([0, 1, 2, 3]));
      await cli(['file', 'download', uploaded.id, '--output', output], { good: false }); assert.deepEqual(fs.readFileSync(output), Buffer.from([0, 1, 2, 3]));
      assert((await cli(['file', 'list', '--kind', 'file'])).data.data.some(f => f.id === uploaded.id));
    });
    await test('CLI transfer approval includes decision details and is sent once', async () => {
      const pending = (await cli(['approval', 'list'])).data.data; assert.equal(pending.length, 2);
      assert(pending.every(a => a.arguments.transfer_details.includes('another path') && !a.always_options.length));
      await cli(['approval', 'answer', pending[0].approval_id, '--decision', 'approve']);
      await cli(['approval', 'answer', pending[0].approval_id, '--decision', 'approve'], { good: false });
    });
    const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, reducedMotion: 'reduce', acceptDownloads: true });
    await context.route('https://example.test/**', route => route.fulfill({ status: 200, contentType: 'text/plain', body: 'Public fixture request page' }));
    page = await context.newPage(); const errors = pageErrors; page.on('pageerror', e => errors.push(e.message));
    await page.goto(qa.base); await page.evaluate(token => localStorage.setItem('harness.token', token), qa.token); await page.reload(); await page.locator('#shell').waitFor({ state: 'visible' });
    const top = () => page.locator('#modal-root > .modal-overlay').last().getByRole('dialog');
    const close = async () => top().getByRole('button', { name: 'Close', exact: true }).click();
    const closeAll = async () => { for (let i = 0; i < 10 && await page.locator('#modal-root > .modal-overlay').count(); i++) await close(); };
    const open = async (tab = 'Input requests') => { await closeAll(); await page.locator('#mcp-btn').click(); if (tab !== 'Input requests') await top().getByRole('button', { name: tab, exact: true }).click(); };
    const review = async name => { await open(); await top().locator('section').filter({ hasText: `Review ${name} fixture` }).getByRole('button', { name: 'Review request' }).click(); };
    await test('Chrome native form fields retain failed draft, optional absence and explicit false/zero', async () => {
      await review('web'); await top().getByRole('button', { name: 'Submit answers' }).click(); await top().getByText('Enter a number.', { exact: true }).waitFor();
      assert.equal(await top().getByRole('checkbox', { name: 'Confirm', exact: true }).isChecked(), false);
      await top().getByLabel('Count', { exact: true }).fill('0'); await top().getByLabel('Choice', { exact: true }).selectOption('a');
      await page.route(`**/v1/mcp/elicitations/${qa.forms.web}/answer`, async route => { await route.fulfill({ status: 400, contentType: 'application/json', body: '{"error":{"message":"Fixture validation error"}}' }); await page.unroute(`**/v1/mcp/elicitations/${qa.forms.web}/answer`); });
      await top().getByRole('button', { name: 'Submit answers' }).click(); await top().getByText('Fixture validation error').waitFor(); assert.equal(await top().getByLabel('Count', { exact: true }).inputValue(), '0');
      await top().getByRole('button', { name: 'Submit answers' }).click(); await until(async () => (await api(`/v1/mcp/elicitations/${qa.forms.web}`)).data.status === 'accepted');
      await until(async () => await top().getByRole('button', { name: 'Submit answers' }).isDisabled());
    });
    await test('Chrome decline, unsupported form and separate manual URL opening', async () => {
      await review('decline'); await top().getByRole('button', { name: 'Decline', exact: true }).click(); await until(async () => (await api(`/v1/mcp/elicitations/${qa.forms.decline}`)).data.status === 'declined');
      await review('unsupported'); await top().getByText(/Unsupported field/).waitFor(); assert(await top().getByRole('button', { name: 'Submit answers' }).isDisabled());
      await top().getByRole('button', { name: 'Cancel request' }).click();
      await review('url'); const popup = page.waitForEvent('popup'); await top().getByRole('link', { name: 'Open connector request' }).click(); const opened = await popup; await opened.close();
      assert.equal((await api(`/v1/mcp/elicitations/${qa.forms.url}`)).data.status, 'pending');
      await top().getByRole('button', { name: 'Cancel request' }).click();
    });
    await test('Chrome task preview, verified skills and external-content label', async () => {
      await open('Tasks'); await top().locator('section').filter({ hasText: 'large preview' }).first().getByRole('button', { name: 'Details' }).click(); await top().getByText('Result preview — truncated').waitFor(); await top().getByText('TRUNCATED_PUBLIC_PREVIEW').waitFor();
      await open('Skills'); await top().locator('section').filter({ hasText: qa.skillsName }).getByRole('button', { name: 'Browse skills' }).click(); await top().getByRole('button', { name: 'Read skill', exact: true }).click(); await top().getByText('expected', { exact: true }).waitFor(); await top().getByText(/External guidance/).waitFor();
      await open('Skills'); await top().locator('section').filter({ hasText: qa.unsupportedName }).getByRole('button', { name: 'Browse skills' }).click(); await top().getByText('This connector does not support remote skills.').waitFor();
    });
    await test('Chrome opaque import, download, attachment removal keeps stored file', async () => {
      await open('Files'); await top().getByLabel('Import file into Harness').setInputFiles({ name: 'browser.bin', mimeType: 'application/octet-stream', buffer: Buffer.from([4, 5, 6]) });
      const row = top().locator('section').filter({ hasText: 'browser.bin' }); await row.waitFor();
      const downloaded = page.waitForEvent('download'); await row.getByRole('button', { name: 'Download', exact: true }).click(); const download = await downloaded; const destination = path.join(scratch, 'browser-download.bin'); await download.saveAs(destination); assert.deepEqual(fs.readFileSync(destination), Buffer.from([4, 5, 6]));
      const file = (await api('/v1/files?kind=file')).data.data.find(f => f.name === 'browser.bin'); assert(file);
      await row.getByRole('button', { name: 'Attach to chat' }).click(); await page.locator('.attach-tray').getByText('browser.bin').waitFor(); await page.getByRole('button', { name: 'Remove browser.bin', exact: true }).click();
      assert.equal((await api(`/v1/files/${file.id}`)).status, 200);
    });
    await test('Chrome transfer approval shows names/sizes and same-origin details without always', async () => {
      await open('Approvals'); await top().getByText(/another path on the same host/).waitFor(); assert.equal(await top().getByRole('button', { name: /always/i }).count(), 0);
      await top().getByRole('button', { name: 'Deny', exact: true }).click(); await until(async () => (await api('/v1/approvals')).data.data.length === 0);
    });
    await test('Chrome connector enable/disable and 375px dark 200% keyboard layout', async () => {
      await open('Connectors'); let row = top().locator('section').filter({ hasText: qa.serverName }); await row.getByRole('button', { name: 'Disable', exact: true }).click(); await row.getByRole('button', { name: 'Enable', exact: true }).click();
      await page.setViewportSize({ width: 375, height: 900 }); await page.emulateMedia({ colorScheme: 'dark', reducedMotion: 'reduce' });
      await page.evaluate(() => { document.documentElement.style.fontSize = '200%'; });
      assert(await top().evaluate(el => el.scrollWidth <= el.clientWidth + 1));
      await page.keyboard.press('Tab'); assert(await top().evaluate(el => el.contains(document.activeElement)));
      if (process.env.MCP_QA_SCREENSHOT) await page.screenshot({ path: process.env.MCP_QA_SCREENSHOT, fullPage: true });
      await page.evaluate(() => { document.documentElement.style.fontSize = ''; }); await page.setViewportSize({ width: 1280, height: 900 });
    });
    await test('Chrome account switch closes drafts and stale 401 cannot clear replacement account', async () => {
      await review('switch'); await top().getByLabel('Count', { exact: true }).fill('2');
      let release; const held = new Promise(r => release = r); let intercepted = false;
      await page.route('**/v1/mcp/tasks?*', async route => { intercepted = true; await held; await route.fulfill({ status: 401, contentType: 'application/json', body: '{"error":{"message":"old session"}}' }); });
      await close(); await top().getByRole('button', { name: 'Tasks', exact: true }).click(); await until(() => intercepted);
      await page.evaluate(async token => { const api = await import('/api.js'); api.setToken(token); }, qa.otherToken); release(); await wait(150);
      assert.equal(await page.locator('#modal-root > .modal-overlay').count(), 0); assert.equal(await page.evaluate(() => localStorage.getItem('harness.token')), qa.otherToken);
      await page.unroute('**/v1/mcp/tasks?*'); await page.reload(); await page.locator('#shell').waitFor({ state: 'visible' }); await page.locator('#mcp-btn').click(); await top().getByText('No pending input requests.').waitFor();
      assert.equal((await api(`/v1/mcp/elicitations/${qa.forms.switch}`)).data.status, 'pending');
    });
    await test('CLI delete and revoked connector/owner access remain server-authoritative', async () => {
      await cli(['file', 'delete', uploaded.id]); await cli(['file', 'get', uploaded.id], { good: false });
      await cli(['server', 'disable', qa.server]); await cli(['server', 'enable', qa.server]); await cli(['server', 'delete', qa.server]); await cli(['server', 'get', qa.server], { good: false });
    });
    assert.deepEqual(errors, []); console.log(`MCP client contracts: ${reports.length} passed`);
    await context.close();
  } finally { await browser.close(); fs.rmSync(scratch, { recursive: true, force: true }); }
})().catch(error => { console.error(error.stack); process.exitCode = 1; });
