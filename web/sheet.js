import { h } from './ui.js';
import { clone, makeId } from './artifact-utils.js';

export const SHEET_LIMITS = Object.freeze({ rows: 200, columns: 52, tabs: 20, cells: 10000 });

export function defaultSheetDocument() {
  return { tabs: [{ id: 'tab-1', name: 'Sheet 1', rows: 12, columns: 8, cells: {} }], active_tab: 'tab-1' };
}

export function parseCoordinate(coordinate) {
  const match = /^([A-Z]{1,2})([1-9][0-9]{0,2})$/.exec(String(coordinate));
  if (!match) throw new Error(`Invalid cell coordinate: ${coordinate}`);
  const column = [...match[1]].reduce((value, letter) => value * 26 + letter.charCodeAt(0) - 64, 0);
  const row = Number(match[2]);
  if (row > SHEET_LIMITS.rows || column > SHEET_LIMITS.columns) throw new Error(`Cell is out of bounds: ${coordinate}`);
  return { row, column };
}

export function coordinateName(row, column) {
  if (!Number.isInteger(row) || !Number.isInteger(column) || row < 1 || column < 1 || row > SHEET_LIMITS.rows || column > SHEET_LIMITS.columns) {
    throw new Error('Cell is out of bounds.');
  }
  let value = column;
  let letters = '';
  while (value) {
    letters = String.fromCharCode(65 + ((value - 1) % 26)) + letters;
    value = Math.floor((value - 1) / 26);
  }
  return `${letters}${row}`;
}

export function parseRange(range) {
  const match = /^([A-Z]{1,2}[1-9][0-9]{0,2}):([A-Z]{1,2}[1-9][0-9]{0,2})$/.exec(String(range));
  if (!match) throw new Error('Use a range such as A1:B10.');
  const start = parseCoordinate(match[1]);
  const end = parseCoordinate(match[2]);
  if (start.row > end.row || start.column > end.column || (end.row - start.row + 1) * (end.column - start.column + 1) > 10000) {
    throw new Error('Range is inverted or too large.');
  }
  return { start, end };
}

class CalculationError extends Error {
  constructor(code) {
    super(code);
    this.code = code;
  }
}

class FormulaParser {
  constructor(source, context) {
    this.source = source;
    this.context = context;
    this.position = 0;
  }

  whitespace() {
    while (/\s/.test(this.source[this.position] || '')) this.position++;
  }

  eat(character) {
    this.whitespace();
    if (this.source[this.position] !== character) return false;
    this.position++;
    return true;
  }

  parse() {
    const value = this.expression();
    this.whitespace();
    if (this.position !== this.source.length) throw new CalculationError('#ERROR!');
    return this.finite(value);
  }

  finite(value) {
    if (this.context.syntaxOnly) return value;
    if (!Number.isFinite(value)) throw new CalculationError('#NUM!');
    return value;
  }

  expression() {
    let value = this.term();
    while (true) {
      if (this.eat('+')) value = this.finite(value + this.term());
      else if (this.eat('-')) value = this.finite(value - this.term());
      else return value;
    }
  }

  term() {
    let value = this.factor();
    while (true) {
      if (this.eat('*')) value = this.finite(value * this.factor());
      else if (this.eat('/')) {
        const divisor = this.factor();
        if (!this.context.syntaxOnly && divisor === 0) throw new CalculationError('#DIV/0!');
        value = this.finite(value / divisor);
      } else return value;
    }
  }

  factor() {
    const depth = this.context.depth;
    if (depth && depth.value >= 200) throw new CalculationError('#LIMIT!');
    if (depth) depth.value++;
    try {
      if (this.eat('+')) return this.factor();
      if (this.eat('-')) return -this.factor();
      return this.primary();
    } finally { if (depth) depth.value--; }
  }

