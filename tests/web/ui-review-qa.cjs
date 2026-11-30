// Focused browser regressions against local mock endpoints; no server/provider calls.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const { chromium } = require(process.env.QA_PLAYWRIGHT_MODULE || 'playwright');
const web = path.resolve(__dirname, '../../web');
const server = http.createServer((req, res) => {
  const name = new URL(req.url, 'http://localhost').pathname;
  if (name === '/fixture.html') { res.setHeader('Content-Type', 'text/html'); res.end('<!doctype html><html><head><link rel="stylesheet" href="/app.css"><link rel="stylesheet" href="/workspace.css"></head><body><div id="app"><main><button id="invoker">Open</button></main><div id="toast-stack"></div><div id="modal-root" hidden></div></div></body></html>'); return; }
  const file = path.resolve(web, '.' + (name === '/' ? '/index.html' : name));
  if (!file.startsWith(web + path.sep) || !fs.existsSync(file) || !fs.statSync(file).isFile()) { res.writeHead(404).end(); return; }
  res.setHeader('Content-Type', file.endsWith('.js') ? 'text/javascript' : file.endsWith('.css') ? 'text/css' : file.endsWith('.html') ? 'text/html' : 'application/octet-stream');
  fs.createReadStream(file).pipe(res);
});
const wait = ms => new Promise(r => setTimeout(r, ms));
const until = async predicate => { for (let i = 0; i < 100; i++) { if (await predicate()) return; await wait(50); } throw new Error('Condition did not settle'); };
const ship = () => ({ id: 's1', title: 'Old title', body: 'Old description', base_branch: 'main', head_branch: 'feature', head_revision: 'abc123', status: 'ready', repo: 'fixture/repo' });
const meeting = () => ({ id: 'm1', title: 'Fixture meeting', status: 'stopped', notes: 'Saved notes', action_items: '', notes_revision: 0, transcript_revision: 0 });
let browser, base;
async function fixture(handler = () => undefined, full = false) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  await context.addInitScript(() => { if (!localStorage.getItem('harness.token')) localStorage.setItem('harness.token', 'fixture-alice'); });
  const calls = [], errors = [];
  await context.route('**/v1/**', async route => {
    const req = route.request(), url = new URL(req.url());
    const call = { path: url.pathname, url, method: req.method(), body: req.postDataJSON(), token: req.headers().authorization, lastEventId: req.headers()['last-event-id'], route };
    calls.push(call);
    try {
      const supplied = await handler(call);
      if (supplied?.abort) { await route.abort('failed'); return; }
      if (supplied?.sse) { await route.fulfill({ contentType: 'text/event-stream', body: supplied.sse }); return; }
      const status = typeof supplied?.status === 'number' ? supplied.status : 200;
      let data = typeof supplied?.status === 'number' ? supplied.data : supplied;
      if (data === undefined) {
        if (call.path === '/v1/me') data = { user: { id: call.token?.includes('bob') ? 'bob' : 'alice', name: 'Fixture user', email: 'fixture@example.test', role: 'admin' } };
        else if (call.path === '/v1/models') data = { data: [{ id: 'fixture-model' }], default: 'fixture-model' };
        else if (call.path === '/v1/autonomy') data = { autonomy: {}, defaults: { job: {} } };
        else if (call.path === '/v1/schedules/preview') data = { next_local: ['2027-01-01 09:00'] };
        else if (call.path === '/v1/events') { await route.fulfill({ contentType: 'text/event-stream', body: ': fixture\n\n' }); return; }
        else data = { data: [] };
      }
      await route.fulfill({ status, contentType: 'application/json', body: JSON.stringify(data) });
    } catch (error) { if (!String(error).includes('Target page, context or browser has been closed')) errors.push(error); }
  });
  const page = await context.newPage(); page.on('pageerror', error => errors.push(error));
  await page.goto(base + (full ? '/' : '/fixture.html'));
  if (full) await page.locator('#shell').waitFor({ state: 'visible' });
  return { context, page, calls, errors, async close() { await context.close(); assert.deepEqual(errors.map(String), []); } };
}
async function run(name, fn) { await fn(); console.log('PASS ' + name); }
(async () => {
  await new Promise(r => server.listen(0, '127.0.0.1', r)); base = `http://127.0.0.1:${server.address().port}`;
  browser = await chromium.launch({ headless: true, ...(process.env.QA_CHROME_EXECUTABLE ? { executablePath: process.env.QA_CHROME_EXECUTABLE } : {}) });
  try {
    await run('modal trailing disclosure is reachable and account teardown restores background', async () => {
      const f = await fixture();
      await f.page.evaluate(async () => { const { h, openModal } = await import('/ui.js'); document.querySelector('#invoker').focus(); openModal({ title: 'Details', content: h('div', {}, h('button', { text: 'Last button' }), h('details', {}, h('summary', { text: 'Included sources' }), 'Evidence')) }); });
      await f.page.getByRole('button', { name: 'Last button' }).focus(); await f.page.keyboard.press('Tab');
      assert.equal(await f.page.evaluate(() => document.activeElement.textContent), 'Included sources');
      await f.page.keyboard.press('Enter'); assert(await f.page.locator('details').evaluate(n => n.open));
      await f.page.evaluate(async () => (await import('/ui.js')).closeAllModals());
      assert.equal(await f.page.locator('main').evaluate(n => n.inert), false);
      assert.equal(await f.page.evaluate(() => document.activeElement.id), 'invoker'); await f.close();
    });
    await run('cross-tab account change clears old drafts, dialogs and current conversation', async () => {
      const f = await fixture(undefined, true);
      await f.page.locator('#composer-input').fill('Alice private draft');
      await f.page.locator('.workspace-nav > summary').click(); await f.page.getByRole('button', { name: 'Scheduled jobs', exact: true }).click();
      await f.page.getByRole('dialog', { name: 'Scheduled jobs' }).getByLabel('Name', { exact: true }).fill('Alice job');
      const other = await f.context.newPage(); await other.goto(base + '/fixture.html');
      await other.evaluate(async () => (await import('/api.js')).setToken('fixture-bob'));
      await until(async () => (await f.page.locator('[role=dialog]').count()) === 0);
      await f.page.locator('#shell').waitFor({ state: 'visible' });
      assert.equal(await f.page.locator('#composer-input').inputValue(), '');
      assert.equal(await f.page.evaluate(() => localStorage.getItem('harness.token')), 'fixture-bob');
      await f.page.getByRole('button', { name: 'Scheduled jobs', exact: true }).click();
      assert.equal(await f.page.getByRole('dialog', { name: 'Scheduled jobs' }).getByLabel('Name', { exact: true }).inputValue(), '');
      assert(!f.calls.some(c => c.method === 'POST' && c.path === '/v1/schedules')); await f.close();
    });
    await run('expired session closes knowledge modal and makes sign-in reachable', async () => {
      const f = await fixture(c => c.path === '/v1/knowledge' ? { status: 401, data: { error: { message: 'Expired' } } } : undefined, true);
      await f.page.locator('.workspace-nav > summary').click(); await f.page.getByRole('button', { name: 'Knowledge', exact: true }).click();
      await f.page.locator('#auth-screen').waitFor({ state: 'visible' });
      assert.equal(await f.page.locator('[role=dialog]').count(), 0);
      assert.equal(await f.page.locator('#auth-screen').evaluate(n => n.inert), false);
      await f.page.locator('#auth-email').fill('new@example.test'); await f.close();
    });
    await run('publishing saves draft then confirms and sends exact saved snapshot', async () => {
      let row = ship();
      const f = await fixture(c => {
        if (c.path === '/v1/ship') return { data: [row] };
        if (c.path === '/v1/ship/s1' && c.method === 'PATCH') { row = { ...row, ...c.body, title: c.body.title.trim() }; return row; }
        if (c.path === '/v1/ship/s1') return row;
        if (c.path.endsWith('/publish')) { assert.deepEqual(c.body, { expected_head: row.head_revision, expected_title: row.title, expected_body: row.body, expected_base_branch: row.base_branch }); row.status = 'published'; return row; }
      });
      await f.page.evaluate(async () => (await import('/ship.js')).openShip());
      await f.page.getByRole('button', { name: 'Review Old title' }).click();
      await f.page.getByLabel('Pull-request title').fill(' New reviewed title '); await f.page.getByLabel('Description (Markdown supported)').fill('Reviewed body');
      await f.page.getByRole('button', { name: 'Publish pull request', exact: true }).click();
      const confirm = f.page.getByRole('dialog', { name: 'Publish this pull request?' }); await confirm.waitFor();
      assert(await confirm.getByText('Reviewed body', { exact: true }).isVisible()); assert(!f.calls.some(c => c.path.endsWith('/publish')));
      await confirm.getByRole('button', { name: 'Publish', exact: true }).click(); await until(() => f.calls.some(c => c.path.endsWith('/publish')));
      assert.equal(row.title, 'New reviewed title'); await f.close();
    });
    await run('failed Ship save retains the draft and never publishes', async () => {
      const f = await fixture(c => c.path === '/v1/ship' ? { data: [ship()] } : c.path === '/v1/ship/s1' ? (c.method === 'PATCH' ? { status: 503, data: { error: { message: 'Save failed; reconnect and retry' } } } : ship()) : undefined);
      await f.page.evaluate(async () => (await import('/ship.js')).openShip()); await f.page.getByRole('button', { name: 'Review Old title' }).click();
      await f.page.getByLabel('Pull-request title').fill('Keep this unsaved title'); await f.page.getByRole('button', { name: 'Publish pull request', exact: true }).click();
      await f.page.getByRole('alert').filter({ hasText: 'Save failed' }).waitFor();
      assert.equal(await f.page.getByLabel('Pull-request title').inputValue(), 'Keep this unsaved title');
      assert(!f.calls.some(c => c.path.endsWith('/publish'))); await f.close();
    });
    await run('Ship poll failure offers recovery and closing stops polling', async () => {
      let reads = 0;
      const f = await fixture(c => c.path === '/v1/ship' ? { data: [ship()] } : c.path === '/v1/ship/s1' ? (++reads > 1 ? { abort: true } : { ...ship(), status: 'preparing' }) : undefined);
      await f.page.evaluate(async () => (await import('/ship.js')).openShip()); await f.page.getByRole('button', { name: 'Review Old title' }).click();
      await f.page.getByRole('button', { name: 'Retry status' }).waitFor();
      await f.page.getByRole('button', { name: 'Close', exact: true }).click(); const before = reads; await wait(2200); assert.equal(reads, before); await f.close();
    });
    await run('knowledge status polling preserves drafts and Cancel never deletes', async () => {
      let reads = 0;
      const kb = { id: 'k1', owner_id: 'alice', name: 'Knowledge fixture', description: 'Saved', access: {} };
      const f = await fixture(c => c.path === '/v1/knowledge' ? { data: [kb] } : c.path === '/v1/knowledge/k1' ? { knowledge: kb, shares: [], files: [{ id: 'file1', name: 'Public fixture.txt', status: ++reads > 1 ? 'ready' : 'processing', size_bytes: 5 }] } : undefined);
      await f.page.evaluate(async () => (await import('/knowledge.js')).openKnowledge({ user: { id: 'alice' } }));
      await f.page.getByRole('button', { name: 'Knowledge fixture' }).click(); await f.page.getByLabel('Description', { exact: true }).fill('Unsaved private draft');
      await until(() => reads > 1); assert.equal(await f.page.getByLabel('Description', { exact: true }).inputValue(), 'Unsaved private draft');
      await f.page.getByRole('button', { name: 'Delete knowledge base' }).click(); await f.page.getByRole('button', { name: 'Cancel', exact: true }).click();
      assert(!f.calls.some(c => c.method === 'DELETE')); await f.close();
    });
    await run('meeting Escape preserves draft, then Save and close persists it', async () => {
      let row = meeting();
      const f = await fixture(c => c.path === '/v1/meetings' ? { data: [row] } : c.path === '/v1/meetings/m1' ? (c.method === 'PATCH' ? { meeting: row = { ...row, ...c.body, notes_revision: 1 } } : { meeting: row, segments: [] }) : undefined);
      await f.page.evaluate(async () => (await import('/meetings.js')).openMeetings()); await f.page.getByRole('button', { name: /Fixture meeting/ }).click();
      await f.page.getByLabel('Markdown notes', { exact: true }).fill('Important draft'); await f.page.keyboard.press('Escape');
      await f.page.getByRole('button', { name: 'Keep editing' }).click(); assert.equal(await f.page.getByLabel('Markdown notes', { exact: true }).inputValue(), 'Important draft');
      await f.page.keyboard.press('Escape'); await f.page.getByRole('button', { name: 'Save changes', exact: true }).click();
      await until(async () => (await f.page.locator('[role=dialog]').count()) === 0); assert.equal(row.notes, 'Important draft'); await f.close();
    });
    await run('whiteboard repeated arrows and Tab retain keyboard focus', async () => {
      const f = await fixture();
      await f.page.evaluate(async () => { const { WhiteboardEditor } = await import('/whiteboard.js'); const host = document.createElement('div'); host.style.height = '600px'; document.querySelector('main').append(host); window.board = new WhiteboardEditor(host, { elements: ['a','b'].map((id,i) => ({ id, type: 'note', text: id, x: i*300, y: 0, width: 200, height: 100, color: '#ffffff' })), connectors: [] }, { canEdit: true, onChange() {} }); });
      await f.page.locator('[data-id="a"]').focus(); await f.page.keyboard.press('ArrowRight'); await f.page.keyboard.press('ArrowRight');
      assert.equal(await f.page.evaluate(() => window.board.document.elements[0].x), 20); assert.equal(await f.page.evaluate(() => document.activeElement.dataset.id), 'a');
      await f.page.keyboard.press('Tab'); assert.equal(await f.page.evaluate(() => document.activeElement.dataset.id), 'b'); await f.close();
    });
    await run('Inbox and job history can open conversations with the keyboard', async () => {
      const f = await fixture(c => c.path === '/v1/inbox' ? { data: [{ id: 'i1', title: 'Inbox fixture', conversation_id: 'c1' }] } : c.path === '/v1/schedules' ? { data: [{ id: 'j1', name: 'Job fixture', kind: 'cron', expr: '0 9 * * *' }] } : c.path === '/v1/schedules/j1/runs' ? { data: [{ conversation_id: 'c2', status: 'completed' }] } : undefined);
      await f.page.evaluate(async () => (await import('/autonomy.js')).openInbox({ onOpenConversation: id => window.opened = id }));
      await f.page.getByRole('button', { name: 'Open conversation' }).focus(); await f.page.keyboard.press('Enter'); await until(async () => (await f.page.evaluate(() => window.opened)) === 'c1');
      await f.page.evaluate(async () => (await import('/autonomy.js')).openJobs({ onOpenConversation: id => window.opened = id }));
      await f.page.getByRole('button', { name: 'History', exact: true }).click(); await f.page.getByRole('button', { name: 'Open conversation' }).focus(); await f.page.keyboard.press('Enter');
      await until(async () => (await f.page.evaluate(() => window.opened)) === 'c2'); await f.close();
    });
    await run('Activity changing filters supersedes an in-flight read', async () => {
      let release;
      const f = await fixture(async c => { if (c.path === '/v1/activity') { if (!c.url.searchParams.get('source')) await new Promise(r => release = r); return { data: [{ title: c.url.searchParams.get('source') ? 'Chat result' : 'Wrong old result', source: 'chat', status: 'completed' }] }; } });
      await f.page.evaluate(async () => (await import('/activity.js')).openActivity()); await until(() => !!release);
      await f.page.getByLabel('Filter by source').selectOption('chat'); await f.page.getByText('Chat result', { exact: true }).waitFor(); release(); await wait(150);
      assert.equal(await f.page.getByText('Wrong old result', { exact: true }).count(), 0); await f.close();
    });
    await run('MCP mutation error stays visible through polling and files paginate', async () => {
      const f = await fixture(c => c.path === '/v1/approvals' ? { data: [{ summary: 'Fixture approval', run_id: 'r1', approval_id: 'a1', arguments: {} }] } : c.path.includes('/approvals/a1') ? { status: 503, data: { error: { message: 'Approval failed; retry when connected' } } } : c.path === '/v1/files' ? { data: [{ id: c.url.searchParams.has('before') ? 'f2' : 'f1', name: c.url.searchParams.has('before') ? 'Second file' : 'First file', status: 'ready' }], next_before: c.url.searchParams.has('before') ? null : '2026-11-01T00:00:00Z' } : undefined);
      await f.page.evaluate(async () => (await import('/mcp.js')).openMcp({ initial: 'Approvals' }));
      await f.page.getByRole('button', { name: 'Approve once' }).click(); await f.page.getByRole('alert').filter({ hasText: 'Approval failed' }).waitFor(); await wait(4200);
      assert(await f.page.getByRole('alert').filter({ hasText: 'Approval failed' }).isVisible());
      await f.page.getByRole('button', { name: 'Files', exact: true }).click(); await f.page.getByRole('button', { name: 'Load more' }).click();
      await f.page.getByRole('heading', { name: 'Second file' }).waitFor();
      assert(await f.page.getByRole('heading', { name: 'First file' }).isVisible()); assert(await f.page.getByRole('heading', { name: 'Second file' }).isVisible()); await f.close();
    });
    await run('beginner schedule creates exact daily expression without exposing admin emergency controls', async () => {
      const f = await fixture(); await f.page.evaluate(async () => (await import('/autonomy.js')).openJobs({ user: { role: 'admin' } }));
      await f.page.getByLabel('Name', { exact: true }).fill('Morning check'); await f.page.getByLabel('Time', { exact: true }).fill('09:30'); await f.page.getByLabel('What should Harness do?', { exact: true }).fill('Summarize my plan');
      assert.equal(await f.page.getByRole('button', { name: 'Stop work for every user' }).isVisible(), false);
      await f.page.getByRole('button', { name: 'Create job', exact: true }).click(); await until(() => f.calls.some(c => c.path === '/v1/schedules' && c.method === 'POST'));
      const body = f.calls.find(c => c.path === '/v1/schedules' && c.method === 'POST').body; assert.equal(body.expr, '30 9 * * *'); assert.equal(body.kind, 'cron'); await f.close();
    });
    await run('meeting proposal has readable literal summary and read-only visual preview', async () => {
      const document = { elements: [{ id: 'n1', type: 'note', text: '<script>literal text</script>', x: 0, y: 0, width: 250, height: 120, color: '#ffffff' }], connectors: [] };
      const proposal = { id: 'p1', title: 'Decision board', kind: 'whiteboard', state: 'pending', can_apply: true, operations: [{ op: 'board_put', collection: 'elements', value: document.elements[0] }], preview_document: document, content_hash: 'fixture-hash' };
      const f = await fixture(c => c.path === '/v1/meetings/m1' ? { meeting: meeting() } : c.path === '/v1/meetings/m1/proposals' ? { data: [proposal] } : c.path === '/v1/meetings/m1/proposals/p1' ? { proposal } : undefined);
      await f.page.evaluate(async () => (await import('/meeting-proposals.js')).openMeetingProposals({ meetingId: 'm1' })); await f.page.getByRole('button', { name: 'Review proposal' }).click();
      await f.page.getByText('Set note: <script>literal text</script>', { exact: true }).waitFor();
      assert(await f.page.getByText('Set note: <script>literal text</script>', { exact: true }).isVisible()); assert.equal(await f.page.locator('.proposal-preview [data-id="n1"]').count(), 1);
      assert.equal(await f.page.locator('.proposal-preview script').count(), 0); assert.equal(await f.page.getByRole('button', { name: '+ Note', exact: true }).isEnabled(), false); await f.close();
    });
    await run('advisor off hides configuration and still permits disabling with no models', async () => {
      const f = await fixture(c => c.path === '/v1/advisor/settings' ? { enabled: false, max_tokens: 2048 } : undefined);
      await f.page.evaluate(async () => { document.querySelector('main').append((await import('/advisor.js')).advisorSection()); });
      await f.page.getByLabel('Enable second opinions').waitFor(); assert.equal(await f.page.getByLabel('Advisor model').isVisible(), false);
      assert(await f.page.getByRole('button', { name: 'Save', exact: true }).isEnabled()); await f.close();
    });
    await run('mobile workspace navigation retains labelled features and an accessible Close button', async () => {
      const f = await fixture(undefined, true); await f.page.locator('.workspace-nav > summary').click();
      await f.page.locator('.workspace-advanced > summary').click();
      await f.page.setViewportSize({ width: 390, height: 844 });
      await f.page.getByRole('button', { name: 'Open sidebar' }).click();
      for (const name of ['Artifacts', 'Meetings', 'Plan', 'Captures', 'Knowledge', 'Scheduled jobs', 'Activity', 'Connectors & requests', 'Publish changes']) assert(await f.page.getByRole('button', { name, exact: true }).isVisible());
      const close = f.page.locator('#close-drawer'); assert.equal(await close.textContent(), 'Close sidebar'); assert((await close.boundingBox()).height >= 44);
      assert(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
      for (const height of [844, 520]) {
        await f.page.setViewportSize({ width: 390, height });
        await f.page.locator('#search').focus();
        const geometry = await f.page.evaluate(() => Object.fromEntries(['close-drawer', 'new-chat', 'search', 'conversation-list'].map(id => { const r = document.getElementById(id).getBoundingClientRect(); return [id, { top: r.top, bottom: r.bottom, height: r.height }]; })));
        for (const [id, r] of Object.entries(geometry)) assert(r.top >= 0 && r.bottom <= height && r.height >= 44, `${id} stays reachable at ${height}px: ${JSON.stringify(r)}`);
        assert.equal(await f.page.evaluate(() => scrollY), 0);
      }
      await close.click(); assert.equal(await f.page.getByRole('button', { name: 'Open sidebar' }).getAttribute('aria-expanded'), 'false');
      assert.equal(await f.page.evaluate(() => document.activeElement.id), 'menu-btn'); await f.close();
    });
    await run('an existing cross-client run is followed, approved and cancelled without a second send', async () => {
      const id = '00000000-0000-4000-8000-000000000001'; let cancelled = false, approved = false;
      const conversation = { id, title: 'Shared active conversation', model: 'fixture-model' };
      const assistant = { id: 'a1', role: 'assistant', content: 'Previous partial content', status: 'streaming', conversation_id: id };
      const event = (id, event, data) => `id: ${id}\nevent: ${event}\ndata: ${JSON.stringify(data)}\n\n`;
      const f = await fixture(c => {
        if (c.path === '/v1/conversations') return { data: [conversation] };
        if (c.path === `/v1/conversations/${id}`) return { conversation, messages: [{ ...assistant, status: cancelled ? 'cancelled' : 'streaming' }], active_run_id: cancelled ? null : 'r1' };
        if (c.path === '/v1/events') return { sse: event(1, 'hello', { active_runs: cancelled ? [] : [{ conversation_id: id, run_id: 'r1' }], approvals: approved ? [] : [{ conversation_id: id, run_id: 'r1', approval_id: 'approval1', summary: 'Read fixture workspace', tool: 'read_file', arguments: { path: 'public.txt' } }] }) };
        if (c.path === '/v1/runs/r1/events') return { sse: cancelled ? event(3, 'run.ended', { status: 'cancelled' }) : event(1, 'message.created', { run_id: 'r1', assistant_message_id: 'a1' }) + event(2, 'message.delta', { text: 'From existing run' }) };
        if (c.path === '/v1/runs/r1/approvals/approval1') { approved = true; assert.equal(c.body.decision, 'approve'); return {}; }
        if (c.path === '/v1/runs/r1/cancel') { cancelled = true; return {}; }
      }, true);
      await f.page.evaluate(id => { location.hash = 'c=' + id; }, id);
      await f.page.getByText('From existing run', { exact: true }).waitFor();
      assert.equal(f.calls.find(c => c.path === '/v1/runs/r1/events').lastEventId, '0');
      await f.page.getByRole('button', { name: 'Approve', exact: true }).click(); await until(() => approved);
      await f.page.getByRole('button', { name: 'Stop', exact: true }).click(); await until(() => cancelled);
      await f.page.getByRole('button', { name: 'Stop', exact: true }).waitFor({ state: 'hidden' });
      assert(!f.calls.some(c => c.method === 'POST' && (c.path.endsWith('/messages') || c.path === '/v1/conversations')));
      assert.equal(f.calls.filter(c => c.path === '/v1/runs/r1/cancel').length, 1); await f.close();
    });
    await run('project conflict keeps the draft until the latest revision is explicitly reviewed', async () => {
      let project={id:'p1',name:'Demo',kind:'sandbox',revision:1,map_freshness:'partial',archived:false,execution:{state:'ready'},workspace_root:'/workspace/projects/p1'};
      const f=await fixture(c=>{
        if(c.path==='/v1/projects')return {data:[project],capabilities:{sandbox:{available:true}}};
        if(c.path==='/v1/projects/p1/map')return {project,nodes:[{id:'core',kind:'core',label:'Core',basis:'declared',freshness:'declared'}],edges:[],complete:false};
        if(c.path==='/v1/projects/p1'&&c.method==='PATCH'){
          if(c.body.expected_revision!==project.revision)return {status:409,data:{error:{message:'Project changed'}}};
          project={...project,...c.body,revision:project.revision+1};return project;
        }
      });
      await f.page.evaluate(async()=> (await import('/projects.js')).openProjects({}));
      await f.page.getByRole('button',{name:'Demo',exact:true}).click();
      await f.page.getByRole('button',{name:'Rename',exact:true}).click();
      await f.page.getByLabel('Name',{exact:true}).fill('My draft');project={...project,name:'Other client',revision:2};
      await f.page.getByRole('button',{name:'Save changes',exact:true}).click();
      await f.page.getByRole('button',{name:'Review latest project',exact:true}).click();
      assert.equal(await f.page.getByLabel('Name',{exact:true}).inputValue(),'My draft');
      assert.equal(f.calls.filter(c=>c.method==='PATCH').length,1);
      await f.page.getByRole('button',{name:'Use this revision for my draft',exact:true}).click();
      assert.equal(f.calls.filter(c=>c.method==='PATCH').length,1);
      await f.page.getByRole('button',{name:'Save changes',exact:true}).click();
      await f.page.getByRole('heading',{name:'My draft',exact:true}).waitFor();
      assert.equal(project.revision,3);await f.close();
    });
    console.log('PASS all focused browser regressions (mock endpoints; no provider calls)');
  } finally { await browser.close(); await new Promise(r => server.close(r)); }
})().catch(error => { console.error(error); process.exitCode = 1; });
