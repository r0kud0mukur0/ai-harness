import { request, getToken } from './api.js';
import { h, openModal, confirmDialog } from './ui.js';
import { WhiteboardEditor } from './whiteboard.js';
import { SheetEditor } from './sheet.js';
import { DashboardEditor } from './dashboard.js';

const kindName = kind => ({ whiteboard: 'Whiteboard', sheet: 'Sheet', dashboard: 'Dashboard' })[kind] || kind;

export function operationSummary(op, document = {}) {
  const tab = document.tabs?.find(tab => tab.id === op.tab_id)?.name || op.tab_id || 'sheet';
  switch (op.op) {
    case 'board_put': return op.collection === 'connectors' ? `Set connection: ${op.value?.label || 'Unlabelled connection'}` : `Set ${op.value?.type || 'item'}: ${op.value?.text || 'No text'}`;
    case 'board_remove': return `Remove ${op.collection === 'connectors' ? 'connection' : 'board item'} ${op.id}`;
    case 'sheet_cells': return `Update ${Object.keys(op.cells || {}).length} cells in ${tab}: ${Object.entries(op.cells || {}).slice(0, 8).map(([cell, value]) => `${cell}: ${value === null ? 'clear' : value.value}`).join('; ')}${Object.keys(op.cells || {}).length > 8 ? '… See the preview for all cells.' : ''}`;
    case 'sheet_tab': return `Update sheet ${tab}${op.name ? `; name: ${op.name}` : ''}${op.rows ? `; ${op.rows} rows` : ''}${op.columns ? `; ${op.columns} columns` : ''}`;
    case 'sheet_add_tab': return `Add sheet: ${op.tab?.name || 'Untitled'}`;
    case 'sheet_remove_tab': return `Remove sheet: ${tab}`;
    case 'dashboard_put': return `Set ${op.chart?.type || ''} chart: ${op.chart?.title || 'Untitled'} (${op.chart?.range || ''})`;
    case 'dashboard_remove': return `Remove chart: ${op.id}`;
    default: return 'Unrecognized change. Review its technical details before applying.';
  }
}

