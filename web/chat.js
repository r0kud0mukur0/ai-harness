import { effortRank } from './ui.js';
import { request } from './api.js';
import { toast, modelLabel } from './ui.js';
import { MessageView } from './messages.js';
import { RunController } from './runs.js';
import { anchorCards } from './learning.js';
import { AttachmentTray } from './files.js';

const PENDING_USER = 'pending-user';
const PENDING_ASSISTANT = 'pending-assistant';

export class Chat {
  constructor(callbacks = {}) {
    this.callbacks = callbacks;
    this.messagesEl = document.getElementById('messages');
    this.listEl = document.getElementById('message-list');
    this.emptyEl = document.getElementById('empty-state');
    this.jumpEl = document.getElementById('jump-latest');
    this.formEl = document.getElementById('composer');
    this.inputEl = document.getElementById('composer-input');
    this.modelEl = document.getElementById('model-select');
    this.modeEl = document.getElementById('chat-mode');
    this.mode = 'build';
    this.modeBusy = false;
    this.pendingMode = false;
    this.familyEl = document.getElementById('model-family');
    this.sendEl = document.getElementById('send-btn');
    this.stopEl = document.getElementById('stop-btn');
    this.titleEl = document.getElementById('chat-title');

    this.models = [];
    this.defaultModel = '';
    this.model = '';
    this.conversationId = null;
    this.conversation = null;
    this.messages = [];
    this.streaming = false;
    this.runId = null;
    this.assistantId = null;
    this.lastEventId = null;
    this.runEnded = true;
    this.queued = false;
    this.resumeFromStart = true;
    this.eventsSeen = false;
    this.abort = null;
    this.streamToken = 0;
    this.thinkingStartedAt = 0;
    this.thinkingTimer = 0;
    this.reloadTimer = 0;
    this.frame = 0;
    this.stick = true;
    this.editingId = null;
    this.lastSend = null;
    this.toolActivities = new Map();
    this.subagents = new Map();
    this.sources = new Map();
    this.thinkingSeconds = new Map();
    this.learned = [];

    this.view = new MessageView(this);
    this.runs = new RunController(this);
    this.attachments = new AttachmentTray(this);
    this.sendAttachments = [];
    this.bind();
  }

  bind() {
    this.formEl.addEventListener('submit', (event) => {
      event.preventDefault();
      this.send();
    });
    this.inputEl.addEventListener('keydown', (event) => {
      if (event.key === 'Enter' && !event.shiftKey && !event.isComposing) {
        event.preventDefault();
        this.send();
      }
    });
    this.inputEl.addEventListener('input', () => this.autoGrow());
    this.familyEl.addEventListener('change',()=>{this.setModel(this.models.find(m=>this.family(m.id)===this.familyEl.value)?.id||'');this.modelEl.dispatchEvent(new Event('change'));});
    this.modelEl.addEventListener('change', () => {
      this.model = this.modelEl.value;
      if (this.conversationId) {
        request(`/v1/conversations/${this.conversationId}`, { method: 'PATCH', body: { model: this.model } })
          .then((updated) => {
            if (updated && updated.conversation) {
              this.conversation = updated.conversation;
              this.callbacks.onConversation?.(updated.conversation);
            }
          })
          .catch(() => {});
      }
    });
    this.modeEl.addEventListener('change', () => this.changeMode(this.modeEl.value));
    this.stopEl.addEventListener('click', () => this.stop());
    this.jumpEl.addEventListener('click', () => {
      this.stick = true;
      this.scrollToBottom(true);
    });
    this.messagesEl.addEventListener('scroll', () => this.view.onScroll(), { passive: true });
    this.listEl.addEventListener('click', (event) => this.view.onClick(event));
  }

  setModels(models, defaultModel = '') {
    this.models = Array.isArray(models) && models.length ? [...models].sort((a,b) => effortRank(b.id) - effortRank(a.id)) : [];
    this.defaultModel = defaultModel || this.models[0]?.id || '';
    const current = this.model || this.defaultModel;
    this.familyEl.replaceChildren(...[...new Set(this.models.map(m=>this.family(m.id)))].map(id=>option(id,id)));
    this.setModel(current);
  }

