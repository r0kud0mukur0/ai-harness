import test from 'node:test';
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import {
  defaultSheetDocument, calculateSheet, rangeMatrix, parseCSV, csvFromSheet, importCSV,
  safeCSVText, validateSheetDocument, coordinateName, parseCoordinate,
} from '../../web/sheet.js';
import {
  defaultWhiteboardDocument, screenToWorld, worldToScreen, fitView, validateWhiteboardDocument,
} from '../../web/whiteboard.js';
import { sourceNeedsRefresh, chartSeries, validateDashboardDocument, defaultDashboardDocument } from '../../web/dashboard.js';
import { escapeXML, clone } from '../../web/artifact-utils.js';

const computedFixtures = JSON.parse(readFileSync(new URL('../../crates/harness-server/tests/fixtures/artifact-computed.json', import.meta.url)));
for (const fixture of computedFixtures) test(`shared computed fixture: ${fixture.name}`, () => {
  const cells = Object.fromEntries(Object.entries(fixture.cells || {}).map(([name, value]) => [name, { value }]));
  if (fixture.generated === 'unary_limit') cells.A1 = { value: `=${'+'.repeat(201)}1` };
  if (fixture.generated === 'dependency_limit') for (let r = 1; r <= 200; r++) cells[`A${r}`] = { value: r === 200 ? '=+1' : `=A${r + 1}` };
  if (fixture.generated === 'operation_limit') cells.AZ200 = { value: '=SUM(A1:AZ190,A1:AZ190,A1:AZ190,A1:AZ190,A1:AZ190,A1:AZ190)' };
  const document = { active_tab: 't', tabs: [{ id: 't', name: 'Fixture', rows: fixture.rows, columns: fixture.columns, cells }] };
  if (fixture.invalid) { assert.throws(() => validateSheetDocument(document)); return; }
  validateSheetDocument(document);
  if (fixture.error) assert.throws(() => rangeMatrix(document, 't', fixture.range));
  else {
    const matrix = rangeMatrix(document, 't', fixture.range);
    assert.deepEqual(matrix, fixture.matrix);
    if (fixture.series) assert.deepEqual(chartSeries(matrix), fixture.series);
  }
});

test('formulas evaluate arithmetic, references, dependencies and aggregate ranges', () => {
  const document = defaultSheetDocument();
  Object.assign(document.tabs[0].cells, {
    A1: { value: '2' }, A2: { value: '3' }, A3: { value: '=A1+A2*2' },
    B1: { value: '=SUM(A1:A3)' }, B2: { value: '=AVERAGE(A1:A2)' },
    B3: { value: '=MIN(A1:A3)' }, B4: { value: '=MAX(A1:A3)' }, C1: { value: '=B1+1' },
  });
  const values = calculateSheet(document);
  assert.equal(values.A3, 8);
  assert.equal(values.B1, 13);
  assert.equal(values.B2, 2.5);
  assert.equal(values.B3, 2);
  assert.equal(values.B4, 8);
  assert.equal(values.C1, 14);
  validateSheetDocument(document);
});

test('cycles, division by zero, invalid references and literal text stay visible', () => {
  const document = defaultSheetDocument();
  Object.assign(document.tabs[0].cells, {
    A1: { value: '=B1' }, B1: { value: '=A1' }, C1: { value: '=1/0' },
    D1: { value: '=AZ200' }, E1: { value: '<img src=x onerror=alert(1)>' },
  });
  const values = calculateSheet(document);
  assert.equal(values.A1, '#CYCLE!');
  assert.equal(values.B1, '#CYCLE!');
  assert.equal(values.C1, '#DIV/0!');
  assert.equal(values.D1, '#REF!');
  assert.equal(values.E1, '<img src=x onerror=alert(1)>');
  assert.doesNotThrow(() => validateSheetDocument(document));
  for (const formula of ['=1+', '=SUM()', '=A01', '=NOPE(A1)']) {
    document.tabs[0].cells.A1 = { value: formula };
    assert.throws(() => validateSheetDocument(document), `accepted malformed formula ${formula}`);
  }
});

test('coordinates convert in both directions', () => {
  for (const coordinate of ['A1', 'Z20', 'AA1', 'AZ200']) {
    const { row, column } = parseCoordinate(coordinate);
    assert.equal(coordinateName(row, column), coordinate);
  }
  assert.throws(() => parseCoordinate('A0'));
  assert.throws(() => parseCoordinate('BA1'));
});