export function openMeetingProposals({ meetingId, model = '', onOpenArtifact }) {
  const account = getToken();
  const root = h('div', { class: 'meeting-proposals' });
  const status = h('p', { class: 'muted small', role: 'status' });
  const choices = h('select', { class: 'input', 'aria-label': 'Proposal target' });
  const title = h('input', { class: 'input', 'aria-label': 'New artifact title', maxlength: 160, value: 'Meeting decisions' });
  const titleField = h('label', { class: 'field' }, h('span', { text: 'New private artifact title' }), title);
  const modelInput = h('input', { class: 'input', 'aria-label': 'Proposal model', value: model, placeholder: 'Server default' });
  const list = h('div', { class: 'meeting-proposal-list' });
  let meeting = null;
  let artifacts = [];
  let generatingId = null;
  let controller = null;
  let closed = false;
  const path = `/v1/meetings/${meetingId}/proposals`;
  const alive = () => !closed && getToken() === account;
  const modal = openModal({ title: 'Meeting artifact proposals', wide: true, content: root, onClose: () => {
    closed = true;
    if (generatingId) cancel(generatingId);
  } });
  const generate = h('button', { class: 'btn primary', type: 'button', text: 'Generate proposal', disabled: true });
  const stop = h('button', { class: 'btn', type: 'button', text: 'Cancel generation', hidden: true, onclick: () => cancel(generatingId) });
  root.append(
    h('p', { class: 'small', text: 'Uses the last saved notes and captions. Unsaved meeting drafts remain in their editor. Generation only creates a preview; Apply changes the selected artifact after you review the exact operations. New artifacts are private.' }),
    h('div', { class: 'meeting-proposal-form' }, h('label', { class: 'field' }, h('span', { text: 'Target' }), choices), titleField,
      h('details', {}, h('summary', { text: 'Advanced generation options' }), h('label', { class: 'field' }, h('span', { text: 'Model (optional)' }), modelInput))),
    h('div', { class: 'row-actions' }, generate, stop, h('button', { class: 'btn', type: 'button', text: 'Refresh proposals', onclick: load })), status, list,
  );
  choices.addEventListener('change', () => { titleField.hidden = !choices.value.startsWith('new:'); });
  generate.addEventListener('click', async () => {
    if (!meeting || generatingId || !alive()) return;
    const id = crypto.randomUUID();
    const body = { id, expected_transcript_revision: meeting.transcript_revision, expected_notes_revision: meeting.notes_revision };
    if (choices.value.startsWith('new:')) { body.kind = choices.value.slice(4); body.title = title.value; }
    else { const target = artifacts.find(a => a.id === choices.value); if (!target) return; body.target_id = target.id; body.expected_target_revision = target.revision; }
    if (modelInput.value.trim()) body.model = modelInput.value.trim();
    generatingId = id; controller = new AbortController();
    generate.disabled = true; stop.hidden = false; status.textContent = 'Generating a preview… Closing this dialog cancels generation.';
    try {
      const result = await request(path, { method: 'POST', body, signal: controller.signal });
      if (!alive()) return;
      generatingId = null;
      await load();
      preview(result.proposal);
    } catch (error) {
      if (alive() && error.name !== 'AbortError') status.textContent = error.message || 'Proposal generation failed.';
    } finally {
      if (generatingId === id) generatingId = null;
      if (alive()) { generate.disabled = false; stop.hidden = true; }
    }
  });
  async function cancel(id) {
    if (!id || getToken() !== account) { controller?.abort(); return; }
    try {
      await request(`${path}/${id}`, { method: 'DELETE' });
      controller?.abort();
      if (generatingId === id) generatingId = null;
      if (alive()) { status.textContent = 'Generation cancelled.'; await load(); }
    } catch (error) { if (alive()) status.textContent = error.message || 'Cancellation failed. Retry Cancel generation.'; }
  }
  async function load() {
    try {
      const [source, targets, result] = await Promise.all([request(`/v1/meetings/${meetingId}`), request('/v1/artifacts'), request(path)]);
      if (!alive()) return;
      meeting = source.meeting; artifacts = (targets.data || []).filter(a => a.can_edit);
      const selected = choices.value;
      choices.replaceChildren(...['whiteboard', 'sheet', 'dashboard'].map(kind => h('option', { value: `new:${kind}`, text: `New private ${kindName(kind).toLowerCase()}` })),
        ...artifacts.map(a => h('option', { value: a.id, text: `${a.title} · ${kindName(a.kind)} · revision ${a.revision}` })));
      if ([...choices.options].some(o => o.value === selected)) choices.value = selected;
      titleField.hidden = !choices.value.startsWith('new:');
      generate.disabled = !!generatingId;
      status.textContent = `Saved source: transcript revision ${meeting.transcript_revision}, notes revision ${meeting.notes_revision}.`;
      list.replaceChildren(...(result.data || []).map(p => h('article', { class: 'meeting-proposal-row' },
        h('h3', { text: p.title }), h('p', { class: 'small muted', text: `${kindName(p.kind)} · ${p.state} · ${new Date(p.created_at).toLocaleString()}${p.stale_source || p.stale_target ? ' · Stale: regenerate before applying' : ''}` }),
        h('button', { class: 'btn', type: 'button', text: 'Review proposal', onclick: async () => {
          try { const result = await request(`${path}/${p.id}`); if (alive()) preview(result.proposal); } catch (error) { if (alive()) status.textContent = error.message; }
        } }),
      )));
      if (!list.children.length) list.append(h('p', { class: 'muted small', text: 'No proposals yet.' }));
    } catch (error) { if (alive()) status.textContent = error.message || 'Could not load proposals.'; }
  }
  function preview(p) {
    if (!alive()) return;
    const content = h('div', { class: 'meeting-proposals' });
    const previewController = new AbortController();
    const canvas = h('div', { class: 'proposal-preview', 'aria-label': 'Read-only proposed artifact' });
    const errorLine = h('p', { class: 'form-error', role: 'status', text: p.error || '' });
    const applied = h('p', { class: 'small' });
    let resultId = p.result_artifact_id;
    const open = h('button', { class: 'btn', type: 'button', text: 'Open artifact editor', hidden: !resultId || !onOpenArtifact, onclick: async () => {
      if (await onOpenArtifact?.(resultId)) { dialog.close(); modal.close(); }
    } });
    const apply = h('button', { class: 'btn primary', type: 'button', text: 'Apply reviewed proposal', disabled: !p.can_apply, onclick: async () => {
      if (!alive()) return;
      const confirmed = await confirmDialog({ title: 'Apply this exact proposal?', message: `${p.target_id ? 'Update the selected artifact' : 'Create a private artifact'} using the preview shown here. If the source or target changed, applying will be refused.`, confirmLabel: 'Apply proposal' });
      if (!confirmed || !alive()) return;
      apply.disabled = true;
      try {
        const result = await request(`${path}/${p.id}/apply`, { method: 'POST', body: { content_hash: p.content_hash } });
        if (!alive() || !dialog.dialog.isConnected) return;
        resultId = result.artifact_id;
        applied.textContent = `${result.already_applied ? 'Already applied' : 'Applied'} · artifact revision ${result.revision}`;
        open.hidden = !onOpenArtifact; discard.disabled = true; await load();
      } catch (error) { if (alive()) { errorLine.textContent = error.message || 'Apply failed. The preview was retained.'; apply.disabled = error.status === 409 || error.status === 403 || error.status === 404; } }
    } });
    const discard = h('button', { class: 'btn danger', type: 'button', text: p.state === 'generating' ? 'Cancel generation' : 'Discard proposal', disabled: p.state === 'applied' || p.state === 'discarded', onclick: async () => {
      if (!alive()) return;
      try { await request(`${path}/${p.id}`, { method: 'DELETE' }); dialog.close(); await load(); } catch (error) { if (alive()) errorLine.textContent = error.message; }
    } });
    content.append(
      h('p', { text: `${p.title} · ${kindName(p.kind)} · ${p.target_id ? `target revision ${p.target_revision}` : 'new private artifact'}` }),
      h('p', { class: 'small muted', text: 'Based on meeting content. Review the proposed changes before applying them.' }),
      h('p', { class: 'small', text: p.stale_source || p.stale_target ? 'This preview is stale. Generate and review a new proposal; it cannot be applied.' : `State: ${p.state}.` }),
      h('h3', { text: 'Proposed changes' }), h('ul', {}, ...(p.operations || []).map(op => h('li', { text: operationSummary(op, p.preview_document || {}) }))),
      p.preview_document ? canvas : h('p', { text: 'No preview is available yet.' }),
      h('details', {}, h('summary', { text: 'Technical details' }),
        h('p', { class: 'small muted', text: `Source transcript ${p.transcript_revision}, notes ${p.notes_revision} · ${new Date(p.generated_at || p.created_at).toLocaleString()} · ${p.model || 'No model result'}` }),
        h('h4', { text: 'Exact operations' }), h('pre', { class: 'meeting-proposal-json', tabindex: 0, text: JSON.stringify(p.operations || [], null, 2) }),
        h('h4', { text: 'Complete resulting document' }), h('pre', { class: 'meeting-proposal-json', tabindex: 0, text: JSON.stringify(p.preview_document || {}, null, 2) }),
        h('p', { class: 'small meeting-proposal-hash', text: `Content hash: ${p.content_hash || 'Not generated'}` })), errorLine, applied,
      h('div', { class: 'row-actions' }, apply, discard, open),
    );
    const dialog = openModal({ title: 'Review artifact changes', content, wide: true, onClose: () => previewController.abort() });
    if (p.preview_document) {
      const options = { canEdit: false, onChange: () => {} };
      try {
        if (p.kind === 'whiteboard') new WhiteboardEditor(canvas, p.preview_document, options).fit();
        else if (p.kind === 'sheet') new SheetEditor(canvas, p.preview_document, options);
        else if (p.kind === 'dashboard') new DashboardEditor(canvas, p.preview_document, { ...options,
          loadArtifact: async id => (await request(`/v1/artifacts/${id}`, { signal: previewController.signal })).artifact,
          readRevision: id => request(`/v1/artifacts/${id}/revision`, { signal: previewController.signal }),
          listSources: async () => [],
        });
      } catch { canvas.replaceChildren(h('p', { text: 'This preview could not be displayed. Review its technical details before applying.' })); }
    }
  }
  load();
  return modal;
}
