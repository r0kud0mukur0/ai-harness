// Remote control in the browser: the account's live event channel, the
// "Remote sessions" list (CLI agents on other computers), the bar shown on a
// remote conversation (presence, approval mode) and approval cards.
import { request, stream } from './api.js';
import { h, toast } from './ui.js';

const MODES = [
  ['ask', 'Ask before edits and commands'],
  ['edits', 'Edits run, commands ask'],
  ['yolo', 'Run everything'],
];

export class Remote {
  constructor({ chat, sidebar, onOpen }) {
    this.chat = chat;
    this.sidebar = sidebar;
    this.onOpen = onOpen;
    this.listEl = document.getElementById('remote-sessions');
    this.barEl = document.getElementById('remote-bar');
    this.approvalsEl = document.getElementById('approval-area');
    this.sessions = [];
    this.approvals = [];
    this.detailRemote = null;
    this.abort = null;
    this.running = false;
    this.refreshTimer = 0;
    this.convTimers = new Map();
    this.epoch = 0;
  }

  start() {
    if (this.running) return;
    this.running = true;
    this.epoch++;
    this.refreshSessions();
    if (window.parent !== window && new URLSearchParams(location.search).get('pane') === '1') {
      this.parentEvents = event => {
        if (event.origin === location.origin && event.source === window.parent && event.data?.type === 'harness-remote-event') this.onEvent(event.data.event);
      };
      window.addEventListener('message', this.parentEvents);
      const epoch = this.epoch;
      Promise.all([request('/v1/approvals'), request('/v1/runs')]).then(([approvals,runs]) => {
        if(this.running && epoch===this.epoch)this.onEvent({event:'hello',data:{approvals:approvals.data||[],active_runs:runs.data||[]}});
      }).catch(()=>{});
    } else this.loop();
  }

  stop() {
    this.running = false;
    if(this.parentEvents)window.removeEventListener('message',this.parentEvents);
    this.parentEvents=null;
    this.epoch++;
    if (this.abort) this.abort.abort();
    window.clearTimeout(this.refreshTimer);
    for (const timer of this.convTimers.values()) window.clearTimeout(timer);
    this.convTimers.clear();
    this.detailRemote = null;
    this.sessions = [];
    this.approvals = [];
    this.render();
  }

  async loop() {
    const epoch = this.epoch;
    let attempt = 0;
    while (this.running && epoch === this.epoch) {
      this.abort = new AbortController();
      try {
        await stream('/v1/events', {
          signal: this.abort.signal,
          onEvent: (event) => {
            if (epoch !== this.epoch) return;
            attempt = 0;
            this.onEvent(event);
          },
        });
      } catch (error) {
        if (!this.running || (error && error.name === 'AbortError')) return;
        if (error && error.status === 401) return;
      }
      attempt += 1;
      await new Promise((resolve) => window.setTimeout(resolve, Math.min(10000, 600 * attempt)));
    }
  }

  onEvent(event) {
    if(window.parent===window)for(const frame of document.querySelectorAll('.chat-pane-frame'))frame.contentWindow?.postMessage({type:'harness-remote-event',event},location.origin);
    const d = event.data || {};
    switch (event.event) {
      case 'hello':
        this.approvals = Array.isArray(d.approvals) ? d.approvals : [];
        this.refreshSessions();
        for (const run of d.active_runs || []) this.maybeAttach(run.conversation_id);
        this.renderApprovals();
        break;
      case 'resync':
        this.refreshSessions();
        request('/v1/approvals').then((r) => { this.approvals = r.data || []; this.renderApprovals(); }).catch(() => {});
        break;
      case 'run.started':
        this.refreshSoon();
        this.maybeAttach(d.conversation_id);
        break;
      case 'run.ended':
      case 'agent.presence':
      case 'agent.updated':
        this.refreshSoon();
        break;
      case 'conversation.updated':
        this.conversationChanged(d.conversation_id, d.deleted);
        break;
      case 'approval.requested':
        if (!this.approvals.some((a) => a.approval_id === d.approval_id)) this.approvals.push(d);
        this.renderApprovals();
        this.renderSessions();
        break;
      case 'approval.resolved':
        this.approvals = this.approvals.filter((a) => a.approval_id !== d.approval_id);
        this.renderApprovals();
        this.renderSessions();
        break;
      default:
        break;
    }
  }

