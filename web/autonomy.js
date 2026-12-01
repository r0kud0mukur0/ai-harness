// Notifications (the inbox) and the unread badge. Scheduled jobs live in automations.js.

import { request } from './api.js';
import { h, toast, mountView, emptyState } from './ui.js';

/** Date and time, short (job times matter to the minute, unlike conversation dates). */
function when(value) {
  if (!value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

export function openInbox({ container, onOpenConversation, onUnreadChanged } = {}) {
  const modal = mountView({ container, sheet: true, title: 'Notifications' });
  const body = modal.body;
  let unread = 0;
  let before = null;

  const unreadText = h('span', { class: 'muted small' });
  const markAll = h('button', { class: 'btn', type: 'button', text: 'Mark all read' });
  const header = h('div', { class: 'page-toolbar' }, unreadText, markAll);
  const list = h('div', { class: 'notification-list' });
  const footer = h('div', {});
  body.append(header, list, footer);

  const setUnread = (count) => {
    unread = Number(count) || 0;
    unreadText.textContent = `${unread} unread`;
    onUnreadChanged?.(unread);
  };

  async function refreshUnread() {
    try {
      const result = await request('/v1/inbox', { query: { unread: true, limit: 1 } });
      setUnread(result?.unread_count ?? unread);
    } catch {
      // Keep the last known count.
    }
  }

  function renderFooter() {
    footer.replaceChildren();
    if (!before) return;
    const button = h('button', { class: 'btn', type: 'button', text: 'Load more' });
    button.addEventListener('click', async () => {
      button.disabled = true;
      try {
        const result = await request('/v1/inbox', { query: { before, limit: 50 } });
        const items = Array.isArray(result?.data) ? result.data : [];
        for (const item of items) list.append(renderItem(item));
        before = result?.next_before || null;
        setUnread(result?.unread_count ?? unread);
        renderFooter();
      } catch (error) {
        toast(error.message || "Can't reach the server");
        button.disabled = false;
      }
    });
    footer.append(button);
  }

  function renderItem(item) {
    const isUnread = !item.read_at;
    const titleText = `${item.kind === 'job_failed' ? 'Failed: ' : ''}${item.title || ''}`;
    const rawBody = String(item.body || '');
    const bodyText = rawBody.length > 300 ? `${rawBody.slice(0, 300)}…` : rawBody;
    const title = h('div', { class: `notification-title${isUnread ? ' unread' : ''}`, text: titleText });
    const date = h('span', { class: 'muted small', text: when(item.created_at) });
    const head = h('div', { class: 'notification-head' }, isUnread ? h('span', { class: 'unread-dot', 'aria-label': 'Unread' }) : null, title, date);
    const bodyNode = bodyText ? h('div', { class: 'notification-body', text: bodyText }) : null;
    const actions = h('div', { class: 'notification-actions' });
    const del = h('button', { class: 'link-btn', type: 'button', text: 'Delete' });
    actions.append(del);
    let unreadBtn = null;
    if (!isUnread) {
      unreadBtn = h('button', { class: 'link-btn', type: 'button', text: 'Mark unread' });
      actions.append(unreadBtn);
    }
    const node = h('article', { class: `notification${isUnread ? ' unread' : ''}${item.kind === 'job_failed' ? ' failed' : ''}` }, head, bodyNode, actions);
    const open = h('button', { class: 'btn', type: 'button', text: item.conversation_id ? 'Open chat' : 'Mark read' });
    actions.prepend(open);

    open.addEventListener('click', async () => {
      open.disabled = true;
      let nextItem = item;
      try {
        const result = await request(`/v1/inbox/${item.id}`, { method: 'PATCH', body: { read: true } });
        setUnread(result?.unread_count ?? unread);
        nextItem = result?.item || { ...item, read_at: item.read_at || new Date().toISOString() };
      } catch (error) {
        toast(error.message || "Can't reach the server");
        open.disabled = false;
      }
      if (item.conversation_id) {
        onOpenConversation?.(item.conversation_id);
        modal.close();
        return;
      }
      node.replaceWith(renderItem(nextItem));
    });

    del.addEventListener('click', async (event) => {
      event.stopPropagation();
      del.disabled = true;
      try {
        const result = await request(`/v1/inbox/${item.id}`, { method: 'DELETE' });
        node.remove();
        if (result && typeof result.unread_count === 'number') setUnread(result.unread_count);
        else await refreshUnread();
      } catch (error) {
        toast(error.message || "Can't reach the server");
        del.disabled = false;
      }
    });

    if (unreadBtn) {
      unreadBtn.addEventListener('click', async (event) => {
        event.stopPropagation();
        unreadBtn.disabled = true;
        try {
          const result = await request(`/v1/inbox/${item.id}`, { method: 'PATCH', body: { read: false } });
          setUnread(result?.unread_count ?? unread);
          node.replaceWith(renderItem(result?.item || { ...item, read_at: null }));
        } catch (error) {
          toast(error.message || "Can't reach the server");
          unreadBtn.disabled = false;
        }
      });
    }

    return node;
  }

  async function load() {
    list.replaceChildren(h('p', { class: 'muted small', text: 'Loading…' }));
    footer.replaceChildren();
    try {
      const result = await request('/v1/inbox', { query: { limit: 50 } });
      const items = Array.isArray(result?.data) ? result.data : [];
      setUnread(result?.unread_count ?? 0);
      list.replaceChildren();
      if (!items.length) {
        list.append(emptyState({ icon: 'bell', title: 'You’re all caught up', text: 'Results of automations and messages from Burrow show up here.' }));
      }
      for (const item of items) list.append(renderItem(item));
      before = result?.next_before || null;
      renderFooter();
    } catch (error) {
      list.replaceChildren(h('p', { class: 'muted small', text: error.message || "Can't reach the server" }));
    }
  }

  markAll.addEventListener('click', async () => {
    markAll.disabled = true;
    try {
      const result = await request('/v1/inbox/read-all', { method: 'POST' });
      setUnread(result?.unread_count ?? 0);
      await load();
    } catch (error) {
      toast(error.message || "Can't reach the server");
    } finally {
      markAll.disabled = false;
    }
  });

  load();
  return modal;
}

export function startInboxBadge(badgeEl, onCount) {
  let timer = 0;
  let stopped = false;

  const poll = async () => {
    if (stopped) return;
    try {
      const result = await request('/v1/inbox', { query: { unread: true, limit: 1 } });
      if (stopped) return;
      const count = Number(result?.unread_count) || 0;
      if (badgeEl) {
        if (count > 0) {
          badgeEl.hidden = false;
          badgeEl.textContent = count > 99 ? '99+' : String(count);
        } else {
          badgeEl.hidden = true;
          badgeEl.textContent = '';
        }
      }
      onCount?.(count);
    } catch {
      // Badge polling is best-effort.
    }
  };

  const onFocus = () => { poll(); };
  window.addEventListener('focus', onFocus);
  poll();
  timer = window.setInterval(poll, 30000);

  return {
    refresh() {
      poll();
    },
    stop() {
      stopped = true;
      window.clearInterval(timer);
      timer = 0;
      window.removeEventListener('focus', onFocus);
    },
  };
}
