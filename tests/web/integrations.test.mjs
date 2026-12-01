import test from 'node:test';
import assert from 'node:assert/strict';
import { connectorHealth } from '../../web/sandbox-settings.js';
import { filterCatalog } from '../../web/learning.js';

test('connector health tells people what to do next', () => {
  const base = { enabled: true, scope: 'mine', transport: 'http', headers: [], tools: [{}, {}], checked_at: 'x' };
  assert.equal(connectorHealth({ ...base }, true).label, 'Connected · 2 tools');
  assert.equal(connectorHealth({ ...base, last_error: 'MCP handshake failed' }, true).action, 'signin');
  assert.equal(connectorHealth({ ...base, last_error: 'MCP handshake failed' }, false).label, "Can't connect");
  assert.equal(connectorHealth({ ...base, last_error: 'no secret named "K"' }, true).label, 'Needs an API key');
  assert.equal(connectorHealth({ ...base, enabled: false }, true).label, 'Turned off');
  assert.equal(connectorHealth({ ...base, account: { connected: true }, last_error: 'expired' }, true).action, 'signin');
});

test('skill library shows popular skills first and searches everything', () => {
  const all = [
    { name: 'zeta', description: 'pdf tools', featured: false },
    { name: 'pdf', description: 'read PDFs', featured: true },
    { name: 'alpha', description: 'other', featured: false },
  ];
  assert.deepEqual(filterCatalog(all, '').map((s) => s.name), ['pdf']);
  assert.deepEqual(filterCatalog(all, 'pdf').map((s) => s.name), ['pdf', 'zeta']);
});
