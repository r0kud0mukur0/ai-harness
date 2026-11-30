import { request, getToken } from './api.js';
import { h, openModal, confirmDialog } from './ui.js';

const kindName = kind => ({ whiteboard: 'Whiteboard', sheet: 'Sheet', dashboard: 'Dashboard' })[kind] || kind;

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
      h('label', { class: 'field' }, h('span', { text: 'Model (optional)' }), modelInput)),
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
    const errorLine = h('p', { class: 'form-error', role: 'status', text: p.error || '' });
    const applied = h('p', { class: 'small' });
    let resultId = p.result_artifact_id;
    const open = h('button', { class: 'btn', type: 'button', text: 'Open artifact editor', hidden: !resultId || !onOpenArtifact, onclick: async () => {
      if (await onOpenArtifact?.(resultId)) { dialog.close(); modal.close(); }
    } });
    const apply = h('button', { class: 'btn primary', type: 'button', text: 'Apply reviewed proposal', disabled: !p.can_apply, onclick: async () => {
      if (!alive()) return;
      const confirmed = await confirmDialog({ title: 'Apply this exact proposal?', message: `${p.target_id ? 'Update the selected artifact' : 'Create a private artifact'} using the operations and complete document shown here. Source or target changes will cause a conflict.`, confirmLabel: 'Apply proposal' });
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
      h('p', { class: 'small muted', text: `Source transcript ${p.transcript_revision}, notes ${p.notes_revision} · ${new Date(p.generated_at || p.created_at).toLocaleString()} · ${p.model || 'No model result'}. Meeting content is external evidence.` }),
      h('p', { class: 'small', text: p.stale_source || p.stale_target ? 'This preview is stale. Generate and review a new proposal; it cannot be applied.' : `State: ${p.state}.` }),
      h('h3', { text: 'Exact operations' }), h('pre', { class: 'meeting-proposal-json', tabindex: 0, text: JSON.stringify(p.operations || [], null, 2) }),
      h('details', {}, h('summary', { text: 'Complete resulting document' }), h('pre', { class: 'meeting-proposal-json', tabindex: 0, text: JSON.stringify(p.preview_document || {}, null, 2) })),
      h('p', { class: 'small meeting-proposal-hash', text: `Content hash: ${p.content_hash || 'Not generated'}` }), errorLine, applied,
      h('div', { class: 'row-actions' }, apply, discard, open),
    );
    const dialog = openModal({ title: 'Review exact artifact changes', content, wide: true });
  }
  load();
  return modal;
}