  primary() {
    this.whitespace();
    if (this.eat('(')) {
      const value = this.expression();
      if (!this.eat(')')) throw new CalculationError('#ERROR!');
      return value;
    }
    const rest = this.source.slice(this.position);
    const number = /^(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?/.exec(rest);
    if (number) {
      this.position += number[0].length;
      const value = Number(number[0]);
      if (!Number.isFinite(value)) throw new CalculationError('#NUM!');
      return value;
    }
    const identifier = /^[A-Z]+/.exec(rest)?.[0];
    if (!identifier) throw new CalculationError('#ERROR!');
    this.position += identifier.length;
    this.whitespace();
    if (this.source[this.position] === '(') {
      this.position++;
      return this.function(identifier);
    }
    const digits = /^\d+/.exec(this.source.slice(this.position))?.[0];
    if (!digits) throw new CalculationError('#REF!');
    this.position += digits.length;
    const reference = `${identifier}${digits}`;
    try {
      const cell = parseCoordinate(reference);
      if (!this.context.syntaxOnly && (cell.row > this.context.rows || cell.column > this.context.columns)) throw new CalculationError('#REF!');
      return this.context.getCell(reference);
    } catch (error) {
      if (error instanceof CalculationError) throw error;
      throw new CalculationError('#REF!');
    }
  }

  function(name) {
    if (!['SUM', 'AVERAGE', 'MIN', 'MAX'].includes(name)) throw new CalculationError('#ERROR!');
    const values = [];
    let argumentsCount = 0;
    while (true) {
      argumentsCount++;
      if (argumentsCount > 32) throw new CalculationError('#LIMIT!');
      const saved = this.position;
      this.whitespace();
      const range = /^([A-Z]{1,2}\s*[1-9][0-9]{0,2})\s*:\s*([A-Z]{1,2}\s*[1-9][0-9]{0,2})/.exec(this.source.slice(this.position));
      if (range) {
        this.position += range[0].length;
        try {
          const { start, end } = parseRange(`${range[1]}:${range[2]}`.replace(/\s/g, ''));
          if (!this.context.syntaxOnly && (end.row > this.context.rows || end.column > this.context.columns)) throw new CalculationError('#REF!');
          values.push(...this.context.getRange(start, end));
        } catch (error) {
          if (error instanceof CalculationError) throw error;
          throw new CalculationError('#REF!');
        }
      } else {
        this.position = saved;
        values.push(this.expression());
      }
      if (this.eat(')')) break;
      if (!this.eat(',')) throw new CalculationError('#ERROR!');
    }
    if (!values.length) throw new CalculationError('#ERROR!');
    if (this.context.syntaxOnly) return 0;
    if (name === 'SUM') return this.finite(values.reduce((sum, value) => sum + value, 0));
    if (name === 'AVERAGE') return this.finite(values.reduce((sum, value) => sum + value, 0) / values.length);
    return this.finite(name === 'MIN' ? Math.min(...values) : Math.max(...values));
  }
}

class Calculator {
  constructor(document, tabId) {
    this.tab = document.tabs.find((tab) => tab.id === tabId);
    if (!this.tab) throw new Error('The selected tab no longer exists.');
    this.cache = new Map();
    this.visiting = new Set();
    this.operations = 0;
    this.depth = { value: 0 };
  }

  tick() {
    if (++this.operations > 50000) throw new CalculationError('#LIMIT!');
  }

  raw(coordinate) {
    return this.tab.cells[coordinate]?.value ?? '';
  }

  numeric(coordinate) {
    this.tick();
    const value = this.display(coordinate);
    if (typeof value === 'number') return value;
    if (value === '') return 0;
    if (typeof value === 'string' && value.startsWith('#')) throw new CalculationError(value);
    throw new CalculationError('#VALUE!');
  }