  // A run started somewhere else on the conversation that is open here: follow it.
  maybeAttach(conversationId) {
    const chat = this.chat;
    if (!conversationId || conversationId !== chat.conversationId || chat.streaming) return;
    chat.reloadConversation(chat.streamToken);
  }

  conversationChanged(id, deleted) {
    if (!id) return;
    if (deleted) {
      this.sidebar.remove(id);
      if (this.chat.conversationId === id) this.chat.newChat();
      this.refreshSoon();
      return;
    }
    window.clearTimeout(this.convTimers.get(id));
    this.convTimers.set(id, window.setTimeout(async () => {
      this.convTimers.delete(id);
      try {
        const detail = await request(`/v1/conversations/${id}`);
        if (detail && detail.conversation) {
          this.sidebar.upsert(detail.conversation);
          if (this.chat.conversationId === id) {
            this.chat.titleEl.textContent = detail.conversation.title || 'New chat';
            this.setDetail(detail);
          }
        }
      } catch {
        // The list catches up on the next change.
      }
    }, 300));
    this.refreshSoon();
  }

  refreshSoon() {
    window.clearTimeout(this.refreshTimer);
    this.refreshTimer = window.setTimeout(() => this.refreshSessions(), 250);
  }

  async refreshSessions() {
    try {
      const r = await request('/v1/agent/sessions');
      this.sessions = Array.isArray(r?.data) ? r.data : [];
    } catch {
      return;
    }
    this.render();
  }

  // Called by the chat whenever it loads a conversation (null for a new chat).
  setDetail(detail) {
    this.detailRemote = detail && detail.remote ? detail.remote : null;
    this.renderBar();
    this.renderApprovals();
    this.renderSessions();
  }

  currentSession() {
    const id = this.chat.conversationId;
    if (!id) return null;
    return this.sessions.find((s) => s.conversation_id === id)
      || (this.detailRemote && this.detailRemote.conversation_id === id ? this.detailRemote : null);
  }

  render() {
    this.renderSessions();
    this.renderBar();
    this.renderApprovals();
  }

  renderSessions() {
    const el = this.listEl;
    if (!el) return;
    el.replaceChildren();
    el.hidden = this.sessions.length === 0;
    if (!this.sessions.length) return;
    el.append(h('div', { class: 'remote-heading', text: 'Remote sessions' }));
    for (const s of this.sessions) {
      const waiting = this.approvals.filter((a) => a.conversation_id === s.conversation_id).length;
      const active = s.conversation_id === this.chat.conversationId;
      const status = waiting ? `${waiting} waiting for you` : s.active_run_id ? 'working…' : s.online ? 'online' : `offline · ${ago(s.last_seen_at)}`;
      const item = h('button', {
        type: 'button',
        class: `remote-item ${active ? 'active' : ''}`,
        title: `${s.host} · ${s.cwd}`,
      },
      h('span', { class: `presence ${s.online ? 'on' : 'off'}`, 'aria-label': s.online ? 'Online' : 'Offline' }),
      h('span', { class: 'remote-text' },
        h('span', { class: 'remote-title', text: s.title || folderName(s.cwd) }),
        h('span', { class: `remote-sub ${waiting ? 'attention' : ''}`, text: `${s.host} · ${status}` }),
      ));
      item.addEventListener('click', () => this.onOpen?.(s.conversation_id));
      el.append(item);
    }
  }

