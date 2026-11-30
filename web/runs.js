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
    if (kind === 'send' && chat.sendAttachments && chat.sendAttachments.length) {
      body.attachments = chat.sendAttachments.map(({ type, id }) => ({ type, id }));
    }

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
        this.fail(new Error("Can't reach the server"));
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
    if (error && error.name !== 'AbortError') toast(error.message || "Can't reach the server");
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
      case 'retrieval.started': {
        const id = chat.assistantId;
        if (!id) break;
        const list = chat.toolActivities.get(id) || [];
        list.push({ id: 'retrieval', name: 'retrieval', args: { files: data.files || [], waiting: data.waiting_for || [] }, done: false, ok: true });
        chat.toolActivities.set(id, list);
        chat.updateStreamingNode();
        break;
      }
      case 'retrieval.completed':
      case 'retrieval.failed': {
        const id = chat.assistantId;
        if (!id) break;
        const tool = (chat.toolActivities.get(id) || []).find((item) => item.id === 'retrieval');
        if (tool) {
          tool.done = true;
          tool.ok = event.event === 'retrieval.completed';
        }
        if (Array.isArray(data.sources) && data.sources.length) {
          chat.sources.set(id, mergeSources(chat.sources.get(id) || [], data.sources));
        }
        chat.updateStreamingNode();
        break;
      }
      case 'tool.started': {
        const id = chat.assistantId;
        if (!id) break;
        const list = chat.toolActivities.get(id) || [];
        if (!list.some((item) => item.id === data.id)) list.push({ id: data.id, name: data.name, args: data.arguments, parent: data.parent_call_id, status: 'running', done: false, ok: true });
        chat.toolActivities.set(id, list);
        chat.updateStreamingNode();
        break;
      }
      case 'tool.completed':
      case 'tool.failed':
      case 'tool.cancelled': {
        const id = chat.assistantId;
        if (!id) break;
        const list = chat.toolActivities.get(id) || [];
        const tool = list.find((item) => item.id === data.id);
        if (tool) {
          tool.done = true;
          tool.status = data.status || event.event.slice(5);
          tool.ok = event.event === 'tool.completed' && data.ok !== false;
          if (typeof data.output === 'string') tool.output = data.output;
          else if (!tool.ok && data.preview) tool.output = data.preview;
        }
        if (Array.isArray(data.sources) && data.sources.length) {
          const existing = chat.sources.get(id) || [];
          chat.sources.set(id, mergeSources(existing, data.sources));
        }
        chat.updateStreamingNode();
        break;
      }
      case 'tool.output': {
        // Live output of a command running on a remote computer.
        const list = chat.toolActivities.get(chat.assistantId) || [];
        const tool = list.find((item) => item.id === data.id);
        if (tool) {
          tool.output = ((tool.output || '') + (data.text || '')).slice(-20000);
          chat.scheduleUpdate();
        }
        break;
      }
      case 'subagent.started':
      case 'subagent.completed': {
        const id = chat.assistantId;
        if (!id) break;
        const list = chat.subagents.get(id) || [];
        let sub = list.find((s) => s.run_id === data.run_id);
        if (!sub) {
          sub = { tool_call_id: data.tool_call_id, run_id: data.run_id, conversation_id: data.conversation_id, goal: data.goal || 'Subagent', status: 'running', preview: '' };
          list.push(sub);
        }
        if (event.event === 'subagent.completed') {
          sub.status = data.status || 'done';
          sub.preview = data.preview || data.error || '';
        }
        chat.subagents.set(id, list);
        chat.updateStreamingNode();
        break;
      }
      case 'run.preempted': {
        // A background run gave the engine to a chat and will redo this step.
        const message = chat.currentAssistant();
        if (message) {
          message.content = data.content || '';
          message.thinking = data.thinking || '';
          chat.scheduleUpdate();
        }
        break;
      }
      case 'learning.learned': {
        chat.addLearned(data);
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

function sourceKey(source) {
  if (source.url) return source.url;
  if (source.file_id) return `file:${source.file_id}:${source.page ?? ''}:${source.chunk ?? ''}`;
  return '';
}

function mergeSources(existing, incoming) {
  const seen = new Set(existing.map(sourceKey));
  const merged = [...existing];
  for (const source of incoming) {
    const key = source && sourceKey(source);
    if (key && !seen.has(key)) {
      seen.add(key);
      merged.push(source);
    }
  }
  return merged;
}