  display(coordinate) {
    if (this.cache.has(coordinate)) return this.cache.get(coordinate);
    if (this.visiting.has(coordinate)) throw new CalculationError('#CYCLE!');
    if (this.visiting.size >= 200) throw new CalculationError('#LIMIT!');
    this.visiting.add(coordinate);
    let result;
    try {
      const raw = this.raw(coordinate);
      if (typeof raw !== 'string') throw new CalculationError('#ERROR!');
      if (raw.startsWith('=')) {
        if (new TextEncoder().encode(raw).length > 512) throw new CalculationError('#LIMIT!');
        result = new FormulaParser(raw.slice(1), {
          rows: this.tab.rows,
          columns: this.tab.columns,
          depth: this.depth,
          getCell: (reference) => this.numeric(reference),
          getRange: (start, end) => {
            const values = [];
            for (let row = start.row; row <= end.row; row++) {
              for (let column = start.column; column <= end.column; column++) values.push(this.numeric(coordinateName(row, column)));
            }
            return values;
          },
        }).parse();
        result = Number(result.toPrecision(12));
      } else if (/^-?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/.test(raw.trim()) && raw.trim()) {
        result = Number(raw);
        if (!Number.isFinite(result)) throw new CalculationError('#NUM!');
      } else {
        result = raw;
      }
    } catch (error) {
      result = error instanceof CalculationError ? error.code : '#ERROR!';
    }
    this.visiting.delete(coordinate);
    this.cache.set(coordinate, result);
    if (typeof result === 'string' && result.startsWith('#')) throw new CalculationError(result);
    return result;
  }
}

export function calculateSheet(document, tabId = document.active_tab) {
  const calculator = new Calculator(document, tabId);
  const values = {};
  for (const coordinate of Object.keys(calculator.tab.cells).sort()) {
    try {
      values[coordinate] = calculator.display(coordinate);
    } catch (error) {
      values[coordinate] = error instanceof CalculationError ? error.code : '#ERROR!';
    }
  }
  return values;
}

export function rangeMatrix(document, tabId, range) {
  const { start, end } = parseRange(range);
  const calculator = new Calculator(document, tabId);
  if (end.row > calculator.tab.rows || end.column > calculator.tab.columns) throw new Error('Range exceeds selected tab bounds.');
  const matrix = [];
  for (let row = start.row; row <= end.row; row++) {
    const line = [];
    for (let column = start.column; column <= end.column; column++) {
      try { line.push(calculator.display(coordinateName(row, column))); }
      catch (error) { line.push(error instanceof CalculationError ? error.code : '#ERROR!'); }
    }
    matrix.push(line);
  }
  return matrix;
}

export function validateSheetDocument(document) {
  if (!document || !Array.isArray(document.tabs) || document.tabs.length < 1 || document.tabs.length > SHEET_LIMITS.tabs) throw new Error('Invalid sheet tabs.');
  const ids = new Set();
  let populated = 0;
  for (const tab of document.tabs) {
    if (!tab || typeof tab.id !== 'string' || !tab.id || ids.has(tab.id) || typeof tab.name !== 'string' || !tab.name.trim()) throw new Error('Invalid or duplicate tab.');
    if (!Number.isInteger(tab.rows) || !Number.isInteger(tab.columns) || tab.rows < 1 || tab.columns < 1 || tab.rows > SHEET_LIMITS.rows || tab.columns > SHEET_LIMITS.columns || !tab.cells || typeof tab.cells !== 'object' || Array.isArray(tab.cells)) throw new Error('Invalid tab bounds or cells.');
    ids.add(tab.id);
    populated += Object.keys(tab.cells).length;
    for (const [coordinate, cell] of Object.entries(tab.cells)) {
      const parsed = parseCoordinate(coordinate);
      if (parsed.row > tab.rows || parsed.column > tab.columns || !cell || typeof cell.value !== 'string' || cell.value.length > 4000) throw new Error(`Invalid cell ${coordinate}.`);
      if (cell.value.startsWith('=')) {
        if (new TextEncoder().encode(cell.value).length > 512) throw new Error('Formulas are limited to 512 UTF-8 bytes.');
        new FormulaParser(cell.value.slice(1), {
          syntaxOnly: true, rows: tab.rows, columns: tab.columns, getCell: () => 0, getRange: () => [0],
        }).parse();
      }
    }
  }
  if (populated > SHEET_LIMITS.cells || !ids.has(document.active_tab)) throw new Error('Invalid active tab or too many populated cells.');
  return document;
}

export function safeCSVText(value) {
  const text = String(value ?? '');
  return /^\s*[=+\-@]/.test(text) ? `'${text}` : text;
}

export function parseCSV(text) {
  if (String(text).length > 512 * 1024) throw new Error('CSV files are limited to 512 KiB.');
  const rows = [[]];
  let field = '';
  let quoted = false;
  let afterQuote = false;
  const pushField = () => {
    rows[rows.length - 1].push(field);
    field = '';
    afterQuote = false;
  };
  const pushRow = () => {
    pushField();
    rows.push([]);
  };
  for (let index = 0; index < text.length; index++) {
    const character = text[index];
    if (quoted) {
      if (character === '"') {
        if (text[index + 1] === '"') {
          field += '"';
          index++;
        } else {
          quoted = false;
          afterQuote = true;
        }
      } else field += character;
      continue;
    }
    if (afterQuote && character !== ',' && character !== '\n' && character !== '\r') throw new Error('Unexpected text after a quoted CSV field.');
    if (character === '"') {
      if (field || afterQuote) throw new Error('Unexpected quote in CSV field.');
      quoted = true;
    } else if (character === ',') pushField();
    else if (character === '\n' || character === '\r') {
      if (character === '\r' && text[index + 1] === '\n') index++;
      pushRow();
    } else field += character;
  }
  if (quoted) throw new Error('Unclosed quoted CSV field.');
  pushField();
  if (rows.length > 1 && rows[rows.length - 1].length === 1 && rows[rows.length - 1][0] === '' && /[\r\n]$/.test(text)) rows.pop();
  if (rows.length > SHEET_LIMITS.rows || rows.some((row) => row.length > SHEET_LIMITS.columns)) throw new Error('CSV exceeds the 200 row by 52 column limit.');
  return rows;
}

export function csvFromSheet(document, tabId = document.active_tab) {
  const tab = document.tabs.find((item) => item.id === tabId);
  if (!tab) throw new Error('The selected tab no longer exists.');
  const rows = [];
  for (let row = 1; row <= tab.rows; row++) {
    const values = [];
    for (let column = 1; column <= tab.columns; column++) {
      const text = safeCSVText(tab.cells[coordinateName(row, column)]?.value ?? '');
      values.push(/[",\r\n]/.test(text) ? `"${text.replace(/"/g, '""')}"` : text);
    }
    while (values.length && values[values.length - 1] === '') values.pop();
    rows.push(values.join(','));
  }
  while (rows.length && rows[rows.length - 1] === '') rows.pop();
  return `${rows.join('\r\n')}\r\n`;
}

export function importCSV(document, text) {
  const next = clone(document);
  const rows = parseCSV(text);
  const tab = next.tabs.find((item) => item.id === next.active_tab);
  tab.cells = {};
  tab.rows = Math.max(12, rows.length);
  tab.columns = Math.max(8, ...rows.map((row) => row.length));
  rows.forEach((row, rowIndex) => row.forEach((value, columnIndex) => {
    if (value !== '') tab.cells[coordinateName(rowIndex + 1, columnIndex + 1)] = { value: safeCSVText(value) };
  }));
  return next;
}

export class SheetEditor {
  constructor(container, document, { canEdit, onChange }) {
    this.container = container;
    this.document = clone(document);
    this.canEdit = canEdit;
    this.onChange = onChange;
    this.selected = 'A1';
    this.pendingCells = new Set();
    this.formulaInput = h('input', { class: 'input sheet-formula-input', type: 'text', disabled: !canEdit, 'aria-label': 'Selected cell value or formula' });
    this.formulaInput.addEventListener('input', () => this.updateCell(this.selected, this.formulaInput.value));
    this.render();
  }

  activeTab() {
    return this.document.tabs.find((tab) => tab.id === this.document.active_tab);
  }

  changed() {
    this.onChange(this.document);
  }

  updateCell(coordinate, value) {
    const tab = this.activeTab();
    const previous = tab.cells[coordinate];
    if ((previous?.value ?? '') === value) return;
    if (!value && !previous?.format) delete tab.cells[coordinate];
    else tab.cells[coordinate] = { ...previous, value };
    this.pendingCells.add(coordinate);
    this.changed();
  }

  setCell(coordinate, value) {
    this.updateCell(coordinate, value);
    if (this.pendingCells.delete(coordinate)) this.render();
  }

  render() {
    const tab = this.activeTab();
    const values = calculateSheet(this.document, tab.id);
    const tabs = h('div', { class: 'sheet-tabs', role: 'tablist', 'aria-label': 'Sheet tabs' });
    for (const item of this.document.tabs) {
      const button = h('button', { type: 'button', role: 'tab', 'aria-selected': item.id === tab.id, class: item.id === tab.id ? 'active' : '', text: item.name });
      button.addEventListener('click', () => {
        this.document.active_tab = item.id;
        this.selected = 'A1';
        this.changed();
        this.render();
      });
      tabs.append(button);
    }
    const addButton = (label, action, disabled = false) => h('button', { class: 'btn small-btn', type: 'button', text: label, disabled, onclick: action });
    const toolbar = h('div', { class: 'artifact-kind-toolbar' },
      addButton('+ Row', () => { tab.rows++; this.changed(); this.render(); }, !this.canEdit || tab.rows >= SHEET_LIMITS.rows),
      addButton('+ Column', () => { tab.columns++; this.changed(); this.render(); }, !this.canEdit || tab.columns >= SHEET_LIMITS.columns),
      addButton('+ Tab', () => this.addTab(), !this.canEdit || this.document.tabs.length >= SHEET_LIMITS.tabs),
      addButton('Rename tab', () => this.renameTab(), !this.canEdit),
      addButton('Delete tab', () => this.deleteTab(), !this.canEdit || this.document.tabs.length <= 1),
      h('span', { class: 'toolbar-spacer' }),
      addButton('Bold', () => this.format('bold'), !this.canEdit),
      addButton('Italic', () => this.format('italic'), !this.canEdit),
    );
    const table = h('table', { class: 'sheet-grid', 'aria-label': `${tab.name} cells` });
    const header = h('tr', {}, h('th', { class: 'sheet-row-number', text: '' }));
    for (let column = 1; column <= tab.columns; column++) header.append(h('th', { scope: 'col', text: coordinateName(1, column).replace('1', '') }));
    table.append(header);
    for (let row = 1; row <= tab.rows; row++) {
      const line = h('tr', {}, h('th', { scope: 'row', class: 'sheet-row-number', text: row }));
      for (let column = 1; column <= tab.columns; column++) {
        const coordinate = coordinateName(row, column);
        const raw = tab.cells[coordinate]?.value ?? '';
        const computed = values[coordinate] ?? '';
        const format = tab.cells[coordinate]?.format || {};
        const input = h('input', {
          class: `sheet-cell ${String(computed).startsWith('#') ? 'cell-error' : ''}`,
          value: String(computed), 'aria-label': `${coordinate}, ${raw.startsWith('=') ? `formula ${raw}, value ${computed}` : computed}`,
          title: String(computed).startsWith('#') ? `${coordinate}: ${computed}` : coordinate,
          readOnly: !this.canEdit,
          style: `font-weight:${format.bold ? '700' : '400'};font-style:${format.italic ? 'italic' : 'normal'};color:${format.color || 'inherit'};background:${format.background || 'transparent'}`,
        });
        input.addEventListener('focus', () => {
          this.selected = coordinate;
          const currentValue = tab.cells[coordinate]?.value ?? '';
          input.value = currentValue;
          this.formulaInput.value = currentValue;
          this.container.querySelector('.sheet-selected-coordinate').textContent = coordinate;
          input.select();
        });
        input.addEventListener('input', () => {
          this.updateCell(coordinate, input.value);
          this.formulaInput.value = input.value;
        });
        input.addEventListener('blur', () => this.setCell(coordinate, input.value));
        input.addEventListener('keydown', (event) => {
          if (event.key === 'Enter') {
            event.preventDefault();
            input.blur();
            const next = coordinateName(Math.min(tab.rows, row + 1), column);
            this.container.querySelector(`input[aria-label^="${next},"]`)?.focus();
          }
        });
        line.append(h('td', {}, input));
      }
      table.append(line);
    }
    this.formulaInput.value = tab.cells[this.selected]?.value ?? '';
    this.formulaInput.onkeydown = (event) => {
      if (event.key === 'Enter') {
        event.preventDefault();
        this.setCell(this.selected, this.formulaInput.value);
      }
    };
    const formulaBar = h('div', { class: 'sheet-formula-bar' },
      h('span', { class: 'sheet-selected-coordinate', text: this.selected }), this.formulaInput,
    );
    this.container.replaceChildren(toolbar, formulaBar, h('div', { class: 'sheet-grid-wrap' }, table), tabs);
    this.pendingCells.clear();
  }

  addTab() {
    const id = makeId('tab');
    const number = this.document.tabs.length + 1;
    this.document.tabs.push({ id, name: `Sheet ${number}`, rows: 12, columns: 8, cells: {} });
    this.document.active_tab = id;
    this.selected = 'A1';
    this.changed();
    this.render();
  }

  renameTab() {
    const tab = this.activeTab();
    const name = window.prompt('Tab name', tab.name)?.trim();
    if (!name) return;
    if (name.length > 80) return window.alert('Tab names are limited to 80 characters.');
    tab.name = name;
    this.changed();
    this.render();
  }

  deleteTab() {
    const tab = this.activeTab();
    if (!window.confirm(`Delete tab “${tab.name}” and its cells?`)) return;
    this.document.tabs = this.document.tabs.filter((item) => item.id !== tab.id);
    this.document.active_tab = this.document.tabs[0].id;
    this.selected = 'A1';
    this.changed();
    this.render();
  }

  format(key) {
    const tab = this.activeTab();
    const cell = { ...(tab.cells[this.selected] || { value: '' }) };
    cell.format = { ...cell.format, [key]: !cell.format?.[key] };
    tab.cells[this.selected] = cell;
    this.changed();
    this.render();
  }
}
