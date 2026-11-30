import { h } from './ui.js';
import { clone, makeId } from './artifact-utils.js';
import { rangeMatrix } from './sheet.js';

const SVG_NS = 'http://www.w3.org/2000/svg';
const COLORS = ['var(--accent)', 'var(--ok)', 'var(--warning)', 'var(--danger)', 'var(--text-soft)'];

function svg(tag, attrs = {}, ...children) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [key, value] of Object.entries(attrs)) if (value !== undefined && value !== null) node.setAttribute(key, String(value));
  for (const child of children.flat()) if (child !== null && child !== undefined) node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  return node;
}

export function defaultDashboardDocument() {
  return { charts: [] };
}

export function sourceNeedsRefresh(cachedRevision, currentRevision) {
  return cachedRevision === undefined || cachedRevision === null || cachedRevision !== currentRevision;
}

export function validateDashboardDocument(document) {
  if (!document || !Array.isArray(document.charts) || document.charts.length > 20) throw new Error('Invalid dashboard charts.');
  const ids = new Set();
  for (const chart of document.charts) {
    if (!chart || typeof chart.id !== 'string' || !chart.id || ids.has(chart.id) || !['bar', 'line', 'table'].includes(chart.type)) throw new Error('Invalid or duplicate chart.');
    if (typeof chart.title !== 'string' || typeof chart.source_id !== 'string' || !/^[0-9a-f-]{36}$/i.test(chart.source_id) || typeof chart.tab_id !== 'string' || !chart.tab_id || typeof chart.range !== 'string') throw new Error('Invalid chart source or title.');
    ids.add(chart.id);
  }
  return document;
}

export function chartSeries(matrix) {
  if (!matrix.length) return { headers: [], rows: [] };
  return {
    headers: matrix[0].slice(1).map((value, index) => String(value || `Column ${index + 1}`)),
    rows: matrix.slice(1).map((row) => ({
      label: String(row[0] ?? ''),
      values: row.slice(1).map((value) => {
        if (typeof value === 'number' && Number.isFinite(value)) return value;
        if (typeof value === 'string' && value.trim() && /^-?(?:\d+(?:\.\d*)?|\.\d+)$/.test(value.trim())) return Number(value);
        return null;
      }),
    })),
  };
}

function tableView(matrix) {
  const table = h('table', { class: 'dashboard-table' }, h('caption', { text: 'All values in the selected range' }));
  matrix.forEach((row, rowIndex) => {
    const line = h('tr');
    row.forEach((value) => line.append(h(rowIndex === 0 ? 'th' : 'td', { scope: rowIndex === 0 ? 'col' : null, text: String(value ?? '') })));
    table.append(line);
  });
  return table;
}

