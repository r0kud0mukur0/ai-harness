import { stream } from './api.js';
import { toast } from './ui.js';

const PENDING_USER = 'pending-user';
const PENDING_ASSISTANT = 'pending-assistant';

export class RunController {
  constructor(chat) {
    this.chat = chat;
  }

  async post(kind, target, content, idem) {
    const chat = this.chat;
    const token = ++chat.streamToken;
    chat.streaming = true;
    chat.runEnded = false;
    chat.runId = null;
    chat.lastEventId = null;
    chat.queued = false;
    chat.resumeFromStart = true;
    chat.eventsSeen = false;
    chat.setStreamingUI();

    const path = kind === 'send'
      ? `/v1/conversations/${chat.conversationId}/messages`
      : kind === 'regenerate'
        ? `/v1/messages/${target}/regenerate`
        : `/v1/messages/${target}/edit`;
    const body = kind === 'send' || kind === 'edit'
      ? { content, model: chat.model }
      : { model: chat.model };

    for (let attempt = 0; attempt < 2; attempt++) {
      if (token !== chat.streamToken) return;
      chat.abort = new AbortController();
      try {
        await stream(path, {
          method: 'POST',
          body,
          headers: { 'Idempotency-Key': idem },
          signal: chat.abort.signal,
          onEvent: (event) => {
            if (token !== chat.streamToken) return;
            chat.eventsSeen = true;
            if (event.id) chat.lastEventId = event.id;
            this.apply(event);
          },
        });
        break;
      } catch (error) {
        if (token !== chat.streamToken) return;
        if (error && error.name === 'AbortError') return;
        if (chat.runEnded) return;
        if (!chat.eventsSeen && attempt === 0) continue;
        if (chat.runId && !chat.runEnded) {
          chat.resumeFromStart = false;
          await this.follow(chat.runId, chat.lastEventId || '0', token);
          return;
        }
        this.fail(error);
        return;
      }
    }

    if (token !== chat.streamToken) return;
    if (!chat.runEnded) {
      if (chat.runId) {
        chat.resumeFromStart = false;
        await this.follow(chat.runId, chat.lastEventId || '0', token);
      } else {
        this.fail(new Error("Can't reach Harness"));
      }
    }
  }

  async follow(runId, after, token) {
    const chat = this.chat;
    if (token !== chat.streamToken) return;
    chat.runId = runId;
    chat.runEnded = false;
    chat.streaming = true;
    chat.resumeFromStart = !after || after === '0';
    chat.setStreamingUI();
    let cursor = after || '0';

    for (let attempt = 0; attempt < 6; attempt++) {
      if (token !== chat.streamToken) return;
      chat.abort = new AbortController();
      try {
        await stream(`/v1/runs/${runId}/events`, {
          headers: { 'Last-Event-ID': cursor },
          signal: chat.abort.signal,
          onEvent: (event) => {
            if (token !== chat.streamToken) return;
            if (event.id) {
              chat.lastEventId = event.id;
              cursor = event.id;
            }
            this.apply(event);
          },
        });
      } catch (error) {
        if (token !== chat.streamToken) return;
        if (error && error.name === 'AbortError') return;
        if (chat.runEnded) return;
      }
      if (chat.runEnded) return;
      await new Promise((resolve) => window.setTimeout(resolve, 800 * (attempt + 1)));
      cursor = chat.lastEventId || cursor;
    }

    if (token === chat.streamToken && !chat.runEnded) {
      const message = chat.currentAssistant();
      if (message) message.status = 'failed';
      toast('Lost connection to the reply. Retry when ready.');
      chat.finishStreaming();
      chat.renderMessages();
    }
  }

  fail(error) {
    const chat = this.chat;
    const message = chat.currentAssistant();
    if (message) message.status = 'failed';
    chat.stopThinkingTimer();
    chat.streaming = false;
    chat.runEnded = true;
    chat.setStreamingUI();
    if (error && error.name !== 'AbortError') toast(error.message || "Can't reach Harness");
    chat.renderMessages();
  }

