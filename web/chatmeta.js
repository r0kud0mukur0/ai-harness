// Per-chat folder, tags and share dialogs, plus the sidebar folder bar.

import { request, getToken } from './api.js';
import { h, toast, openModal, confirmDialog, copyText, formatDate } from './ui.js';

let dialogSeq = 0;

function errorText(error) {
  return error?.message || "Can't reach the server";
}

function loadingRow(text = 'Loading…') {
  return h('p', { class: 'muted small', text });
}

function folderTree(folders, parentId, selectedId, name) {
  const container = h('div', { class: 'folder-tree' });
  for (const folder of folders) {
    if ((folder.parent_id ?? null) !== parentId) continue;
    const radio = h('input', { type: 'radio', name, value: folder.id });
    radio.checked = folder.id === selectedId;
    container.append(h('label', { class: 'radio-row' }, radio, h('span', { text: folder.name || '' })));
    const children = folderTree(folders, folder.id, selectedId, name);
    if (children.children.length) container.append(h('div', { class: 'folder-children' }, children));
  }
  return container;
}

export function moveToFolderDialog(conversation) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      modal.close();
      resolve(value);
    };
    const list = h('div', { class: 'dialog-list' });
    const body = h('div', {},
      list,
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => finish(null) }),
        h('button', { class: 'btn primary', type: 'button', text: 'Save', onclick: () => save() }),
      ),
    );
    const modal = openModal({ title: 'Move to folder', content: body, onClose: () => finish(null) });
    const name = `folder-choice-${++dialogSeq}`;
    const selectedId = conversation.folder_id || null;
    list.append(loadingRow());

    const noneRadio = h('input', { type: 'radio', name, value: '' });
    noneRadio.checked = !selectedId;

    request('/v1/folders')
      .then((result) => {
        const folders = Array.isArray(result?.data) ? result.data : [];
        const ids = new Set(folders.map((folder) => folder.id));
        const top = folders.filter((folder) => !folder.parent_id || !ids.has(folder.parent_id));
        const tree = h('div', { class: 'folder-tree' });
        for (const folder of top) {
          const radio = h('input', { type: 'radio', name, value: folder.id });
          radio.checked = folder.id === selectedId;
          tree.append(h('label', { class: 'radio-row' }, radio, h('span', { text: folder.name || '' })));
          const children = folderTree(folders, folder.id, selectedId, name);
          if (children.children.length) tree.append(h('div', { class: 'folder-children' }, children));
        }
        list.replaceChildren(
          h('label', { class: 'radio-row' }, noneRadio, h('span', { text: 'No folder' })),
          tree,
        );
      })
      .catch((error) => {
        list.replaceChildren(
          h('label', { class: 'radio-row' }, noneRadio, h('span', { text: 'No folder' })),
          h('p', { class: 'muted small', text: errorText(error) }),
        );
      });

    async function save() {
      const checked = list.querySelector(`input[name="${name}"]:checked`);
      const folderId = checked && checked.value ? checked.value : null;
      try {
        const response = await request(`/v1/conversations/${conversation.id}`, {
          method: 'PATCH',
          body: { folder_id: folderId },
        });
        finish(response?.conversation || null);
      } catch (error) {
        toast(errorText(error));
      }
    }
  });
}

