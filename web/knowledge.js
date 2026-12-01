import { request, uploadFile } from './api.js';
import { h, toast, openModal, confirmDialog, formatDate, mountView, emptyState } from './ui.js';

export function openKnowledge({ user, container = null, initialId = '' }) {
  let view = 0;
  let pollTimer;
  let closed = false;
  const controller = new AbortController();

  const stopPolling = () => {
    window.clearTimeout(pollTimer);
    pollTimer = undefined;
  };
  const modal = mountView({
    container, page: true, title: 'Knowledge',
    wide: true,
    onClose: () => {
      closed = true;
      controller.abort();
      view += 1;
      stopPolling();
    },
  });
  const body = modal.body;

  const address = (path) => { if (container && window.location.hash !== path) history.replaceState(null, '', path); };

  async function showList() {
    if (closed) return;
    const current = ++view;
    stopPolling();
    address('#/chats/knowledge');

    const name = h('input', { type: 'text', required: true, maxlength: '200' });
    const description = h('input', { type: 'text', maxlength: '2000' });
    const form = h('form', {},
      h('label', { class: 'field' }, h('span', { text: 'Name' }), name),
      h('label', { class: 'field' }, h('span', { text: 'Description (optional)' }), description),
      h('button', { class: 'btn primary', type: 'submit', text: 'Create' }),
    );
    const list = h('div', {}, h('p', { class: 'muted small', text: 'Loading…' }));
    body.replaceChildren(
      h('section', { class: 'settings-section' }, h('h3', { text: 'New knowledge base' }), form),
      h('section', { class: 'settings-section' }, list),
    );

    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      try {
        const created = await request('/v1/knowledge', {
          method: 'POST',
          body: { name: name.value.trim(), description: description.value.trim() },
        });
        await showDetail(created.id);
      } catch (error) {
        reportError(error);
      }
    });

    try {
      const result = await request('/v1/knowledge');
      if (closed || current !== view) return;
      const bases = Array.isArray(result?.data) ? result.data : [];
      list.replaceChildren();
      if (!bases.length) {
        list.append(emptyState({ icon: 'knowledge', title: 'No knowledge bases yet',
          text: 'Create one above, add documents, then pin it to a chat or project from its Knowledge panel.' }));
        return;
      }
      for (const kb of bases) {
        const count = Number(kb.file_count) || 0;
        const access = kb.access || {};
        const direct = Boolean(access.direct_share) || (Array.isArray(access.direct_grant_ids) && access.direct_grant_ids.length > 0);
        list.append(h('button', {
          class: 'kb-row',
          type: 'button',
          onclick: () => showDetail(kb.id),
        },
        h('strong', { text: kb.name }),
        kb.shared_with_me ? h('span', { class: 'kb-badge', text: `Shared by ${kb.owner_name}` }) : null,
        kb.shared_with_me && direct ? h('span', { class: 'kb-badge', text: 'Direct' }) : null,
        kb.shared_with_me && access.group_managed ? h('span', { class: 'kb-badge', text: 'Group' }) : null,
        kb.description ? h('div', { class: 'muted small', text: kb.description }) : null,
        h('div', { class: 'muted small', text: `${count} ${count === 1 ? 'file' : 'files'}` }),
        ));
      }
    } catch (error) {
      if (current === view && !closed) reportError(error);
    }
  }

  async function showDetail(id) {
    if (closed) return;
    const current = ++view;
    stopPolling();
    address(`#/chats/knowledge/${encodeURIComponent(id)}`);
    body.replaceChildren(h('p', { class: 'muted small', text: 'Loading…' }));

    try {
      const result = await request(`/v1/knowledge/${id}`);
      if (closed || current !== view) return;
      const kb = result.knowledge;
      const files = Array.isArray(result.files) ? result.files : [];
      const shares = Array.isArray(result.shares) ? result.shares : [];
      const access = kb.access || {};
      const owned = kb.owner_id === user.id;
      let available = [];
      let grants = [];
      let groups = [];

      if (owned) {
        const [mine, grantResult, groupResult] = await Promise.allSettled([
          request('/v1/files', { query: { limit: 200, kind: 'document' } }),
          request('/v1/grants', { query: { resource_type: 'kb', resource_id: kb.id } }),
          request('/v1/groups'),
        ]);
        if (mine.status === 'fulfilled') {
          const attached = new Set(files.map((file) => file.id));
          available = (Array.isArray(mine.value?.data) ? mine.value.data : []).filter((file) => (
            file.status === 'ready' && file.kind === 'document' && !attached.has(file.id)
          ));
        }
        if (grantResult.status === 'fulfilled') {
          grants = Array.isArray(grantResult.value?.data) ? grantResult.value.data : [];
        }
        if (groupResult.status === 'fulfilled') {
          groups = Array.isArray(groupResult.value?.data) ? groupResult.value.data : [];
        }
        const failed = [mine, grantResult, groupResult].find((result) => result.status === 'rejected');
        if (failed && current === view && !closed) reportError(failed.reason);
      }
      if (closed || current !== view) return;

      const content = h('div', {},
        h('button', { class: 'btn', type: 'button', text: '‹ All knowledge bases', onclick: showList }),
        owned ? ownerEditor(kb) : sharedHeader(kb, access),
        filesSection(kb, files, owned),
        files.length ? searchSection(kb) : null,
        owned ? uploadSection(kb) : null,
        owned ? existingFileSection(kb, available) : null,
        owned ? sharingSection(kb, shares) : leaveSection(kb, access),
        owned ? grantsSection(kb, grants, groups) : null,
        owned ? dangerSection(kb) : null,
      );
      body.replaceChildren(content);

      if (files.some((file) => file.status === 'processing')) pollFiles(id, current);
    } catch (error) {
      if (current === view && !closed) reportError(error);
    }
  }

  function pollFiles(id, current) {
    pollTimer = window.setTimeout(async () => {
      if (current !== view || closed) return;
      try {
        const result = await request(`/v1/knowledge/${id}`, { signal: controller.signal });
        if (current !== view || closed) return;
        const files = result.files || [];
        for (const row of body.querySelectorAll('[data-file-id]')) {
          const file = files.find(item => item.id === row.dataset.fileId);
          row.querySelector('.kb-status').textContent = file ? fileStatus(file) : 'No longer in this knowledge base';
        }
        body.querySelector('.kb-poll-error')?.remove();
        if (files.some(file => file.status === 'processing')) pollFiles(id, current);
      } catch (error) {
        if (closed || current !== view || error.name === 'AbortError') return;
        const notice = h('div', { class: 'kb-poll-error', role: 'status' },
          h('p', { text: 'Document status could not be refreshed. Your draft is unchanged.' }),
          h('button', { class: 'btn', type: 'button', text: 'Retry document status', onclick: () => { notice.remove(); pollFiles(id, current); } }));
        body.append(notice);
      }
    }, 2000);
  }

  function ownerEditor(kb) {
    const name = h('input', { type: 'text', value: kb.name, required: true, maxlength: '200' });
    const description = h('input', { type: 'text', value: kb.description || '', maxlength: '2000' });
    const form = h('form', {},
      h('label', { class: 'field' }, h('span', { text: 'Name' }), name),
      h('label', { class: 'field' }, h('span', { text: 'Description' }), description),
      h('button', { class: 'btn primary', type: 'submit', text: 'Save' }),
    );
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      try {
        await request(`/v1/knowledge/${kb.id}`, {
          method: 'PATCH',
          body: { name: name.value.trim(), description: description.value.trim() },
        });
        await showDetail(kb.id);
      } catch (error) {
        reportError(error);
      }
    });
    return h('section', { class: 'settings-section' }, form);
  }

  function sharedHeader(kb, access) {
    const direct = Boolean(access.direct_share) || (Array.isArray(access.direct_grant_ids) && access.direct_grant_ids.length > 0);
    const group = Boolean(access.group_managed);
    const accessText = direct && group
      ? 'You have direct and group access.'
      : group ? 'You have group access.' : direct ? 'You have direct access.' : '';
    return h('section', { class: 'settings-section' },
      h('h3', { text: kb.name }),
      kb.description ? h('p', { class: 'muted small', text: kb.description }) : null,
      h('p', { class: 'muted small', text: `Shared with you by ${kb.owner_name} (read-only).` }),
      accessText ? h('p', { class: 'muted small', text: accessText }) : null,
      group ? h('p', { class: 'muted small', text: 'Group access is managed by the group owner or an admin.' }) : null,
    );
  }

  function filesSection(kb, files, owned) {
    const container = h('div', { class: 'kb-files' });
    if (!files.length) container.append(h('p', { class: 'muted small', text: 'No documents in this knowledge base yet.' }));
    for (const file of files) {
      const meta = [formatSize(file.size_bytes), formatDate(file.created_at)].filter(Boolean).join(' · ');
      container.append(h('div', { class: 'kb-file', dataset: { fileId: file.id } },
        h('div', {},
          h('div', { text: file.name }),
          h('div', { class: 'muted small', text: meta }),
          h('div', { class: 'kb-status', text: fileStatus(file) }),
        ),
        h('button', { class: 'btn', type: 'button', text: 'View text', onclick: () => showText(file) }),
        owned ? h('button', {
          class: 'btn danger',
          type: 'button',
          text: 'Remove',
          onclick: async () => {
            try {
              await request(`/v1/knowledge/${kb.id}/files/${file.id}`, { method: 'DELETE' });
              await showDetail(kb.id);
            } catch (error) {
              reportError(error);
            }
          },
        }) : null,
      ));
    }
    return h('section', { class: 'settings-section' }, h('h3', { text: 'Files' }), container);
  }

  // Search one knowledge base the way Burrow does when it answers.
  function searchSection(kb) {
    const input = h('input', { type: 'search', placeholder: 'Search these documents', 'aria-label': `Search ${kb.name}` });
    const results = h('div', { class: 'kb-results', 'aria-live': 'polite' });
    const form = h('form', { class: 'inline-form' }, input, h('button', { class: 'btn', type: 'submit', text: 'Search' }));
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const query = input.value.trim();
      if (!query) return;
      results.replaceChildren(h('p', { class: 'muted small', role: 'status', text: 'Searching…' }));
      try {
        const result = await request(`/v1/knowledge/${kb.id}/search`, { method: 'POST', body: { query, limit: 8 } });
        const hits = Array.isArray(result?.data) ? result.data : [];
        results.replaceChildren(...(hits.length ? hits.map((hit) => h('article', { class: 'kb-hit' },
          h('div', { class: 'kb-hit-head' }, h('strong', { text: hit.file_name || 'Document' }), h('span', { class: 'muted small', text: [hit.page ? `Page ${hit.page}` : '', typeof hit.score === 'number' ? `Match ${Math.round(hit.score * 100)}%` : ''].filter(Boolean).join(' · ') })),
          h('p', { class: 'kb-hit-text', text: String(hit.content || '').slice(0, 600) })))
          : [h('p', { class: 'muted small', text: 'No passages match. Try other words.' })]));
      } catch (error) { results.replaceChildren(h('p', { class: 'form-error', role: 'alert', text: error.message || "Can't reach the server" })); }
    });
    return h('section', { class: 'settings-section' }, h('h3', { text: 'Search' }), h('p', { class: 'muted small', text: 'See which passages Burrow would find for a question.' }), form, results);
  }

  // The text Burrow extracted from a document, page by page.
  async function showText(file) {
    const body = h('div', { class: 'kb-text' }, h('p', { class: 'muted small', role: 'status', text: 'Loading text…' }));
    openModal({ title: file.name, content: body, wide: true });
    try {
      const result = await request(`/v1/files/${file.id}/text`);
      const pages = Array.isArray(result?.pages) ? result.pages : [];
      if (!pages.length) { body.replaceChildren(h('p', { class: 'muted', text: result?.status && result.status !== 'ready' ? `This document is ${result.status}. Try again when it is ready.` : 'No text could be extracted from this document.' })); return; }
      body.replaceChildren(...pages.map((page, index) => h('section', { class: 'kb-page' },
        pages.length > 1 ? h('h3', { class: 'sub', text: `Page ${page.page ?? index + 1}` }) : null,
        h('pre', { class: 'kb-page-text', text: typeof page === 'string' ? page : (page.text ?? page.content ?? '') }))));
    } catch (error) { body.replaceChildren(h('p', { class: 'form-error', role: 'alert', text: error.message || "Can't reach the server" })); }
  }

  function uploadSection(kb) {
    const input = h('input', {
      type: 'file',
      multiple: true,
      accept: '.pdf,.docx,.md,.txt,.html,.htm,.csv,.json,.rs,.py,.js,.ts,.swift,text/*',
      hidden: true,
    });
    const button = h('button', { class: 'btn', type: 'button', text: 'Upload documents', onclick: () => input.click() });
    input.addEventListener('change', async () => {
      if (!input.files.length) return;
      stopPolling();
      button.disabled = true;
      try {
        for (const file of input.files) {
          try {
            await uploadFile(file, { knowledgeId: kb.id });
          } catch (error) {
            reportError(error);
          }
        }
      } finally {
        input.value = '';
        button.disabled = false;
      }
      await showDetail(kb.id);
    });
    return h('section', { class: 'settings-section' }, button, input);
  }

  function existingFileSection(kb, available) {
    const select = h('select', { 'aria-label': 'Existing document' });
    if (!available.length) {
      select.append(h('option', { value: '', text: 'No ready documents available' }));
      select.disabled = true;
    } else {
      for (const file of available) select.append(h('option', { value: file.id, text: file.name }));
    }
    const add = h('button', {
      class: 'btn',
      type: 'button',
      text: 'Add',
      disabled: !available.length,
      onclick: async () => {
        if (!select.value) return;
        try {
          await request(`/v1/knowledge/${kb.id}/files`, { method: 'POST', body: { file_id: select.value } });
          await showDetail(kb.id);
        } catch (error) {
          reportError(error);
        }
      },
    });
    return h('section', { class: 'settings-section' },
      h('h3', { text: 'Add existing file' }),
      h('div', { class: 'field' }, select, add),
    );
  }

  function sharingSection(kb, shares) {
    const list = h('div', { class: 'kb-files' });
    if (!shares.length) list.append(h('p', { class: 'muted small', text: 'No direct people shares yet.' }));
    for (const share of shares) {
      list.append(h('div', { class: 'kb-file' },
        h('div', {},
          h('div', { text: share.name || share.email }),
          h('div', { class: 'muted small', text: share.email }),
        ),
        h('button', {
          class: 'btn danger',
          type: 'button',
          text: 'Remove',
          onclick: async () => {
            try {
              await request(`/v1/knowledge/${kb.id}/shares/${share.user_id}`, { method: 'DELETE' });
              await showDetail(kb.id);
            } catch (error) {
              reportError(error);
            }
          },
        }),
      ));
    }
    const email = h('input', { type: 'email', required: true, autocomplete: 'email' });
    const form = h('form', {},
      h('label', { class: 'field' }, h('span', { text: 'Email' }), email),
      h('button', { class: 'btn primary', type: 'submit', text: 'Share' }),
    );
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      try {
        await request(`/v1/knowledge/${kb.id}/shares`, { method: 'POST', body: { email: email.value.trim() } });
        await showDetail(kb.id);
      } catch (error) {
        reportError(error);
      }
    });
    return h('section', { class: 'settings-section' },
      h('h3', { text: 'People' }),
      h('p', {
        class: 'muted small',
        text: 'People you share with can read and search this base in their chats; they cannot change it.',
      }),
      list,
      form,
    );
  }

  function leaveSection(kb, access) {
    const direct = Boolean(access.direct_share) || (Array.isArray(access.direct_grant_ids) && access.direct_grant_ids.length > 0);
    const group = Boolean(access.group_managed);
    if (!direct) {
      return h('section', { class: 'settings-section' },
        h('p', {
          class: 'muted small',
          text: group
            ? 'Leave is managed by the group owner or an admin.'
            : 'You have read-only access through a grant.',
        }),
      );
    }
    return h('section', { class: 'settings-section' },
      h('button', {
        class: 'btn danger',
        type: 'button',
        text: group ? 'Leave direct access' : 'Leave',
        onclick: async () => {
          try {
            const left = await request(`/v1/knowledge/${kb.id}/access`, { method: 'DELETE' });
            if (left?.group_managed) {
              toast('Left direct access. Group access remains.', 'info');
              await showDetail(kb.id);
            } else {
              await showList();
            }
          } catch (error) {
            reportError(error);
          }
        },
      }),
    );
  }

  function grantsSection(kb, grants, groups) {
    const list = h('div', { class: 'kb-files' });
    if (!grants.length) list.append(h('p', { class: 'muted small', text: 'No group or direct grants yet.' }));
    for (const grant of grants) {
      const kind = grant.principal_type === 'group' ? 'Group' : 'Person';
      list.append(h('div', { class: 'kb-file' },
        h('div', {},
          h('div', { text: grant.principal_name || kind }),
          h('div', { class: 'muted small', text: `${kind} · ${grant.permission || 'read'} access` }),
        ),
        h('button', {
          class: 'btn danger',
          type: 'button',
          text: 'Remove',
          onclick: async () => {
            try {
              await request(`/v1/grants/${grant.id}`, { method: 'DELETE' });
              await showDetail(kb.id);
            } catch (error) {
              reportError(error);
            }
          },
        }),
      ));
    }
    const select = h('select', { 'aria-label': 'Group' });
    if (!groups.length) {
      select.append(h('option', { value: '', text: 'No groups available' }));
      select.disabled = true;
    } else {
      for (const group of groups) select.append(h('option', { value: group.id, text: group.name }));
    }
    const add = h('button', {
      class: 'btn',
      type: 'button',
      text: 'Add group',
      disabled: !groups.length,
      onclick: async () => {
        if (!select.value) return;
        try {
          await request('/v1/grants', {
            method: 'POST',
            body: {
              resource_type: 'kb',
              resource_id: kb.id,
              principal_type: 'group',
              principal_id: select.value,
            },
          });
          await showDetail(kb.id);
        } catch (error) {
          reportError(error);
        }
      },
    });
    return h('section', { class: 'settings-section' },
      h('h3', { text: 'Groups and grants' }),
      h('p', {
        class: 'muted small',
        text: 'Group members and people with a direct grant can read and search this base. Knowledge base permissions are read-only.',
      }),
      list,
      h('div', { class: 'field' }, select, add),
    );
  }

  function dangerSection(kb) {
    return h('section', { class: 'settings-section' },
      h('h3', { text: 'Danger zone' }),
      h('button', {
        class: 'btn danger',
        type: 'button',
        text: 'Delete knowledge base',
        onclick: async () => {
          const deleteFiles = h('input', { type: 'checkbox' });
          const confirmed = await confirmDialog({
            title: 'Delete knowledge base?',
            message: `Delete “${kb.name}”? This cannot be undone.`,
            confirmLabel: 'Delete',
            danger: true,
            content: h('label', { class: 'toggle' }, deleteFiles, 'Also delete files that are in no other knowledge base'),
          });
          if (!confirmed) return;
          try {
            await request(`/v1/knowledge/${kb.id}`, { method: 'DELETE', query: { delete_files: deleteFiles.checked } });
            await showList();
          } catch (error) {
            reportError(error);
          }
        },
      }),
    );
  }

  if (initialId) showDetail(initialId); else showList();
  return modal;
}

function formatSize(value) {
  const bytes = Number(value) || 0;
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${Math.ceil(bytes / 1024)} KB`;
}

function fileStatus(file) {
  let status = file.status === 'processing' ? 'Processing…' : file.status === 'failed' ? file.error || 'Failed' : 'Ready';
  if (file.pages) status += ` · ${file.pages} ${file.pages === 1 ? 'page' : 'pages'}`;
  return status;
}

function reportError(error) {
  toast(error.message || "Can't reach the server");
}
