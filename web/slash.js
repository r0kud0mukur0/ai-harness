// Slash-command prompt picker for the composer.

import { request } from './api.js';
import { h } from './ui.js';

const SLASH_RE = /(^|\s)\/([a-z0-9_-]*)$/i;

export class SlashPrompts {
  constructor({ textarea, form, commands = [] }) {
    this.commands = commands;
    this.textarea = textarea;
    this.form = form;
    this.form.classList.add('slash-host');
    this.prompts = null;
    this.loading = false;
    this.version = 0;
    this.popup = null;
    this.items = [];
    this.index = 0;
    this.range = null;
    this.dismissed = false;

    this.textarea.addEventListener('input', () => {
      this.dismissed = false;
      this.update();
    });
    this.textarea.addEventListener('keyup', () => this.update());
    this.textarea.addEventListener('click', () => this.update());
    this.form.addEventListener('keydown', (event) => this.onKeyDown(event), true);
    document.addEventListener('mousedown', (event) => {
      if (!this.popup) return;
      if (this.popup.contains(event.target) || this.textarea.contains(event.target)) return;
      this.close();
    });
  }

  refresh() {
    this.version++;
    this.prompts = null;
    this.loading = false;
    if (this.popup) this.update();
  }

  async load() {
    if (this.loading) return;
    this.loading = true;
    const version = this.version;
    try {
      const result = await request('/v1/prompts');
      if (version !== this.version) return;
      this.prompts = Array.isArray(result?.data) ? result.data : [];
    } catch {
      if (version !== this.version) return;
      this.prompts = [];
    } finally {
      if (version === this.version) {
        this.loading = false;
        this.update();
      }
    }
  }

  update() {
    if (this.dismissed) return;
    const caret = this.textarea.selectionStart ?? 0;
    const before = this.textarea.value.slice(0, caret);
    const match = SLASH_RE.exec(before);
    if (!match) {
      this.close();
      return;
    }
    this.range = {
      start: caret - match[2].length - 1,
      end: caret,
      query: match[2],
    };
    if (this.prompts === null) {
      if (!this.loading) this.load();
      this.render(this.matches(match[2]));
      return;
    }
    if (!this.prompts.length && !this.commands.length) {
      this.renderEmpty();
      return;
    }
    const matches = this.matches(match[2]);
    if (!matches.length) {
      this.close();
      return;
    }
    this.render(matches);
  }

  matches(query) {
    const needle = String(query || '').toLowerCase();
    const prefixed = [];
    const rest = [];
    for (const prompt of [...(this.range?.start === 0 ? this.commands : []), ...(this.prompts || [])]) {
      const command = String(prompt.command || '').toLowerCase();
      if (command.startsWith(needle)) prefixed.push(prompt);
      else if (String(prompt.title || '').toLowerCase().includes(needle)) rest.push(prompt);
    }
    return [...prefixed, ...rest];
  }

  ensurePopup() {
    if (this.popup) return;
    this.popup = h('div', {
      class: 'slash-popup',
      role: 'listbox',
      'aria-label': 'Commands and prompts',
    });
    this.form.append(this.popup);
  }

  renderLoading() {
    this.ensurePopup();
    this.items = [];
    this.popup.replaceChildren(h('div', { class: 'slash-loading', text: 'Loading prompts…' }));
  }

  renderEmpty() {
    this.ensurePopup();
    this.items = [];
    this.popup.replaceChildren(h('div', {
      class: 'slash-empty',
      role: 'option',
      'aria-disabled': 'true',
      text: 'No prompts yet — add them in Library',
    }));
  }

  render(matches) {
    this.ensurePopup();
    if (this.index >= matches.length) this.index = 0;
    if (this.index < 0) this.index = 0;
    this.items = matches.map((prompt, index) => {
      const item = h('button', {
        class: 'slash-item',
        type: 'button',
        role: 'option',
        'aria-selected': String(index === this.index),
        onclick: () => this.insert(prompt),
      },
        h('span', { class: 'slash-command', text: `/${prompt.command}` }),
        h('span', { class: 'slash-title', text: prompt.title || '' }),
      );
      return { prompt, el: item };
    });
    this.popup.replaceChildren(...this.items.map((item) => item.el));
    this.highlight();
  }

  highlight() {
    for (let index = 0; index < this.items.length; index += 1) {
      const item = this.items[index];
      item.el.setAttribute('aria-selected', String(index === this.index));
      if (index === this.index) item.el.scrollIntoView({ block: 'nearest' });
    }
  }

  move(delta) {
    if (!this.items.length) return;
    this.index = (this.index + delta + this.items.length) % this.items.length;
    this.highlight();
  }

  insert(prompt) {
    const range = this.range;
    if (!range) return;
    const value = this.textarea.value;
    const before = value.slice(0, range.start);
    const after = value.slice(range.end);
    const content = prompt.action ? '' : String(prompt.content ?? '');
    this.textarea.value = before + content + after;
    const caret = before.length + content.length;
    this.textarea.setSelectionRange(caret, caret);
    this.close();
    this.textarea.dispatchEvent(new Event('input', { bubbles: true }));
    this.textarea.focus();
    if (prompt.action) prompt.action();
  }

  onKeyDown(event) {
    if (!this.popup) return;
    const key = event.key;
    if (key !== 'ArrowDown' && key !== 'ArrowUp' && key !== 'Enter' && key !== 'Tab' && key !== 'Escape') return;
    event.preventDefault();
    event.stopPropagation();
    if (key === 'ArrowDown') this.move(1);
    else if (key === 'ArrowUp') this.move(-1);
    else if (key === 'Escape') {
      this.dismissed = true;
      this.close();
    } else {
      const item = this.items[this.index];
      if (item) this.insert(item.prompt);
      else this.close();
    }
  }

  close() {
    if (this.popup) {
      this.popup.remove();
      this.popup = null;
    }
    this.items = [];
    this.range = null;
  }
}