  family(id) { return effortRank(id)>0 ? 'DeepSeek' : id; }

  setModel(id) {
    const selected=this.models.find(m=>m.id===id)||(id?{id}:this.models[0]);
    const available=selected&&!this.models.some(m=>m.id===selected.id)?[...this.models,selected]:this.models;
    const family=selected?this.family(selected.id):'';
    if(family&&![...this.familyEl.options].some(o=>o.value===family))this.familyEl.append(option(family,family));
    this.familyEl.value=family;
    this.modelEl.replaceChildren(...available.filter(m=>this.family(m.id)===family).map(m=>option(m.id,effortRank(m.id)>0?modelLabel(m.id):'Default effort')));
    if(!this.modelEl.options.length)this.modelEl.append(option('','Default'));
    this.modelEl.value=selected?.id||'';
    this.model=this.modelEl.value;
    this.modelEl.disabled=family!=='DeepSeek';
  }

  async changeMode(mode) {
    const id=this.conversationId;
    if(this.streaming||this.modeBusy||(this.conversation?.owner_id && this.conversation.owner_id!==this.callbacks.getUserId?.())){this.modeEl.value=this.mode;return;}
    if(!id){this.mode=mode;return;}
    this.modeBusy=true;this.modeEl.disabled=true;
    try {const result=await request(`/v1/conversations/${id}/mode`,{method:'PUT',body:{mode}});if(this.conversationId===id)this.mode=result.mode;}
    catch(e){toast(e.message);}
    finally {if(this.conversationId===id){this.modeEl.value=this.mode;this.modeEl.disabled=false;}this.modeBusy=false;}
  }

  newChat() {
    this.mode='build';this.pendingMode=false;this.modeEl.value='build';this.modeEl.disabled=false;
    this.abortStream();
    this.conversationId = null;
    this.conversation = null;
    this.messages = [];
    this.editingId = null;
    this.assistantId = null;
    this.runId = null;
    this.lastEventId = null;
    this.runEnded = true;
    this.queued = false;
    this.lastSend = null;
    this.toolActivities.clear();
    this.subagents.clear();
    this.sources.clear();
    this.thinkingSeconds.clear();
    this.learned = [];
    this.attachments.clear();
    this.titleEl.textContent = 'New chat';
    this.setModel(this.defaultModel);
    this.renderMessages();
    this.callbacks.onActive?.(null);
    this.callbacks.onDetail?.(null);
    this.callbacks.onNewChat?.();
    this.inputEl.focus();
  }

  async openConversation(id) {
    this.abortStream();
    this.editingId = null;
    this.conversationId = id;
    this.conversation = null;
    this.messages = [];
    this.learned = [];
    this.assistantId = null;
    this.runId = null;
    this.lastEventId = null;
    this.runEnded = true;
    this.titleEl.textContent = 'Loading…';
    this.renderMessages();
    this.callbacks.onActive?.(id);
    try {
      await this.loadConversation(id);
    } catch (error) {
      if (error && error.name === 'AbortError') return;
      toast(error.message || "Can't reach the server");
      this.newChat();
    }
  }

  async loadConversation(id) {
    const [detail, mode] = await Promise.all([request(`/v1/conversations/${id}`), request(`/v1/conversations/${id}/mode`)]);
    if (this.conversationId !== id) return;
    this.mode=mode.mode;this.pendingMode=false;this.modeEl.value=this.mode;
    this.conversation = detail.conversation;
    this.modeEl.disabled=!!detail.conversation.owner_id && detail.conversation.owner_id!==this.callbacks.getUserId?.();
    this.messages = Array.isArray(detail.messages) ? detail.messages : [];
    this.editingId = null;
    this.setModel(detail.conversation.model || this.model);
    this.titleEl.textContent = detail.conversation.title || 'New chat';
    this.renderMessages();
    this.scrollToBottom(true);
    this.loadLearned(id);
    this.callbacks.onConversation?.(detail.conversation);
    this.callbacks.onActive?.(id);
    this.callbacks.onDetail?.(detail);
    if (detail.active_run_id) {
      const lastAssistant = [...this.messages].reverse().find((m) => m.role === 'assistant');
      this.assistantId = lastAssistant ? lastAssistant.id : null;
      this.runId = detail.active_run_id;
      this.lastEventId = null;
      this.runEnded = false;
      this.streaming = true;
      this.resumeFromStart = true;
      this.setStreamingUI();
      const token = ++this.streamToken;
      this.followRun(detail.active_run_id, '0', token);
    }
  }

