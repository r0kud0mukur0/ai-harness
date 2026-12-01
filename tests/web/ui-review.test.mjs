import test from 'node:test';
import assert from 'node:assert/strict';
import { scheduleValue } from '../../web/schedule-form.js';
import { operationSummary } from '../../web/meeting-proposals.js';
import { FolderBar } from '../../web/chatmeta.js';
import { Chat } from '../../web/chat.js';

const storage = new Map();
globalThis.window = new EventTarget();
globalThis.localStorage = { getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value), removeItem: key => storage.delete(key) };
const api = await import('../../web/api.js');
const deferred = () => { let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve }; };

test('daily, weekly, once and interval controls preserve server schedule semantics', () => {
  assert.deepEqual(scheduleValue('daily', { time: '09:30' }), { kind: 'cron', expr: '30 9 * * *' });
  assert.deepEqual(scheduleValue('weekly', { time: '00:05', day: '0' }), { kind: 'cron', expr: '5 0 * * 0' });
  assert.deepEqual(scheduleValue('once', { once: '2027-02-03T13:20' }), { kind: 'once', expr: '2027-02-03T13:20' });
  assert.deepEqual(scheduleValue('interval', { amount: '6', unit: 'h' }), { kind: 'interval', expr: '6h' });
  const expr = 'FREQ=MONTHLY;BYDAY=MO;BYSETPOS=1';
  assert.deepEqual(scheduleValue('advanced', { kind: 'rrule', expr }), { kind: 'rrule', expr });
  for (const values of [{ amount: '0', unit: 'h' }, { amount: '1.5', unit: 'h' }, { amount: '10', unit: 'x' }]) assert.throws(() => scheduleValue('interval', values));
  assert.throws(() => scheduleValue('daily', { time: '24:00' }));
});

test('proposal summaries distinguish clearing cells and removing content', () => {
  assert.equal(operationSummary({ op: 'sheet_cells', tab_id: 't', cells: { A1: null, B1: { value: '=SUM(A2:A3)' } } }, { tabs: [{ id: 't', name: 'Budget' }] }), 'Update 2 cells in Budget: A1: clear; B1: =SUM(A2:A3)');
  assert.equal(operationSummary({ op: 'board_remove', collection: 'elements', id: 'note1' }), 'Remove board item note1');
  assert.equal(operationSummary({ op: 'board_put', value: { type: 'note', text: '<script>literal</script>' } }), 'Set note: <script>literal</script>');
});

test('account replacement aborts reads and rejects a late JSON body', async () => {
  api.setToken('fixture-alice');
  const body = deferred(); let signal;
  globalThis.fetch = async (_, init) => { signal = init.signal; return { ok: true, status: 200, text: () => body.promise }; };
  const pending = api.request('/v1/private'); await Promise.resolve();
  api.setToken('fixture-bob'); body.resolve('{"private":"alice"}');
  await assert.rejects(pending, { name: 'AbortError' });
  assert.equal(signal.aborted, true); assert.equal(api.getToken(), 'fixture-bob');
});

test('upload rechecks account after the response JSON finishes', async () => {
  api.setToken('fixture-alice');
  const body = deferred();
  globalThis.fetch = async () => ({ ok: true, status: 200, json: () => body.promise });
  const pending = api.uploadFile(new Blob(['public fixture']), { opaque: true }); await Promise.resolve();
  api.setToken('fixture-bob'); body.resolve({ id: 'alice-file' });
  await assert.rejects(pending, { name: 'AbortError' });
});

test('delayed error bodies cannot surface old-account errors after replacement', async () => {
  for (const start of [
    () => api.request('/v1/private'),
    () => api.stream('/v1/events', { onEvent() {} }),
    () => api.uploadFile(new Blob(['public fixture']), { opaque: true }),
    () => api.downloadFile('public-fixture'),
  ]) {
    api.setToken('fixture-alice');
    const body = deferred();
    globalThis.fetch = async () => ({ ok: false, status: 403, json: () => body.promise });
    const pending = start(); await Promise.resolve();
    api.setToken('fixture-bob'); body.resolve({ error: { message: 'Private old-account error' } });
    await assert.rejects(pending, { name: 'AbortError' });
  }
});

