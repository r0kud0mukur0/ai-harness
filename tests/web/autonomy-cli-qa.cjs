// Actual CLI subprocesses against verified autonomy HTTP shapes. No engine calls.
const assert = require('node:assert/strict');
const http = require('node:http');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const binary = process.env.HARNESS_CLI_PATH || path.resolve(__dirname, '../../target/debug/harness-cli' + (process.platform === 'win32' ? '.exe' : ''));
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'autonomy-cli-'));
const id = '00000000-0000-4000-8000-000000000001';
const childID = '00000000-0000-4000-8000-000000000002';
const pending = [], requests = [];
let fixtureError;
const server = http.createServer(async (req, res) => {
  try {
    let text = ''; for await (const bytes of req) text += bytes;
    const request = { method: req.method, path: req.url, body: text ? JSON.parse(text) : null };
    requests.push(request);
    assert.equal(req.headers.authorization, 'Bearer fixture-autonomy');
    assert.equal(req.headers['cf-access-client-secret'], 'fixture-only-secret');
    const expected = pending.shift(); assert(expected, 'Unexpected HTTP request');
    assert.deepEqual(request, expected.request);
    res.writeHead(expected.status, { 'Content-Type': 'application/json', ...(expected.headers || {}) });
    res.end(expected.response === undefined ? '' : JSON.stringify(expected.response));
  } catch (error) {
    fixtureError = error; res.writeHead(500); res.end(JSON.stringify({ error: { message: 'Fixture mismatch' } }));
  }
});
async function cli(args, { input = '', fail = false, json = true } = {}) {
  const env = { ...process.env, HARNESS_URL: `http://127.0.0.1:${server.address().port}`, HARNESS_TOKEN: 'fixture-autonomy', CF_ACCESS_CLIENT_ID: 'fixture-only-id', CF_ACCESS_CLIENT_SECRET: 'fixture-only-secret', APPDATA: temp, XDG_CONFIG_HOME: temp, NO_COLOR: '1' };
  const proc = spawn(binary, [...args, ...(json ? ['--json'] : [])], { env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
  let out = '', err = '';
  proc.stdout.on('data', b => out += b); proc.stderr.on('data', b => err += b);
  proc.stdin.on('error', e => { if (e.code !== 'EPIPE') fixtureError = e; });
  proc.stdin.end(input);
  const timer = setTimeout(() => proc.kill(), 15_000);
  const code = await new Promise((resolve, reject) => { proc.on('error', reject); proc.on('close', resolve); });
  clearTimeout(timer);
  if (fixtureError) throw fixtureError;
  assert.equal(code === 0, !fail, `${args.slice(0, 3).join(' ')}: ${err}`);
  assert(!out.includes('\x1b') && !err.includes('\x1b'));
  assert(!out.includes('fixture-only-secret') && !err.includes('fixture-only-secret'));
  if (fail) assert.equal(out, '', 'Errors must stay on stderr');
  return { out, err, data: !fail && json ? JSON.parse(out) : undefined };
}
async function expect(args, method, route, body, response, options = {}) {
  const before = requests.length;
  pending.push({ request: { method, path: route, body }, response, status: options.status || 200, headers: options.headers });
  const result = await cli(args, options);
  assert.equal(pending.length, 0); assert.equal(requests.length, before + 1, 'One request, no retries');
  return result;
}
async function invalid(args, input = '') {
  const count = requests.length; const result = await cli(args, { input, fail: true });
  assert.equal(requests.length, count, 'Invalid input must not reach HTTP'); return result;
}
async function test(name, fn) { await fn(); console.log(`PASS ${name}`); }
const schedule = { id, name: 'Check inbox', kind: 'interval', expr: '1h', tz: 'UTC', prompt: 'Summarize', enabled: true, notify: false, model: null, max_steps: null, max_tokens: 1000, max_seconds: null, upcoming: ['2026-11-28T03:00:00Z'] };
const status = { autonomy: { paused: false, global_paused: false, daily_tokens: 150000, used_tokens_today: 20, reserved_tokens_today: 50, daily_runs: 25, runs_today: 1, reserved_runs_today: 1 }, active_runs: 1, defaults: { tz: 'UTC' } };
(async () => {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    await test('four top-level families and detailed range help', async () => {
      const help = await cli(['--help'], { json: false });
      for (const name of ['job', 'inbox', 'autonomy', 'subagent']) assert(help.out.includes(name));
      const create = await cli(['job', 'create', '--help'], { json: false }); assert.match(create.out, /2,000,000/); assert.match(create.out, /86,400/);
      const kill = await cli(['autonomy', 'kill', '--help'], { json: false }); assert.match(kill.out, /--global/); assert.match(kill.out, /ALL/);
    });
    await test('job list/get wrappers, text details and untouched JSON', async () => {
      assert.deepEqual((await expect(['job', 'list'], 'GET', '/v1/schedules', null, { data: [schedule] })).data, { data: [schedule] });
      const text = await expect(['job', 'get', id], 'GET', `/v1/schedules/${id}`, null, { schedule, runs: [] }, { json: false });
      assert.match(text.out, /schedule:/); assert.match(text.out, /prompt: Summarize/); assert(!text.out.startsWith('{'));
      const empty = await expect(['job', 'list'], 'GET', '/v1/schedules', null, { data: [] }, { json: false }); assert.match(empty.out, /No items/);
    });
    await test('job create names, false booleans and nullable defaults', async () => {
      const args = ['job', 'create', '--name', 'Check inbox', '--kind', 'interval', '--expr', '1h', '--prompt', 'Summarize', '--notify', 'false', '--enabled', 'false', '--max-tokens', '100', '--clear', 'model'];
      await expect(args, 'POST', '/v1/schedules', { name: 'Check inbox', kind: 'interval', expr: '1h', prompt: 'Summarize', notify: false, enabled: false, max_tokens: 100, model: null }, schedule, { status: 201 });
    });
    await test('job patch stdin, named precedence, omission and explicit null', async () => {
      await expect(['job', 'update', id, '--file', '-', '--name', 'Named', '--notify', 'false', '--clear', 'max_seconds'], 'PATCH', `/v1/schedules/${id}`, { name: 'Named', notify: false, model: null, max_seconds: null }, schedule, { input: '{"name":"JSON","model":null}' });
      await expect(['job', 'update', id, '--enabled', 'false'], 'PATCH', `/v1/schedules/${id}`, { enabled: false }, schedule);
      await invalid(['job', 'update', id, '--body', '{"model":"m"}', '--clear', 'model']);
      await invalid(['job', 'update', id, '--body', '{"model":null}', '--model', 'm']);
      await invalid(['job', 'update', id, '--max-steps', '2', '--clear', 'max_steps']);
    });
    await test('job validation rejects malformed fields, ranges and excessive input before HTTP', async () => {
      for (const body of ['[]', '{', '{"unknown":1}', '{"enabled":null}', '{"notify":"false"}', '{"max_steps":0}', '{"max_steps":51}', '{"max_tokens":99}', '{"max_tokens":2000001}', '{"max_seconds":9}', '{"max_seconds":86401}', '{"max_steps":1.5}', '{"max_steps":"2"}', '{"name":" "}', '{}']) await invalid(['job', 'update', id, '--file', '-'], body);
      await invalid(['job', 'create', '--name', 'Missing']);
      await invalid(['job', 'update', '../admin', '--name', 'Bad']);
      await invalid(['job', 'update', id, '--file', '-'], 'x'.repeat(2 * 1024 * 1024 + 1));
      await invalid(['job', 'update', id, '--file', '-', '--prompt-file', '-'], '{}');
      await invalid(['job', 'update', id, '--prompt-file', '-'], 'é'.repeat(10001));
      await invalid(['job', 'update', id, '--prompt-file', '-'], Buffer.from([0xff]));
    });
    await test('bounded disk JSON and prompt files preserve UTF-8', async () => {
      const bodyFile = path.join(temp, 'job.json'), promptFile = path.join(temp, 'prompt.txt');
      fs.writeFileSync(bodyFile, '{"name":"File job","kind":"cron","expr":"0 8 * * *"}'); fs.writeFileSync(promptFile, 'Check café');
      await expect(['job', 'create', '--file', bodyFile, '--prompt-file', promptFile], 'POST', '/v1/schedules', { name: 'File job', kind: 'cron', expr: '0 8 * * *', prompt: 'Check café' }, schedule);
      fs.writeFileSync(bodyFile, 'x'.repeat(2 * 1024 * 1024 + 1)); await invalid(['job', 'update', id, '--file', bodyFile]);
      assert.equal(fs.readFileSync(promptFile, 'utf8'), 'Check café');
    });
    await test('preview/run/history exact paths and enabled pause/resume', async () => {
      const preview = { next: ['2026-11-28T03:00:00Z'], next_local: ['Sat 2026-11-28 03:00 UTC'], tz: 'UTC' };
      await expect(['job', 'preview', '--kind', 'once', '--expr', '2026-11-28T03:00:00Z', '--tz', 'UTC'], 'POST', '/v1/schedules/preview', { kind: 'once', expr: '2026-11-28T03:00:00Z', tz: 'UTC' }, preview);
      await expect(['job', 'run', id], 'POST', `/v1/schedules/${id}/run`, {}, { status: 'started', run_id: childID }, { status: 202 });
      await expect(['job', 'runs', id, '--limit', '200'], 'GET', `/v1/schedules/${id}/runs?limit=200`, null, { data: [{ id: childID, status: 'completed', tokens: 50 }] });
      for (const [action, enabled] of [['pause', false], ['resume', true]]) await expect(['job', action, id], 'PATCH', `/v1/schedules/${id}`, { enabled }, schedule);
      await invalid(['job', 'runs', id, '--limit', '201']);
    });
    await test('deletion requires explicit yes and JSON 204 is null', async () => {
      await invalid(['job', 'delete', id]);
      assert.equal((await expect(['job', 'delete', id, '--yes'], 'DELETE', `/v1/schedules/${id}`, null, undefined, { status: 204 })).data, null);
    });
    await test('inbox filter and cursor encoding, read/unread/read-all/delete', async () => {
      const cursor = '2026-11-28T01:00:00+03:00';
      const query = new URLSearchParams({ unread: 'false', before: cursor, limit: '5' });
      const envelope = { data: [{ id, title: 'Notice', body: 'Finished', read_at: null }], unread_count: 1, next_before: cursor };
      const text = await expect(['inbox', 'list', '--unread', 'false', '--before', cursor, '--limit', '5'], 'GET', `/v1/inbox?${query}`, null, envelope, { json: false }); assert.match(text.out, /Unread: 1/); assert(text.out.includes(cursor));
      await expect(['inbox', 'list', '--unread', 'true'], 'GET', '/v1/inbox?unread=true&limit=20', null, envelope);
      for (const [action, read] of [['read', true], ['unread', false]]) await expect(['inbox', action, id], 'PATCH', `/v1/inbox/${id}`, { read }, { item: envelope.data[0], unread_count: 1 });
      await expect(['inbox', 'read-all'], 'POST', '/v1/inbox/read-all', {}, { marked: 2, unread_count: 0 });
      await invalid(['inbox', 'list', '--limit', '101']); await invalid(['inbox', 'delete', id]);
      await expect(['inbox', 'delete', id, '--yes'], 'DELETE', `/v1/inbox/${id}`, null, undefined, { status: 204 });
    });
    await test('self ESTOP stays self; admin global scope is explicit; kill requires yes', async () => {
      await expect(['autonomy', 'status'], 'GET', '/v1/autonomy', null, status);
      for (const action of ['pause', 'resume', 'kill']) {
        if (action === 'kill') { await invalid(['autonomy', action]); await invalid(['autonomy', action, '--global']); }
        const extra = action === 'kill' ? ['--yes'] : [];
        await expect(['autonomy', action, ...extra], 'POST', '/v1/autonomy/estop', { action }, status);
        await expect(['autonomy', action, '--global', ...extra], 'POST', '/v1/admin/estop', { action }, { global_paused: action !== 'resume', cancelled_runs: 0 });
      }
    });
    await test('admin budget zero/null/false and signed integer limits', async () => {
      await expect(['autonomy', 'user-status', id], 'GET', `/v1/admin/users/${id}/autonomy`, null, status);
      await expect(['autonomy', 'user-budget', id, '--daily-tokens', '0', '--daily-runs', '2147483647', '--paused', 'false', '--clear', 'max_schedules'], 'PATCH', `/v1/admin/users/${id}/autonomy`, { daily_tokens: 0, daily_runs: 2147483647, paused: false, max_schedules: null }, status);
      await expect(['autonomy', 'user-budget', id, '--file', '-'], 'PATCH', `/v1/admin/users/${id}/autonomy`, { daily_tokens: null }, status, { input: '{"daily_tokens":null}' });
      for (const body of ['{"paused":null}', '{"daily_tokens":-1}', '{"daily_runs":2147483648}', '{"unexpected":1}']) await invalid(['autonomy', 'user-budget', id, '--body', body]);
      await invalid(['autonomy', 'user-budget', id, '--body', '{"daily_tokens":2}', '--clear', 'daily_tokens']);
      await invalid(['autonomy', 'user-budget', id, '--body', '{"daily_tokens":null}', '--daily-tokens', '1']);
    });
    await test('subagent parent/message listings and owner-authorized cancellation', async () => {
      const data = [{ id: childID, status: 'completed', title: 'Research', content: 'Result' }];
      await expect(['subagent', 'list', '--run', id], 'GET', `/v1/runs/${id}/children`, null, { data });
      const text = await expect(['subagent', 'list', '--message', id], 'GET', `/v1/messages/${id}/subagents`, null, { run_id: id, data }, { json: false }); assert.match(text.out, /content: Result/);
      await invalid(['subagent', 'list']); await invalid(['subagent', 'list', '--run', id, '--message', id]); await invalid(['subagent', 'cancel', childID]);
      await expect(['subagent', 'cancel', childID, '--yes'], 'POST', `/v1/runs/${childID}/cancel`, {}, undefined, { status: 202 });
    });
    await test('HTTP failures and redirect never retry or forward credentials', async () => {
      for (const code of [401, 403, 409, 429, 503]) {
        const result = await expect(['job', 'run', id], 'POST', `/v1/schedules/${id}/run`, {}, { error: { code: 'skipped', message: 'Fixture refusal' } }, { status: code, fail: true }); assert.match(result.err, /Fixture refusal/);
      }
      await expect(['autonomy', 'pause'], 'POST', '/v1/autonomy/estop', { action: 'pause' }, undefined, { status: 302, headers: { Location: `http://127.0.0.1:${server.address().port}/must-not-follow` }, fail: true });
    });
    await test('untrusted terminal controls are visible in text and preserved in JSON', async () => {
      const hostile = '\x1b]52;c;Y2xpcGJvYXJk\x07\x1b[31m\x9b31m\x9dtitle\x9c\x00\x7f\rtext\nnext\tcolumn';
      const response = { data: [{ id: hostile, title: hostile, status: hostile, body: hostile, content: hostile }], unread_count: hostile, next_before: hostile, run_id: hostile };
      const forbidden = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/;
      const listed = await expect(['inbox', 'list'], 'GET', '/v1/inbox?limit=20', null, response, { json: false });
      assert(!forbidden.test(listed.out)); assert.match(listed.out, /\\u\{1b\}/); assert(listed.out.includes('text\nnext\tcolumn'));
      const detail = await expect(['autonomy', 'status'], 'GET', '/v1/autonomy', null, { [hostile]: { [hostile]: hostile } }, { json: false });
      assert(!forbidden.test(detail.out)); assert.match(detail.out, /\\u\{9b\}/);
      assert.deepEqual((await expect(['inbox', 'list'], 'GET', '/v1/inbox?limit=20', null, response)).data, response);
    });
    console.log('14 autonomy CLI HTTP groups passed.');
  } finally {
    await new Promise(resolve => server.close(resolve));
    assert.equal(path.dirname(temp), fs.realpathSync(os.tmpdir()));
    fs.rmSync(temp, { recursive: true });
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