  /** Cards the learning loop made from this conversation (shown under replies). */
  async loadLearned(id) {
    try {
      const result = await request('/v1/learning/cards', { query: { conversation_id: id, limit: 100 } });
      if (this.conversationId !== id) return;
      this.learned = Array.isArray(result?.data) ? result.data : [];
      if (this.learned.length) this.renderMessages();
    } catch {
      // Cards are extra; the chat works without them.
    }
  }

  /** Add or update one card (from the chat stream or the learning events stream). */
  addLearned(card) {
    if (!card || !card.id) return;
    if (card.conversation_id && card.conversation_id !== this.conversationId) return;
    const index = this.learned.findIndex((c) => c.id === card.id);
    if (index >= 0) this.learned[index] = card;
    else this.learned.push(card);
    this.renderMessages();
    this.scrollToBottom();
  }

  learnedByMessage() {
    return anchorCards(this.messages, this.learned);
  }

  async send() {
    const text = this.inputEl.value.trim();
    if (!text || this.streaming || this.modeBusy) return;
    if (!this.attachments.canSend()) {
      toast('Wait for the upload to finish.', 'info');
      return;
    }

    if (!this.conversationId) {
      this.modeBusy=true;this.modeEl.disabled=true;
      try {
        const extra = this.callbacks.newChatOptions?.() || {};
        const conversation = await request('/v1/conversations', { method: 'POST', body: { model: extra.preset_id ? undefined : this.model, ...extra } });
        this.conversation = conversation;
        this.conversationId = conversation.id;
        this.pendingMode=this.mode!=='build';
        if (![...this.modelEl.options].some((model) => model.value === conversation.model)) {
          this.modelEl.append(option(conversation.model, modelLabel(conversation.model)));
        }
        this.setModel(conversation.model);
        this.titleEl.textContent = conversation.title || 'New chat';
        this.callbacks.onConversation?.(conversation);
        this.callbacks.onActive?.(conversation.id);
      } catch (error) {
        toast(error.message || "Can't reach the server");
        return;
      } finally { this.modeBusy=false;this.modeEl.disabled=false; }
    }
    if(this.pendingMode) {
      this.modeBusy=true;this.modeEl.disabled=true;
      try { await request(`/v1/conversations/${this.conversationId}/mode`,{method:'PUT',body:{mode:this.mode}});this.pendingMode=false; }
      catch(error){toast(error.message);return;}
      finally{this.modeBusy=false;this.modeEl.disabled=false;}
    }

    this.inputEl.value = '';
    this.autoGrow();
    const idem = crypto.randomUUID();
    const attachments = this.attachments.take();
    this.sendAttachments = attachments;
    this.lastSend = { conversationId: this.conversationId, content: text, model: this.model, idem, attachments };
    this.messages.push({
      id: PENDING_USER, conversation_id: this.conversationId, role: 'user',
      content: text, status: 'done', sibling_ids: [], attachments,
    });
    this.messages.push({
      id: PENDING_ASSISTANT, conversation_id: this.conversationId, role: 'assistant',
      content: '', thinking: '', model: this.model, status: 'streaming', sibling_ids: [],
    });
    this.editingId = null;
    this.assistantId = PENDING_ASSISTANT;
    this.beginStreaming();
    this.renderMessages();
    this.scrollToBottom(true);
    await this.runPost('send', null, text, idem);
  }

