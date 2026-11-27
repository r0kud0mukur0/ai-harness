import { renderMarkdown } from './markdown.js';
import { h, toast, copyText, shortHost, modelLabel } from './ui.js';

export class MessageView {
  constructor(chat) {
    this.chat = chat;
    this.listEl = chat.listEl;
    this.messagesEl = chat.messagesEl;
    this.emptyEl = chat.emptyEl;
    this.jumpEl = chat.jumpEl;
    this.inputEl = chat.inputEl;
  }

  renderMessages() {
    const chat = this.chat;
    this.listEl.replaceChildren();
    for (const message of chat.messages) {
      this.listEl.append(this.messageNode(message));
    }
    this.emptyEl.hidden = chat.messages.length > 0;
    this.updateJump();
  }

  messageNode(message) {
    return message.role === 'user' ? this.userNode(message) : this.assistantNode(message);
  }

  userNode(message) {
    const chat = this.chat;
    const node = h('article', { class: 'message user', dataset: { messageId: message.id } });
    if (chat.editingId === message.id) {
      const textarea = h('textarea', { 'aria-label': 'Edit message' });
      textarea.value = message.content || '';
      node.append(h('div', { class: 'user-bubble editing' }, textarea,
        h('div', { class: 'edit-actions' },
          h('button', { class: 'btn', type: 'button', dataset: { action: 'cancel-edit' }, text: 'Cancel' }),
          h('button', { class: 'btn primary', type: 'button', dataset: { action: 'save-edit' }, text: 'Save' }),
        ),
      ));
    } else {
      node.append(h('div', { class: 'user-bubble', text: message.content || '' }));
    }
    node.append(h('div', { class: 'message-actions' },
      h('button', { class: 'action-btn', type: 'button', dataset: { action: 'copy' }, text: 'Copy' }),
      h('button', { class: 'action-btn', type: 'button', dataset: { action: 'edit' }, text: 'Edit', disabled: chat.streaming }),
    ));
    const siblings = this.siblingNode(message);
    if (siblings) node.append(siblings);
    return node;
  }

  assistantNode(message) {
    const chat = this.chat;
    const node = h('article', { class: 'message assistant', dataset: { messageId: message.id } });
    node.append(h('div', { class: 'msg-head' },
      h('span', { class: 'msg-role', text: 'AI Harness' }),
      h('span', { class: 'msg-model', text: modelLabel(message.model || chat.model) }),
    ));

    if (message.thinking) {
      node.append(h('details', { class: 'thinking' },
        h('summary', { text: this.thinkingLabel(message) }),
        h('div', { class: 'thinking-body', text: message.thinking }),
      ));
    }

    const tools = h('div', { class: 'tools' });
    this.fillTools(tools, message);
    node.append(tools);

    node.append(h('div', { class: 'answer', 'aria-live': 'polite', html: renderMarkdown(message.content || '') }));

    const typing = h('div', { class: 'typing' },
      h('span', { class: 'spinner' }),
      h('span', { text: 'Writing…' }),
    );
    typing.hidden = !(message.status === 'streaming' && !message.content && !this.toolsFor(message).length);
    node.append(typing);

    const sources = h('div', { class: 'sources' });
    this.fillSources(sources, message);
    node.append(sources);

    const status = h('div', { class: 'msg-status' });
    this.fillStatus(status, message);
    node.append(status);

    node.append(h('div', { class: 'message-actions' },
      h('button', { class: 'action-btn', type: 'button', dataset: { action: 'copy' }, text: 'Copy' }),
      h('button', { class: 'action-btn', type: 'button', dataset: { action: 'regenerate' }, text: 'Regenerate', disabled: chat.streaming }),
    ));
    const siblings = this.siblingNode(message);
    if (siblings) node.append(siblings);
    return node;
  }

