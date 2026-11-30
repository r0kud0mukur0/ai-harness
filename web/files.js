// Composer attachments: upload files (button, drag and drop, paste) and attach
// knowledge bases to the next message. Documents are processed on the server;
// a message can be sent while they are still processing (the reply waits).

import { request, uploadFile, getToken } from './api.js';
import { h, toast } from './ui.js';
import { openMcp } from './mcp.js';

const ACCEPT = '.pdf,.docx,.md,.markdown,.txt,.html,.htm,.csv,.tsv,.json,.yaml,.yml,.toml,.xml,.log,.rs,.py,.js,.ts,.tsx,.swift,.kt,.java,.c,.h,.cpp,.go,.rb,.php,.sh,.sql,.css,text/*,image/*';

let seq = 0;

export class AttachmentTray {
  constructor(chat) {
    this.chat = chat;
    this.items = [];
    this.pollTimer = 0;

    this.trayEl = h('div', { class: 'attach-tray', hidden: true });
    this.inputEl = h('input', { type: 'file', multiple: true, accept: ACCEPT, hidden: true, 'aria-hidden': 'true' });
    this.buttonEl = h('button', {
      class: 'icon-btn attach-btn', type: 'button', 'aria-label': 'Attach files or knowledge', title: 'Attach files or knowledge',
      'aria-haspopup': 'menu', 'aria-expanded': 'false', text: '+',
    });
    this.menuEl = h('div', { class: 'attach-menu', role: 'menu', hidden: true });

    const composer = chat.formEl;
    composer.insertBefore(this.trayEl, chat.inputEl);
    const row = composer.querySelector('.composer-row');
    const left = h('div', { class: 'composer-left' }, this.buttonEl, this.menuEl, this.inputEl);
    row.insertBefore(left, row.firstChild);
    left.append(chat.modelEl);

    this.buttonEl.addEventListener('click', (event) => {
      event.stopPropagation();
      if (this.menuEl.hidden) this.openMenu();
      else this.closeMenu();
    });
    document.addEventListener('click', (event) => {
      if (!this.menuEl.hidden && !this.menuEl.contains(event.target)) this.closeMenu();
    });
    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && !this.menuEl.hidden) this.closeMenu();
    });
    this.inputEl.addEventListener('change', () => {
      this.addFiles([...this.inputEl.files]);
      this.inputEl.value = '';
    });
    chat.inputEl.addEventListener('paste', (event) => {
      const files = [...(event.clipboardData?.files || [])];
      if (files.length) {
        event.preventDefault();
        this.addFiles(files);
      }
    });
    this.bindDrop(document.querySelector('.main') || composer);
  }

  bindDrop(zone) {
    let depth = 0;
    const hasFiles = (event) => [...(event.dataTransfer?.types || [])].includes('Files');
    zone.addEventListener('dragenter', (event) => {
      if (!hasFiles(event)) return;
      event.preventDefault();
      depth++;
      zone.classList.add('drop-active');
    });
    zone.addEventListener('dragover', (event) => {
      if (!hasFiles(event)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = 'copy';
    });
    zone.addEventListener('dragleave', () => {
      depth = Math.max(0, depth - 1);
      if (!depth) zone.classList.remove('drop-active');
    });
    zone.addEventListener('drop', (event) => {
      if (!hasFiles(event)) return;
      event.preventDefault();
      depth = 0;
      zone.classList.remove('drop-active');
      this.addFiles([...event.dataTransfer.files]);
    });
  }

  async openMenu() {
    this.menuEl.replaceChildren(
      h('button', { class: 'attach-item', type: 'button', role: 'menuitem', text: 'Upload files…', onClick: () => { this.closeMenu(); this.inputEl.click(); } }),
      h('button', { class: 'attach-item', type: 'button', role: 'menuitem', text: 'Stored files & connector uploads…', onClick: () => { this.closeMenu(); openMcp({ initial: 'Files', onAttach: file => this.addStoredFile(file) }); } }),
      h('div', { class: 'attach-head', text: 'Knowledge' }),
      h('div', { class: 'attach-note', text: 'Loading…' }),
    );
    this.menuEl.hidden = false;
    this.buttonEl.setAttribute('aria-expanded', 'true');
    try {
      const list = await request('/v1/knowledge');
      const bases = Array.isArray(list?.data) ? list.data : [];
      this.menuEl.lastElementChild.remove();
      if (!bases.length) {
        this.menuEl.append(h('div', { class: 'attach-note', text: 'No knowledge bases yet (Settings → Knowledge).' }));
      }
      for (const kb of bases) {
        const attached = this.items.some((item) => item.kind === 'knowledge' && item.id === kb.id);
        this.menuEl.append(h('button', {
          class: 'attach-item', type: 'button', role: 'menuitem', disabled: attached,
          title: kb.description || kb.name,
          onClick: () => { this.addKnowledge(kb); this.closeMenu(); },
        }, h('span', { text: kb.name }), h('span', { class: 'attach-meta', text: `${kb.file_count} file${kb.file_count === 1 ? '' : 's'}${kb.shared_with_me ? ' · shared' : ''}` })));
      }
    } catch (error) {
      this.menuEl.lastElementChild.textContent = error.message || "Can't reach the server";
    }
  }

  closeMenu() {
    this.menuEl.hidden = true;
    this.buttonEl.setAttribute('aria-expanded', 'false');
  }

  addKnowledge(kb) {
    if (this.items.some((item) => item.kind === 'knowledge' && item.id === kb.id)) return;
    this.items.push({ key: `k${++seq}`, kind: 'knowledge', id: kb.id, name: kb.name, status: 'ready' });
    this.render();
  }

  addFiles(files) {
    for (const file of files) this.upload(file);
  }

  addStoredFile(file) {
    if (this.items.some(item => item.kind === 'file' && item.id === file.id)) return;
    this.items.push({ key: `f${++seq}`, kind: 'file', id: file.id, name: file.name, status: file.status, fileKind: file.kind, stored: true });
    this.render();
  }

  async upload(file) {
    const item = { key: `f${++seq}`, kind: 'file', id: null, name: file.name || 'upload', status: 'uploading', fileKind: (file.type || '').startsWith('image/') ? 'image' : 'document' };
    this.items.push(item);
    this.render();
    try {
      const created = await uploadFile(file);
      item.id = created.id;
      item.status = created.status;
      item.fileKind = created.kind;
      item.error = created.error;
      if (!this.items.includes(item)) request(`/v1/files/${created.id}`, { method: 'DELETE' }).catch(() => {});
    } catch (error) {
      item.status = 'failed';
      item.error = error.message;
      toast(`${item.name}: ${error.message || 'upload failed'}`);
    }
    this.render();
    this.schedulePoll();
  }

  schedulePoll() {
    if (this.pollTimer || !this.items.some((item) => item.status === 'processing')) return;
    this.pollTimer = window.setTimeout(async () => {
      this.pollTimer = 0;
      for (const item of this.items.filter((i) => i.status === 'processing' && i.id)) {
        try {
          const f = await request(`/v1/files/${item.id}`);
          item.status = f.status;
          item.error = f.error;
        } catch { /* keep polling */ }
      }
      this.render();
      this.schedulePoll();
    }, 1500);
  }

  remove(key) {
    const item = this.items.find((i) => i.key === key);
    this.items = this.items.filter((i) => i.key !== key);
    // A file uploaded just for this message and never sent is deleted again.
    if (item && item.kind === 'file' && item.id && !item.stored) request(`/v1/files/${item.id}`, { method: 'DELETE' }).catch(() => {});
    this.render();
  }

  /** True when every upload has a server id (processing is fine). */
  canSend() {
    return !this.items.some((item) => item.status === 'uploading');
  }

  /** Attachments for the message body, then clear the tray. */
  take() {
    const out = this.items
      .filter((item) => item.id && item.status !== 'failed')
      .map((item) => ({ type: item.kind, id: item.id, name: item.name }));
    this.items = [];
    this.render();
    return out;
  }

  clear() {
    this.items = [];
    this.render();
  }

  render() {
    this.trayEl.replaceChildren();
    this.trayEl.hidden = this.items.length === 0;
    for (const item of this.items) {
      const label = item.status === 'uploading' ? 'Uploading…'
        : item.status === 'processing' ? 'Reading…'
          : item.status === 'failed' ? (item.error || 'Failed')
            : item.kind === 'knowledge' ? 'Knowledge' : item.fileKind === 'image' ? 'Image' : 'Ready';
      this.trayEl.append(h('div', { class: `attach-chip ${item.kind} ${item.status}`, title: item.error || item.name },
        h('span', { class: 'attach-icon', 'aria-hidden': 'true', text: item.kind === 'knowledge' ? '▤' : item.fileKind === 'image' ? '▣' : '▢' }),
        h('span', { class: 'attach-name', text: item.name }),
        h('span', { class: 'attach-state', text: label }),
        h('button', { class: 'attach-remove', type: 'button', 'aria-label': `Remove ${item.name}`, text: '×', onClick: () => this.remove(item.key) }),
      ));
    }
  }
}

