'use strict';

const test = require('node:test');
const assert = require('node:assert/strict');
const { CaptionReducer, MAX_BLOCKS } = require('./caption-reducer.js');

test('cumulative edits update one segment without duplicating text', () => {
  const reducer = new CaptionReducer('session');
  const first = reducer.update([{ key: 'a', text: 'Hello' }]);
  assert.deepEqual(first.changed.map((s) => [s.client_id, s.revision, s.text]), [['session:1', 1, 'Hello']]);
  assert.equal(reducer.update([{ key: 'a', text: 'Hello' }]).changed.length, 0);
  const edited = reducer.update([{ key: 'a', text: 'Hello world' }]);
  assert.deepEqual(edited.changed.map((s) => [s.client_id, s.revision, s.text]), [['session:1', 2, 'Hello world']]);
  const shrunk = reducer.update([{ key: 'a', text: 'Hello' }]);
  assert.equal(shrunk.changed[0].client_id, 'session:1');
  assert.equal(shrunk.changed[0].revision, 3);
  assert.equal(shrunk.changed[0].text, 'Hello');
});

test('rerender reconciles new nodes and reconnect replay can resend unchanged revisions', () => {
  const reducer = new CaptionReducer('reconnect');
  reducer.update([{ key: 'old-a', text: 'Alpha' }, { key: 'old-b', text: 'Beta' }]);
  const rerender = reducer.update([{ key: 'new-a', text: 'Alpha' }, { key: 'new-b', text: 'Beta' }]);
  assert.equal(rerender.changed.length, 0);
  const edit = reducer.update([{ key: 'new-a', text: 'Alpha edited' }, { key: 'new-b', text: 'Beta' }]);
  assert.deepEqual(edit.changed.map((s) => [s.client_id, s.revision]), [['reconnect:1', 2]]);
});

test('repeated phrases and actually known speakers stay distinct', () => {
  const reducer = new CaptionReducer('people');
  const first = reducer.update([
    { key: 'a', text: 'Same words', speaker: 'Ada' },
    { key: 'b', text: 'Same words', speaker: 'Grace' },
  ]);
  assert.equal(first.changed.length, 2);
  assert.notEqual(first.changed[0].client_id, first.changed[1].client_id);
  assert.deepEqual(first.changed.map((s) => s.speaker), ['Ada', 'Grace']);
  assert.equal(reducer.update([
    { key: 'b', text: 'Same words', speaker: 'Grace' },
    { key: 'a', text: 'Same words', speaker: 'Ada' },
  ]).changed.length, 0);
});

test('unknown speakers remain null and disappeared captions get a later id', () => {
  const reducer = new CaptionReducer('unknown');
  const first = reducer.update([{ key: 'a', text: 'Raw displayed caption', speaker: 'Invented?' }]);
  assert.equal(first.changed[0].speaker, 'Invented?');
  const withoutSpeaker = reducer.update([{ key: 'a', text: 'Raw displayed caption', speaker: '' }]);
  assert.equal(withoutSpeaker.changed[0].speaker, null);
  reducer.update([]);
  const later = reducer.update([{ key: 'new', text: 'Raw displayed caption' }]);
  assert.notEqual(later.changed[0].client_id, first.changed[0].client_id);
});

test('caption block and byte bounds are visible drops', () => {
  const reducer = new CaptionReducer('bounds');
  const blocks = Array.from({ length: MAX_BLOCKS + 5 }, (_, i) => ({ key: `k${i}`, text: `caption ${i}` }));
  const result = reducer.update(blocks);
  assert.equal(result.changed.length, MAX_BLOCKS);
  assert.equal(result.dropped, 5);
  const oversized = reducer.update([{ key: 'huge', text: 'é'.repeat(4001) }]);
  assert.equal(oversized.changed.length, 0);
  assert.equal(oversized.dropped, 1);
});

test('a reused DOM node starts new utterances and preserves repeated phrases across speakers', () => {
  const reducer = new CaptionReducer('reused');
  const first = reducer.update([{ key: 'a', text: 'Approved', speaker: 'Ada' }]).changed[0];
  const second = reducer.update([{ key: 'a', text: 'Rejected', speaker: 'Grace' }]).changed[0];
  const third = reducer.update([{ key: 'a', text: 'Approved', speaker: 'Grace' }]).changed[0];
  const fourth = reducer.update([{ key: 'a', text: 'Approved', speaker: 'Ada' }]).changed[0];
  assert.equal(new Set([first, second, third, fourth].map((s) => s.client_id)).size, 4);
  assert.deepEqual([first, second, third, fourth].map((s) => s.revision), [1, 1, 1, 1]);
  assert.equal(reducer.update([{ key: 'a', text: 'Approved today', speaker: 'Ada' }]).changed[0].client_id, fourth.client_id);
});