  siblingNode(message) {
    const ids = Array.isArray(message.sibling_ids) ? message.sibling_ids : [];
    if (ids.length <= 1) return null;
    const index = ids.indexOf(message.id);
    if (index < 0) return null;
    return h('div', { class: 'siblings' },
      h('button', { type: 'button', 'aria-label': 'Previous version', dataset: { action: 'sibling-prev' }, text: '‹', disabled: this.chat.streaming || index === 0 }),
      h('span', { text: `${index + 1}/${ids.length}` }),
      h('button', { type: 'button', 'aria-label': 'Next version', dataset: { action: 'sibling-next' }, text: '›', disabled: this.chat.streaming || index === ids.length - 1 }),
    );
  }

  toolsFor(message) {
    const live = this.chat.toolActivities.get(message.id);
    if (live && live.length) return live;
    const calls = message.tool_calls && Array.isArray(message.tool_calls.calls) ? message.tool_calls.calls : [];
    return calls.map((call) => ({
      id: call.id, name: call.name, args: call.arguments, done: true, ok: call.ok !== false,
    }));
  }

  sourcesFor(message) {
    if (Array.isArray(message.sources) && message.sources.length) return message.sources;
    return this.chat.sources.get(message.id) || [];
  }

  toolLabel(tool) {
    const args = tool.args && typeof tool.args === 'object' ? tool.args : {};
    switch (tool.name) {
      case 'web_search': return `Searching the web: ${args.query || ''}`;
      case 'fetch_url': return `Reading ${args.url || ''}`;
      case 'run_shell': return 'Running a command';
      case 'read_file': return `Reading ${args.path || 'a file'}`;
      case 'write_file': return `Writing ${args.path || 'a file'}`;
      case 'list_files': return `Listing ${args.path || 'files'}`;
      default: return `Using ${tool.name || 'a tool'}`;
    }
  }

  thinkingLabel(message) {
    if (message.status === 'streaming') {
      if (this.chat.thinkingStartedAt) {
        const seconds = Math.max(0, Math.round((Date.now() - this.chat.thinkingStartedAt) / 1000));
        return `Thinking… ${seconds}s`;
      }
      return 'Thinking…';
    }
    const seconds = this.chat.thinkingSeconds.get(message.id);
    if (seconds != null) return `Thought for ${Math.round(seconds)} s`;
    return 'Thoughts';
  }

  fillTools(container, message) {
    const tools = this.toolsFor(message);
    container.replaceChildren();
    container.hidden = tools.length === 0;
    for (const tool of tools) {
      const icon = tool.done
        ? h('span', { class: tool.ok ? 'tool-ok' : 'tool-fail', text: tool.ok ? '✓' : '✗' })
        : h('span', { class: 'spinner' });
      container.append(h('div', { class: 'tool-line' },
        h('span', { class: 'tool-icon' }, icon),
        h('span', { text: this.toolLabel(tool) }),
      ));
    }
  }

