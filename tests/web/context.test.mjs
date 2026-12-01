import test from 'node:test';
import assert from 'node:assert/strict';
import { layoutGraph } from '../../web/context.js';

test('codebase diagram groups files by folder and places every file', () => {
  const files = [];
  for (const dir of ['src/api', 'src/db', 'web', 'docs']) for (let i = 0; i < 12; i++) files.push({ path: `${dir}/f${i}.rs`, lang: 'rust', lines: 10 });
  files.push({ path: 'README.md', lang: 'markdown', lines: 3 });
  const layout = layoutGraph({ files, edges: [], dirs: [], truncated: false, root_name: 'x' });
  assert.equal(layout.points.size, files.length);
  const names = layout.clusters.map((c) => c.name).sort();
  assert.ok(names.includes('(root)'));
  assert.ok(names.includes('web'));
  for (const p of layout.points.values()) {
    assert.ok(p.x >= 0 && p.x <= layout.width && p.y >= 0 && p.y <= layout.height);
  }
});

test('codebase diagram goes one folder deeper when everything shares a root', () => {
  const files = [];
  for (const dir of ['src/a', 'src/b', 'src/c', 'src/d']) for (let i = 0; i < 8; i++) files.push({ path: `${dir}/m${i}.py`, lang: 'python', lines: 1 });
  const layout = layoutGraph({ files, edges: [], dirs: [], truncated: false, root_name: 'x' });
  assert.deepEqual(layout.clusters.map((c) => c.name).sort(), ['src/a', 'src/b', 'src/c', 'src/d']);
});
