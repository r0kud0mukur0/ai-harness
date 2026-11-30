import { request } from './api.js';
import { h, toast, openModal, confirmDialog, confirmUnsaved, copyText } from './ui.js';
import { openMeetingProposals } from './meeting-proposals.js';

function statusLabel(meeting) {
  if (meeting.status !== 'live') return 'Stopped';
  const expiry = new Date(meeting.capture_expires_at || 0).getTime();
  return expiry > Date.now() ? 'Capturing enabled' : 'Capture expired';
}

function download(name, type, value) {
  const url = URL.createObjectURL(new Blob([value], { type }));
  const link = h('a', { href: url, download: name });
  document.body.append(link);
  link.click();
  link.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export function openMeetings(options = {}) {
  const root = h('div', { class: 'meetings-panel' });
  let closed = false;
  const modal = openModal({ page: true, title: 'Meetings', content: root,
    beforeClose: () => !dirty || confirmUnsaved(saveNotes),
    onClose: () => { closed = true; epoch++; window.clearTimeout(pollTimer); window.removeEventListener('beforeunload', warnDraft); },
  });
  modal.dialog.classList.add('modal-wide');
  const list = h('aside', { class: 'meetings-list', 'aria-label': 'Your meetings' });
  const detail = h('section', { class: 'meeting-detail', 'aria-live': 'polite' });
  root.append(
    h('div', { class: 'meetings-sidebar' },
      h('button', { class: 'btn primary', type: 'button', text: 'New meeting', onclick: newMeeting }),
      list,
    ),
    detail,
  );

  let current = null;
  let currentSegments = [];
  let nextCursor = null;
  let epoch = 0;
  let pollTimer = 0;
  let editVersion = 0;
  let dirty = false;
  let generating = false;
  let notesEditor = null;
  let actionsEditor = null;
  let conflictLine = null;
  const warnDraft = event => { if (dirty) { event.preventDefault(); event.returnValue = ''; } };
  window.addEventListener('beforeunload', warnDraft);

  function pairing(data) {
    const value = JSON.stringify({
      server: window.location.origin,
      meeting_id: data.meeting_id,
      capture_token: data.capture_token,
      expires_at: data.expires_at,
    }, null, 2);
    const field = h('textarea', { class: 'pairing-json', readonly: true, rows: 8, 'aria-label': 'Extension pairing JSON' });
    field.value = value;
    const dialog = openModal({
      title: 'Pair the browser companion',
      content: h('div', {},
        h('p', { text: 'This capture token is shown once and expires within 8 hours. Paste it only into the Harness extension popup, never into the Meet page.' }),
        h('p', { class: 'muted small', text: 'The extension will ask to connect only to this Harness origin. Then open your own Meet tab, enable captions, select Start, and select the captions area.' }),
        field,
        h('div', { class: 'modal-actions' },
          h('button', { class: 'btn primary', type: 'button', text: 'Copy pairing JSON', onclick: async () => {
            try { await copyText(value); toast('Pairing JSON copied', 'info'); } catch { toast('Copy failed'); }
          } }),
        ),
      ),
      onClose: () => { field.value = ''; },
    });
    field.addEventListener('focus', () => field.select());
    window.setTimeout(() => field.select(), 0);
    return dialog;
  }

  async function loadList(selectId) {
    if (closed) return;
    list.replaceChildren(h('p', { class: 'muted small', text: 'Loading…' }));
    try {
      const result = await request('/v1/meetings', { query: { limit: 200 } });
      if (closed) return;
      const meetings = Array.isArray(result?.data) ? result.data : [];
      list.replaceChildren();
      if (!meetings.length) list.append(h('p', { class: 'muted small', text: 'No meetings yet.' }));
      for (const meeting of meetings) {
        const open = h('button', {
          class: `meeting-list-item ${current?.id === meeting.id ? 'active' : ''}`,
          type: 'button',
          onclick: () => openMeeting(meeting.id),
        },
        h('span', { class: 'meeting-list-title', text: meeting.title }),
        h('span', { class: `chip ${meeting.status === 'live' ? '' : 'chip-undone'}`, text: statusLabel(meeting) }),
        h('span', { class: 'muted tiny', text: `${meeting.transcript_revision || 0} transcript updates` }));
        list.append(open);
      }
      if (selectId) openMeeting(selectId);
    } catch (error) {
      list.replaceChildren(h('p', { class: 'form-error', text: error.message || "Can't reach the server" }));
    }
  }

  function newMeeting() {
    const title = h('input', { type: 'text', required: true, maxlength: 200, autocomplete: 'off' });
    const url = h('input', { type: 'url', placeholder: 'https://meet.google.com/abc-defg-hij', autocomplete: 'off' });
    const error = h('p', { class: 'form-error', role: 'alert' });
    const form = h('form', {},
      h('label', { class: 'field' }, h('span', { text: 'Title' }), title),
      h('label', { class: 'field' }, h('span', { text: 'Google Meet URL (optional)' }), url),
      error,
      h('div', { class: 'modal-actions' }, h('button', { class: 'btn primary', type: 'submit', text: 'Create meeting' })),
    );
    const dialog = openModal({ title: 'New meeting', content: form });
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      error.textContent = '';
      try {
        const result = await request('/v1/meetings', { method: 'POST', body: { title: title.value, meet_url: url.value.trim() || null } });
        dialog.close();
        await loadList(result.meeting.id);
      } catch (cause) {
        error.textContent = cause.message || "Can't reach the server";
      }
    });
  }

  async function openMeeting(id) {
    if (closed) return;
    if (dirty) {
      const previousEpoch = epoch;
      const version = editVersion;
      const discard = await confirmDialog({ title: 'Discard unsaved notes?', message: 'Your notes and action items have unsaved changes. Stay here to save or copy your draft.', confirmLabel: 'Discard draft' });
      if (!discard || previousEpoch !== epoch || version !== editVersion) return;
    }
    const ownEpoch = ++epoch;
    window.clearTimeout(pollTimer);
    current = null;
    currentSegments = [];
    nextCursor = null;
    dirty = false;
    detail.replaceChildren(h('p', { class: 'muted', text: 'Loading meeting…' }));
    try {
      const result = await request(`/v1/meetings/${id}`, { query: { limit: 500 } });
      if (ownEpoch !== epoch) return;
      current = result.meeting;
      currentSegments = Array.isArray(result.segments) ? result.segments : [];
      nextCursor = result.next_cursor || null;
      renderDetail();
      while (nextCursor && ownEpoch === epoch) await loadSegments(false);
      schedulePoll();
      loadList();
    } catch (error) {
      if (ownEpoch === epoch) detail.replaceChildren(h('p', { class: 'form-error', text: error.message || "Can't reach the server" }));
    }
  }

  function renderDetail(preserveDraft = false) {
    if (!current) return;
    const draft = preserveDraft && dirty ? {
      notes: notesEditor.value, actions: actionsEditor.value, message: conflictLine?.textContent,
    } : null;
    dirty = !!draft;
    editVersion++;
    const meeting = current;
    const live = meeting.status === 'live';
    const modelSelect = h('select', { class: 'model-select', 'aria-label': 'Notes model' });
    modelSelect.append(h('option', { value: '', text: 'Default model' }));
    for (const model of options.models || []) {
      if (model?.id) modelSelect.append(h('option', { value: model.id, text: model.name || model.id }));
    }

    const titleInput = h('input', { class: 'input', type: 'text', value: meeting.title, maxlength: 200, required: true, 'aria-label': 'Meeting title' });
    const urlInput = h('input', { class: 'input', type: 'url', value: meeting.meet_url || '', 'aria-label': 'Google Meet URL' });
    const detailsForm = h('form', { class: 'meeting-details-form' }, titleInput, urlInput, h('button', { class: 'btn small', type: 'submit', text: 'Save details' }));
    detailsForm.addEventListener('submit', async (event) => {
      event.preventDefault();
      const ownEpoch = epoch;
      try {
        const result = await request(`/v1/meetings/${meeting.id}`, { method: 'PATCH', body: { title: titleInput.value, meet_url: urlInput.value.trim() || null } });
        if (ownEpoch !== epoch || current?.id !== meeting.id) return;
        current = { ...result.meeting, notes_revision: dirty ? current.notes_revision : result.meeting.notes_revision };
        renderDetail(true);
        loadList();
      } catch (error) { toast(error.message || "Can't save meeting"); }
    });

    notesEditor = h('textarea', { class: 'meeting-notes-editor', rows: 9, 'aria-label': 'Markdown notes' });
    actionsEditor = h('textarea', { class: 'meeting-notes-editor', rows: 6, 'aria-label': 'Markdown action items' });
    notesEditor.value = draft ? draft.notes : meeting.notes || '';
    actionsEditor.value = draft ? draft.actions : meeting.action_items || '';
    const edited = () => {
      dirty = true;
      editVersion++;
      if (conflictLine) conflictLine.textContent = 'Unsaved draft.';
    };
    notesEditor.addEventListener('input', edited);
    actionsEditor.addEventListener('input', edited);
    conflictLine = h('p', { class: 'form-error', role: 'status' });
    if (draft) conflictLine.textContent = draft.message || 'Unsaved draft.';
    const provenance = meeting.notes_generated_at
      ? `Generated by ${meeting.notes_model || 'model'} at ${new Date(meeting.notes_generated_at).toLocaleString()} from transcript revision ${meeting.notes_source_revision}. Current transcript revision: ${meeting.transcript_revision}.`
      : 'Notes are editable Markdown. Generate only when you ask.';

    const startButton = h('button', { class: 'btn primary', type: 'button', text: live ? 'Restart / pair again' : 'Start / pair', onclick: startCapture });
    const stopButton = h('button', { class: 'btn danger', type: 'button', text: 'Stop / revoke', disabled: !live, onclick: stopCapture });
    const generateButton = h('button', { class: 'btn', type: 'button', text: 'Generate notes', disabled: generating, onclick: () => generateNotes(modelSelect.value) });
    const exportSelect = h('select', { class: 'model-select', 'aria-label': 'Export format' },
      h('option', { value: 'markdown', text: 'Markdown' }), h('option', { value: 'text', text: 'Text' }), h('option', { value: 'json', text: 'JSON' }));
    const exportButton = h('button', { class: 'btn', type: 'button', text: 'Export', onclick: () => exportMeeting(exportSelect.value) });

    detail.replaceChildren(
      h('div', { class: 'meeting-heading' },
        h('div', {}, h('h2', { text: meeting.title }), h('span', { class: `chip ${live ? '' : 'chip-undone'}`, text: statusLabel(meeting) })),
        h('div', { class: 'row-actions' }, startButton, stopButton),
      ),
      h('p', { class: 'muted small', text: live
        ? `Capture authorization expires ${new Date(meeting.capture_expires_at).toLocaleString()}. Capturing starts in Meet only after extension Start and caption selection.`
        : 'Stopped. Ingestion is revoked; restarting creates a fresh token and requires explicit pairing.' }),
      detailsForm,
      h('section', { class: 'meeting-section' },
        h('div', { class: 'meeting-section-head' }, h('h3', { text: 'Live captions' }), h('span', { class: 'muted tiny', text: `Source revision ${meeting.transcript_revision}` })),
        h('div', { class: 'meeting-transcript', tabindex: 0, 'aria-label': 'Meeting transcript' }, transcriptNodes()),
      ),
      h('section', { class: 'meeting-section' },
        h('div', { class: 'meeting-section-head' }, h('h3', { text: 'Notes & action items' }), modelSelect),
        h('p', { class: 'muted tiny', text: provenance }),
        h('label', { class: 'field' }, h('span', { text: 'Notes (Markdown)' }), notesEditor),
        h('label', { class: 'field' }, h('span', { text: 'Action items (Markdown)' }), actionsEditor),
        conflictLine,
        h('div', { class: 'meeting-note-actions' },
          h('button', { class: 'btn primary', type: 'button', text: 'Save notes', onclick: () => saveNotes() }), generateButton),
      ),
      h('div', { class: 'meeting-footer' },
        h('button', { class: 'btn', type: 'button', text: 'Artifact proposals', onclick: () => openMeetingProposals({
          meetingId: current.id, model: modelSelect.value,
          onOpenArtifact: options.onOpenArtifact ? async (id) => {
            if (dirty && !(await confirmDialog({ title: 'Leave unsaved meeting notes?', message: 'Copy or save your draft before leaving. Opening the artifact will close this meeting editor.', confirmLabel: 'Leave draft' }))) return false;
            const opened = await options.onOpenArtifact(id);
            if (opened) { dirty = false; modal.close(); }
            return opened;
          } : undefined,
        }) }),
        h('div', { class: 'row-actions' }, exportSelect, exportButton),
        h('button', { class: 'btn danger', type: 'button', text: 'Delete meeting', onclick: deleteMeeting }),
      ),
    );
  }

  function transcriptNodes() {
    if (!currentSegments.length) return [h('p', { class: 'muted small', text: 'No captions yet. Enable captions in Meet, then explicitly select the live captions area in the companion.' })];
    return currentSegments.map((segment) => h('article', { class: 'transcript-segment', dataset: { clientId: segment.client_id } },
      h('div', { class: 'transcript-meta', text: `${segment.speaker || 'Speaker unknown'} · ${new Date(segment.captured_at).toLocaleTimeString()} · revision ${segment.revision}` }),
      h('div', { class: 'transcript-text', text: segment.text }),
    ));
  }

  function renderTranscript() {
    const container = detail.querySelector('.meeting-transcript');
    if (container) container.replaceChildren(...transcriptNodes());
    const heading = detail.querySelector('.meeting-section-head .muted');
    if (heading && current) heading.textContent = `Source revision ${current.transcript_revision}`;
  }

  async function loadSegments(schedule = true) {
    if (!current) return;
    const id = current.id;
    const ownEpoch = epoch;
    try {
      const result = await request(`/v1/meetings/${id}/segments`, { query: { after: nextCursor || currentSegments.at(-1)?.transcript_seq || 0, limit: 500 } });
      if (ownEpoch !== epoch || current?.id !== id) return;
      const incoming = Array.isArray(result?.data) ? result.data : [];
      const byId = new Map(currentSegments.map((segment) => [segment.client_id, segment]));
      for (const segment of incoming) byId.set(segment.client_id, segment);
      currentSegments = [...byId.values()].sort((a, b) => a.transcript_seq - b.transcript_seq);
      nextCursor = result.next_cursor || null;
      if (result.transcript_revision !== undefined) current.transcript_revision = result.transcript_revision;
      if (result.last_capture_at !== undefined) current.last_capture_at = result.last_capture_at;
      renderTranscript();
    } catch (error) {
      if (ownEpoch === epoch) toast(error.message || "Can't load captions");
    } finally {
      if (schedule && ownEpoch === epoch) schedulePoll();
    }
  }

  function schedulePoll() {
    window.clearTimeout(pollTimer);
    if (!current || modal.dialog.isConnected === false) return;
    if (nextCursor) pollTimer = window.setTimeout(() => loadSegments(), 0);
    else if (current.status === 'live') pollTimer = window.setTimeout(() => loadSegments(), 3000);
  }

  async function saveNotes() {
    if (!current || !notesEditor || !actionsEditor) return false;
    if (!dirty) return true;
    const id = current.id;
    const ownEpoch = epoch;
    const version = editVersion;
    const expected = current.notes_revision;
    try {
      const result = await request(`/v1/meetings/${id}`, {
        method: 'PATCH',
        body: {
          notes: notesEditor.value,
          action_items: actionsEditor.value,
          expected_notes_revision: expected,
        },
      });
      if (ownEpoch !== epoch || current?.id !== id) return false;
      current = result.meeting;
      if (editVersion === version) {
        dirty = false;
        conflictLine.textContent = 'Saved.';
        conflictLine.classList.remove('form-error');
      } else {
        dirty = true;
        conflictLine.textContent = 'The saved version changed while you kept editing. Your newer draft is still here.';
      }
      return !dirty;
    } catch (error) {
      if (ownEpoch !== epoch || current?.id !== id) return false;
      dirty = true;
      if (conflictLine) conflictLine.classList.add('form-error');
      if (conflictLine) conflictLine.textContent = error.status === 409
        ? 'Notes changed elsewhere. Your draft is preserved; copy it, then reopen the meeting to reconcile.'
        : (error.message || "Can't save notes");
      return false;
    }
  }

  async function startCapture() {
    if (dirty && !(await saveNotes())) return;
    const id = current.id;
    const ownEpoch = epoch;
    try {
      const result = await request(`/v1/meetings/${id}/start`, { method: 'POST' });
      if (ownEpoch !== epoch || current?.id !== id) return;
      current = { ...result.meeting, notes_revision: dirty ? current.notes_revision : result.meeting.notes_revision };
      renderDetail(true);
      schedulePoll();
      loadList();
      pairing(result);
    } catch (error) { toast(error.message || "Can't start capture"); }
  }

  async function stopCapture() {
    if (!current) return;
    const id = current.id;
    const ownEpoch = epoch;
    try {
      const result = await request(`/v1/meetings/${id}/stop`, { method: 'POST' });
      if (ownEpoch !== epoch || current?.id !== id) return;
      current = { ...result.meeting, notes_revision: dirty ? current.notes_revision : result.meeting.notes_revision };
      window.clearTimeout(pollTimer);
      renderDetail(true);
      loadList();
      toast('Capture stopped and its token revoked.', 'info');
    } catch (error) { toast(error.message || "Can't stop capture"); }
  }

  function generatedConflict(result) {
    const notes = h('textarea', { class: 'meeting-notes-editor', rows: 8, readonly: true, 'aria-label': 'Generated notes candidate' });
    const actions = h('textarea', { class: 'meeting-notes-editor', rows: 5, readonly: true, 'aria-label': 'Generated action items candidate' });
    notes.value = result.notes || '';
    actions.value = result.action_items || '';
    openModal({ title: 'Generated notes kept separate', content: h('div', {},
      h('p', { class: 'muted', text: `Your draft or the transcript changed, so nothing was replaced in the editor. This candidate used transcript revision ${result.source_revision}, ${result.model}, at ${new Date(result.generated_at).toLocaleString()}.` }),
      h('label', { class: 'field' }, h('span', { text: 'Generated notes' }), notes),
      h('label', { class: 'field' }, h('span', { text: 'Generated action items' }), actions),
      h('button', { class: 'btn', type: 'button', text: 'Copy generated notes', onclick: () => copyText(notes.value).catch(() => toast('Copy failed')) }),
    ) });
  }

  async function generateNotes(model) {
    if (generating || (dirty && !(await saveNotes()))) return;
    const id = current.id;
    const ownEpoch = epoch;
    const version = editVersion;
    generating = true;
    const button = detail.querySelector('.meeting-note-actions .btn:not(.primary)');
    if (button) { button.disabled = true; button.textContent = 'Generating…'; }
    try {
      const result = await request(`/v1/meetings/${id}/generate-notes`, {
        method: 'POST',
        body: { expected_notes_revision: current.notes_revision, model: model || undefined },
      });
      if (ownEpoch !== epoch || current?.id !== id) return;
      current = result.meeting;
      const localDraftChanged = editVersion !== version || dirty;
      if (result.status === 'applied' && !localDraftChanged) {
        renderDetail();
        toast(`Notes generated from transcript revision ${result.source_revision}.`, 'info');
      } else {
        conflictLine.textContent = 'Generated notes are in a separate preview. Your current draft was not replaced.';
        generatedConflict(result);
      }
    } catch (error) {
      toast(error.message || 'Notes generation failed');
    } finally {
      generating = false;
      const currentButton = detail.querySelector('.meeting-note-actions .btn:not(.primary)');
      if (currentButton) { currentButton.disabled = false; currentButton.textContent = 'Generate notes'; }
    }
  }

  async function exportMeeting(format) {
    if (!current) return;
    try {
      const result = await request(`/v1/meetings/${current.id}/export`, { query: { format } });
      const extension = format === 'json' ? 'json' : format === 'text' ? 'txt' : 'md';
      const value = format === 'json' ? JSON.stringify(result, null, 2) : String(result || '');
      const type = format === 'json' ? 'application/json' : format === 'text' ? 'text/plain' : 'text/markdown';
      download(`meeting-${current.id}.${extension}`, type, value);
    } catch (error) { toast(error.message || 'Export failed'); }
  }

  async function deleteMeeting() {
    if (!current) return;
    const confirmed = await confirmDialog({ title: 'Delete meeting?', message: 'This permanently deletes its transcript, captions, notes, action items, and capture authorization.', confirmLabel: 'Delete meeting' });
    if (!confirmed || !current) return;
    try {
      await request(`/v1/meetings/${current.id}`, { method: 'DELETE' });
      epoch++;
      window.clearTimeout(pollTimer);
      current = null;
      dirty = false;
      detail.replaceChildren(h('div', { class: 'meetings-empty' }, h('h2', { text: 'Meeting deleted' }), h('p', { class: 'muted', text: 'Select or create another meeting.' })));
      loadList();
    } catch (error) { toast(error.message || 'Delete failed'); }
  }

  detail.append(h('div', { class: 'meetings-empty' },
    h('h2', { text: 'Turn meeting captions into useful notes' }),
    h('ol', {}, h('li', { text: 'Create a meeting here.' }), h('li', { text: 'Choose Start / pair to connect the Harness browser companion.' }), h('li', { text: 'Turn on captions in your Google Meet tab, then choose Start in the companion and select the captions area.' })),
    h('p', { class: 'muted', text: 'Harness reads the captions you select. It does not record audio or receive your Google password.' }),
  ));
  loadList();
  return modal;
}