function chartView(matrix, type) {
  const { headers, rows: allRows } = chartSeries(matrix);
  const rows = allRows.slice(0, 100);
  const values = rows.flatMap((row) => row.values).filter((value) => value !== null);
  if (!values.length) return h('p', { class: 'muted', text: 'No numeric data in this range.' });
  const seriesCount = Math.max(1, ...rows.map((row) => row.values.length));
  const width = 640;
  const height = 320;
  const left = 90;
  const right = 615;
  const top = 20;
  const bottom = 250;
  let minimum = Math.min(0, ...values);
  let maximum = Math.max(0, ...values);
  if (minimum === maximum) maximum = minimum + 1;
  const y = (value) => bottom - ((value - minimum) / (maximum - minimum)) * (bottom - top);
  const tick = value => new Intl.NumberFormat(undefined, { notation: Math.abs(value) >= 10000 ? 'compact' : 'standard', maximumSignificantDigits: 5 }).format(value);
  const canvas = svg('svg', { viewBox: `0 0 ${width} ${height}`, class: 'dashboard-chart', role: 'img', 'aria-label': `${type === 'bar' ? 'Bar' : 'Line'} chart, ${rows.length} rows and ${seriesCount} series. Exact values are in the table below.` },
    svg('line', { x1: left, y1: bottom, x2: right, y2: bottom, stroke: 'var(--border-strong)' }),
    svg('line', { x1: left, y1: top, x2: left, y2: bottom, stroke: 'var(--border-strong)' }),
    svg('text', { x: left - 8, y: y(maximum) + 4, fill: 'currentColor', 'text-anchor': 'end', 'font-size': 14 }, tick(maximum)),
    svg('text', { x: left - 8, y: y(minimum) + 4, fill: 'currentColor', 'text-anchor': 'end', 'font-size': 14 }, tick(minimum)),
  );
  const slot = (right - left) / Math.max(1, rows.length);
  rows.forEach((row, rowIndex) => {
    if (type === 'bar') {
      const barWidth = Math.max(1, Math.min(30, (slot * 0.8) / seriesCount));
      row.values.forEach((value, seriesIndex) => {
        if (value === null) return;
        const x = left + rowIndex * slot + slot * 0.1 + seriesIndex * barWidth;
        canvas.append(svg('rect', { x, y: Math.min(y(value), y(0)), width: barWidth, height: Math.max(1, Math.abs(y(value) - y(0))), fill: COLORS[seriesIndex % COLORS.length] },
          svg('title', {}, `${row.label} · ${headers[seriesIndex] || `Column ${seriesIndex + 1}`}: ${value}`)));
      });
    }
    if (rows.length <= 6 || rowIndex % Math.ceil(rows.length / 6) === 0) {
      canvas.append(svg('text', { x: left + rowIndex * slot + slot / 2, y: 280, 'text-anchor': 'middle', 'font-size': 14, fill: 'currentColor' }, row.label.length > 10 ? row.label.slice(0, 9) + '…' : row.label,
        svg('title', {}, row.label)));
    }
  });
  if (type === 'line') {
    for (let seriesIndex = 0; seriesIndex < seriesCount; seriesIndex++) {
      let segment = [];
      const flush = () => {
        if (segment.length > 1) canvas.append(svg('polyline', { points: segment.map((point) => `${point.x},${point.y}`).join(' '), fill: 'none', stroke: COLORS[seriesIndex % COLORS.length], 'stroke-width': 2.5, 'stroke-dasharray': seriesIndex ? `${3 + seriesIndex} 3` : undefined }));
        segment = [];
      };
      rows.forEach((row, rowIndex) => {
        const value = row.values[seriesIndex];
        if (value === null || value === undefined) return flush();
        const x = left + rowIndex * slot + slot / 2;
        segment.push({ x, y: y(value) });
        canvas.append(svg('circle', { cx: x, cy: y(value), r: 3, fill: COLORS[seriesIndex % COLORS.length] },
          svg('title', {}, `${row.label} · ${headers[seriesIndex] || `Column ${seriesIndex + 1}`}: ${value}`)));
      });
      flush();
    }
  }
  const legend = h('ol', { class: 'dashboard-legend', 'aria-label': 'Chart series in display order' },
    ...headers.map((header, index) => h('li', {},
      h('span', { class: 'dashboard-series-swatch', style: `--series-color:${COLORS[index % COLORS.length]}`, 'aria-hidden': 'true' }),
      String(header || `Column ${index + 1}`))));
  return h('div', { class: 'dashboard-visual' }, h('div', { class: 'dashboard-plot-scroll', tabindex: 0, role: 'region', 'aria-label': 'Scrollable chart' }, canvas), legend,
    allRows.length > 100 ? h('p', { class: 'muted', text: 'The chart shows the first 100 rows. The table includes all values.' }) : null);
}

export class DashboardEditor {
  constructor(container, document, { canEdit, onChange, loadArtifact, readRevision, listSources }) {
    this.container = container;
    this.document = clone(document);
    this.canEdit = canEdit;
    this.onChange = onChange;
    this.loadArtifact = loadArtifact;
    this.readRevision = readRevision;
    this.listSources = listSources;
    this.cache = new Map();
    this.sources = [];
    this.refreshing = false;
    this.lastRefresh = null;
    this.status = h('div', { class: 'muted small', role: 'status', text: 'Sources have not been refreshed.' });
    this.render();
    this.initialize();
  }

  async initialize() {
    try {
      this.sources = await this.listSources();
    } catch {
      this.sources = [];
    }
    await this.refresh();
  }

  changed() {
    this.onChange(this.document);
  }

