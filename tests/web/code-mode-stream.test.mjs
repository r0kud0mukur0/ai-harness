import assert from 'node:assert/strict';
import test from 'node:test';
import { RunController } from '../../web/runs.js';
import { MessageView } from '../../web/messages.js';

test('inner activity survives filtered output and restores terminal state', () => {
  const chat = { assistantId: 'message', toolActivities: new Map(), sources: new Map(), updateStreamingNode() {} };
  const controller = new RunController(chat);
  const send = (event, data) => controller.apply({ event, data });
  send('tool.started', { id: 'outer', name: 'code_mode', arguments: {} });
  for (const [index, status] of ['completed', 'failed', 'cancelled'].entries()) {
    const id = 'outer:' + index;
    send('tool.started', { id, name: 'artifact_read', arguments: { artifact_id: String(index) }, parent_call_id: 'outer' });
    send('tool.' + status, { id, name: 'artifact_read', status, ok: status === 'completed', preview: status, sources: status === 'completed' ? [{ title: 'Evidence', url: 'https://example.test/evidence' }] : [] });
  }
  send('tool.completed', { id: 'outer', name: 'code_mode', ok: true, preview: 'filtered' });
  const rows = chat.toolActivities.get('message');
  assert.equal(rows.length, 4); assert(rows.every(r => r.done));
  assert.deepEqual(rows.slice(1).map(r => [r.parent, r.status, r.ok]), [['outer', 'completed', true], ['outer', 'failed', false], ['outer', 'cancelled', false]]);
  assert.equal(chat.sources.get('message')[0].url, 'https://example.test/evidence');
  const view = Object.create(MessageView.prototype); view.chat = { toolActivities: new Map() };
  const stored = view.toolsFor({ id: 'stored', tool_calls: [{ id: 'outer:2', name: 'artifact_edit', arguments: { expected_revision: 3 }, parent_call_id: 'outer', ok: false, status: 'cancelled', preview: 'Stopped' }] });
  assert.equal(stored[0].parent, 'outer'); assert.equal(stored[0].output, 'Stopped'); assert.equal(stored[0].args.expected_revision, 3);
});
