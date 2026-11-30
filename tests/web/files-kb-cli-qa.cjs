// Actual CLI subprocesses against verified files/knowledge HTTP shapes. No engine calls.
const assert = require('node:assert/strict');
const http = require('node:http');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const binary = process.env.HARNESS_CLI_PATH || path.resolve(__dirname, '../../target/debug/harness-cli' + (process.platform === 'win32' ? '.exe' : ''));
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'files-kb-cli-'));
const id = '00000000-0000-4000-8000-000000000001';
const fileID = '00000000-0000-4000-8000-000000000002';
const kbID = '00000000-0000-4000-8000-000000000003';
const userID = '00000000-0000-4000-8000-000000000004';
const pending = [], requests = [];
let fixtureError;
const server = http.createServer(async (req, res) => {
  try {
    const chunks = []; for await (const bytes of req) chunks.push(bytes);
    const raw = Buffer.concat(chunks);
    const request = { method: req.method, path: req.url, body: null };
    requests.push(request);
    assert.equal(req.headers.authorization, 'Bearer fixture-files');
    assert.equal(req.headers['cf-access-client-secret'], 'fixture-only-secret');
    const expected = pending.shift(); assert(expected, `Unexpected HTTP request ${req.method} ${req.url}`);
    if (expected.multipart) {
      const ctype = req.headers['content-type'] || '';
      const boundary = (ctype.match(/^multipart\/form-data; boundary=(harness-cli-[0-9a-f]{32})$/) || [])[1];
      assert(boundary, `multipart boundary: ${ctype}`);
      const parts = raw.toString('latin1').split(`--${boundary}`);
      const fields = {};
      for (const part of parts.slice(1, -1)) {
        const sep = part.indexOf('\r\n\r\n');
        const head = part.slice(0, sep), value = part.slice(sep + 4, -2);
        const name = (head.match(/name="([^"]+)"/) || [])[1];
        fields[name] = { head, value };
      }
      const names = Object.keys(fields);
      assert.equal(names.filter(n => n === 'file').length, 1, 'exactly one file field');
      const file = fields.file;
      assert.equal(file.value, expected.multipart.data, 'file bytes');
      assert(file.head.includes(`filename="${expected.multipart.filename}"`), `filename: ${file.head}`);
      if (expected.multipart.mime) assert(file.head.includes(`Content-Type: ${expected.multipart.mime}`), `mime: ${file.head}`);
      if (expected.multipart.knowledge) assert.equal((fields.knowledge_id || {}).value, expected.multipart.knowledge);
      else assert(!('knowledge_id' in fields), 'no knowledge_id field');
      request.body = '<multipart>';
    } else {
      request.body = raw.length ? JSON.parse(raw.toString()) : null;
    }
    if (expected.request) assert.deepEqual(request, expected.request);
    if (expected.raw !== undefined) {
      const headers = { 'Content-Type': 'application/octet-stream', ...(expected.headers || {}) };
      if (!expected.chunked) headers['Content-Length'] = expected.raw.length;
      res.writeHead(expected.status || 200, headers);
      res.end(expected.raw);
      return;
    }
    res.writeHead(expected.status || 200, { 'Content-Type': 'application/json', ...(expected.headers || {}) });
    res.end(expected.response === undefined ? '' : JSON.stringify(expected.response));
  } catch (error) {
    fixtureError = error; res.writeHead(500); res.end(JSON.stringify({ error: { message: 'Fixture mismatch' } }));
  }
});
async function cli(args, { input = '', fail = false, json = true } = {}) {
  const env = { ...process.env, HARNESS_URL: `http://127.0.0.1:${server.address().port}`, HARNESS_TOKEN: 'fixture-files', CF_ACCESS_CLIENT_ID: 'fixture-only-id', CF_ACCESS_CLIENT_SECRET: 'fixture-only-secret', APPDATA: temp, XDG_CONFIG_HOME: temp, NO_COLOR: '1' };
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
  assert(!out.includes('\x1b') && !err.includes('\x1b'), 'no ANSI escapes');
  assert(!out.includes('fixture-only-secret') && !err.includes('fixture-only-secret'), 'no secret leakage');
  if (fail) assert.equal(out, '', 'Errors must stay on stderr');
  return { out, err, data: !fail && json ? JSON.parse(out) : undefined };
}
async function expect(args, method, route, body, response, options = {}) {
  const before = requests.length;
  pending.push({ request: options.multipart ? null : { method, path: route, body }, response, status: options.status, headers: options.headers, multipart: options.multipart, raw: options.raw, chunked: options.chunked });
  const result = await cli(args, options);
  assert.equal(pending.length, 0); assert.equal(requests.length, before + 1, 'One request, no retries');
  return result;
}
async function invalid(args, input = '') {
  const count = requests.length; const result = await cli(args, { input, fail: true });
  assert.equal(requests.length, count, 'Invalid input must not reach HTTP'); return result;
}
async function test(name, fn) { await fn(); console.log(`PASS ${name}`); }
const file = { id: fileID, owner_id: userID, name: 'notes.md', mime: 'text/markdown', size_bytes: 12, kind: 'document', status: 'ready', error: null, pages: 1, chars: 12, created_at: '2026-11-28T10:00:00Z' };
const kb = { id: kbID, owner_id: userID, owner_name: 'Ada', name: 'Docs', description: 'Reference', file_count: 1, shared_with_me: false, created_at: '2026-11-28T10:00:00Z', updated_at: '2026-11-28T10:00:00Z' };
(async () => {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    await test('file and knowledge families expose complete command help', async () => {
      const help = (await cli(['--help'], { json: false })).out;
      assert(help.includes('file') && help.includes('knowledge'));
      for (const args of [['file', 'list'], ['file', 'upload'], ['file', 'download'], ['file', 'delete'], ['knowledge', 'update'], ['knowledge', 'search'], ['knowledge', 'share']]) {
        const sub = await cli([...args, '--help'], { json: false }); assert(sub.out.includes('Usage:'), args.join(' '));
      }
    });
    await test('file list encodes the query in stable order and keeps next_before', async () => {
      const before = '2026-11-28T09:00:00Z';
      const listed = { data: [file], next_before: before };
      assert.deepEqual((await expect(['file', 'list', '--limit', '5', '--before', before, '--kind', 'document'], 'GET', `/v1/files?limit=5&before=${encodeURIComponent(before)}&kind=document`, null, listed)).data, listed);
      assert.deepEqual((await expect(['file', 'list'], 'GET', '/v1/files', null, { data: [], next_before: null })).data, { data: [], next_before: null });
      await invalid(['file', 'list', '--limit', '0']); await invalid(['file', 'list', '--limit', '501']); await invalid(['file', 'list', '--kind', 'file']);
      const human = await expect(['file', 'list'], 'GET', '/v1/files', null, listed, { json: false });
      assert(human.out.includes(fileID) && human.out.includes('notes.md') && human.err.includes(`--before ${before}`));
    });
    await test('file get returns metadata and knowledge ids; text is the extracted envelope', async () => {
      const detail = { ...file, knowledge_ids: [kbID] };
      assert.deepEqual((await expect(['file', 'get', fileID], 'GET', `/v1/files/${fileID}`, null, detail)).data, detail);
      const text = { id: fileID, name: 'notes.md', status: 'ready', pages: ['first page', 'second page'] };
      assert.deepEqual((await expect(['file', 'text', fileID], 'GET', `/v1/files/${fileID}/text`, null, text)).data, text);
      const human = await expect(['file', 'text', fileID], 'GET', `/v1/files/${fileID}/text`, null, text, { json: false });
      assert(human.out.includes('first page') && human.out.includes('second page'));
      await invalid(['file', 'get', 'not-a-uuid']);
    });
    await test('upload sends exactly one multipart file field with a safe basename', async () => {
      const src = path.join(temp, 'hello.txt'); fs.writeFileSync(src, 'hello file bytes');
      await expect(['file', 'upload', src], 'POST', '/v1/files', null, file, { multipart: { filename: 'hello.txt', mime: 'application/octet-stream', data: 'hello file bytes' }, status: 201 });
      await expect(['file', 'upload', src, '--name', 'Report.md', '--mime', 'text/markdown', '--knowledge', kbID], 'POST', '/v1/files', null, file, { multipart: { filename: 'Report.md', mime: 'text/markdown', data: 'hello file bytes', knowledge: kbID }, status: 201 });
      assert.deepEqual(requests.at(-1).body, '<multipart>');
    });
    await test('upload validates bounds, names and mime before HTTP', async () => {
      const src = path.join(temp, 'small.txt'); fs.writeFileSync(src, '12345678901234567890');
      await invalid(['file', 'upload', src, '--max-bytes', '10']);
      const empty = path.join(temp, 'empty.txt'); fs.writeFileSync(empty, '');
      await invalid(['file', 'upload', empty]);
      await invalid(['file', 'upload', temp]);
      await invalid(['file', 'upload', src, '--name', 'bad"name']);
      await invalid(['file', 'upload', src, '--name', '   ']);
      await invalid(['file', 'upload', src, '--mime', 'text/plain; charset=utf-8']);
      await invalid(['file', 'upload', src, '--mime', 'not-a-mime']);
      await invalid(['file', 'upload', path.join(temp, 'missing.bin')]);
    });
    await test('guessed MIME types cover the supported extensions', async () => {
      for (const [name, mime] of [['a.pdf', 'application/pdf'], ['a.docx', 'application/vnd.openxmlformats-officedocument.wordprocessingml.document'], ['a.html', 'text/html'], ['a.md', 'text/markdown'], ['a.PNG', 'image/png'], ['a.rs', 'application/octet-stream']]) {
        const src = path.join(temp, name); fs.writeFileSync(src, 'x');
        await expect(['file', 'upload', src], 'POST', '/v1/files', null, file, { multipart: { filename: name, mime, data: 'x' }, status: 201 });
      }
    });
    await test('download writes exact bytes to the selected path and never overwrites', async () => {
      const out = path.join(temp, 'dl.bin');
      const bytes = Buffer.from('exact \x00 file \xff bytes');
      const result = await expect(['file', 'download', fileID, '--output', out], 'GET', `/v1/files/${fileID}/content`, null, null, { raw: bytes });
      assert.deepEqual(result.data.output, out); assert.equal(result.data.bytes, bytes.length);
      assert.deepEqual(fs.readFileSync(out), bytes);
      const again = await expect(['file', 'download', fileID, '--output', out], 'GET', `/v1/files/${fileID}/content`, null, null, { raw: bytes, fail: true });
      assert(again.err.includes('never overwritten'));
      assert.deepEqual(fs.readFileSync(out), bytes);
      await invalid(['file', 'download', fileID]);
    });
    await test('download size is bounded and partial files are removed', async () => {
      const big = Buffer.alloc(4096, 0x61);
      const noFile = path.join(temp, 'too-big.bin');
      const refused = await expect(['file', 'download', fileID, '--output', noFile, '--max-bytes', '100'], 'GET', `/v1/files/${fileID}/content`, null, null, { raw: big, fail: true });
      assert(refused.err.includes('byte limit')); assert(!fs.existsSync(noFile), 'no file created when the length is known');
      const partial = path.join(temp, 'partial.bin');
      const overflow = await expect(['file', 'download', fileID, '--output', partial, '--max-bytes', '100'], 'GET', `/v1/files/${fileID}/content`, null, null, { raw: big, chunked: true, fail: true });
      assert(overflow.err.includes('byte limit') && overflow.err.includes('removed the partial file'));
      assert(!fs.existsSync(partial), 'partial download removed');
      const ok = path.join(temp, 'ok.bin');
      await expect(['file', 'download', fileID, '--output', ok, '--max-bytes', '5000'], 'GET', `/v1/files/${fileID}/content`, null, null, { raw: big });
      assert.equal(fs.readFileSync(ok).length, 4096);
    });
    await test('file delete requires explicit yes and hits the exact route', async () => {
      await invalid(['file', 'delete', fileID]);
      assert.equal((await expect(['file', 'delete', fileID, '--yes'], 'DELETE', `/v1/files/${fileID}`, null, undefined, { status: 204 })).data, null);
    });
    await test('knowledge list/create/update/delete keep exact bodies and omission semantics', async () => {
      assert.deepEqual((await expect(['knowledge', 'list'], 'GET', '/v1/knowledge', null, { data: [kb] })).data, { data: [kb] });
      await expect(['knowledge', 'create', '--name', ' Docs ', '--description', 'Reference'], 'POST', '/v1/knowledge', { name: 'Docs', description: 'Reference' }, kb, { status: 201 });
      await expect(['knowledge', 'create', '--name', 'Docs'], 'POST', '/v1/knowledge', { name: 'Docs' }, kb, { status: 201 });
      await invalid(['knowledge', 'create', '--name', '  ']);
      await expect(['knowledge', 'update', kbID, '--description', ''], 'PATCH', `/v1/knowledge/${kbID}`, { description: '' }, kb);
      await expect(['knowledge', 'update', kbID, '--name', 'Renamed'], 'PATCH', `/v1/knowledge/${kbID}`, { name: 'Renamed' }, kb);
      await invalid(['knowledge', 'update', kbID]);
      await invalid(['knowledge', 'delete', kbID]);
      await expect(['knowledge', 'delete', kbID, '--yes'], 'DELETE', `/v1/knowledge/${kbID}`, null, undefined, { status: 204 });
      await expect(['knowledge', 'delete', kbID, '--yes', '--delete-files'], 'DELETE', `/v1/knowledge/${kbID}?delete_files=true`, null, undefined, { status: 204 });
    });
    await test('knowledge get shows files and shares only as returned', async () => {
      const detail = { knowledge: kb, files: [file], shares: [{ user_id: userID, email: 'sam@example.test', name: 'Sam', created_at: '2026-11-28T10:00:00Z' }] };
      assert.deepEqual((await expect(['knowledge', 'get', kbID], 'GET', `/v1/knowledge/${kbID}`, null, detail)).data, detail);
      const shared = { knowledge: { ...kb, shared_with_me: true }, files: [file], shares: [] };
      assert.deepEqual((await expect(['knowledge', 'get', kbID], 'GET', `/v1/knowledge/${kbID}`, null, shared)).data.shares, []);
    });
    await test('knowledge file links and shares use exact routes and require yes', async () => {
      await expect(['knowledge', 'add-file', kbID, fileID], 'POST', `/v1/knowledge/${kbID}/files`, { file_id: fileID }, undefined, { status: 204 });
      await invalid(['knowledge', 'remove-file', kbID, fileID]);
      await expect(['knowledge', 'remove-file', kbID, fileID, '--yes'], 'DELETE', `/v1/knowledge/${kbID}/files/${fileID}`, null, undefined, { status: 204 });
      const grantee = { user_id: userID, email: 'sam@example.test', name: 'Sam' };
      await expect(['knowledge', 'share', kbID, '--email', ' Sam@Example.TEST '], 'POST', `/v1/knowledge/${kbID}/shares`, { email: 'sam@example.test' }, grantee, { status: 201 });
      await invalid(['knowledge', 'unshare', kbID, userID]);
      await expect(['knowledge', 'unshare', kbID, userID, '--yes'], 'DELETE', `/v1/knowledge/${kbID}/shares/${userID}`, null, undefined, { status: 204 });
    });
    await test('knowledge search posts the query with a bounded limit', async () => {
      const hits = { data: [{ file_id: fileID, file_name: 'notes.md', page: 1, chunk: 0, content: 'matching excerpt', score: 0.5 }] };
      assert.deepEqual((await expect(['knowledge', 'search', kbID, '--query', 'excerpt'], 'POST', `/v1/knowledge/${kbID}/search`, { query: 'excerpt' }, hits)).data, hits);
      await expect(['knowledge', 'search', kbID, '--query', 'excerpt', '--limit', '50'], 'POST', `/v1/knowledge/${kbID}/search`, { query: 'excerpt', limit: 50 }, hits);
      await invalid(['knowledge', 'search', kbID, '--query', '  ']);
      await invalid(['knowledge', 'search', kbID, '--query', 'q', '--limit', '0']);
      await invalid(['knowledge', 'search', kbID, '--query', 'q', '--limit', '51']);
    });
    await test('HTTP errors surface the exact API error without retry', async () => {
      for (const status of [401, 403, 413, 415, 503]) {
        const r = await expect(['file', 'delete', fileID, '--yes'], 'DELETE', `/v1/files/${fileID}`, null, { error: { code: 'fixture', message: `refusal ${status}` } }, { status, fail: true });
        assert(r.err.includes(`refusal ${status}`), r.err);
      }
      const missing = await expect(['file', 'get', fileID], 'GET', `/v1/files/${fileID}`, null, { error: { code: 'not_found', message: 'not found' } }, { status: 404, fail: true });
      assert(missing.err.includes('not found'), missing.err);
      const forbidden = await expect(['knowledge', 'update', kbID, '--name', 'X'], 'PATCH', `/v1/knowledge/${kbID}`, { name: 'X' }, { error: { code: 'forbidden', message: 'this knowledge base is shared with you read-only' } }, { status: 403, fail: true });
      assert(forbidden.err.includes('read-only'), forbidden.err);
    });
    await test('a 404 on a collection reports the feature being disabled', async () => {
      const notFound = { error: { code: 'not_found', message: 'not found' } };
      const f = await expect(['file', 'list'], 'GET', '/v1/files', null, notFound, { status: 404, fail: true });
      assert(f.err.includes('disabled'), f.err);
      const k = await expect(['knowledge', 'create', '--name', 'Docs'], 'POST', '/v1/knowledge', { name: 'Docs' }, notFound, { status: 404, fail: true });
      assert(k.err.includes('disabled'), k.err);
      const uploadSrc = path.join(temp, 'x.txt'); fs.writeFileSync(uploadSrc, 'x');
      pending.push({ multipart: { filename: 'x.txt', mime: 'application/octet-stream', data: 'x' }, status: 404, response: notFound });
      const u = await cli(['file', 'upload', uploadSrc], { fail: true });
      assert(u.err.includes('disabled'), u.err);
    });
    await test('human output escapes terminal controls while JSON stays exact', async () => {
      const hostile = '\x1b]52;c;YQ==\x07\x9b31m\x00\x7f\rtext\nnext\tcolumn';
      const evil = { ...file, name: hostile };
      const detail = { ...evil, knowledge_ids: [] };
      const human = await expect(['file', 'get', fileID], 'GET', `/v1/files/${fileID}`, null, detail, { json: false });
      assert(!/[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/.test(human.out), human.out);
      assert(human.out.includes('text\nnext\tcolumn'));
      assert.deepEqual((await expect(['file', 'get', fileID], 'GET', `/v1/files/${fileID}`, null, detail)).data, detail);
      const kbHuman = await expect(['knowledge', 'list'], 'GET', '/v1/knowledge', null, { data: [{ ...kb, name: hostile }] }, { json: false });
      assert(!kbHuman.out.includes('\x1b'), kbHuman.out);
      assert(kbHuman.out.includes('\\u{1b}'), kbHuman.out);
    });
    console.log('16 files/knowledge CLI HTTP groups passed.');
  } finally {
    await new Promise(resolve => server.close(resolve));
    assert.equal(path.dirname(temp), fs.realpathSync(os.tmpdir()));
    fs.rmSync(temp, { recursive: true, force: true });
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