test('CSV parser handles quotes, commas, doubled quotes and multiline fields', () => {
  const rows = parseCSV('Name,Note\r\n"Doe, Jane","He said ""hi"""\r\n"Two\nlines",42\r\n');
  assert.deepEqual(rows, [['Name', 'Note'], ['Doe, Jane', 'He said "hi"'], ['Two\nlines', '42']]);
  assert.throws(() => parseCSV('"unterminated'));
  assert.throws(() => parseCSV('"closed"unexpected'));
});

test('CSV export neutralizes formula injection and preserves quoted literal text', () => {
  const document = defaultSheetDocument();
  Object.assign(document.tabs[0].cells, {
    A1: { value: '=1+1' }, B1: { value: '+cmd' }, C1: { value: 'Doe, Jane' },
    A2: { value: 'He said "hi"' }, B2: { value: '<script>alert(1)</script>' },
  });
  const csv = csvFromSheet(document);
  assert.match(csv, /^'=1\+1,'\+cmd/);
  assert.match(csv, /"Doe, Jane"/);
  assert.match(csv, /"He said ""hi"""/);
  assert.ok(!csv.includes('<=script'));
  const imported = importCSV(defaultSheetDocument(), 'A,B\r\n=1+1,"@literal"\r\n');
  assert.equal(imported.tabs[0].cells.A2.value, "'=1+1");
  assert.equal(imported.tabs[0].cells.B2.value, "'@literal");
  assert.equal(calculateSheet(imported).A2, "'=1+1");
  assert.equal(safeCSVText('  -2+3'), "'  -2+3");
});

test('JSON cloning preserves formulas rather than treating them as CSV text', () => {
  const document = defaultSheetDocument();
  document.tabs[0].cells.A1 = { value: '=1+2' };
  const restored = clone(document);
  validateSheetDocument(restored);
  assert.equal(restored.tabs[0].cells.A1.value, '=1+2');
  assert.equal(calculateSheet(restored).A1, 3);
});

test('whiteboard transforms round-trip at arbitrary pan and zoom', () => {
  const view = { x: 145, y: -70, zoom: 1.75 };
  const world = { x: -320.5, y: 92.25 };
  const screen = worldToScreen(world, view);
  const roundTrip = screenToWorld(screen, view);
  assert.ok(Math.abs(roundTrip.x - world.x) < 1e-10);
  assert.ok(Math.abs(roundTrip.y - world.y) < 1e-10);
  const fitted = fitView([{ x: 100, y: 100, width: 200, height: 100 }], 800, 600);
  assert.ok(fitted.zoom > 0 && Number.isFinite(fitted.x));
});

test('whiteboard validation rejects dangling connectors and non-finite coordinates', () => {
  const document = defaultWhiteboardDocument();
  document.elements.push({ id: 'a', type: 'note', x: 0, y: 0, width: 100, height: 80, text: '<b>text</b>', color: '#fff59d' });
  document.connectors.push({ id: 'c', from: 'a', to: 'missing', label: '', color: '#64748b' });
  assert.throws(() => validateWhiteboardDocument(document), /dangling/);
  document.connectors[0].to = 'a';
  validateWhiteboardDocument(document);
  document.elements[0].x = Number.POSITIVE_INFINITY;
  assert.throws(() => validateWhiteboardDocument(document));
});

test('dashboard refresh detects source revisions and recomputes only real source data', () => {
  const sheet = defaultSheetDocument();
  Object.assign(sheet.tabs[0].cells, {
    A1: { value: 'Month' }, B1: { value: 'Sales' },
    A2: { value: 'Jan' }, B2: { value: '10' }, A3: { value: 'Feb' }, B3: { value: '=B2*2' },
  });
  const first = rangeMatrix(sheet, 'tab-1', 'A1:B3');
  assert.deepEqual(chartSeries(first).rows.map((row) => row.values[0]), [10, 20]);
  assert.equal(sourceNeedsRefresh(4, 4), false);
  assert.equal(sourceNeedsRefresh(4, 5), true);
  assert.equal(sourceNeedsRefresh(null, 5), true);
  sheet.tabs[0].cells.B2.value = '12';
  const second = rangeMatrix(sheet, 'tab-1', 'A1:B3');
  assert.deepEqual(chartSeries(second).rows.map((row) => row.values[0]), [12, 24]);
  const dashboard = defaultDashboardDocument();
  dashboard.charts.push({ id: 'c', type: 'bar', title: 'Sales', source_id: crypto.randomUUID(), tab_id: 'tab-1', range: 'A1:B3' });
  validateDashboardDocument(dashboard);
});

test('XML export escaping keeps source text as text', () => {
  assert.equal(escapeXML('<script a="x">&\'</script>'), '&lt;script a=&quot;x&quot;&gt;&amp;&apos;&lt;/script&gt;');
});