export function tagsDialog(conversation) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      modal.close();
      resolve(value);
    };
    const input = h('input', {
      class: 'input',
      type: 'text',
      value: Array.isArray(conversation.tags) ? conversation.tags.join(', ') : '',
      placeholder: 'work, research',
      autocomplete: 'off',
    });
    const suggestions = h('div', { class: 'tag-suggestions' });
    const error = h('p', { class: 'form-error' });
    const body = h('div', {},
      h('label', { class: 'field' }, h('span', { text: 'Tags' }), input),
      h('p', { class: 'muted small', text: 'Comma separated. Tags are lower-cased.' }),
      suggestions,
      error,
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => finish(null) }),
        h('button', { class: 'btn primary', type: 'button', text: 'Save', onclick: () => save() }),
      ),
    );
    const modal = openModal({ title: 'Tags', content: body, onClose: () => finish(null) });

    const currentTags = () => String(input.value || '')
      .split(',')
      .map((tag) => tag.trim().toLowerCase())
      .filter(Boolean);

    const chipEls = [];
    function refreshChips() {
      const tags = new Set(currentTags());
      for (const chip of chipEls) chip.classList.toggle('active', tags.has(chip.dataset.tag));
    }

    input.addEventListener('input', refreshChips);

    request('/v1/tags')
      .then((result) => {
        const tags = Array.isArray(result?.data) ? result.data : [];
        for (const tag of tags) {
          const chip = h('button', {
            class: 'chip small',
            type: 'button',
            title: `${tag.count ?? 0} chats`,
            text: `#${tag.tag}`,
          });
          chip.dataset.tag = tag.tag;
          chip.addEventListener('click', () => {
            const tagsNow = currentTags();
            if (!tagsNow.includes(tag.tag)) tagsNow.push(tag.tag);
            input.value = tagsNow.join(', ');
            refreshChips();
          });
          chipEls.push(chip);
          suggestions.append(chip);
        }
        refreshChips();
      })
      .catch(() => {});

    async function save() {
      const tags = currentTags();
      try {
        const response = await request(`/v1/conversations/${conversation.id}/tags`, {
          method: 'PUT',
          body: { tags },
        });
        finish(Array.isArray(response?.tags) ? response.tags : tags);
      } catch (err) {
        error.textContent = errorText(err);
      }
    }
  });
}

export function shareDialog(conversation) {
  const body = h('div', { class: 'share-dialog' });
  const modal = openModal({ title: 'Share chat', content: body });
  load();

  async function load() {
    body.replaceChildren(loadingRow());
    let share = null;
    try {
      const result = await request(`/v1/conversations/${conversation.id}/share`);
      share = result?.share || null;
    } catch (error) {
      if (error?.status !== 404) {
        body.replaceChildren(h('p', { class: 'muted small', text: errorText(error) }));
        return;
      }
    }
    render(share);
  }

  function render(share) {
    if (!share) {
      body.replaceChildren(
        h('p', { class: 'muted', text: 'Anyone who can reach this Harness site and has the link can read a snapshot of this chat. Later messages are not included unless you update the link.' }),
        h('div', { class: 'modal-actions' },
          h('button', { class: 'btn primary', type: 'button', text: 'Create link', onclick: () => create() }),
        ),
      );
      return;
    }
    const urlInput = h('input', {
      class: 'input share-url',
      type: 'text',
      readonly: true,
      value: share.url || '',
    });
    body.replaceChildren(
      h('p', { class: 'muted small', text: `Snapshot from ${formatDate(share.updated_at)}` }),
      h('div', { class: 'share-link' },
        urlInput,
        h('button', {
          class: 'btn',
          type: 'button',
          text: 'Copy',
          onclick: () => copyText(share.url).then(() => toast('Link copied', 'info')).catch(() => toast('Copy failed')),
        }),
      ),
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Update snapshot', onclick: () => update() }),
        h('button', { class: 'btn danger', type: 'button', text: 'Stop sharing', onclick: () => stop() }),
      ),
    );
  }

  async function create() {
    try {
      const result = await request(`/v1/conversations/${conversation.id}/share`, { method: 'POST' });
      if (result?.share) render(result.share);
      else load();
      toast('Share link created', 'info');
    } catch (error) {
      toast(errorText(error));
    }
  }

  async function update() {
    try {
      const result = await request(`/v1/conversations/${conversation.id}/share`, { method: 'POST' });
      if (result?.share) render(result.share);
      else load();
      toast('Snapshot updated', 'info');
    } catch (error) {
      toast(errorText(error));
    }
  }

  async function stop() {
    const ok = await confirmDialog({
      title: 'Stop sharing?',
      message: 'The link will stop working for everyone.',
      confirmLabel: 'Stop sharing',
    });
    if (!ok) return;
    try {
      await request(`/v1/conversations/${conversation.id}/share`, { method: 'DELETE' });
      load();
    } catch (error) {
      toast(errorText(error));
    }
  }

  return modal;
}