test('late stream unauthorized response cannot sign out the replacement account', async () => {
  api.setToken('fixture-alice'); const headers = deferred(); let unauthorized = 0;
  api.onUnauthorized(() => unauthorized++);
  globalThis.fetch = () => headers.promise;
  const pending = api.stream('/v1/events', { onEvent() { throw new Error('Old event delivered'); } });
  api.setToken('fixture-bob'); headers.resolve({ status: 401 });
  await assert.rejects(pending, { name: 'AbortError' });
  assert.equal(unauthorized, 0); assert.equal(api.getToken(), 'fixture-bob');
});

test('a combined folder read cannot restore a partially loaded previous account', async () => {
  api.setToken('fixture-alice');
  const tags = deferred(), foldersRead = deferred();
  globalThis.fetch = async path => path === '/v1/tags' ? tags.promise : { ok: true, status: 200, text: async () => { foldersRead.resolve(); return '{"data":[{"id":"alice-folder"}]}'; } };
  const current = { folders: [{ id: 'bob-folder' }], tags: [], render() { throw new Error('Old folder state rendered'); } };
  const pending = FolderBar.prototype.load.call(current);
  await foldersRead.promise; await Promise.resolve();
  api.setToken('fixture-bob'); tags.resolve({ ok: true, status: 200, text: async () => '{"data":[]}' });
  await pending;
  assert.deepEqual(current.folders, [{ id: 'bob-folder' }]);
});

test('cancel response and fallback stay with their original run; failed cancellation does not stop a reply', async () => {
  api.setToken('fixture-alice');
  const timers = []; let aborted = 0;
  globalThis.window.setTimeout = fn => timers.push(fn);
  globalThis.document = { getElementById: () => null };
  const chat = { streaming: true, runId: 'r1', streamToken: 1, abortStream() { aborted++; }, currentAssistant: () => ({ status: 'streaming' }), renderMessages() {} };
  const cancel = deferred(); globalThis.fetch = () => cancel.promise;
  const pending = Chat.prototype.stop.call(chat);
  chat.runId = 'r2'; chat.streamToken++;
  cancel.resolve({ ok: true, status: 204 }); await pending;
  assert.equal(timers.length, 0);
  globalThis.fetch = async () => ({ ok: true, status: 204 });
  await Chat.prototype.stop.call(chat);
  assert.equal(timers.length, 1);
  chat.runId = 'r3'; chat.streamToken++; timers.pop()();
  assert.equal(aborted, 0);
  globalThis.fetch = async () => ({ ok: false, status: 503, json: async () => ({ error: { message: 'Try again' } }) });
  await Chat.prototype.stop.call(chat);
  assert.equal(timers.length, 0); assert.equal(aborted, 0);
});


test('chat mode changes are saved before reflecting Plan and cannot leak across chats', async () => {
  api.setToken('fixture-mode');
  const response = deferred(); let posted;
  globalThis.fetch = async (path, init) => { posted = {path, body:JSON.parse(init.body)}; return response.promise; };
  const chat = { conversationId:'chat-a', streaming:false, modeBusy:false, mode:'build', modeEl:{value:'plan',disabled:false} };
  const changing = Chat.prototype.changeMode.call(chat,'plan');
  assert.equal(chat.modeBusy,true);assert.equal(chat.mode,'build');
  assert.deepEqual(posted,{path:'/v1/conversations/chat-a/mode',body:{mode:'plan'}});
  chat.conversationId='chat-b';chat.mode='build';chat.modeEl.value='build';
  response.resolve({ok:true,status:200,text:async()=>'{"mode":"plan"}'});
  await changing;
  assert.equal(chat.mode,'build');assert.equal(chat.modeEl.value,'build');
  chat.streaming=true;chat.modeEl.value='plan';
  await Chat.prototype.changeMode.call(chat,'plan');
  assert.equal(chat.modeEl.value,'build');
});
