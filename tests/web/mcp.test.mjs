import test from 'node:test';
import assert from 'node:assert/strict';
import { fields, choices, initialDraft, answerContent, safeRequestURL, isPending } from '../../web/mcp-forms.js';

const schema = { type: 'object', properties: {
  confirm: { type: 'boolean', default: false }, optional: { type: 'boolean' }, count: { type: 'integer', minimum: 0, maximum: 3 },
  choice: { type: 'string', oneOf: [{ const: 'a', title: 'Alpha' }, { const: 'b', title: 'Beta' }] },
  tags: { type: 'array', items: { type: 'string', anyOf: [{ const: 'x', title: 'First' }, { const: 'y', title: 'Second' }] }, maxItems: 1 },
}, required: ['confirm', 'count', 'choice'] };
test('optional absence, explicit false, numeric zero and false defaults survive', () => {
  const draft = initialDraft(schema);
  assert.equal(draft.confirm.included, true); assert.equal(draft.confirm.value, false); assert.equal(draft.optional.included, false);
  draft.count.value = '0'; draft.choice.value = 'a';
  const checked = answerContent(schema, draft);
  assert.deepEqual({ ...checked.content }, { confirm: false, count: 0, choice: 'a' });
  assert.deepEqual({ ...checked.errors }, {});
  draft.optional.included = true;
  assert.equal(answerContent(schema, draft).content.optional, false);
});
test('blank numeric input never becomes zero; integers and bounds stay strict', () => {
  const draft = initialDraft(schema); draft.choice.value = 'a';
  for (const value of ['', ' ', false, null, '2.1', '4', 'Infinity']) { draft.count.value = value; assert(answerContent(schema, draft).errors.count); }
});
test('enum labels are display-only and array uniqueness is enforced', () => {
  assert.deepEqual(choices(schema.properties.choice), [{ value: 'a', label: 'Alpha' }, { value: 'b', label: 'Beta' }]);
  const draft = initialDraft(schema); draft.tags.included = true; draft.tags.value = ['x', 'x'];
  assert(answerContent(schema, draft).errors.tags);
  draft.choice.value = 'Alpha'; assert(answerContent(schema, draft).errors.choice);
});
test('unicode scalar counts, dates and unknown schema fail honestly', () => {
  const s = { type: 'object', properties: { text: { type: 'string', minLength: 1, maxLength: 1 }, date: { type: 'string', format: 'date' } }, required: ['text', 'date'] };
  const draft = initialDraft(s); draft.text.value = '😀'; draft.date.value = '2026-02-31';
  assert.equal(answerContent(s, draft).errors.text, undefined); assert(answerContent(s, draft).errors.date);
  assert.throws(() => fields({ type: 'object', properties: { nested: { type: 'object' } } }), /Unsupported/);
  assert.throws(() => fields({ ...s, additionalProperties: true }), /unsupported/);
});
test('URL manual opening only accepts credential-free HTTP(S); expiry is inclusive', () => {
  for (const url of ['javascript:alert(1)', 'data:text/html,hi', 'https://user:pass@example.com', '/relative']) assert.equal(safeRequestURL(url), null);
  assert.equal(safeRequestURL('https://example.com/request'), 'https://example.com/request');
  const row = { status: 'pending', expires_at: '2030-01-01T00:00:00Z' };
  assert.equal(isPending(row, Date.parse(row.expires_at)), false);
  assert.equal(isPending({ ...row, status: 'accepted' }, 0), false);
});