export class FolderBar {
  constructor({ container, onChange }) {
    this.container = container;
    this.onChange = onChange;
    this.folders = [];
    this.tags = [];
    this.folderById = new Map();
    this.selectedFolder = null;
    this.selectedTag = null;
    this.menu = null;

    document.addEventListener('click', (event) => {
      if (!this.menu) return;
      if (this.menu.contains(event.target) || this.menu.anchor?.contains(event.target)) return;
      this.closeMenu();
    });
    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') this.closeMenu();
    });
  }

  get filter() {
    return {
      folder_id: this.selectedFolder || undefined,
      tag: this.selectedTag || undefined,
    };
  }

  async load() {
    const account = getToken();
    const [foldersResult, tagsResult] = await Promise.allSettled([
      request('/v1/folders'),
      request('/v1/tags'),
    ]);
    if (account !== getToken()) return;
    this.folders = foldersResult.status === 'fulfilled' && Array.isArray(foldersResult.value?.data)
      ? foldersResult.value.data
      : [];
    this.tags = tagsResult.status === 'fulfilled' && Array.isArray(tagsResult.value?.data)
      ? tagsResult.value.data
      : [];
    this.folderById = new Map(this.folders.map((folder) => [folder.id, folder]));
    if (this.selectedFolder && !this.folderById.has(this.selectedFolder)) this.selectedFolder = null;
    if (this.selectedTag && !this.tags.some((tag) => tag.tag === this.selectedTag)) this.selectedTag = null;
    this.render();
  }

  folderPath() {
    const path = [];
    const seen = new Set();
    let current = this.selectedFolder ? this.folderById.get(this.selectedFolder) : null;
    while (current && !seen.has(current.id)) {
      seen.add(current.id);
      path.unshift(current);
      current = current.parent_id ? this.folderById.get(current.parent_id) : null;
    }
    return path;
  }

  renderBranch(row, parentId, depth) {
    const children = this.folders.filter((folder) => folder.parent_id === parentId);
    if (!children.length) return;
    row.append(h('span', { class: 'folder-sep', text: '›', 'aria-hidden': 'true' }));
    const path = this.folderPath();
    for (const child of children) {
      const active = child.id === this.selectedFolder;
      row.append(this.folderChip(child, active));
      if (path[depth + 1] && path[depth + 1].id === child.id) {
        this.renderBranch(row, child.id, depth + 1);
      }
    }
  }

  folderChip(folder, active) {
    const chip = h('button', {
      class: `chip ${active ? 'active' : ''}`,
      type: 'button',
      title: folder.name || '',
      text: folder.name || '',
    });
    chip.addEventListener('click', () => this.setFolder(folder.id));
    if (!active) return chip;
    const more = h('button', {
      class: 'chip-more',
      type: 'button',
      'aria-label': 'Folder options',
      title: 'Folder options',
      text: '⋯',
    });
    more.addEventListener('click', (event) => {
      event.stopPropagation();
      this.openFolderMenu(more, folder);
    });
    return h('span', { class: 'chip-wrap' }, chip, more);
  }

  render() {
    const row = h('div', { class: 'folder-chips' });
    const all = h('button', {
      class: `chip ${this.selectedFolder ? '' : 'active'}`,
      type: 'button',
      text: 'All',
    });
    all.addEventListener('click', () => this.setFolder(null));
    row.append(all);

    const ids = new Set(this.folders.map((folder) => folder.id));
    const top = this.folders.filter((folder) => !folder.parent_id || !ids.has(folder.parent_id));
    const path = this.folderPath();
    for (const folder of top) {
      const active = folder.id === this.selectedFolder;
      row.append(this.folderChip(folder, active));
      if (path[0] && path[0].id === folder.id) this.renderBranch(row, folder.id, 0);
    }

    const add = h('button', {
      class: 'chip folder-add',
      type: 'button',
      title: 'New folder',
      'aria-label': 'New folder',
      text: '+',
    });
    add.addEventListener('click', () => this.addFolder());
    row.append(add);

    let tagRow = null;
    if (this.tags.length) {
      tagRow = h('div', { class: 'tag-chips' });
      for (const tag of this.tags) {
        const active = this.selectedTag === tag.tag;
        const chip = h('button', {
          class: `chip small ${active ? 'active' : ''}`,
          type: 'button',
          title: `${tag.count ?? 0} chats`,
          text: `#${tag.tag}`,
        });
        chip.addEventListener('click', () => this.setTag(tag.tag));
        tagRow.append(chip);
      }
    }

    this.container.replaceChildren(row, ...(tagRow ? [tagRow] : []));
  }

  setFolder(id) {
    this.selectedFolder = id || null;
    this.render();
    this.emit();
  }

  setTag(tag) {
    this.selectedTag = this.selectedTag === tag ? null : tag;
    this.render();
    this.emit();
  }

  emit() {
    this.onChange?.(this.filter);
  }

  addFolder() {
    const input = h('input', { class: 'input', type: 'text', placeholder: 'Folder name', autocomplete: 'off' });
    const error = h('p', { class: 'form-error' });
    const body = h('div', {},
      h('label', { class: 'field' }, h('span', { text: 'Folder name' }), input),
      error,
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => modal.close() }),
        h('button', { class: 'btn primary', type: 'button', text: 'Create', onclick: () => save() }),
      ),
    );
    const modal = openModal({ title: 'New folder', content: body });
    input.focus();
    input.addEventListener('keydown', (event) => {
      if (event.key === 'Enter') {
        event.preventDefault();
        save();
      }
    });
    const save = async () => {
      const name = input.value.trim();
      if (!name) {
        error.textContent = 'Enter a name.';
        return;
      }
      try {
        await request('/v1/folders', {
          method: 'POST',
          body: { name, parent_id: this.selectedFolder || null },
        });
        modal.close();
        await this.load();
      } catch (err) {
        error.textContent = errorText(err);
      }
    }
  }

  renameFolder(folder) {
    const input = h('input', { class: 'input', type: 'text', value: folder.name || '', autocomplete: 'off' });
    const error = h('p', { class: 'form-error' });
    const body = h('div', {},
      h('label', { class: 'field' }, h('span', { text: 'Folder name' }), input),
      error,
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => modal.close() }),
        h('button', { class: 'btn primary', type: 'button', text: 'Rename', onclick: () => save() }),
      ),
    );
    const modal = openModal({ title: 'Rename folder', content: body });
    input.focus();
    input.addEventListener('keydown', (event) => {
      if (event.key === 'Enter') {
        event.preventDefault();
        save();
      }
    });
    const save = async () => {
      const name = input.value.trim();
      if (!name) {
        error.textContent = 'Enter a name.';
        return;
      }
      try {
        await request(`/v1/folders/${folder.id}`, { method: 'PATCH', body: { name } });
        modal.close();
        await this.load();
      } catch (err) {
        error.textContent = errorText(err);
      }
    }
  }

  async deleteFolder(folder) {
    const ok = await confirmDialog({
      title: 'Delete folder?',
      message: `“${folder.name || 'This folder'}” will be deleted. Chats in it move to “No folder”.`,
      confirmLabel: 'Delete',
    });
    if (!ok) return;
    try {
      await request(`/v1/folders/${folder.id}`, { method: 'DELETE' });
      if (this.selectedFolder === folder.id) this.selectedFolder = null;
      await this.load();
    } catch (error) {
      toast(errorText(error));
    }
  }

  openFolderMenu(anchor, folder) {
    this.closeMenu();
    const menu = h('div', { class: 'folder-menu', role: 'menu' });
    const rename = h('button', { type: 'button', role: 'menuitem', text: 'Rename' });
    rename.addEventListener('click', () => {
      this.closeMenu();
      this.renameFolder(folder);
    });
    const remove = h('button', { type: 'button', role: 'menuitem', class: 'danger', text: 'Delete' });
    remove.addEventListener('click', () => {
      this.closeMenu();
      this.deleteFolder(folder);
    });
    menu.append(rename, remove);
    menu.anchor = anchor;
    anchor.parentElement.append(menu);
    this.menu = menu;
  }

  closeMenu() {
    if (!this.menu) return;
    this.menu.remove();
    this.menu = null;
  }
}
