// Actual CLI subprocesses against verified access HTTP shapes. No engine calls.
const assert = require('node:assert/strict');
const http = require('node:http');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const binary = process.env.HARNESS_CLI_PATH || path.resolve(__dirname, '../../target/debug/harness-cli' + (process.platform === 'win32' ? '.exe' : ''));
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'access-cli-'));
const id = '00000000-0000-4000-8000-000000000001';
const childID = '00000000-0000-4000-8000-000000000002';
const thirdID = '00000000-0000-4000-8000-000000000003';
const pending = [], requests = [];
let fixtureError;
const server = http.createServer(async (req, res) => {
  try {
    let text = ''; for await (const bytes of req) text += bytes;
    const request = { method: req.method, path: req.url, body: text ? JSON.parse(text) : null };
    requests.push(request);
    assert.equal(req.headers.authorization, 'Bearer fixture-access');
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
  const env = { ...process.env, HARNESS_URL: `http://127.0.0.1:${server.address().port}`, HARNESS_TOKEN: 'fixture-access', CF_ACCESS_CLIENT_ID: 'fixture-only-id', CF_ACCESS_CLIENT_SECRET: 'fixture-only-secret', APPDATA: temp, XDG_CONFIG_HOME: temp, NO_COLOR: '1' };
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
const group = { id, name: 'eng', description: 'Engineering', members: 2 };
(async () => {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    await test('all families expose complete command help', async () => {
      const help = (await cli(['--help'], { json: false })).out;
      for (const name of ['group', 'grant', 'share', 'audit']) assert(help.includes(name));
      for (const args of [['group', 'list'], ['group', 'members'], ['grant', 'create'], ['share', 'create'], ['audit', 'list']]) {
        const sub = await cli([...args, '--help'], { json: false }); assert(sub.out.includes('Usage:'));
      }
    });
    await test('group list is membership-scoped by default, --all is the admin list', async () => {
      assert.deepEqual((await expect(['group', 'list'], 'GET', '/v1/groups', null, { data: [group] })).data, { data: [group] });
      assert.deepEqual((await expect(['group', 'list', '--all'], 'GET', '/v1/admin/groups', null, { data: [group] })).data, { data: [group] });
    });
    await test('group create/update trim and keep omissions out of the body', async () => {
      await expect(['group', 'create', '--name', ' eng ', '--description', ' Team '], 'POST', '/v1/admin/groups', { name: 'eng', description: 'Team' }, group, { status: 201 });
      await expect(['group', 'update', id, '--description', ''], 'PATCH', `/v1/admin/groups/${id}`, { description: '' }, group);
      await expect(['group', 'update', id, '--name', 'Renamed'], 'PATCH', `/v1/admin/groups/${id}`, { name: 'Renamed' }, group);
      await invalid(['group', 'update', id]); await invalid(['group', 'create', '--name', '  ']);
      await invalid(['group', 'update', 'not-a-uuid', '--name', 'x']);
    });
    await test('group delete and membership replacement require explicit confirmation', async () => {
      await invalid(['group', 'delete', id]);
      await expect(['group', 'delete', id, '--yes'], 'DELETE', `/v1/admin/groups/${id}`, null, undefined, { status: 204 });
      await invalid(['group', 'members', id, '--user', childID]);
      await invalid(['group', 'members', id, '--user', childID, '--clear', '--yes']);
      await invalid(['group', 'members', id, '--yes']);
      const members = { id, members: [childID, thirdID] };
      await expect(['group', 'members', id, '--user', childID, '--user', childID, '--user', thirdID, '--yes'], 'PUT', `/v1/admin/groups/${id}/members`, { user_ids: [childID, thirdID] }, members);
      await expect(['group', 'members', id, '--clear', '--yes'], 'PUT', `/v1/admin/groups/${id}/members`, { user_ids: [] }, { id, members: [] });
    });
    await test('grant list encodes the query and create sends the exact envelope', async () => {
      const grant = { id, resource_type: 'preset', resource_id: childID, principal_type: 'user', principal_id: thirdID, permission: 'read' };
      assert.deepEqual((await expect(['grant', 'list', '--resource-type', 'preset', '--resource', childID], 'GET', `/v1/grants?resource_type=preset&resource_id=${childID}`, null, { data: [grant] })).data, { data: [grant] });
      await expect(['grant', 'create', '--resource-type', 'preset', '--resource', childID, '--principal-type', 'user', '--principal', thirdID, '--permission', 'write'], 'POST', '/v1/grants', { resource_type: 'preset', resource_id: childID, principal_type: 'user', principal_id: thirdID, permission: 'write' }, grant, { status: 201 });
      await expect(['grant', 'create', '--resource-type', 'kb', '--resource', childID, '--principal-type', 'group', '--principal', thirdID], 'POST', '/v1/grants', { resource_type: 'kb', resource_id: childID, principal_type: 'group', principal_id: thirdID, permission: 'read' }, grant, { status: 201 });
      await invalid(['grant', 'create', '--resource-type', 'kb', '--resource', childID, '--principal-type', 'user', '--principal', thirdID, '--permission', 'write']);
      await invalid(['grant', 'list', '--resource-type', 'preset', '--resource', 'nope']);
      await invalid(['grant', 'delete', id]);
      await expect(['grant', 'delete', id, '--yes'], 'DELETE', `/v1/grants/${id}`, null, undefined, { status: 204 });
    });
    await test('share list/get/create/revoke use exact conversation share routes', async () => {
      const share = { share: { conversation_id: id, title: 'Chat', url: 'https://example.test/shared/tok', created_at: '2026-11-28T00:00:00Z', updated_at: '2026-11-28T00:00:00Z' } };
      await expect(['share', 'list'], 'GET', '/v1/shares', null, { data: [share.share] });
      assert.deepEqual((await expect(['share', 'get', id], 'GET', `/v1/conversations/${id}/share`, null, share)).data, share);
      await invalid(['share', 'create', id]);
      assert.deepEqual((await expect(['share', 'create', id, '--yes'], 'POST', `/v1/conversations/${id}/share`, {}, share, { status: 201 })).data, share);
      await invalid(['share', 'revoke', id]);
      await expect(['share', 'revoke', id, '--yes'], 'DELETE', `/v1/conversations/${id}/share`, null, undefined, { status: 204 });
    });
    await test('audit list enforces limit bounds and the exact route', async () => {
      const entry = { id, time: '2026-11-28T00:00:00Z', action: 'user.create', actor: 'admin', target: 'u', details: {} };
      assert.deepEqual((await expect(['audit', 'list'], 'GET', '/v1/admin/audit?limit=100', null, { data: [entry] })).data, { data: [entry] });
      await expect(['audit', 'list', '--limit', '500'], 'GET', '/v1/admin/audit?limit=500', null, { data: [] });
      await invalid(['audit', 'list', '--limit', '0']); await invalid(['audit', 'list', '--limit', '501']);
    });
    await test('HTTP errors do not retry mutations', async () => {
      for (const status of [401, 403, 429, 503]) await expect(['grant', 'delete', id, '--yes'], 'DELETE', `/v1/grants/${id}`, null, { error: { message: 'Fixture refusal' } }, { status, fail: true });
    });
    await test('human output escapes terminal controls in server strings', async () => {
      const hostile = '\x1b]52;c;YQ==\x07\x9b31m\x00\x7f\rtext\nnext';
      const g = { id, name: hostile, description: hostile, members: 1 };
      const human = await expect(['group', 'list'], 'GET', '/v1/groups', null, { data: [g] }, { json: false });
      assert(!/[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/.test(human.out));
      assert.deepEqual((await expect(['group', 'list'], 'GET', '/v1/groups', null, { data: [g] })).data, { data: [g] });
    });
    console.log('9 access CLI HTTP groups passed.');
  } finally {
    await new Promise(resolve => server.close(resolve));
    assert.equal(path.dirname(temp), fs.realpathSync(os.tmpdir()));
    fs.rmSync(temp, { recursive: true });
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
