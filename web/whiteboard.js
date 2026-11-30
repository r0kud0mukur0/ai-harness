import { h } from './ui.js';
import { clone, makeId } from './artifact-utils.js';

const SVG_NS = 'http://www.w3.org/2000/svg';
const CANVAS_WIDTH = 1000;
const CANVAS_HEIGHT = 650;

function svgElement(tag, attrs = {}, ...children) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value !== undefined && value !== null && value !== false) node.setAttribute(key, String(value));
  }
  for (const child of children.flat()) {
    if (child === null || child === undefined) continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

export function defaultWhiteboardDocument() {
  return { elements: [], connectors: [] };
}

export function screenToWorld(point, view) {
  return { x: (point.x - view.x) / view.zoom, y: (point.y - view.y) / view.zoom };
}

export function worldToScreen(point, view) {
  return { x: point.x * view.zoom + view.x, y: point.y * view.zoom + view.y };
}

export function fitView(elements, width = CANVAS_WIDTH, height = CANVAS_HEIGHT, padding = 50) {
  if (!elements.length) return { x: 0, y: 0, zoom: 1 };
  const left = Math.min(...elements.map((element) => element.x));
  const top = Math.min(...elements.map((element) => element.y));
  const right = Math.max(...elements.map((element) => element.x + element.width));
  const bottom = Math.max(...elements.map((element) => element.y + element.height));
  const zoom = Math.max(0.1, Math.min(4, (width - padding * 2) / Math.max(1, right - left), (height - padding * 2) / Math.max(1, bottom - top)));
  return { x: (width - (right - left) * zoom) / 2 - left * zoom, y: (height - (bottom - top) * zoom) / 2 - top * zoom, zoom };
}

export function validateWhiteboardDocument(document) {
  if (!document || !Array.isArray(document.elements) || !Array.isArray(document.connectors) || document.elements.length > 500 || document.connectors.length > 500) throw new Error('Invalid whiteboard elements or connectors.');
  const ids = new Set();
  const elementIds = new Set();
  for (const element of document.elements) {
    if (!element || typeof element.id !== 'string' || !element.id || ids.has(element.id) || !['note', 'rectangle', 'ellipse'].includes(element.type)) throw new Error('Invalid or duplicate whiteboard element.');
    if (![element.x, element.y, element.width, element.height].every(Number.isFinite) || element.width <= 0 || element.height <= 0 || Math.abs(element.x) > 1000000 || Math.abs(element.y) > 1000000 || element.width > 10000 || element.height > 10000) throw new Error('Invalid whiteboard coordinates.');
    if (typeof element.text !== 'string' || element.text.length > 4000 || !/^#[0-9a-f]{6}$/i.test(element.color)) throw new Error('Invalid whiteboard text or color.');
    ids.add(element.id);
    elementIds.add(element.id);
  }
  for (const connector of document.connectors) {
    if (!connector || typeof connector.id !== 'string' || !connector.id || ids.has(connector.id) || !elementIds.has(connector.from) || !elementIds.has(connector.to)) throw new Error('Invalid connector or dangling reference.');
    if (typeof connector.label !== 'string' || connector.label.length > 1000 || !/^#[0-9a-f]{6}$/i.test(connector.color)) throw new Error('Invalid connector text or color.');
    ids.add(connector.id);
  }
  return document;
}

export class WhiteboardEditor {
  constructor(container, document, { canEdit, onChange }) {
    this.container = container;
    this.document = clone(document);
    this.canEdit = canEdit;
    this.onChange = onChange;
    this.view = { x: 30, y: 30, zoom: 1 };
    this.mode = 'select';
    this.selected = null;
    this.connectFrom = null;
    this.drag = null;
    this.scene = svgElement('g');
    this.svg = svgElement('svg', { class: 'whiteboard-canvas', viewBox: `0 0 ${CANVAS_WIDTH} ${CANVAS_HEIGHT}`, role: 'application', 'aria-label': 'Whiteboard. Tab to select items, Enter to edit, arrow keys to move.', tabindex: 0 });
    const markerId = makeId('arrow');
    this.markerUrl = `url(#${markerId})`;
    const marker = svgElement('marker', { id: markerId, viewBox: '0 0 10 10', refX: 9, refY: 5, markerWidth: 6, markerHeight: 6, orient: 'auto-start-reverse' },
      svgElement('path', { d: 'M 0 0 L 10 5 L 0 10 z', fill: '#64748b' }));
    this.svg.append(svgElement('defs', {}, marker), this.scene);
    this.labelInput = h('input', { class: 'input', type: 'text', disabled: !canEdit, 'aria-label': 'Selected item label', placeholder: 'Select an item' });
    this.colorInput = h('input', { type: 'color', value: '#fff59d', disabled: !canEdit, 'aria-label': 'Selected item color' });
    this.zoomLabel = h('span', { class: 'muted small', text: '100%' });
    this.bind();
    this.render();
  }

  bind() {
    this.svg.addEventListener('pointerdown', (event) => this.pointerDown(event));
    this.svg.addEventListener('pointermove', (event) => this.pointerMove(event));
    this.svg.addEventListener('pointerup', (event) => this.pointerUp(event));
    this.svg.addEventListener('pointercancel', () => { this.drag = null; });
    this.svg.addEventListener('wheel', (event) => this.wheel(event), { passive: false });
    this.svg.addEventListener('keydown', (event) => this.keyDown(event));
    this.labelInput.addEventListener('input', () => {
      const item = this.selectedItem();
      if (!item || !this.canEdit) return;
      if ('text' in item) item.text = this.labelInput.value;
      else item.label = this.labelInput.value;
      this.changed();
      this.draw();
    });
    this.colorInput.addEventListener('input', () => {
      const item = this.selectedItem();
      if (!item || !this.canEdit) return;
      item.color = this.colorInput.value;
      this.changed();
      this.draw();
    });
  }

  changed() {
    this.onChange(this.document);
  }

  localPoint(event) {
    const matrix = this.svg.getScreenCTM();
    if (!matrix) return { x: 0, y: 0 };
    const point = this.svg.createSVGPoint();
    point.x = event.clientX;
    point.y = event.clientY;
    const transformed = point.matrixTransform(matrix.inverse());
    return { x: transformed.x, y: transformed.y };
  }

  selectedItem() {
    return [...this.document.elements, ...this.document.connectors].find((item) => item.id === this.selected) || null;
  }

  select(id) {
    this.selected = id;
    const item = this.selectedItem();
    this.labelInput.value = item ? (item.text ?? item.label) : '';
    this.labelInput.placeholder = item ? 'Item label' : 'Select an item';
    this.colorInput.value = item?.color || '#fff59d';
    this.draw();
    this.renderToolbar();
  }

  pointerDown(event) {
    if (event.button !== 0 && event.button !== 1) return;
    const id = event.target.closest?.('[data-id]')?.getAttribute('data-id');
    if (this.mode === 'connect' && id && this.document.elements.some((element) => element.id === id)) {
      if (!this.connectFrom) {
        this.connectFrom = id;
        this.select(id);
      } else {
        if (this.connectFrom !== id) {
          this.document.connectors.push({ id: makeId('connector'), from: this.connectFrom, to: id, label: '', color: '#64748b' });
          this.changed();
        }
        this.connectFrom = null;
        this.mode = 'select';
        this.select(id);
        this.renderToolbar();
      }
      event.preventDefault();
      return;
    }
    this.select(id || null);
    if (!this.canEdit) return;
    const point = this.localPoint(event);
    const element = this.document.elements.find((item) => item.id === id);
    const panning = this.mode === 'pan' || event.button === 1 || !element;
    this.drag = panning
      ? { type: 'pan', start: point, x: this.view.x, y: this.view.y, moved: false }
      : { type: 'move', id, start: screenToWorld(point, this.view), x: element.x, y: element.y, moved: false };
    this.svg.setPointerCapture(event.pointerId);
    event.preventDefault();
  }

  pointerMove(event) {
    if (!this.drag) return;
    const point = this.localPoint(event);
    if (this.drag.type === 'pan') {
      this.view.x = this.drag.x + point.x - this.drag.start.x;
      this.view.y = this.drag.y + point.y - this.drag.start.y;
    } else {
      const world = screenToWorld(point, this.view);
      const element = this.document.elements.find((item) => item.id === this.drag.id);
      if (!element) return;
      element.x = Math.max(-1000000, Math.min(1000000, this.drag.x + world.x - this.drag.start.x));
      element.y = Math.max(-1000000, Math.min(1000000, this.drag.y + world.y - this.drag.start.y));
    }
    this.drag.moved = true;
    this.draw();
  }

  pointerUp(event) {
    if (!this.drag) return;
    const changed = this.drag.moved && this.drag.type === 'move';
    this.drag = null;
    if (this.svg.hasPointerCapture(event.pointerId)) this.svg.releasePointerCapture(event.pointerId);
    if (changed) this.changed();
  }

  wheel(event) {
    event.preventDefault();
    const point = this.localPoint(event);
    const before = screenToWorld(point, this.view);
    const zoom = Math.max(0.1, Math.min(4, this.view.zoom * Math.exp(-event.deltaY * 0.001)));
    this.view = { x: point.x - before.x * zoom, y: point.y - before.y * zoom, zoom };
    this.draw();
  }

  keyDown(event) {
    if (event.key === 'Tab') return;
    const id = event.target.closest?.('[data-id]')?.getAttribute('data-id');
    if (id) this.select(id);
    if ((event.key === 'Enter' || event.key === 'F2') && this.selected && this.canEdit) {
      event.preventDefault();
      this.labelInput.focus();
      this.labelInput.select();
      return;
    }
    if ((event.key === 'Delete' || event.key === 'Backspace') && this.selected && this.canEdit) {
      event.preventDefault();
      this.removeSelected();
      return;
    }
    if (['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown'].includes(event.key) && this.selected && this.canEdit) {
      const element = this.document.elements.find((item) => item.id === this.selected);
      if (!element) return;
      event.preventDefault();
      const step = event.shiftKey ? 1 : 10;
      if (event.key === 'ArrowLeft') element.x -= step;
      if (event.key === 'ArrowRight') element.x += step;
      if (event.key === 'ArrowUp') element.y -= step;
      if (event.key === 'ArrowDown') element.y += step;
      element.x = Math.max(-1000000, Math.min(1000000, element.x));
      element.y = Math.max(-1000000, Math.min(1000000, element.y));
      this.changed();
      this.draw();
      return;
    }
    if (event.key === '+' || event.key === '=') { event.preventDefault(); this.zoomBy(1.2); }
    if (event.key === '-') { event.preventDefault(); this.zoomBy(1 / 1.2); }
    if (event.key === '0') { event.preventDefault(); this.fit(); }
  }

  zoomBy(factor) {
    const center = { x: CANVAS_WIDTH / 2, y: CANVAS_HEIGHT / 2 };
    const before = screenToWorld(center, this.view);
    const zoom = Math.max(0.1, Math.min(4, this.view.zoom * factor));
    this.view = { x: center.x - before.x * zoom, y: center.y - before.y * zoom, zoom };
    this.draw();
  }

  fit() {
    this.view = fitView(this.document.elements);
    this.draw();
  }

  add(type) {
    const center = screenToWorld({ x: CANVAS_WIDTH / 2, y: CANVAS_HEIGHT / 2 }, this.view);
    const element = {
      id: makeId('element'), type, x: Math.round(center.x - 80), y: Math.round(center.y - 50),
      width: type === 'note' ? 170 : 180, height: type === 'ellipse' ? 110 : 100,
      text: type === 'note' ? 'New note' : '', color: type === 'note' ? '#fff59d' : '#dbeafe',
    };
    this.document.elements.push(element);
    this.mode = 'select';
    this.changed();
    this.select(element.id);
    this.renderToolbar();
  }

  removeSelected() {
    const item = this.selectedItem();
    if (!item) return;
    if ('text' in item) {
      this.document.elements = this.document.elements.filter((element) => element.id !== item.id);
      this.document.connectors = this.document.connectors.filter((connector) => connector.from !== item.id && connector.to !== item.id);
    } else this.document.connectors = this.document.connectors.filter((connector) => connector.id !== item.id);
    this.selected = null;
    this.changed();
    this.select(null);
  }

  renderToolbar() {
    const button = (label, action, disabled = false, className = '') => h('button', { class: `btn small-btn ${className}`, type: 'button', text: label, disabled, onclick: action });
    const toolbar = h('div', { class: 'artifact-kind-toolbar' },
      button('Select', () => { this.mode = 'select'; this.connectFrom = null; this.renderToolbar(); }, false, this.mode === 'select' ? 'active' : ''),
      button('Pan', () => { this.mode = 'pan'; this.connectFrom = null; this.renderToolbar(); }, false, this.mode === 'pan' ? 'active' : ''),
      button('+ Note', () => this.add('note'), !this.canEdit),
      button('+ Rectangle', () => this.add('rectangle'), !this.canEdit),
      button('+ Ellipse', () => this.add('ellipse'), !this.canEdit),
      button(this.connectFrom ? 'Choose target…' : '+ Connector', () => {
        this.mode = 'connect';
        this.connectFrom = this.selected && this.document.elements.some((element) => element.id === this.selected) ? this.selected : null;
        this.renderToolbar();
      }, !this.canEdit, this.mode === 'connect' ? 'active' : ''),
      h('span', { class: 'toolbar-spacer' }),
      button('−', () => this.zoomBy(1 / 1.2), false, 'zoom-button'),
      this.zoomLabel,
      button('+', () => this.zoomBy(1.2), false, 'zoom-button'),
      button('Fit view', () => this.fit()),
      button('Delete', () => this.removeSelected(), !this.canEdit || !this.selected),
    );
    this.toolbar?.replaceWith(toolbar);
    this.toolbar = toolbar;
  }

  draw() {
    const focused = this.scene.contains(document.activeElement) ? document.activeElement.getAttribute('data-id') : null;
    this.scene.replaceChildren();
    this.scene.setAttribute('transform', `translate(${this.view.x} ${this.view.y}) scale(${this.view.zoom})`);
    this.zoomLabel.textContent = `${Math.round(this.view.zoom * 100)}%`;
    for (const connector of this.document.connectors) {
      const from = this.document.elements.find((element) => element.id === connector.from);
      const to = this.document.elements.find((element) => element.id === connector.to);
      if (!from || !to) continue;
      const start = { x: from.x + from.width / 2, y: from.y + from.height / 2 };
      const end = { x: to.x + to.width / 2, y: to.y + to.height / 2 };
      const selected = connector.id === this.selected;
      const group = svgElement('g', { 'data-id': connector.id, tabindex: 0, role: 'button', 'aria-label': `Connector ${connector.label || `from ${from.text || from.type} to ${to.text || to.type}`}` });
      group.append(
        svgElement('line', { x1: start.x, y1: start.y, x2: end.x, y2: end.y, stroke: 'transparent', 'stroke-width': 18 }),
        svgElement('line', { x1: start.x, y1: start.y, x2: end.x, y2: end.y, stroke: selected ? '#636bfe' : connector.color, 'stroke-width': selected ? 4 : 2, 'marker-end': this.markerUrl }),
      );
      if (connector.label) group.append(svgElement('text', { x: (start.x + end.x) / 2, y: (start.y + end.y) / 2 - 8, 'text-anchor': 'middle', fill: '#475569', 'font-size': 14 }, connector.label));
      this.scene.append(group);
    }
    for (const element of this.document.elements) {
      const selected = element.id === this.selected;
      const group = svgElement('g', { 'data-id': element.id, transform: `translate(${element.x} ${element.y})`, tabindex: 0, role: 'button', 'aria-label': `${element.type}: ${element.text || 'no label'}` });
      const shape = element.type === 'ellipse'
        ? svgElement('ellipse', { cx: element.width / 2, cy: element.height / 2, rx: element.width / 2, ry: element.height / 2 })
        : svgElement('rect', { width: element.width, height: element.height, rx: element.type === 'note' ? 5 : 2 });
      shape.setAttribute('fill', element.color);
      shape.setAttribute('stroke', selected ? '#636bfe' : '#94a3b8');
      shape.setAttribute('stroke-width', selected ? 3 : 1.2);
      group.append(shape);
      const lines = element.text.split('\n').slice(0, Math.max(1, Math.floor((element.height - 16) / 20)));
      const text = svgElement('text', { x: 10, y: 25, fill: '#1f2937', 'font-size': 15, 'font-family': 'system-ui, sans-serif' });
      lines.forEach((line, index) => text.append(svgElement('tspan', { x: 10, dy: index ? 20 : 0 }, line.slice(0, 200))));
      group.append(text);
      group.addEventListener('dblclick', () => { if (this.canEdit) { this.labelInput.focus(); this.labelInput.select(); } });
      this.scene.append(group);
    }
    if (focused) [...this.scene.children].find(node => node.getAttribute('data-id') === focused)?.focus({ preventScroll: true });
  }

  render() {
    this.renderToolbar();
    const inspector = h('div', { class: 'whiteboard-inspector' }, this.labelInput, this.colorInput);
    this.container.replaceChildren(this.toolbar, inspector, h('div', { class: 'whiteboard-canvas-wrap' }, this.svg));
    this.draw();
  }

  exportSVG() {
    const copy = this.svg.cloneNode(true);
    copy.setAttribute('xmlns', SVG_NS);
    copy.removeAttribute('tabindex');
    copy.removeAttribute('role');
    copy.removeAttribute('class');
    copy.querySelectorAll('[tabindex], [data-id]').forEach((node) => {
      node.removeAttribute('tabindex');
      node.removeAttribute('data-id');
      node.removeAttribute('role');
      node.removeAttribute('aria-label');
    });
    const scene = copy.querySelector('g');
    const view = fitView(this.document.elements);
    scene.setAttribute('transform', `translate(${view.x} ${view.y}) scale(${view.zoom})`);
    return `<?xml version="1.0" encoding="UTF-8"?>\n${new XMLSerializer().serializeToString(copy)}`;
  }
}
