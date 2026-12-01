import { request } from './api.js';
import { installArtifact, setArtifactApp } from './artifact-pwa.js';
import { h, toast, openModal, confirmDialog, formatDate } from './ui.js';
import { clone, downloadText, safeFilename, importText } from './artifact-utils.js';
import { SheetEditor, defaultSheetDocument, validateSheetDocument, csvFromSheet, importCSV } from './sheet.js';
import { WhiteboardEditor, defaultWhiteboardDocument, validateWhiteboardDocument } from './whiteboard.js';
import { DashboardEditor, defaultDashboardDocument, validateDashboardDocument } from './dashboard.js';

const KINDS = ['whiteboard', 'sheet', 'dashboard'];
const kindLabel = (kind) => ({ whiteboard: 'Whiteboard', sheet: 'Sheet', dashboard: 'Dashboard' })[kind] || kind;
const defaults = { whiteboard: defaultWhiteboardDocument, sheet: defaultSheetDocument, dashboard: defaultDashboardDocument };
const validators = { whiteboard: validateWhiteboardDocument, sheet: validateSheetDocument, dashboard: validateDashboardDocument };

export class Artifacts {
  constructor(callbacks = {}) {
    this.callbacks = callbacks;
    this.root = document.getElementById('artifact-app');
    this.artifact = null;
    this.document = null;
    this.editor = null;
    this.baseRevision = 0;
    this.dirty = false;
    this.saving = false;
    this.conflict = false;
    this.conflictAcknowledged = false;
    this.error = '';
    this.pollTimer = 0;
    this.token = 0;
    window.addEventListener('beforeunload', (event) => { if (this.dirty) { event.preventDefault(); event.returnValue = ''; } });
    this.root.addEventListener('keydown', (event) => {
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 's' && this.artifact) {
        event.preventDefault();
        this.save();
      }
    });
  }

  open() {
    if (!this.root.hidden) return;
    this.root.hidden = false;
    return this.showLibrary(true);
  }

  stop(force = false) {
    if (!force && this.dirty && !window.confirm('Leave this artifact with unsaved changes? Your local draft will be discarded.')) return false;
    this.token++;
    clearInterval(this.pollTimer);
    this.pollTimer = 0;
    this.root.hidden = true;
    if (force) {
      this.artifact = null;
      this.document = null;
      this.editor = null;
      this.dirty = false;
      this.root.replaceChildren();
    }
    return true;
  }

  canReplace() {
    return !this.dirty || window.confirm('Replace the local unsaved draft? Export it first if you need a copy.');
  }

  setTitle(title) {
    this.callbacks.onTitle?.(title || 'Artifacts');
  }

  async showLibrary(force = false) {
    if (!force && !this.canReplace()) return;
    const token = ++this.token;
    clearInterval(this.pollTimer);
    this.artifact = null;
    this.document = null;
    this.editor = null;
    this.dirty = false;
    this.conflict = false;
    this.setTitle('Artifacts');
    this.root.replaceChildren(h('div', { class: 'artifact-loading', role: 'status', text: 'Loading artifacts…' }));
    try {
      const response = await request('/v1/artifacts');
      if (token !== this.token) return;
      this.renderLibrary(Array.isArray(response?.data) ? response.data : []);
    } catch (error) {
      if (token !== this.token) return;
      this.root.replaceChildren(
        h('div', { class: 'form-error', role: 'alert', text: error.message || 'Could not load artifacts.' }),
        h('button', { class: 'btn', type: 'button', text: 'Try again', onclick: () => this.showLibrary(true) }),
      );
    }
  }

  renderLibrary(items) {
    const kind = h('select', { class: 'input', 'aria-label': 'Artifact kind' }, ...KINDS.map((value) => h('option', { value, text: kindLabel(value) })));
    const title = h('input', { class: 'input', type: 'text', maxlength: 160, required: true, value: 'Untitled whiteboard', 'aria-label': 'New artifact title' });
    kind.addEventListener('change', () => { title.value = `Untitled ${kindLabel(kind.value).toLowerCase()}`; });
    const create = h('button', { class: 'btn primary', type: 'submit', text: 'Create' });
    const form = h('form', { class: 'artifact-create' }, kind, title, create);
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      create.disabled = true;
      try {
        const response = await request('/v1/artifacts', { method: 'POST', body: { kind: kind.value, title: title.value.trim(), document: defaults[kind.value]() } });
        await this.openArtifact(response.artifact.id, { force: true });
      } catch (error) {
        toast(error.message || 'Could not create artifact.');
        create.disabled = false;
      }
    });
    const grid = h('div', { class: 'artifact-library-grid' });
    for (const artifact of items) {
      const open = h('button', { class: 'artifact-card-open', type: 'button' },
        h('span', { class: `artifact-kind-badge kind-${artifact.kind}`, text: kindLabel(artifact.kind) }),
        h('strong', { text: artifact.title }),
        h('span', { class: 'muted small', text: `${artifact.access === 'owner' ? 'Owned by you' : artifact.access === 'edit' ? 'Can edit' : 'Read only'} · revision ${artifact.revision}` }),
        h('span', { class: 'muted small', text: `Updated ${formatDate(artifact.updated_at)}` }),
      );
      open.addEventListener('click', () => this.openArtifact(artifact.id));
      const actions = h('div', { class: 'artifact-card-actions' });
      if (artifact.access === 'owner') {
        actions.append(
          h('button', { class: 'link-btn', type: 'button', text: 'Rename', onclick: () => this.renameFromLibrary(artifact) }),
          h('button', { class: 'link-btn danger', type: 'button', text: 'Delete', onclick: () => this.deleteArtifact(artifact) }),
        );
      }
      grid.append(h('article', { class: 'artifact-card' }, open, actions));
    }
    if (!items.length) grid.append(h('div', { class: 'artifact-empty' }, h('h3', { text: 'No artifacts yet' }), h('p', { text: 'Create a private whiteboard, sheet or dashboard. Share it only when you are ready.' })));
    this.root.replaceChildren(h('div', { class: 'artifact-library' },
      h('div', { class: 'artifact-library-heading' }, h('div', {}, h('h2', { text: 'Artifacts' }), h('p', { class: 'muted', text: 'Collaborative whiteboards, sheets and dashboards.' })), form),
      grid,
    ));
  }

  async renameFromLibrary(artifact) {
    const title = window.prompt('Artifact title', artifact.title)?.trim();
    if (!title || title === artifact.title) return;
    try {
      await request(`/v1/artifacts/${artifact.id}`, { method: 'PATCH', body: { title } });
      this.showLibrary(true);
    } catch (error) {
      toast(error.message || 'Could not rename artifact.');
    }
  }

  async deleteArtifact(artifact) {
    const ok = await confirmDialog({ title: `Delete ${kindLabel(artifact.kind).toLowerCase()}?`, message: `“${artifact.title}” and all of its revisions will be permanently deleted for everyone.` });
    if (!ok) return;
    try {
      await request(`/v1/artifacts/${artifact.id}`, { method: 'DELETE' });
      toast('Artifact deleted', 'info');
      this.showLibrary(true);
    } catch (error) {
      toast(error.message || 'Could not delete artifact.');
    }
  }

  async openArtifact(id, { force = false } = {}) {
    if (!force && this.artifact?.id !== id && !this.canReplace()) return;
    const token = ++this.token;
    clearInterval(this.pollTimer);
    this.root.replaceChildren(h('div', { class: 'artifact-loading', role: 'status', text: 'Loading artifact…' }));
    try {
      const response = await request(`/v1/artifacts/${id}`);
      if (token !== this.token) return;
      this.setupEditor(response.artifact);
    } catch (error) {
      if (token !== this.token) return;
      toast(error.message || 'Could not open artifact.');
      this.showLibrary(true);
    }
  }

  setupEditor(artifact) {
    this.artifact = artifact;
    this.document = clone(artifact.document || defaults[artifact.kind]());
    this.baseRevision = artifact.revision;
    this.dirty = false;
    this.saving = false;
    this.conflict = false;
    this.conflictAcknowledged = false;
    this.error = '';
    this.setTitle(artifact.title);
    setArtifactApp(artifact.id);
    this.renderEditor();
    clearInterval(this.pollTimer);
    this.pollTimer = window.setInterval(() => this.poll(), 5000);
  }

  renderEditor() {
    const artifact = this.artifact;
    const back = h('button', { class: 'btn small-btn', type: 'button', text: `← ${this.callbacks.backLabel?.() || 'Library'}`, onclick: () => (this.callbacks.onBack ? this.callbacks.onBack() : this.showLibrary()) });
    const title = h('input', { class: 'artifact-title-input', value: artifact.title, maxlength: 160, disabled: artifact.access !== 'owner', 'aria-label': 'Artifact title' });
    title.addEventListener('change', async () => {
      const next = title.value.trim();
      if (!next || next === artifact.title) { title.value = artifact.title; return; }
      try {
        const response = await request(`/v1/artifacts/${artifact.id}`, { method: 'PATCH', body: { title: next } });
        this.artifact = response.artifact;
        title.value = response.artifact.title;
        this.setTitle(response.artifact.title);
      } catch (error) {
        title.value = artifact.title;
        toast(error.message || 'Could not rename artifact.');
      }
    });
    this.statusElement = h('span', { class: 'artifact-save-status', role: 'status', 'aria-live': 'polite' });
    this.saveButton = h('button', { class: 'btn primary small-btn', type: 'button', text: 'Save', onclick: () => this.save() });
    const exportFormat = h('select', { class: 'input artifact-export-format', 'aria-label': 'Export format' });
    const formats = artifact.kind === 'whiteboard' ? ['JSON', 'SVG'] : artifact.kind === 'sheet' ? ['JSON', 'CSV'] : ['JSON'];
    exportFormat.append(...formats.map((format) => h('option', { value: format.toLowerCase(), text: format })));
    const actions = h('div', { class: 'artifact-editor-actions' },
      this.statusElement,
      this.saveButton,
      h('button', { class: 'btn artifact-install', type: 'button', text: 'Install this artifact', onclick: () => installArtifact(artifact.id) }),
      exportFormat,
      h('button', { class: 'btn small-btn', type: 'button', text: 'Export', onclick: () => this.export(exportFormat.value) }),
      h('button', { class: 'btn small-btn', type: 'button', text: 'Import JSON', disabled: !artifact.can_edit, onclick: () => this.importJSON() }),
      artifact.kind === 'sheet' ? h('button', { class: 'btn small-btn', type: 'button', text: 'Import CSV', disabled: !artifact.can_edit, onclick: () => this.importCSV() }) : null,
      h('button', { class: 'btn small-btn', type: 'button', text: 'History', onclick: () => this.showHistory() }),
      artifact.access === 'owner' ? h('button', { class: 'btn small-btn', type: 'button', text: 'Share', onclick: () => this.showShare() }) : null,
      artifact.access === 'owner' ? h('button', { class: 'btn danger small-btn', type: 'button', text: 'Delete', onclick: () => this.deleteArtifact(artifact) }) : null,
    );
    this.conflictElement = h('div', { class: 'artifact-conflict', role: 'alert', hidden: true });
    const content = h('div', { class: `artifact-editor-content artifact-${artifact.kind}` });
    this.root.replaceChildren(h('div', { class: 'artifact-editor' },
      h('div', { class: 'artifact-editor-bar' }, back, title, actions),
      this.conflictElement,
      content,
    ));
    const options = { canEdit: artifact.can_edit, onChange: (document) => this.documentChanged(document) };
    if (artifact.kind === 'whiteboard') this.editor = new WhiteboardEditor(content, this.document, options);
    else if (artifact.kind === 'sheet') this.editor = new SheetEditor(content, this.document, options);
    else this.editor = new DashboardEditor(content, this.document, {
      ...options,
      loadArtifact: async (id) => (await request(`/v1/artifacts/${id}`)).artifact,
      readRevision: (id) => request(`/v1/artifacts/${id}/revision`),
      listSources: async () => (await request('/v1/artifacts')).data.filter((item) => item.kind === 'sheet'),
    });
    this.renderStatus();
  }

  documentChanged(document) {
    this.document = clone(document);
    this.dirty = true;
    this.error = '';
    this.renderStatus();
  }

  renderStatus() {
    if (!this.statusElement || !this.saveButton) return;
    this.statusElement.className = `artifact-save-status ${this.error || this.conflict ? 'error' : this.dirty ? 'unsaved' : ''}`;
    this.statusElement.textContent = this.saving ? 'Saving…' : this.conflict ? 'Conflict — local draft kept' : this.error || (this.dirty ? 'Unsaved changes' : `Saved · revision ${this.baseRevision}`);
    this.saveButton.disabled = !this.artifact?.can_edit || !this.dirty || this.saving;
    this.saveButton.textContent = this.saving ? 'Saving…' : 'Save';
    if (!this.conflict || this.conflictAcknowledged) {
      this.conflictElement.hidden = true;
      return;
    }
    this.conflictElement.hidden = false;
    this.conflictElement.replaceChildren(
      h('strong', { text: 'This artifact changed elsewhere.' }),
      h('span', { text: ' Your unsaved draft is still here. Reload the latest version, keep editing without overwriting, or save your draft as a new artifact.' }),
      h('div', { class: 'artifact-conflict-actions' },
        h('button', { class: 'btn small-btn', type: 'button', text: 'Reload latest', onclick: async () => {
          if (!this.canReplace()) return;
          await this.openArtifact(this.artifact.id, { force: true });
        } }),
        h('button', { class: 'btn small-btn', type: 'button', text: 'Keep local draft', onclick: () => {
          this.conflictAcknowledged = true;
          this.conflictElement.hidden = true;
          this.statusElement.textContent = 'Unsaved local draft kept · not overwritten';
        } }),
        h('button', { class: 'btn primary small-btn', type: 'button', text: 'Save as new', onclick: () => this.saveAsNew() }),
      ),
    );
  }

  async save() {
    if (!this.artifact?.can_edit || !this.dirty || this.saving) return;
    const id = this.artifact.id;
    const expected = this.baseRevision;
    const serialized = JSON.stringify(this.document);
    const document = clone(this.document);
    this.saving = true;
    this.error = '';
    this.renderStatus();
    try {
      validators[this.artifact.kind](document);
      const response = await request(`/v1/artifacts/${id}`, { method: 'PATCH', body: { document, revision: expected } });
      if (this.artifact?.id !== id) return;
      this.artifact = response.artifact;
      this.baseRevision = response.artifact.revision;
      this.dirty = JSON.stringify(this.document) !== serialized;
      this.conflict = false;
      this.conflictAcknowledged = false;
    } catch (error) {
      if (error.status === 409) {
        this.conflict = true;
        this.conflictAcknowledged = false;
      } else this.error = error.message || 'Save failed. Your local draft is still here.';
      if (error.status !== 409) toast(this.error);
    } finally {
      this.saving = false;
      this.renderStatus();
    }
  }

  async saveAsNew() {
    if (!this.artifact || !this.document) return;
    try {
      const response = await request('/v1/artifacts', { method: 'POST', body: {
        kind: this.artifact.kind, title: `${this.artifact.title} copy`.slice(0, 160), document: clone(this.document),
      } });
      await this.openArtifact(response.artifact.id, { force: true });
      toast('Local draft saved as a new artifact', 'info');
    } catch (error) {
      toast(error.message || 'Could not save a copy.');
    }
  }

  async poll() {
    if (!this.artifact || this.saving) return;
    const id = this.artifact.id;
    const revision = this.baseRevision;
    try {
      const status = await request(`/v1/artifacts/${id}/revision`);
      if (this.artifact?.id !== id || this.baseRevision !== revision) return;
      if (status.revision !== revision) {
        if (this.dirty) {
          this.conflict = true;
          this.conflictAcknowledged = false;
          this.renderStatus();
        } else {
          await this.openArtifact(id, { force: true });
          return;
        }
      }
      if (this.error === 'Refresh failed; local changes are preserved.') {
        this.error = '';
        this.renderStatus();
      }
      if (this.artifact.kind === 'dashboard') await this.editor?.refresh();
    } catch (error) {
      if (this.artifact?.id !== id) return;
      if (error.status === 404 || error.status === 403) {
        if (this.dirty) {
          this.conflict = true;
          this.conflictAcknowledged = false;
          this.renderStatus();
        } else {
          this.error = 'This artifact was deleted or your access was revoked.';
          clearInterval(this.pollTimer);
          this.renderStatus();
        }
      } else if (error.status !== 401) {
        this.error = 'Refresh failed; local changes are preserved.';
        this.renderStatus();
      }
    }
  }

  export(format) {
    if (!this.artifact) return;
    const filename = safeFilename(this.artifact.title);
    if (format === 'svg') return downloadText(`${filename}.svg`, this.editor.exportSVG(), 'image/svg+xml');
    if (format === 'csv') return downloadText(`${filename}.csv`, csvFromSheet(this.document), 'text/csv;charset=utf-8');
    downloadText(`${filename}.json`, JSON.stringify({ harness_artifact: 1, kind: this.artifact.kind, title: this.artifact.title, document: this.document }, null, 2));
  }

  async importJSON() {
    if (!this.artifact?.can_edit) return;
    try {
      const text = await importText('.json,application/json');
      if (text === null) return;
      const data = JSON.parse(text);
      if (data.harness_artifact !== 1 || data.kind !== this.artifact.kind || !data.document) throw new Error('Choose JSON exported from the same Burrow artifact kind.');
      validators[this.artifact.kind](data.document);
      this.documentChanged(data.document);
      this.editor = null;
      this.renderEditorPreservingDraft();
      toast('JSON imported. Save to create a new revision.', 'info');
    } catch (error) {
      toast(error.message || 'Could not import JSON.');
    }
  }

  async importCSV() {
    if (!this.artifact?.can_edit) return;
    try {
      const text = await importText('.csv,text/csv');
      if (text === null) return;
      this.documentChanged(importCSV(this.document, text));
      this.renderEditorPreservingDraft();
      toast('CSV imported as literal text. Save to create a new revision.', 'info');
    } catch (error) {
      toast(error.message || 'Could not import CSV.');
    }
  }

  renderEditorPreservingDraft() {
    const artifact = this.artifact;
    const document = clone(this.document);
    const dirty = this.dirty;
    this.setupEditor({ ...artifact, document, revision: this.baseRevision });
    this.dirty = dirty;
    this.renderStatus();
  }

  async showHistory() {
    if (!this.artifact) return;
    const artifactId = this.artifact.id;
    const body = h('div', {}, h('p', { class: 'muted', text: 'Loading the latest 50 revisions…' }));
    const modal = openModal({ title: 'Revision history', content: body, wide: true });
    try {
      const response = await request(`/v1/artifacts/${artifactId}/history`);
      body.replaceChildren(h('p', { class: 'muted', text: 'Restoring creates a new revision; existing history is never changed.' }));
      for (const revision of response.data) {
        const restore = h('button', { class: 'btn small-btn', type: 'button', text: 'Restore', disabled: !this.artifact.can_edit || revision.revision === this.baseRevision });
        restore.addEventListener('click', async () => {
          if (this.dirty && !this.canReplace()) return;
          restore.disabled = true;
          try {
            const result = await request(`/v1/artifacts/${artifactId}/history/${revision.revision}/restore`, { method: 'POST', body: { revision: this.baseRevision } });
            modal.close();
            this.setupEditor(result.artifact);
            toast(`Restored revision ${revision.revision} as revision ${result.artifact.revision}`, 'info');
          } catch (error) {
            restore.disabled = false;
            if (error.status === 409) {
              this.conflict = true;
              this.conflictAcknowledged = false;
              this.renderStatus();
              modal.close();
            } else toast(error.message || 'Could not restore revision.');
          }
        });
        body.append(h('details', { class: 'artifact-revision' },
          h('summary', {}, h('span', { text: `Revision ${revision.revision} · ${revision.actor_email} · ${new Date(revision.created_at).toLocaleString()}` }), restore),
          h('pre', { text: JSON.stringify(revision.document, null, 2) }),
        ));
      }
    } catch (error) {
      body.replaceChildren(h('p', { class: 'form-error', role: 'alert', text: error.message || 'Could not load history.' }));
    }
  }

  async showShare() {
    if (!this.artifact || this.artifact.access !== 'owner') return;
    const id = this.artifact.id;
    const email = h('input', { class: 'input', type: 'email', required: true, autocomplete: 'off', placeholder: 'person@example.com' });
    const role = h('select', { class: 'input' }, h('option', { value: 'view', text: 'Can view' }), h('option', { value: 'edit', text: 'Can edit' }));
    const add = h('button', { class: 'btn primary', type: 'submit', text: 'Add member' });
    const error = h('p', { class: 'form-error', role: 'alert' });
    const list = h('div', { class: 'artifact-members' });
    const form = h('form', { class: 'artifact-share-form' },
      h('label', { class: 'field' }, h('span', { text: 'Existing user email' }), email),
      h('label', { class: 'field' }, h('span', { text: 'Permission' }), role), add,
    );
    const body = h('div', {},
      h('p', { class: 'muted', text: 'Only signed-in Burrow accounts can be added. Sharing never includes sessions, tokens or connector credentials. Removal takes effect immediately.' }),
      form, error, list,
    );
    openModal({ title: 'Share artifact', content: body });
    const load = async () => {
      try {
        const response = await request(`/v1/artifacts/${id}/members`);
        list.replaceChildren();
        if (!response.data.length) list.append(h('p', { class: 'muted', text: 'Private — no members yet.' }));
        for (const member of response.data) {
          const permission = h('select', { class: 'input', 'aria-label': `Permission for ${member.email}` },
            h('option', { value: 'view', text: 'Can view', selected: member.role === 'view' }),
            h('option', { value: 'edit', text: 'Can edit', selected: member.role === 'edit' }));
          permission.addEventListener('change', async () => {
            try {
              await request(`/v1/artifacts/${id}/members`, { method: 'POST', body: { email: member.email, role: permission.value } });
              await load();
            } catch (loadError) { error.textContent = loadError.message; }
          });
          list.append(h('div', { class: 'artifact-member-row' },
            h('div', {}, h('strong', { text: member.name }), h('div', { class: 'muted small', text: member.email })),
            permission,
            h('button', { class: 'btn danger small-btn', type: 'button', text: 'Remove', onclick: async () => {
              try {
                await request(`/v1/artifacts/${id}/members/${member.user_id}`, { method: 'DELETE' });
                await load();
              } catch (removeError) { error.textContent = removeError.message; }
            } }),
          ));
        }
      } catch (loadError) {
        error.textContent = loadError.message || 'Could not load members.';
      }
    };
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      add.disabled = true;
      error.textContent = '';
      try {
        await request(`/v1/artifacts/${id}/members`, { method: 'POST', body: { email: email.value.trim(), role: role.value } });
        email.value = '';
        await load();
      } catch (addError) {
        error.textContent = addError.message || 'Could not add member.';
      } finally {
        add.disabled = false;
      }
    });
    await load();
  }
}