  async refresh() {
    if (this.refreshing) return;
    this.refreshing = true;
    const ids = [...new Set(this.document.charts.map((chart) => chart.source_id))];
    for (const id of ids) {
      try {
        const status = await this.readRevision(id);
        const cached = this.cache.get(id);
        if (!cached || sourceNeedsRefresh(cached.revision, status.revision) || cached.unavailable) {
          const artifact = await this.loadArtifact(id);
          if (artifact.kind !== 'sheet') throw new Error('Not a sheet');
          this.cache.set(id, { artifact, revision: artifact.revision, unavailable: false });
        }
      } catch {
        this.cache.set(id, { unavailable: true, revision: null, artifact: null });
      }
    }
    this.lastRefresh = new Date();
    this.refreshing = false;
    this.renderSourceViews();
  }

  renderSourceViews() {
    const cards = this.container.querySelectorAll('.dashboard-card');
    this.document.charts.forEach((chart, index) => {
      const card = cards[index];
      if (!card) return;
      const { content, sourceStatus } = this.sourceView(chart);
      card.querySelector('h3').textContent = chart.title || 'Untitled chart';
      const summary = card.querySelector('.dashboard-config > summary');
      if (summary) summary.textContent = `Configure ${chart.title || 'chart'}`;
      for (const [selector, options] of [
        ['.dashboard-source-select', this.sourceOptions(chart.source_id)],
        ['.dashboard-tab-select', this.tabOptions(chart)],
      ]) {
        const select = card.querySelector(selector);
        if (select && (select.options.length !== options.length || options.some((option, i) =>
          select.options[i].value !== option.value || select.options[i].text !== option.text))) {
          select.replaceChildren(...options);
        }
      }
      const previousTable = card.querySelector('.dashboard-values');
      const tableWasFocused = previousTable?.querySelector('summary') === document.activeElement;
      const nextTable = content.querySelector?.('.dashboard-values');
      if (nextTable && previousTable) nextTable.open = previousTable.open;
      card.querySelector('.dashboard-card-content').replaceChildren(content);
      if (tableWasFocused) nextTable?.querySelector('summary').focus();
      card.querySelector('.dashboard-source-status').textContent = sourceStatus;
    });
    this.status.textContent = this.lastRefresh ? `Last refresh ${this.lastRefresh.toLocaleTimeString()}` : 'Sources have not been refreshed.';
  }

  async addChart() {
    if (!this.sources.length) {
      window.alert('Create a sheet or ask its owner for access first.');
      return;
    }
    try {
      const source = this.sources[0];
      const artifact = await this.loadArtifact(source.id);
      this.cache.set(source.id, { artifact, revision: artifact.revision, unavailable: false });
      this.document.charts.push({
        id: makeId('chart'), type: 'bar', title: source.title, source_id: source.id,
        tab_id: artifact.document.tabs[0]?.id || 'tab-1', range: 'A1:B8',
      });
      this.changed();
      this.render();
      await this.refresh();
    } catch (error) {
      window.alert(error.message || 'The source is unavailable.');
    }
  }

  sourceOptions(selected) {
    const options = this.sources.map((source) => h('option', { value: source.id, selected: source.id === selected, text: source.title }));
    if (!this.sources.some((source) => source.id === selected)) options.unshift(h('option', { value: selected, selected: true, text: 'Unavailable source' }));
    return options;
  }

  tabOptions(chart) {
    const tabs = this.cache.get(chart.source_id)?.artifact?.document?.tabs || [];
    const options = tabs.map((tab) => h('option', { value: tab.id, selected: tab.id === chart.tab_id, text: tab.name }));
    if (!tabs.some((tab) => tab.id === chart.tab_id)) options.unshift(h('option', { value: chart.tab_id, text: chart.tab_id, selected: true }));
    return options;
  }