  apply(event) {
    const chat = this.chat;
    const data = event.data || {};
    switch (event.event) {
      case 'message.created': {
        chat.runId = data.run_id || chat.runId;
        if (data.user_message) {
          const pending = chat.messages.findIndex((m) => m.id === PENDING_USER);
          if (pending >= 0) chat.messages[pending] = data.user_message;
          else if (!chat.messages.some((m) => m.id === data.user_message.id)) {
            const assistant = chat.messages.findIndex((m) => m.id === PENDING_ASSISTANT);
            if (assistant >= 0) chat.messages.splice(assistant, 0, data.user_message);
            else chat.messages.push(data.user_message);
          }
        }
        if (data.assistant_message_id) {
          const id = data.assistant_message_id;
          chat.assistantId = id;
          const pending = chat.messages.findIndex((m) => m.id === PENDING_ASSISTANT);
          if (pending >= 0) {
            const message = chat.messages[pending];
            message.id = id;
            message.model = data.model || message.model;
            message.status = 'streaming';
            if (chat.resumeFromStart) {
              message.content = '';
              message.thinking = '';
            }
          } else if (!chat.messages.some((m) => m.id === id)) {
            chat.messages.push({
              id, conversation_id: chat.conversationId, role: 'assistant',
              content: '', thinking: '', model: data.model || chat.model,
              status: 'streaming', sibling_ids: [id],
            });
          } else if (chat.resumeFromStart) {
            const message = chat.messages.find((m) => m.id === id);
            message.content = '';
            message.thinking = '';
          }
        }
        chat.renderMessages();
        break;
      }
      case 'run.queued':
        chat.queued = true;
        chat.updateStreamingNode();
        break;
      case 'run.started':
        chat.queued = false;
        if (data.assistant_message_id) chat.assistantId = data.assistant_message_id;
        chat.updateStreamingNode();
        break;
      case 'thinking.delta': {
        const message = chat.currentAssistant();
        if (message) {
          if (!message.thinking) chat.thinkingStartedAt = Date.now();
          message.thinking = (message.thinking || '') + (data.text || '');
          if (!chat.thinkingTimer) chat.startThinkingTimer();
          chat.updateStreamingNode();
        }
        break;
      }
      case 'message.delta': {
        const message = chat.currentAssistant();
        if (message) {
          message.content += data.text || '';
          chat.scheduleUpdate();
        }
        break;
      }
      case 'tool.started': {
        const id = chat.assistantId;
        if (!id) break;
        const list = chat.toolActivities.get(id) || [];
        list.push({ id: data.id, name: data.name, args: data.arguments, done: false, ok: true });
        chat.toolActivities.set(id, list);
        chat.updateStreamingNode();
        break;
      }
      case 'tool.completed': {
        const id = chat.assistantId;
        if (!id) break;
        const list = chat.toolActivities.get(id) || [];
        const tool = list.find((item) => item.id === data.id);
        if (tool) {
          tool.done = true;
          tool.ok = data.ok !== false;
        }
        if (Array.isArray(data.sources) && data.sources.length) {
          const existing = chat.sources.get(id) || [];
          chat.sources.set(id, mergeSources(existing, data.sources));
        }
        chat.updateStreamingNode();
        break;
      }
      case 'message.completed': {
        const message = chat.currentAssistant();
        if (message) {
          message.status = 'done';
          if (Array.isArray(data.sources)) message.sources = data.sources;
          if (data.thinking_seconds != null) chat.thinkingSeconds.set(message.id, data.thinking_seconds);
        }
        chat.stopThinkingTimer();
        chat.updateStreamingNode();
        break;
      }
      case 'title.updated': {
        const title = data.title || '';
        if (chat.conversation) chat.conversation.title = title;
        chat.titleEl.textContent = title || 'New chat';
        chat.callbacks.onTitle?.(chat.conversationId, title);
        break;
      }
      case 'run.failed': {
        const message = chat.currentAssistant();
        if (message) message.status = 'failed';
        chat.stopThinkingTimer();
        toast(data.message || 'Generation failed');
        chat.updateStreamingNode();
        break;
      }
      case 'run.cancelled': {
        const message = chat.currentAssistant();
        if (message) message.status = 'cancelled';
        chat.stopThinkingTimer();
        chat.updateStreamingNode();
        break;
      }
      case 'message.snapshot': {
        const message = data.message;
        if (message) {
          const index = chat.messages.findIndex((m) => m.id === message.id);
          if (index >= 0) chat.messages[index] = message;
          else chat.messages.push(message);
          chat.assistantId = message.id;
          if (Array.isArray(message.sources)) chat.sources.set(message.id, message.sources);
        }
        if (data.error) toast(data.error);
        chat.renderMessages();
        break;
      }
      case 'run.ended': {
        chat.runEnded = true;
        chat.streaming = false;
        chat.queued = false;
        chat.stopThinkingTimer();
        const message = chat.currentAssistant();
        if (message && data.status) {
          if (data.status === 'failed') message.status = 'failed';
          else if (data.status === 'cancelled') message.status = 'cancelled';
          else if (data.status === 'done' && message.status === 'streaming') message.status = 'done';
        }
        chat.setStreamingUI();
        chat.updateStreamingNode();
        chat.reloadSoon(chat.streamToken);
        break;
      }
      default:
        break;
    }
  }
}

function mergeSources(existing, incoming) {
  const seen = new Set(existing.map((source) => source.url));
  const merged = [...existing];
  for (const source of incoming) {
    if (source && source.url && !seen.has(source.url)) {
      seen.add(source.url);
      merged.push(source);
    }
  }
  return merged;
}
