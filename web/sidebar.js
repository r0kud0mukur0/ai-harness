import { request } from './api.js';
import { h, toast, debounce, openModal, confirmDialog, sortConversations } from './ui.js';
import { moveToFolderDialog, tagsDialog, shareDialog } from './chatmeta.js';

export class Sidebar {
  constructor(callbacks = {}) {
    this.callbacks = callbacks;
    this.listEl = document.getElementById('conversation-list');
    this.searchEl = document.getElementById('search');
    this.emptyEl = document.getElementById('sidebar-empty');
    this.loadingEl = document.getElementById('sidebar-loading');
    this.conversations = [];
    this.nextBefore = null;
    this.query = '';
    this.loading = false;
    this.pendingReset = false;
    this.activeId = null;
    this.menu = null;
    this.filter = {};

    const search = debounce(() => this.load(true), 250);
    this.searchEl.addEventListener('input', search);
    this.listEl.addEventListener('scroll', () => this.onScroll(), { passive: true });
    document.addEventListener('click', (event) => {
      if (!this.menu) return;
      if (this.menu.contains(event.target) || this.menu.anchor?.contains(event.target)) return;
      this.closeMenu();
    });
    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') this.closeMenu();
    });
  }

  setFilter(filter = {}) {
    this.filter = filter;
    this.load(true);
  }

  async load(reset = true) {
    if (this.loading) {
      if (reset) this.pendingReset = true;
      return;
    }
    this.loading = true;
    this.query = this.searchEl.value.trim();
    if (reset) {
      this.nextBefore = null;
      this.loadingEl.hidden = false;
      this.emptyEl.hidden = true;
    }
    try {
      const page = await request('/v1/conversations', {
        query: {
          q: this.query || undefined, before: reset ? undefined : this.nextBefore, limit: 50,
          folder_id: this.filter.folder_id, tag: this.filter.tag,
        },
      });
      const data = Array.isArray(page?.data) ? page.data : [];
      if (reset) {
        this.conversations = data;
      } else {
        const seen = new Set(this.conversations.map((conversation) => conversation.id));
        this.conversations.push(...data.filter((conversation) => !seen.has(conversation.id)));
      }
      this.nextBefore = page?.next_before || null;
      this.conversations = sortConversations(this.conversations);
      this.render();
    } catch (error) {
      if (error && error.name !== 'AbortError') toast(error.message || "Can't reach the server");
    } finally {
      this.loading = false;
      this.loadingEl.hidden = true;
      if (this.pendingReset) {
        this.pendingReset = false;
        this.load(true);
      }
    }
  }

  onScroll() {
    if (this.loading || !this.nextBefore) return;
    const el = this.listEl;
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 220) this.load(false);
  }

  setActive(id) {
    this.activeId = id || null;
    this.render();
  }

  upsert(conversation) {
    if (!conversation || !conversation.id) return;
    const index = this.conversations.findIndex((item) => item.id === conversation.id);
    if (index >= 0) this.conversations[index] = conversation;
    else this.conversations.unshift(conversation);
    this.conversations = sortConversations(this.conversations);
    this.render();
  }

  updateTitle(id, title) {
    const conversation = this.conversations.find((item) => item.id === id);
    if (!conversation) return;
    conversation.title = title || null;
    this.render();
  }

  remove(id) {
    this.conversations = this.conversations.filter((conversation) => conversation.id !== id);
    if (this.activeId === id) this.activeId = null;
    this.render();
  }

  render() {
    this.closeMenu();
    this.listEl.replaceChildren();
    for (const conversation of this.conversations) {
      this.listEl.append(this.item(conversation));
    }
    const empty = this.conversations.length === 0;
    this.emptyEl.hidden = !empty || this.loading;
    this.emptyEl.textContent = this.query ? 'No chats match your search.' : 'No chats yet. Start a new chat.';
  }

  item(conversation) {
    const active = conversation.id === this.activeId;
    const item = h('div', { class: `conversation-item ${active ? 'active' : ''}` });
    const open = h('button', { class: 'conv-open', type: 'button', title: conversation.title || 'New chat', 'aria-current': active ? 'page' : undefined },
      conversation.pinned ? h('span', { class: 'conv-pin', text: '⌖', 'aria-label': 'Pinned' }) : null,
      h('span', { class: 'conv-title', text: conversation.title || 'New chat' }),
    );
    open.addEventListener('click', () => {
      this.closeMenu();
      this.callbacks.onOpen?.(conversation.id);
    });

    const menuButton = h('button', {
      class: 'conv-menu-btn', type: 'button', 'aria-label': `Options for ${conversation.title || 'New chat'}`,
      'aria-haspopup': 'menu', 'aria-expanded': 'false', text: '⋯',
    });
    menuButton.addEventListener('click', (event) => {
      event.stopPropagation();
      if (this.menu && this.menu.anchor === menuButton) this.closeMenu(true);
      else this.openMenu(menuButton, conversation);
    });

    item.append(open, menuButton);
    return item;
  }

  openMenu(anchor, conversation) {
    this.closeMenu();
    const menu = h('div', { class: 'conv-menu', role: 'menu' });
    const add = (label, action, danger = false) => {
      const button = h('button', { type: 'button', role: 'menuitem', class: danger ? 'danger' : '', text: label });
      button.addEventListener('click', () => {
        this.closeMenu();
        anchor.focus();
        action();
      });
      menu.append(button);
    };
    add('Rename', () => this.rename(conversation));
    add(conversation.pinned ? 'Unpin' : 'Pin', () => this.pin(conversation));
    add('Move to folder', async () => {
      const updated = await moveToFolderDialog(conversation);
      if (updated) this.load(true);
    });
    add('Tags', async () => {
      const tags = await tagsDialog(conversation);
      if (tags) {
        conversation.tags = tags;
        this.callbacks.onTagsChanged?.();
        if (this.filter.tag) this.load(true);
      }
    });
    add('Share link', () => shareDialog(conversation));
    add('Archive', () => this.archive(conversation));
    add('Delete', () => this.delete(conversation), true);
    menu.anchor = anchor;
    anchor.setAttribute('aria-expanded', 'true');
    anchor.parentElement.append(menu);
    this.menu = menu;
    menu.addEventListener('keydown', (event) => {
      const items = [...menu.querySelectorAll('[role="menuitem"]')];
      const index = items.indexOf(document.activeElement);
      let next = null;
      if (event.key === 'ArrowDown') next = items[(index + 1 + items.length) % items.length];
      else if (event.key === 'ArrowUp') next = items[(index - 1 + items.length) % items.length];
      else if (event.key === 'Home') next = items[0];
      else if (event.key === 'End') next = items[items.length - 1];
      else if (event.key === 'Escape' || event.key === 'Tab') {
        event.preventDefault();
        event.stopPropagation();
        this.closeMenu(true);
        return;
      }
      if (next) {
        event.preventDefault();
        next.focus();
      }
    });
    menu.querySelector('button')?.focus();
  }

  closeMenu(restoreFocus = false) {
    if (!this.menu) return;
    const anchor = this.menu.anchor;
    if (anchor) anchor.setAttribute('aria-expanded', 'false');
    this.menu.remove();
    this.menu = null;
    if (restoreFocus) anchor?.focus();
  }

  rename(conversation) {
    const input = h('input', { class: 'input', type: 'text', value: conversation.title || '', 'aria-label': 'Chat title' });
    const body = h('div', {},
      h('label', { class: 'field' }, h('span', { text: 'Title' }), input),
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => modal.close() }),
        h('button', { class: 'btn primary', type: 'button', text: 'Save', onclick: () => save() }),
      ),
    );
    const modal = openModal({ title: 'Rename chat', content: body });
    const save = async () => {
      const title = input.value.trim();
      if (!title) return;
      try {
        const updated = await request(`/v1/conversations/${conversation.id}`, { method: 'PATCH', body: { title } });
        const next = updated?.conversation || { ...conversation, title };
        this.upsert(next);
        this.callbacks.onRenamed?.(conversation.id, title);
        modal.close();
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    };
    input.addEventListener('keydown', (event) => {
      if (event.key === 'Enter') { event.preventDefault(); save(); }
    });
  }

  async pin(conversation) {
    try {
      const updated = await request(`/v1/conversations/${conversation.id}`, {
        method: 'PATCH', body: { pinned: !conversation.pinned },
      });
      this.upsert(updated?.conversation || { ...conversation, pinned: !conversation.pinned });
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }

  async archive(conversation) {
    try {
      await request(`/v1/conversations/${conversation.id}`, { method: 'PATCH', body: { archived: true } });
      this.remove(conversation.id);
      this.callbacks.onArchived?.(conversation.id);
      toast('Archived', 'info');
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }

  async delete(conversation) {
    const ok = await confirmDialog({
      title: 'Delete chat?',
      message: `“${conversation.title || 'New chat'}” and its messages will be permanently deleted.`,
      confirmLabel: 'Delete',
    });
    if (!ok) return;
    try {
      await request(`/v1/conversations/${conversation.id}`, { method: 'DELETE' });
      this.remove(conversation.id);
      this.callbacks.onDeleted?.(conversation.id);
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }
}