  config(chart) {
    const field = (label, control) => h('label', { class: 'field' }, h('span', { text: label }), control);
    const source = h('select', { class: 'input dashboard-source-select' }, ...this.sourceOptions(chart.source_id));
    source.addEventListener('change', async () => {
      try {
        const artifact = await this.loadArtifact(source.value);
        chart.source_id = source.value;
        chart.tab_id = artifact.document.tabs[0]?.id || '';
        this.cache.set(source.value, { artifact, revision: artifact.revision, unavailable: false });
        this.changed();
        this.render();
        await this.refresh();
      } catch {
        source.value = chart.source_id;
        window.alert('That sheet is unavailable.');
      }
    });
    const tab = h('select', { class: 'input dashboard-tab-select' }, ...this.tabOptions(chart));
    tab.addEventListener('change', () => { chart.tab_id = tab.value; this.changed(); this.render(); });
    const range = h('input', { class: 'input', value: chart.range, 'aria-label': 'Chart range' });
    range.addEventListener('input', () => { chart.range = range.value.trim().toUpperCase(); this.changed(); });
    range.addEventListener('change', () => { chart.range = range.value.trim().toUpperCase(); this.changed(); this.render(); });
    const title = h('input', { class: 'input', value: chart.title });
    title.addEventListener('input', () => {
      chart.title = title.value; this.changed();
      const card = title.closest('.dashboard-card');
      card.querySelector('h3').textContent = chart.title || 'Untitled chart';
      card.querySelector('.dashboard-config > summary').textContent = `Configure ${chart.title || 'chart'}`;
    });
    const type = h('select', { class: 'input' }, ...['bar', 'line', 'table'].map((value) => h('option', { value, selected: value === chart.type, text: value[0].toUpperCase() + value.slice(1) })));
    type.addEventListener('change', () => { chart.type = type.value; this.changed(); this.render(); });
    return h('details', { class: 'dashboard-config' },
      h('summary', { text: `Configure ${chart.title || 'chart'}` }),
      h('div', { class: 'dashboard-config-grid' },
        field('Title', title), field('Type', type), field('Sheet', source), field('Tab', tab), field('Range', range),
        h('button', { class: 'btn danger small-btn', type: 'button', text: 'Remove chart', onclick: () => {
          this.document.charts = this.document.charts.filter((item) => item.id !== chart.id);
          this.changed();
          this.render();
        } }),
      ),
    );
  }

  sourceView(chart) {
    const cached = this.cache.get(chart.source_id);
    let content;
    let sourceStatus = 'Source unavailable or not shared with you.';
    if (cached && !cached.unavailable) {
      try {
        const matrix = rangeMatrix(cached.artifact.document, chart.tab_id, chart.range);
        content = chart.type === 'table' ? tableView(matrix) : h('div', {}, chartView(matrix, chart.type),
          h('details', { class: 'dashboard-values' }, h('summary', { text: 'Table of all values' }),
            h('div', { class: 'dashboard-table-scroll', tabindex: 0, role: 'region', 'aria-label': 'Scrollable chart data table' }, tableView(matrix))));
        sourceStatus = `Source revision ${cached.revision}`;
      } catch {
        content = h('p', { class: 'form-error', text: 'The selected tab or range is unavailable.' });
        sourceStatus = `Source revision ${cached.revision}`;
      }
    } else content = h('p', { class: 'muted', text: sourceStatus });
    return { content, sourceStatus };
  }

  chart(chart) {
    const { content, sourceStatus } = this.sourceView(chart);
    return h('section', { class: 'dashboard-card' },
      h('h3', { text: chart.title || 'Untitled chart' }),
      this.canEdit ? this.config(chart) : null,
      h('div', { class: 'dashboard-card-content' }, content),
      h('div', { class: 'dashboard-source-status muted small', text: sourceStatus }),
    );
  }

  render() {
    const toolbar = h('div', { class: 'artifact-kind-toolbar' },
      h('button', { class: 'btn small-btn', type: 'button', text: '+ Chart', disabled: !this.canEdit, onclick: () => this.addChart() }),
      h('button', { class: 'btn small-btn', type: 'button', text: this.refreshing ? 'Refreshing…' : 'Refresh sources', disabled: this.refreshing, onclick: () => this.refresh() }),
      this.status,
    );
    this.status.textContent = this.lastRefresh ? `Last refresh ${this.lastRefresh.toLocaleTimeString()}` : 'Sources have not been refreshed.';
    const grid = h('div', { class: 'dashboard-grid' });
    for (const chart of this.document.charts) grid.append(this.chart(chart));
    if (!this.document.charts.length) grid.append(h('div', { class: 'artifact-empty', text: this.canEdit ? 'Add a chart and select a sheet, tab and range. The first row is used for labels.' : 'This dashboard has no charts.' }));
    this.container.replaceChildren(toolbar, grid);
  }
}