  fillSources(container, message) {
    const sources = this.sourcesFor(message);
    container.replaceChildren();
    container.hidden = sources.length === 0;
    if (!sources.length) return;
    container.append(h('div', { class: 'sources-title', text: 'Sources' }));
    for (const source of sources) {
      if (!source || !/^https?:\/\//i.test(source.url || '')) continue;
      const label = source.title || shortHost(source.url);
      container.append(h('a', {
        href: source.url, target: '_blank', rel: 'noopener noreferrer', text: label, title: source.url,
      }));
    }
  }

  fillStatus(container, message) {
    container.replaceChildren();
    container.classList.toggle('failed', message.status === 'failed');
    if (message.status === 'failed' || message.status === 'cancelled') {
      container.hidden = false;
      container.append(h('span', { text: message.status === 'failed' ? 'Failed' : 'Stopped' }));
      container.append(h('button', { class: 'action-btn', type: 'button', dataset: { action: 'retry' }, text: 'Retry' }));
      return;
    }
    if (this.chat.queued && message.status === 'streaming') {
      container.hidden = false;
      container.append(h('span', { text: 'Waiting for the model…' }));
      return;
    }
    container.hidden = true;
  }

  updateStreamingNode() {
    const chat = this.chat;
    const message = chat.currentAssistant();
    if (!message) return;
    const node = this.listEl.querySelector(`[data-message-id="${cssEscape(message.id)}"]`);
    if (!node) {
      this.renderMessages();
      return;
    }
    const answer = node.querySelector('.answer');
    if (answer) answer.innerHTML = renderMarkdown(message.content || '');

    const thinking = node.querySelector('.thinking');
    if (message.thinking) {
      if (!thinking) {
        this.renderMessages();
        return;
      }
      const summary = thinking.querySelector('summary');
      if (summary) summary.textContent = this.thinkingLabel(message);
      const body = thinking.querySelector('.thinking-body');
      if (body) body.textContent = message.thinking;
    } else if (thinking) {
      thinking.remove();
    }

    const tools = node.querySelector('.tools');
    if (tools) this.fillTools(tools, message);
    else if (this.toolsFor(message).length) {
      this.renderMessages();
      return;
    }

    const sources = node.querySelector('.sources');
    if (sources) this.fillSources(sources, message);
    else if (this.sourcesFor(message).length) {
      this.renderMessages();
      return;
    }

    const status = node.querySelector('.msg-status');
    if (status) this.fillStatus(status, message);

    const typing = node.querySelector('.typing');
    if (typing) typing.hidden = !(message.status === 'streaming' && !message.content && !this.toolsFor(message).length);

    node.querySelectorAll('[data-action="regenerate"]').forEach((button) => { button.disabled = chat.streaming; });
    node.querySelectorAll('[data-action="sibling-prev"], [data-action="sibling-next"]').forEach((button) => { button.disabled = chat.streaming; });
    this.scrollToBottom();
  }

  onClick(event) {
    const chat = this.chat;
    const actionEl = event.target.closest('[data-action]');
    if (!actionEl) return;
    const action = actionEl.dataset.action;
    const messageEl = actionEl.closest('[data-message-id]');
    const id = messageEl ? messageEl.dataset.messageId : null;
    const message = id ? chat.messages.find((m) => m.id === id) : null;

    if (action === 'copy-code') {
      const code = actionEl.closest('.code-block')?.querySelector('code');
      if (code) copyText(code.textContent).then(() => toast('Copied', 'info')).catch(() => toast('Copy failed'));
      return;
    }
    if (action === 'copy' && message) {
      copyText(message.content).then(() => toast('Copied', 'info')).catch(() => toast('Copy failed'));
      return;
    }
    if (action === 'edit' && message) {
      chat.editingId = message.id;
      this.renderMessages();
      const textarea = this.listEl.querySelector(`[data-message-id="${cssEscape(message.id)}"] textarea`);
      if (textarea) {
        textarea.focus();
        textarea.setSelectionRange(textarea.value.length, textarea.value.length);
      }
      return;
    }
    if (action === 'cancel-edit') {
      chat.editingId = null;
      this.renderMessages();
      return;
    }
    if (action === 'save-edit' && message) {
      const textarea = messageEl.querySelector('textarea');
      if (textarea) chat.edit(message, textarea.value);
      return;
    }
    if (action === 'regenerate' && message) {
      chat.regenerate(message);
      return;
    }
    if (action === 'retry' && message) {
      chat.retry(message);
      return;
    }
    if (action === 'sibling-prev' && message) {
      chat.switchSibling(message, -1);
      return;
    }
    if (action === 'sibling-next' && message) {
      chat.switchSibling(message, 1);
    }
  }

  onScroll() {
    const el = this.messagesEl;
    this.chat.stick = el.scrollHeight - el.scrollTop - el.clientHeight < 90;
    this.updateJump();
  }

  updateJump() {
    const el = this.messagesEl;
    const overflow = el.scrollHeight > el.clientHeight + 20;
    this.jumpEl.hidden = !(overflow && !this.chat.stick && this.chat.messages.length > 0);
  }

  scrollToBottom(force = false) {
    if (!force && !this.chat.stick) return;
    this.messagesEl.scrollTop = this.messagesEl.scrollHeight;
    this.updateJump();
  }

  autoGrow() {
    this.inputEl.style.height = 'auto';
    this.inputEl.style.height = `${Math.min(this.inputEl.scrollHeight, 200)}px`;
  }
}

function cssEscape(value) {
  if (window.CSS && typeof window.CSS.escape === 'function') return window.CSS.escape(value);
  return String(value).replace(/["\\]/g, '\\$&');
}