  renderBar() {
    const el = this.barEl;
    if (!el) return;
    const s = this.currentSession();
    el.replaceChildren();
    el.hidden = !s;
    if (!s) return;
    const select = h('select', { class: 'mode-select', 'aria-label': 'Approval mode', title: 'Approval mode' });
    for (const [value, label] of MODES) {
      const o = h('option', { value, text: label });
      if (value === s.mode) o.selected = true;
      select.append(o);
    }
    select.addEventListener('change', async () => {
      try {
        await request(`/v1/agent/sessions/${s.id}`, { method: 'PATCH', body: { mode: select.value } });
        this.refreshSoon();
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    });
    const rules = Array.isArray(s.allow_rules) ? s.allow_rules.length : 0;
    const clear = rules
      ? h('button', { type: 'button', class: 'link-btn', text: `Forget ${rules} “always”`, title: 'Ask again for everything allowed with “always”' })
      : null;
    clear?.addEventListener('click', async () => {
      try {
        await request(`/v1/agent/sessions/${s.id}`, { method: 'PATCH', body: { clear_rules: true } });
        this.refreshSoon();
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    });
    el.append(...[
      h('span', { class: `presence ${s.online ? 'on' : 'off'}` }),
      h('span', { class: 'remote-bar-text' },
        h('strong', { text: `Remote: ${s.host}` }),
        h('span', { class: 'remote-cwd', text: s.cwd }),
        h('span', { class: 'remote-state', text: s.online ? 'online' : `offline · last seen ${ago(s.last_seen_at)} — run harness-cli agent -c there` }),
      ),
      clear,
      select,
    ].filter(Boolean));
  }

  renderApprovals() {
    const el = this.approvalsEl;
    if (!el) return;
    el.replaceChildren();
    const here = this.approvals.filter((a) => a.conversation_id === this.chat.conversationId);
    const elsewhere = this.approvals.filter((a) => a.conversation_id !== this.chat.conversationId);
    for (const a of here) el.append(this.card(a));
    if (elsewhere.length) {
      const first = elsewhere[0];
      const s = this.sessions.find((x) => x.conversation_id === first.conversation_id);
      const go = h('button', { type: 'button', class: 'approval-elsewhere', text: `${elsewhere.length} approval${elsewhere.length > 1 ? 's' : ''} waiting${s ? ` in ${s.title || s.host}` : ''} — open` });
      go.addEventListener('click', () => this.onOpen?.(first.conversation_id));
      el.append(go);
    }
    el.hidden = el.childElementCount === 0;
    // The composer floats over the messages: keep the last message above the cards.
    const messages = this.chat.messagesEl;
    if (messages) messages.style.paddingBottom = el.hidden ? '' : `${el.offsetHeight + 160}px`;
  }

  card(a) {
    const args = a.arguments || {};
    let detail = '';
    if (a.tool === 'run_shell') detail = args.command || '';
    else if (a.tool === 'edit_file') detail = `${args.path || ''}\n${diff(args.old_string, args.new_string)}`;
    else if (a.tool === 'write_file') detail = `${args.path || ''}\n${clipLines(args.content || '', 40)}`;
    else detail = JSON.stringify(args, null, 2);
    const buttons = h('div', { class: 'approval-actions' });
    const card = h('div', { class: 'approval-card', role: 'group', 'aria-label': 'Approval needed' },
      h('div', { class: 'approval-head' },
        h('span', { class: 'approval-badge', text: 'Approval needed' }),
        h('span', { class: 'approval-summary', text: a.summary || a.tool }),
      ),
      h('pre', { class: 'approval-detail', text: detail }),
      buttons,
    );
    const answer = async (decision, always) => {
      for (const b of buttons.querySelectorAll('button')) b.disabled = true;
      try {
        await request(`/v1/runs/${a.run_id}/approvals/${a.approval_id}`, { method: 'POST', body: { decision, always } });
      } catch (error) {
        if (error.status === 409) toast('Already answered on another device.', 'info');
        else {
          toast(error.message || "Can't reach the server");
          for (const b of buttons.querySelectorAll('button')) b.disabled = false;
          return;
        }
      }
      this.approvals = this.approvals.filter((x) => x.approval_id !== a.approval_id);
      this.renderApprovals();
      this.renderSessions();
    };
    const approve = h('button', { type: 'button', class: 'btn primary', text: 'Approve' });
    approve.addEventListener('click', () => answer('approve'));
    const deny = h('button', { type: 'button', class: 'btn', text: 'Deny' });
    deny.addEventListener('click', () => answer('deny'));
    buttons.append(approve, deny);
    for (const o of a.always_options || []) {
      const b = h('button', { type: 'button', class: 'link-btn', text: o.label });
      b.addEventListener('click', () => answer('approve', o.scope));
      buttons.append(b);
    }
    return card;
  }
}

function folderName(path) {
  if (!path) return 'Remote session';
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] || path;
}

function ago(value) {
  if (!value) return 'a while ago';
  const s = Math.max(0, (Date.now() - new Date(value).getTime()) / 1000);
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  return `${Math.round(s / 86400)} d ago`;
}

function clipLines(text, n) {
  const lines = String(text).split('\n');
  return lines.length > n ? `${lines.slice(0, n).join('\n')}\n… ${lines.length - n} more lines` : text;
}

function diff(oldText, newText) {
  const minus = String(oldText || '').split('\n').map((l) => `- ${l}`);
  const plus = String(newText || '').split('\n').map((l) => `+ ${l}`);
  return clipLines([...minus, ...plus].join('\n'), 40);
}
