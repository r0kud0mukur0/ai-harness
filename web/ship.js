import { request } from './api.js';
import { h, toast, openModal, confirmDialog, confirmUnsaved } from './ui.js';

const STATUS_LABEL = { preparing: 'Preparing…', ready: 'Ready to publish', failed: 'Failed', publishing: 'Publishing…', uncertain: 'Check the repository before retrying', published: 'Published', cancelled: 'Cancelled' };
const when = value => value ? new Date(value).toLocaleString() : '';
const field = (title, input) => h('label', { class: 'field' }, h('span', { text: title }), input);
const busyStatus = row => ['preparing', 'publishing'].includes(row.status);

export function openShip({ conversationId } = {}) {
  let selected = null, closed = false, timer, version = 0;
  let dirty = () => false, saveDraft = async () => null;
  const controller = new AbortController();
  const canLeave = () => !dirty() || confirmUnsaved(async () => !!(await saveDraft()));
  const dispose = () => { closed = true; version++; clearTimeout(timer); controller.abort(); };
  const modal = openModal({ title: 'Publish changes', wide: true, beforeClose: canLeave, onClose: dispose });
  const listSection = h('section', { class: 'settings-section' });
  const detailSection = h('section', { class: 'settings-section' });
  const connection = h('div', { role: 'status' });
  modal.body.append(h('p', { class: 'muted', text: 'Prepare changes from this chat’s connected workspace, review them, then publish a pull request. This includes all changes in that working tree, including other chats’ work.' }), listSection, detailSection, connection);
  const call = (path, options = {}) => request(path, { ...options, signal: controller.signal });
  const failure = (error, fallback) => { if (!closed && error.name !== 'AbortError') toast(error.message || fallback); };

  async function load() {
    if (closed) return;
    listSection.replaceChildren(h('p', { class: 'muted', text: 'Loading requests…' }));
    try {
      const [ships, sessions] = await Promise.all([call('/v1/ship'), call('/v1/agent/sessions')]);
      if (!closed) {
        const scoped = (sessions.data || []).filter(s => !conversationId || s.conversation_id === conversationId);
        renderList((ships.data || []).filter(row => !conversationId || scoped.some(s => s.id === row.session_id)), scoped);
      }
    } catch (error) {
      if (!closed && error.name !== 'AbortError') listSection.replaceChildren(h('p', { role: 'alert', text: error.message }), h('button', { class: 'btn', type: 'button', text: 'Retry', onclick: load }));
    }
  }

  function renderList(rows, sessions) {
    const list = h('div');
    if (!rows.length) list.append(h('p', { class: 'muted', text: 'No requests yet. Choose a connected workspace to prepare one.' }));
    for (const row of rows) list.append(h('div', { class: 'settings-row' },
      h('div', {}, h('strong', { text: row.title || 'Untitled request' }), h('p', { class: 'muted small', text: `${STATUS_LABEL[row.status] || row.status} · ${when(row.created_at)}` })),
      h('button', { class: 'btn', type: 'button', text: 'Review request', 'aria-label': `Review ${row.title || 'untitled request'}`, onclick: () => openDetail(row.id) }),
    ));
    const form = h('form');
    if (!sessions.length) form.append(h('p', { class: 'muted', text: 'No publishing agent is connected to this chat. Connect a workspace agent to this conversation to prepare a pull request. VM sandbox files alone do not provide publishing yet.' }));
    else {
      const workspace = h('select', {}, ...sessions.map(s => h('option', { value: s.id, text: `${s.host} — ${s.cwd}${s.online ? '' : ' (offline)'}` })));
      const base = h('input', { type: 'text', placeholder: 'Default branch', autocomplete: 'off' });
      const checks = h('input', { type: 'text', placeholder: 'For example: cargo test', autocomplete: 'off' });
      const prepare = h('button', { class: 'btn primary', type: 'submit', text: 'Prepare a pull request' });
      form.append(field('Connected workspace', workspace), h('details', {}, h('summary', { text: 'Advanced preparation options' }), field('Base branch (optional)', base), field('Checks command (optional)', checks)), prepare);
      if (!sessions.some(s => s.online)) form.append(h('p', { class: 'muted', text: 'Workspaces are offline. Reconnect your workspace before preparation can run.' }));
      form.addEventListener('submit', async event => {
        event.preventDefault();
        if (!(await canLeave()) || closed) return;
        prepare.disabled = true;
        try {
          const created = await call('/v1/ship', { method: 'POST', body: { session_id: workspace.value, ...(base.value.trim() ? { base_branch: base.value.trim() } : {}), ...(checks.value.trim() ? { checks: checks.value.trim() } : {}) } });
          await openDetail(created.id, true);
        } catch (error) { failure(error, 'Preparation failed.'); }
        finally { prepare.disabled = false; }
      });
    }
    listSection.replaceChildren(h('h3', { text: 'Your requests' }), list, h('h3', { text: 'New request' }), form);
  }

  async function openDetail(id, approved = false) {
    if (closed || (!approved && !(await canLeave()))) return;
    clearTimeout(timer); connection.replaceChildren();
    selected = id; dirty = () => false;
    const turn = ++version;
    detailSection.replaceChildren(h('p', { class: 'muted', text: 'Loading request…' }));
    try {
      const row = await call(`/v1/ship/${id}`);
      if (!closed && turn === version) renderDetail(row);
    } catch (error) {
      if (!closed && turn === version && error.name !== 'AbortError') detailSection.replaceChildren(h('p', { role: 'alert', text: error.message }), h('button', { class: 'btn', type: 'button', text: 'Retry', onclick: () => openDetail(id, true) }));
    }
  }

  function renderDetail(row) {
    if (closed || selected !== row.id) return;
    clearTimeout(timer); connection.replaceChildren(); dirty = () => false;
    const editable = ['ready', 'failed', 'uncertain'].includes(row.status);
    const children = [h('h3', { text: row.title || 'Untitled request' }), h('p', { role: 'status', text: `${STATUS_LABEL[row.status] || row.status} · ${row.head_branch || ''} → ${row.base_branch || ''}` })];
    if (row.error) children.push(h('p', { class: 'form-error', role: 'alert', text: row.error }));
    if (row.summary) children.push(h('p', { text: row.summary }));
    let title, body, base, saving = false;
    saveDraft = async () => {
      if (!dirty()) return row;
      if (saving) return null;
      saving = true;
      for (const input of [title, body, base]) input.disabled = true;
      try {
        const updated = await call(`/v1/ship/${row.id}`, { method: 'PATCH', body: { title: title.value, body: body.value, base_branch: base.value.trim() } });
        if (closed || selected !== row.id) return null;
        renderDetail(updated);
        return updated;
      } catch (error) { failure(error, 'Save failed. Your draft is still here.'); return null; }
      finally { saving = false; for (const input of [title, body, base]) input.disabled = false; }
    };
    if (editable) {
      title = h('input', { type: 'text', value: row.title || '', maxlength: 256 });
      base = h('input', { type: 'text', value: row.base_branch || '' });
      body = h('textarea', { rows: 10 }); body.value = row.body || '';
      dirty = () => title.value !== (row.title || '') || base.value.trim() !== (row.base_branch || '') || body.value !== (row.body || '');
      children.push(field('Pull-request title', title), field('Base branch', base), field('Description (Markdown supported)', body), h('button', { class: 'btn', type: 'button', text: 'Save text', onclick: () => saveDraft() }));
    }
    if (row.checks) children.push(h('details', {}, h('summary', { text: 'Checks output' }), h('pre', { class: 'mcp-content', text: row.checks })));
    if (row.diff_stat) children.push(h('h4', { text: 'Changed files' }), h('pre', { class: 'mcp-content', text: row.diff_stat }));
    if (row.diff) children.push(h('details', {}, h('summary', { text: 'Review code changes' }), h('pre', { class: 'ship-diff', tabindex: 0, text: row.diff })));
    if (row.status === 'published' && row.pr_url) {
      children.push(h('a', { class: 'btn', href: row.pr_url, target: '_blank', rel: 'noopener noreferrer', text: `Open pull request #${row.pr_number}` }));
      const monitor = row.monitor || {};
      children.push(h('p', { class: 'muted', text: monitor.enabled ? `Watching until ${when(monitor.expires_at)}${monitor.last_error ? ` · ${monitor.last_error}` : ''}` : 'Watching is off.' }));
      children.push(h('button', { class: 'btn', type: 'button', text: monitor.enabled ? 'Stop watching' : 'Watch again', onclick: async event => {
        const button = event.currentTarget; button.disabled = true;
        try { renderDetail(await call(`/v1/ship/${row.id}/monitor`, { method: 'POST', body: { action: monitor.enabled ? 'stop' : 'start' } })); }
        catch (error) { failure(error, 'Could not change watching.'); button.disabled = false; }
      } }));
    }
    const actions = h('div', { class: 'modal-actions' });
    if (editable) {
      actions.append(h('button', { class: 'btn', type: 'button', text: 'Prepare again', onclick: async event => {
        if (!(await canLeave()) || closed) return;
        const button = event.target; button.disabled = true;
        try { await call(`/v1/ship/${row.id}/prepare`, { method: 'POST', body: {} }); await openDetail(row.id, true); }
        catch (error) { failure(error, 'Preparation failed.'); button.disabled = false; }
      } }));
      actions.append(h('button', { class: 'btn primary', type: 'button', text: 'Publish pull request', onclick: async event => {
        const button = event.currentTarget; button.disabled = true;
        try {
          const reviewed = await saveDraft();
          if (!reviewed || closed) return;
          const ok = await confirmDialog({ title: 'Publish this pull request?', danger: false, confirmLabel: 'Publish',
            message: `This publishes the saved text below on ${reviewed.repo || 'the connected repository'}: ${reviewed.head_branch} → ${reviewed.base_branch}.`,
            content: h('div', {}, h('h3', { text: reviewed.title }), h('pre', { class: 'mcp-content', text: reviewed.body }), h('p', { class: 'muted small', text: `Reviewed revision: ${reviewed.head_revision}. If the workspace changed, publishing is refused.` })),
          });
          if (!ok || closed || selected !== reviewed.id) return;
          await call(`/v1/ship/${reviewed.id}/publish`, { method: 'POST', body: { expected_head: reviewed.head_revision, expected_title: reviewed.title, expected_body: reviewed.body, expected_base_branch: reviewed.base_branch } });
          await openDetail(reviewed.id, true);
        } catch (error) { failure(error, 'Publishing could not be confirmed. Refresh the request before trying again.'); }
        finally { button.disabled = false; }
      } }));
    }
    actions.append(h('button', { class: 'btn', type: 'button', text: 'Refresh request', onclick: () => openDetail(row.id) }), h('button', { class: 'btn danger', type: 'button', text: 'Delete request', onclick: async () => {
      if (!(await confirmDialog({ title: 'Delete this request?', message: 'The prepared text and watching settings are removed. A published pull request is not deleted.' })) || closed) return;
      try {
        await call(`/v1/ship/${row.id}`, { method: 'DELETE' });
        selected = null; version++; clearTimeout(timer); dirty = () => false; detailSection.replaceChildren(); await load();
      } catch (error) { failure(error, 'Delete failed.'); }
    } }));
    children.push(actions); detailSection.replaceChildren(...children);
    if (busyStatus(row)) poll(row.id, version);
  }

  function poll(id, turn) {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      if (closed || selected !== id || version !== turn) return;
      try {
        const row = await call(`/v1/ship/${id}`);
        if (closed || selected !== id || version !== turn) return;
        if (busyStatus(row)) poll(id, turn);
        else renderDetail(row);
      } catch (error) {
        if (closed || version !== turn || error.name === 'AbortError') return;
        connection.replaceChildren(h('p', { text: 'Connection lost. Preparation or publishing may still be running. Refresh to check its status.' }), h('button', { class: 'btn', type: 'button', text: 'Retry status', onclick: () => openDetail(id) }));
      }
    }, 2000);
  }
  load();
  return modal;
}