  async regenerate(message) {
    if (this.streaming || !message || message.role !== 'assistant') return;
    const index = this.messages.findIndex((m) => m.id === message.id);
    if (index < 0) return;
    const target = message.id;
    this.messages.splice(index);
    this.messages.push({
      id: PENDING_ASSISTANT, conversation_id: this.conversationId, role: 'assistant',
      content: '', thinking: '', model: this.model, status: 'streaming', sibling_ids: [],
    });
    this.assistantId = PENDING_ASSISTANT;
    this.beginStreaming();
    this.renderMessages();
    this.scrollToBottom(true);
    await this.runPost('regenerate', target, null, crypto.randomUUID());
  }

  async edit(message, content) {
    const text = String(content || '').trim();
    if (this.streaming || !message || message.role !== 'user' || !text) return;
    const index = this.messages.findIndex((m) => m.id === message.id);
    if (index < 0) return;
    const target = message.id;
    const parent = message.parent_id || null;
    this.messages.splice(index);
    this.messages.push({
      id: PENDING_USER, conversation_id: this.conversationId, role: 'user',
      parent_id: parent, content: text, status: 'done', sibling_ids: [],
    });
    this.messages.push({
      id: PENDING_ASSISTANT, conversation_id: this.conversationId, role: 'assistant',
      content: '', thinking: '', model: this.model, status: 'streaming', sibling_ids: [],
    });
    this.editingId = null;
    this.assistantId = PENDING_ASSISTANT;
    this.beginStreaming();
    this.renderMessages();
    this.scrollToBottom(true);
    await this.runPost('edit', target, text, crypto.randomUUID());
  }

