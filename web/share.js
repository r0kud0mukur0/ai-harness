// Read-only view of a shared conversation. No auth header: the token in the
// path is the credential.

import { h, formatDate } from './ui.js';
import { renderMarkdown } from './markdown.js';

const token = decodeURIComponent(location.pathname.split('/').filter(Boolean).pop() || '');
const titleEl = document.getElementById('share-title');
const metaEl = document.getElementById('share-meta');
const statusEl = document.getElementById('share-status');
const listEl = document.getElementById('share-messages');

function showStatus(message) {
  statusEl.textContent = message;
  statusEl.hidden = false;
}

async function load() {
  if (!token) {
    showStatus('This link has been revoked or never existed.');
    return;
  }

  let response;
  try {
    response = await fetch(`/v1/shared/${encodeURIComponent(token)}`, {
      headers: { Accept: 'application/json' },
    });
  } catch {
    showStatus('This shared conversation could not be loaded.');
    return;
  }

  if (response.status === 404) {
    showStatus('This link has been revoked or never existed.');
    return;
  }
  if (!response.ok) {
    showStatus('This shared conversation could not be loaded.');
    return;
  }

  let data;
  try {
    data = await response.json();
  } catch {
    showStatus('This shared conversation could not be loaded.');
    return;
  }

  const title = data?.title || 'Shared conversation';
  const owner = data?.owner_name || 'someone';
  const date = formatDate(data?.shared_at);
  titleEl.textContent = title;
  metaEl.textContent = date ? `Shared by ${owner} · ${date}` : `Shared by ${owner}`;
  document.title = `${title} · Self-Hosted Harness`;
  statusEl.hidden = true;

  listEl.replaceChildren();
  const messages = Array.isArray(data?.messages) ? data.messages : [];
  for (const message of messages) {
    if (message?.role === 'user') {
      listEl.append(h('div', { class: 'share-message user' },
        h('div', { class: 'user-bubble', text: message.content || '' }),
      ));
    } else {
      listEl.append(h('div', { class: 'share-message assistant' },
        h('div', { class: 'answer', html: renderMarkdown(message?.content || '') }),
      ));
    }
  }
  if (!listEl.children.length) {
    listEl.append(h('p', { class: 'share-empty muted', text: 'This conversation has no messages.' }));
  }
}

load();
