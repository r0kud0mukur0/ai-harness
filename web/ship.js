// Ship: prepare a pull request from a connected workspace, review it, publish
// it explicitly, and watch it for up to seven days.

import { request } from './api.js';
import { h, toast, openModal, confirmDialog } from './ui.js';

function when(value) {
  if (!value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

const STATUS_LABEL = {
  preparing: 'Preparing…',
  ready: 'Ready to publish',
  failed: 'Failed',
  publishing: 'Publishing…',
  uncertain: 'Uncertain — check before retrying',
  published: 'Published',
  cancelled: 'Cancelled',
};

export function openShip() {
  const modal = openModal({ title: 'Ship', wide: true });
  const body = modal.body;
  const listSection = h('section', { class: 'settings-section' });
  const detailSection = h('section', { class: 'settings-section' });
  body.append(listSection, detailSection);

  let selected = null;

  async function load() {
    listSection.replaceChildren(h('h3', { text: 'Ship requests' }), h('p', { class: 'muted small', text: 'Loading…' }));
    try {
      const [ships, sessions] = await Promise.all([request('/v1/ship'), request('/v1/agent/sessions')]);
      renderList(Array.isArray(ships?.data) ? ships.data : [], Array.isArray(sessions?.data) ? sessions.data : []);
    } catch (error) {
      listSection.replaceChildren(h('h3', { text: 'Ship requests' }), h('p', { class: 'muted small', text: error.message || "Can't reach the server" }));
    }
  }

  function renderList(rows, sessions) {
    const list = h('div', {});
    if (rows.length === 0) {
      list.append(h('p', { class: 'muted small', text: 'Nothing yet. Pick a workspace below to prepare your first pull request.' }));
    }
    for (const row of rows) {
      const title = h('div', { class: 'small', style: 'font-weight: 600;', text: row.title || '(draft)' });
      const bits = [STATUS_LABEL[row.status] || row.status, row.session?.host || '', row.head_branch ? `${row.head_branch} → ${row.base_branch}` : '', when(row.created_at)].filter(Boolean);
      const meta = h('div', { class: 'muted small', text: bits.join(' · ') });
      const children = [title, meta];
      if (row.pr_url) {
        children.push(h('a', { class: 'small', href: row.pr_url, target: '_blank', rel: 'noopener noreferrer', text: row.pr_url }));
      }
      const node = h('div', { class: 'settings-row', style: 'display: block; padding: 10px 0; border-bottom: 1px solid rgba(0, 0, 0, 0.06); cursor: pointer;' }, ...children);
      node.addEventListener('click', () => openDetail(row.id));
      list.append(node);
    }

    // New request: choose one of the connected workspaces.
    const online = sessions.filter((s) => s.online);
    const form = h('div', { style: 'margin-top: 16px;' });
    const sessionSelect = h('select', { style: 'width: 100%; margin-bottom: 8px;' });
    for (const s of sessions) {
      sessionSelect.append(h('option', { value: s.id, text: `${s.host} — ${s.cwd}${s.online ? '' : ' (offline)'}` }));
    }
    const baseInput = h('input', { type: 'text', placeholder: 'Base branch (default: the remote HEAD, e.g. main)', autocomplete: 'off', style: 'width: 100%; margin-bottom: 8px;' });
    const checksInput = h('input', { type: 'text', placeholder: 'Checks command to run (optional, e.g. cargo test)', autocomplete: 'off', style: 'width: 100%; margin-bottom: 8px;' });
    const prepareBtn = h('button', { class: 'btn primary', type: 'button', text: 'Prepare a pull request' });
    if (sessions.length === 0) {
      form.append(h('p', { class: 'muted small', text: 'No workspace is connected. Run `harness-cli agent` in a repository first.' }));
    } else {
      form.append(h('h3', { text: 'New request' }), sessionSelect, baseInput, checksInput, prepareBtn);
      if (online.length === 0) {
        form.append(h('p', { class: 'muted small', text: 'All workspaces are offline; preparation starts once the workspace reconnects.' }));
      }
    }
    prepareBtn.addEventListener('click', async () => {
      prepareBtn.disabled = true;
      try {
        const payload = { session_id: sessionSelect.value };
        if (baseInput.value.trim()) payload.base_branch = baseInput.value.trim();
        if (checksInput.value.trim()) payload.checks = checksInput.value.trim();
        const created = await request('/v1/ship', { method: 'POST', body: payload });
        toast('Preparing — the workspace gathers the change set now.', 'ok');
        if (created?.id) openDetail(created.id);
        load();
      } catch (error) {
        toast(error.message || 'Prepare failed');
        prepareBtn.disabled = false;
      }
    });
    listSection.replaceChildren(h('h3', { text: 'Ship requests' }), list, form);
  }

  async function openDetail(id) {
    selected = id;
    detailSection.replaceChildren(h('p', { class: 'muted small', text: 'Loading…' }));
    try {
      const row = await request(`/v1/ship/${id}`);
      renderDetail(row);
    } catch (error) {
      detailSection.replaceChildren(h('p', { class: 'muted small', text: error.message || "Can't load the request" }));
    }
  }

  function renderDetail(row) {
    const editable = ['ready', 'failed', 'uncertain'].includes(row.status);
    const headerRow = h('div', { style: 'display: flex; justify-content: space-between; align-items: baseline;' },
      h('h3', { text: row.title || '(draft)' }),
      h('button', { class: 'link-btn', type: 'button', text: 'Back to list' }),
    );
    headerRow.lastChild.addEventListener('click', () => {
      selected = null;
      detailSection.replaceChildren();
      load();
    });

    const statusLine = h('p', { class: 'muted small', text: [
      STATUS_LABEL[row.status] || row.status,
      row.session ? `workspace ${row.session.host}${row.session.online ? '' : ' (offline)'}` : '',
      row.head_branch ? `${row.head_branch} → ${row.base_branch}` : '',
      row.head_revision ? `@ ${String(row.head_revision).slice(0, 12)}` : '',
    ].filter(Boolean).join(' · ') });

    const children = [headerRow, statusLine];
    if (row.error) children.push(h('p', { class: 'small', style: 'color: var(--danger, #b3261e); white-space: pre-wrap;', text: row.error }));
    if (row.summary) children.push(h('p', { class: 'small', text: row.summary }));

    // Editable PR text (title, body, base) while the request can still change.
    let titleInput = null;
    let bodyInput = null;
    let baseInput = null;
    if (editable) {
      titleInput = h('input', { type: 'text', value: row.title || '', maxlength: '256', autocomplete: 'off', style: 'width: 100%; margin-bottom: 8px;' });
      baseInput = h('input', { type: 'text', value: row.base_branch || '', placeholder: 'Base branch', autocomplete: 'off', style: 'width: 100%; margin-bottom: 8px;' });
      bodyInput = h('textarea', { rows: '10', style: 'width: 100%; margin-bottom: 8px; font-family: inherit;' });
      bodyInput.value = row.body || '';
      const saveBtn = h('button', { class: 'btn', type: 'button', text: 'Save text' });
      saveBtn.addEventListener('click', async () => {
        saveBtn.disabled = true;
        try {
          const updated = await request(`/v1/ship/${row.id}`, {
            method: 'PATCH',
            body: { title: titleInput.value, body: bodyInput.value, base_branch: baseInput.value.trim() },
          });
          toast('Saved.', 'ok');
          renderDetail(updated);
        } catch (error) {
          toast(error.message || 'Save failed');
          saveBtn.disabled = false;
        }
      });
      children.push(h('label', { class: 'muted small', text: 'PR title' }), titleInput, h('label', { class: 'muted small', text: 'Base branch' }), baseInput, h('label', { class: 'muted small', text: 'PR body (Markdown)' }), bodyInput, saveBtn);
    }

    if (row.checks) children.push(h('h4', { text: 'Checks' }), h('pre', { class: 'small', style: 'white-space: pre-wrap;', text: row.checks }));
    if (row.diff_stat) children.push(h('h4', { text: 'Diff stat' }), h('pre', { class: 'small', style: 'white-space: pre-wrap;', text: row.diff_stat }));
    if (row.diff) {
      const lines = String(row.diff).split('\n');
      const shown = lines.slice(0, 400).join('\n') + (lines.length > 400 ? `\n… (${lines.length - 400} more lines on the server)` : '');
      children.push(h('h4', { text: 'Diff' }), h('pre', { class: 'small', style: 'white-space: pre-wrap; max-height: 320px; overflow: auto;', text: shown }));
    }

    if (row.status === 'published' && row.pr_url) {
      children.push(h('p', {}, h('a', { href: row.pr_url, target: '_blank', rel: 'noopener noreferrer', text: `Open PR #${row.pr_number}` })));
      const m = row.monitor || {};
      const monitorLine = h('p', { class: 'muted small', text: m.enabled
        ? `Watching the PR until ${when(m.expires_at)}${m.last_error ? ` — last error: ${m.last_error}` : ''}`
        : 'The PR monitor is off.' });
      const toggle = h('button', { class: 'btn', type: 'button', text: m.enabled ? 'Stop watching' : 'Watch again' });
      toggle.addEventListener('click', async () => {
        toggle.disabled = true;
        try {
          const updated = await request(`/v1/ship/${row.id}/monitor`, { method: 'POST', body: { action: m.enabled ? 'stop' : 'start' } });
          renderDetail(updated);
        } catch (error) {
          toast(error.message || 'Monitor change failed');
          toggle.disabled = false;
        }
      });
      children.push(monitorLine, toggle);
    }

    // Actions.
    const actions = h('div', { style: 'display: flex; gap: 8px; margin-top: 12px; flex-wrap: wrap;' });
    if (editable) {
      const again = h('button', { class: 'btn', type: 'button', text: 'Prepare again' });
      again.addEventListener('click', async () => {
        again.disabled = true;
        try {
          await request(`/v1/ship/${row.id}/prepare`, { method: 'POST', body: {} });
          toast('Preparing again.', 'ok');
          pollWhileBusy(row.id);
        } catch (error) {
          toast(error.message || 'Prepare failed');
          again.disabled = false;
        }
      });
      actions.append(again);
      const publish = h('button', { class: 'btn primary', type: 'button', text: 'Publish pull request' });
      publish.addEventListener('click', async () => {
        const ok = await confirmDialog({
          title: 'Publish pull request?',
          message: `This opens a real pull request on ${row.repo || 'the origin remote'}: ${row.head_branch} → ${row.base_branch}, exactly at revision ${row.head_revision}. If the workspace moved since this review, the publish refuses.`,
          confirmLabel: 'Publish',
          danger: false,
        });
        if (!ok) return;
        publish.disabled = true;
        try {
          await request(`/v1/ship/${row.id}/publish`, { method: 'POST', body: { expected_head: row.head_revision } });
          toast('Publishing — the result lands in your inbox.', 'ok');
          pollWhileBusy(row.id);
        } catch (error) {
          toast(error.message || 'Publish failed');
          publish.disabled = false;
        }
      });
      actions.append(publish);
    }
    const del = h('button', { class: 'link-btn', type: 'button', text: 'Delete request' });
    del.addEventListener('click', async () => {
      const ok = await confirmDialog({ title: 'Delete this ship request?', message: 'The prepared text and monitor state are removed. An open pull request on GitHub is not touched.' });
      if (!ok) return;
      try {
        await request(`/v1/ship/${row.id}`, { method: 'DELETE' });
        selected = null;
        detailSection.replaceChildren();
        load();
      } catch (error) {
        toast(error.message || 'Delete failed');
      }
    });
    actions.append(del);
    children.push(actions);

    detailSection.replaceChildren(...children);
    if (['preparing', 'publishing'].includes(row.status)) pollWhileBusy(row.id);
  }

  // While the server works, refresh the detail view until it settles.
  function pollWhileBusy(id) {
    const timer = setInterval(async () => {
      if (selected !== id) {
        clearInterval(timer);
        return;
      }
      try {
        const row = await request(`/v1/ship/${id}`);
        if (['preparing', 'publishing'].includes(row.status)) return;
        clearInterval(timer);
        renderDetail(row);
        load();
      } catch {
        clearInterval(timer);
      }
    }, 2000);
  }

  load();
  return modal;
}