  async switchSibling(message, offset) {
    if (this.streaming || !message || !Array.isArray(message.sibling_ids)) return;
    const index = message.sibling_ids.indexOf(message.id);
    const target = message.sibling_ids[index + offset];
    if (!target) return;
    try {
      await request(`/v1/conversations/${this.conversationId}`, {
        method: 'PATCH', body: { select_message: target },
      });
      await this.loadConversation(this.conversationId);
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }

  retry(message) {
    if (this.streaming) return;
    if (!message || !message.id || message.id.startsWith('pending-')) {
      this.retrySend();
      return;
    }
    if (message.role === 'assistant') this.regenerate(message);
  }

  async retrySend() {
    if (this.streaming || !this.lastSend) return;
    if (this.lastSend.conversationId !== this.conversationId) return;
    const assistant = this.messages.find((m) => m.id === PENDING_ASSISTANT);
    if (assistant) {
      assistant.content = '';
      assistant.thinking = '';
      assistant.status = 'streaming';
    }
    this.toolActivities.delete(PENDING_ASSISTANT);
    this.sources.delete(PENDING_ASSISTANT);
    this.sendAttachments = this.lastSend.attachments || [];
    this.assistantId = PENDING_ASSISTANT;
    this.beginStreaming();
    this.renderMessages();
    this.scrollToBottom(true);
    await this.runPost('send', null, this.lastSend.content, this.lastSend.idem);
  }

  async stop() {
    if (!this.streaming) return;
    if (this.runId) {
      const runId = this.runId, token = this.streamToken;
      try {
        await request(`/v1/runs/${runId}/cancel`, { method: 'POST' });
      } catch (error) {
        if (token !== this.streamToken || error.name === 'AbortError') return;
        if (error.status !== 409) { toast(error.message || "Can't reach the server"); return; }
      }
      if (token !== this.streamToken || runId !== this.runId) return;
      window.setTimeout(() => {
        if (this.streaming && token === this.streamToken && runId === this.runId) {
          this.abortStream();
          const message = this.currentAssistant();
          if (message) message.status = 'cancelled';
          this.renderMessages();
        }
      }, 5000);
    } else {
      this.abortStream();
      const message = this.currentAssistant();
      if (message) message.status = 'cancelled';
      this.renderMessages();
    }
  }

  beginStreaming() {
    this.streaming = true;
    this.runEnded = false;
    this.runId = null;
    this.lastEventId = null;
    this.queued = false;
    this.resumeFromStart = true;
    this.eventsSeen = false;
    this.thinkingStartedAt = 0;
    this.stopThinkingTimer();
    this.setStreamingUI();
  }

  abortStream() {
    if (this.abort) {
      try { this.abort.abort(); } catch { /* already aborted */ }
      this.abort = null;
    }
    this.streamToken++;
    this.streaming = false;
    this.queued = false;
    this.stopThinkingTimer();
    this.setStreamingUI();
  }

  runPost(kind, target, content, idem) {
    return this.runs.post(kind, target, content, idem);
  }

  followRun(runId, after, token) {
    return this.runs.follow(runId, after, token);
  }

  applyEvent(event) {
    this.runs.apply(event);
  }

  failCurrent(error) {
    this.runs.fail(error);
  }

  finishStreaming() {
    this.streaming = false;
    this.queued = false;
    this.stopThinkingTimer();
    this.setStreamingUI();
  }

  reloadSoon(token) {
    window.clearTimeout(this.reloadTimer);
    this.reloadTimer = window.setTimeout(() => this.reloadConversation(token), 80);
  }

  async reloadConversation(token) {
    if (!this.conversationId) return;
    try {
      const detail = await request(`/v1/conversations/${this.conversationId}`);
      if (token && token !== this.streamToken) return;
      if (!detail || !detail.conversation || detail.conversation.id !== this.conversationId) return;
      this.conversation = detail.conversation;
      this.messages = Array.isArray(detail.messages) ? detail.messages : [];
      this.setModel(detail.conversation.model || this.model);
      this.titleEl.textContent = detail.conversation.title || 'New chat';
      this.renderMessages();
      if (this.stick) this.scrollToBottom(true);
      this.callbacks.onConversation?.(detail.conversation);
      this.callbacks.onDetail?.(detail);
      if (detail.active_run_id && !this.streaming) {
        const lastAssistant = [...this.messages].reverse().find((m) => m.role === 'assistant');
        this.assistantId = lastAssistant ? lastAssistant.id : null;
        this.runId = detail.active_run_id;
        this.lastEventId = null;
        this.runEnded = false;
        this.streaming = true;
        this.resumeFromStart = true;
        this.setStreamingUI();
        const next = ++this.streamToken;
        this.followRun(detail.active_run_id, '0', next);
      }
    } catch (error) {
      if (error && error.name !== 'AbortError') toast(error.message || "Can't reach the server");
    }
  }

  currentAssistant() {
    if (this.assistantId) {
      const found = this.messages.find((m) => m.id === this.assistantId);
      if (found) return found;
    }
    return [...this.messages].reverse().find((m) => m.role === 'assistant') || null;
  }

  startThinkingTimer() {
    this.stopThinkingTimer();
    this.thinkingTimer = window.setInterval(() => this.updateStreamingNode(), 500);
  }

  stopThinkingTimer() {
    if (this.thinkingTimer) {
      window.clearInterval(this.thinkingTimer);
      this.thinkingTimer = 0;
    }
  }

  scheduleUpdate() {
    if (this.frame) return;
    this.frame = window.requestAnimationFrame(() => {
      this.frame = 0;
      this.updateStreamingNode();
    });
  }

  setStreamingUI() {
    this.modeEl.disabled = this.streaming || this.modeBusy || !!(this.conversation?.owner_id && this.conversation.owner_id!==this.callbacks.getUserId?.());
    this.sendEl.hidden = this.streaming;
    this.stopEl.hidden = !this.streaming;
    this.sendEl.disabled = this.streaming;
    this.callbacks.onStreaming?.(this.streaming);
  }

  scrollToBottom(force = false) {
    this.view.scrollToBottom(force);
  }

  autoGrow() {
    this.view.autoGrow();
  }

  renderMessages() {
    this.view.renderMessages();
  }

  updateStreamingNode() {
    this.view.updateStreamingNode();
  }
}

function option(value, label) {
  const el = document.createElement('option');
  el.value = value;
  el.textContent = label;
  return el;
}