/** Chips for the attachments of a sent message. Images get a thumbnail. */
export function attachmentChips(list) {
  if (!Array.isArray(list) || !list.length) return null;
  const wrap = h('div', { class: 'msg-attachments' });
  for (const att of list) {
    const chip = h('span', { class: `attach-chip sent ${att.type}`, title: att.name || '' },
      h('span', { class: 'attach-icon', 'aria-hidden': 'true', text: att.type === 'knowledge' ? '▤' : '▢' }),
      h('span', { class: 'attach-name', text: att.name || (att.type === 'knowledge' ? 'Knowledge base' : 'File') }),
    );
    wrap.append(chip);
    if (att.type === 'file' && att.id && /\.(png|jpe?g|gif|webp)$/i.test(att.name || '')) thumbnail(att.id, chip);
  }
  return wrap;
}

const thumbs = new Map();

async function thumbnail(id, chip) {
  try {
    let url = thumbs.get(id);
    if (!url) {
      const response = await fetch(`/v1/files/${id}/content`, { headers: { Authorization: `Bearer ${getToken()}` } });
      if (!response.ok) return;
      const blob = await response.blob();
      // CSP allows data: images, not blob: URLs.
      url = await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result);
        reader.onerror = reject;
        reader.readAsDataURL(blob);
      });
      thumbs.set(id, url);
    }
    chip.querySelector('.attach-icon')?.replaceWith(h('img', { class: 'attach-thumb', src: url, alt: '' }));
  } catch { /* keep the icon */ }
}
