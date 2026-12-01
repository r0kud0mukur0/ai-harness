import { request } from './api.js';
import { h, toast, debounce, openModal, confirmDialog, sortConversations, icon } from './ui.js';
import { moveToFolderDialog, tagsDialog, shareDialog } from './chatmeta.js';

export class Sidebar {
  constructor(callbacks = {}) {
    this.callbacks = callbacks;
    this.listEl = document.getElementById('conversation-list');
    this.searchEl = document.getElementById('search');
    this.emptyEl = document.getElementById('sidebar-empty');
    this.loadingEl = document.getElementById('sidebar-loading');
    this.conversations = [];
    this.nextBefore = null;
    this.query = '';
    this.loading = false;
    this.pendingReset = false;
    this.activeId = null;
    this.menu = null;
    this.filter = {};
    this.projects = [];
    this.expandedProjects = new Set();
    this.projectDisplay = {sort:'title'};
    try { Object.assign(this.projectDisplay, JSON.parse(localStorage.getItem('harness.project-display') || '{}')); } catch {}
    this.display = { group:'sections', sort:'updated', show:'active', density:'comfortable' };
    try { Object.assign(this.display, JSON.parse(localStorage.getItem('harness.chat-display') || '{}')); } catch {}
    window.addEventListener('harness-account-changed',()=>{this.projects=[];this.setSelecting(false);});
    // Bulk selection: Select in the header shows checkboxes and the action bar.
    this.selecting = false;
    this.selected = new Set();
    this.bulkEl = document.getElementById('bulk-bar');
    if (this.bulkEl) {
      this.bulkCount = h('span', { class: 'bulk-count', role: 'status', text: 'Select chats' });
      const action = (label, kind, extra = '') => h('button', { class: `btn${extra}`, type: 'button', text: label, onclick: () => this.bulk(kind) });
      this.bulkButtons = [action('Pin', 'pin'), action('Archive', 'archive'), action('Delete', 'delete', ' danger')];
      this.bulkEl.replaceChildren(h('div', { class: 'bulk-row' }, this.bulkCount, h('button', { class: 'link-btn', type: 'button', text: 'Done', onclick: () => this.setSelecting(false) })),
        h('div', { class: 'bulk-actions' }, ...this.bulkButtons));
    }

    const search = debounce(() => this.load(true), 250);
    this.searchEl.addEventListener('input', search);
    this.listEl.addEventListener('scroll', () => this.onScroll(), { passive: true });
    document.addEventListener('click', (event) => {
      if (!this.menu) return;
      if (this.menu.contains(event.target) || this.menu.anchor?.contains(event.target)) return;
      this.closeMenu();
    });
    document.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') this.closeMenu();
    });
  }

  setFilter(filter = {}) {
    this.filter = filter;
    this.load(true);
  }

  async load(reset = true) {
    if (this.loading) {
      if (reset) this.pendingReset = true;
      return;
    }
    this.loading = true;
    this.query = this.searchEl.value.trim();
    if (reset) {
      this.nextBefore = null;
      this.loadingEl.hidden = false;
      this.emptyEl.hidden = true;
    }
    try {
      const page = await request('/v1/conversations', {
        query: {
          q: this.query || undefined, before: reset ? undefined : this.nextBefore, limit: 50,
          folder_id: this.filter.folder_id, tag: this.filter.tag, archived: this.display.show === "archived",
          active: this.display.show === 'running' || undefined, project_id: this.display.project || undefined,
        },
      });
      if (reset) {
        try { const projects = await request('/v1/projects', {query:{limit:200}}); this.projects = projects.data || []; this.callbacks.onProjects?.(this.projects); }
        catch (error) { if (error.name === 'AbortError') throw error; this.projects = []; }
      }
      const data = Array.isArray(page?.data) ? page.data : [];
      if (reset) {
        this.conversations = data;
      } else {
        const seen = new Set(this.conversations.map((conversation) => conversation.id));
        this.conversations.push(...data.filter((conversation) => !seen.has(conversation.id)));
      }
      this.nextBefore = page?.next_before || null;
      this.conversations = sortConversations(this.conversations);
      this.render();
    } catch (error) {
      if (error && error.name !== 'AbortError') toast(error.message || "Can't reach the server");
    } finally {
      this.loading = false;
      this.loadingEl.hidden = true;
      if (this.pendingReset) {
        this.pendingReset = false;
        this.load(true);
      }
    }
  }

  onScroll() {
    if (this.loading || !this.nextBefore) return;
    const el = this.listEl;
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 220) this.load(false);
  }

  setActive(id) {
    this.activeId = id || null;
    this.render();
  }

  upsert(conversation) {
    if (!conversation || !conversation.id) return;
    const index = this.conversations.findIndex((item) => item.id === conversation.id);
    if (index >= 0) this.conversations[index] = conversation;
    else this.conversations.unshift(conversation);
    this.conversations = sortConversations(this.conversations);
    this.render();
  }

  updateTitle(id, title) {
    const conversation = this.conversations.find((item) => item.id === id);
    if (!conversation) return;
    conversation.title = title || null;
    this.render();
  }

  remove(id) {
    this.conversations = this.conversations.filter((conversation) => conversation.id !== id);
    if (this.activeId === id) this.activeId = null;
    this.render();
  }

  setSelecting(on) {
    this.selecting = !!on;
    this.selected.clear();
    if (this.bulkEl) this.bulkEl.hidden = !this.selecting;
    this.callbacks.onSelecting?.(this.selecting);
    this.syncBulk();
    if (this.listEl) this.render();
  }

  syncBulk() {
    if (!this.bulkEl) return;
    const n = this.selected.size;
    this.bulkCount.textContent = n ? `${n} selected` : 'Select chats';
    for (const button of this.bulkButtons) button.disabled = n === 0;
    const all = this.conversations.filter(c => this.selected.has(c.id));
    this.bulkButtons[0].textContent = all.length && all.every(c => c.pinned) ? 'Unpin' : 'Pin';
  }

  async bulk(kind) {
    const list = this.conversations.filter(c => this.selected.has(c.id));
    if (!list.length) return;
    const n = list.length, noun = n === 1 ? 'chat' : 'chats';
    if (kind === 'delete' && !await confirmDialog({ title: `Delete ${n} ${noun}?`, message: `The selected ${noun} and their messages will be permanently deleted. This can't be undone.`, confirmLabel: 'Delete' })) return;
    if (kind === 'archive' && !await confirmDialog({ title: `Archive ${n} ${noun}?`, message: 'Archived chats leave your list. Find them again with Show archived in the list options.', confirmLabel: 'Archive', danger: false })) return;
    const pin = !list.every(c => c.pinned);
    let failed = 0;
    for (const conversation of list) {
      try {
        if (kind === 'delete') { await request(`/v1/conversations/${conversation.id}`, { method: 'DELETE' }); this.remove(conversation.id); this.callbacks.onDeleted?.(conversation.id); }
        else if (kind === 'archive') { await request(`/v1/conversations/${conversation.id}`, { method: 'PATCH', body: { archived: true } }); this.remove(conversation.id); this.callbacks.onArchived?.(conversation.id); }
        else { const updated = await request(`/v1/conversations/${conversation.id}`, { method: 'PATCH', body: { pinned: pin } }); this.upsert(updated?.conversation || { ...conversation, pinned: pin }); }
      } catch { failed++; }
    }
    const verb = { delete: 'Deleted', archive: 'Archived', pin: pin ? 'Pinned' : 'Unpinned' }[kind];
    toast(failed ? `${verb} ${n - failed} of ${n}. ${failed} could not be changed; try again.` : `${verb} ${n} ${noun}.`, failed ? 'error' : 'info');
    this.setSelecting(false);
  }

  render() {
    this.closeMenu();
    this.listEl.replaceChildren();
    this.listEl.classList.toggle('compact-chats',this.display.density==='compact');
    let rows = [...this.conversations];
    if(this.display.show==='pinned') rows=rows.filter(c=>c.pinned);
    if(this.display.sort==='title') rows.sort((a,b)=>(a.title||'').localeCompare(b.title||''));
    else if(this.display.sort==='created') rows.sort((a,b)=>String(b.created_at||'').localeCompare(String(a.created_at||'')));
    else rows.sort((a,b)=>String(b.updated_at||'').localeCompare(String(a.updated_at||'')));
    const heading=(label,scope)=>h('summary',{},h('span',{class:'section-heading'},h('span',{text:label}),scope?h('button',{class:'icon-btn small',type:'button','aria-label':`${label} display options`,title:`${label} display options`,onclick:e=>{e.preventDefault();e.stopPropagation();this.displayOptions(scope);}},icon('filter',16)):null));
    const section=(label,items,scope)=>{const node=h('details',{class:'chat-section',open:true},heading(label,scope),...items.map(c=>this.item(c)));this.listEl.append(node);return node;};
    const pinned=rows.filter(c=>c.pinned);
    if(pinned.length)section('Pinned',pinned);
    const projectSection=h('details',{class:'chat-section',open:true},heading('Projects','projects'));
    const projects=[...this.projects].sort((a,b)=>this.projectDisplay.sort==='title'?a.name.localeCompare(b.name):String(b.updated_at||b.created_at).localeCompare(String(a.updated_at||a.created_at)));
    for(const project of projects) {
      const add=h('button',{class:'icon-btn small project-add',type:'button','aria-label':`New chat in ${project.name}`,title:`New chat in ${project.name}`,onclick:e=>{e.preventDefault();e.stopPropagation();this.callbacks.onNewProjectChat?.(project.id);}},icon('plus',16));
      const count=rows.filter(c=>c.project_id===project.id&&!c.pinned).length;
      const group=h('details',{class:'project-chat-section',open:this.expandedProjects.has(project.id)},
        h('summary',{},h('span',{class:'project-chevron'},icon('chevron',14)),h('a',{class:'project-name',href:`#/chats/project/${encodeURIComponent(project.id)}`,title:`Open ${project.name}`,text:project.name}),count?h('span',{class:'project-count',text:String(count)}):null,add),
        ...rows.filter(c=>c.project_id===project.id&&!c.pinned).map(c=>this.item(c)));
      group.addEventListener('toggle',()=>{if(group.open)this.expandedProjects.add(project.id);else this.expandedProjects.delete(project.id);});
      projectSection.append(group);
    }
    if(!projects.length)projectSection.append(h('p',{class:'section-empty',text:'No projects yet. Use New → New project.'}));
    this.listEl.append(projectSection);
    const recent=rows.filter(c=>!c.pinned&&!this.projects.some(p=>p.id===c.project_id));
    const recents=section('Recents',[], 'recents');
    if(this.display.group==='date') {
      const dates=[...new Set(recent.map(c=>String(c.updated_at||'').slice(0,10)))];
      for(const date of dates)recents.append(h('p',{class:'section-empty',text:date||'Earlier'}),...recent.filter(c=>String(c.updated_at||'').slice(0,10)===date).map(c=>this.item(c)));
    } else recents.append(...recent.map(c=>this.item(c)));
    if(this.nextBefore)this.listEl.append(h('button',{class:'project-open',type:'button',text:'Load more chats',onclick:()=>this.load(false)}));
    const empty = this.conversations.length === 0;
    this.emptyEl.hidden = !empty || this.loading;
    this.emptyEl.textContent = this.query ? 'No chats match your search.' : this.display.show === 'archived' ? 'No archived chats.' : 'No chats yet. Start one with New chat.';
    this.syncBulk();
  }

  displayOptions(scope = 'recents') {
    if(scope==='projects') {
      const select=h('select',{'aria-label':'Sort projects'},h('option',{value:'title',text:'Name'}),h('option',{value:'updated',text:'Last updated'}));select.value=this.projectDisplay.sort;
      select.addEventListener('change',()=>{this.projectDisplay.sort=select.value;localStorage.setItem('harness.project-display',JSON.stringify(this.projectDisplay));this.render();});
      openModal({title:'Projects display',content:h('label',{class:'field'},h('span',{text:'Sort projects'}),select)});return;
    }
    const field=(title,key,options)=>{
      const select=h('select',{},options.map(([value,label])=>h('option',{value,text:label})));select.value=this.display[key];
      select.addEventListener('change',()=>{this.display[key]=select.value;save();if(key==='show'||key==='project')this.load(true);else this.render();});
      return h('label',{class:'field'},h('span',{text:title}),select);
    };
    const save=()=>{try{localStorage.setItem('harness.chat-display',JSON.stringify(this.display));}catch{}};
    const modal=openModal({title:'Chat list options',content:h('div',{},
      field('Group by','group',[['sections','None'],['date','Date updated']]),
      field('Sort by','sort',[['updated','Last updated'],['created','Date created'],['title','Title']]),
      field('Show','show',[['active','All chats'],['running','Active chats (replying now)'],['pinned','Pinned chats'],['archived','Archived chats']]),
      field('Project','project',[['','All projects'],['none','Personal chats'],...this.projects.filter(p=>!p.archived).map(p=>[p.id,p.name])]),
      h('button',{class:'btn',type:'button',text:'Folders & tags',onclick:()=>{const bar=document.getElementById('folder-bar');bar.classList.toggle('show-filters');modal.close();}}),
      field('Display','density',[['comfortable','Comfortable'],['compact','Compact']]),
      h('p',{class:'muted small',text:'Sorting applies to loaded chats. Load more to include older conversations.'}),
      h('button',{class:'btn',type:'button',text:'Reset to defaults',onclick:()=>{this.display={group:'sections',sort:'updated',show:'active',density:'comfortable'};save();this.load(true);modal.close();}}))});
  }

  item(conversation) {
    const active = conversation.id === this.activeId;
    const item = h('div', { class: `conversation-item ${active ? 'active' : ''}` });
    if (this.selecting) {
      const box = h('input', { type: 'checkbox', class: 'conv-check', 'aria-label': `Select ${conversation.title || 'New chat'}` });
      box.checked = this.selected.has(conversation.id);
      box.addEventListener('change', () => { if (box.checked) this.selected.add(conversation.id); else this.selected.delete(conversation.id); item.classList.toggle('selected', box.checked); this.syncBulk(); });
      item.classList.toggle('selected', box.checked);
      const label = h('label', { class: 'conv-open conv-select' }, box, h('span', { class: 'conv-title', text: conversation.title || 'New chat' }));
      item.append(label);
      return item;
    }
    const open = h('button', { class: 'conv-open', type: 'button', title: conversation.title || 'New chat', 'aria-current': active ? 'page' : undefined },
      h('span', { class: 'conv-title', text: conversation.title || 'New chat' }),
      conversation.pinned ? h('span', { class: 'conv-pin', title: 'Pinned' }, h('span', { class: 'sr-only', text: 'Pinned' }), icon('pin', 14)) : null,
    );
    open.addEventListener('click', () => {
      this.closeMenu();
      this.callbacks.onOpen?.(conversation.id);
    });

    const menuButton = h('button', {
      class: 'conv-menu-btn', type: 'button', 'aria-label': `Options for ${conversation.title || 'New chat'}`,
      'aria-haspopup': 'menu', 'aria-expanded': 'false', text: '⋯',
    });
    menuButton.addEventListener('click', (event) => {
      event.stopPropagation();
      if (this.menu && this.menu.anchor === menuButton) this.closeMenu(true);
      else this.openMenu(menuButton, conversation);
    });

    open.draggable = true;
    open.addEventListener('dragstart', event => {
      event.dataTransfer.setData('application/x-harness-chat', conversation.id);
      event.dataTransfer.effectAllowed = 'copy';
    });
    item.append(open, menuButton);
    return item;
  }

  openMenu(anchor, conversation) {
    this.closeMenu();
    const menu = h('div', { class: 'conv-menu', role: 'menu' });
    const add = (label, action, danger = false) => {
      const button = h('button', { type: 'button', role: 'menuitem', class: danger ? 'danger' : '', text: label });
      button.addEventListener('click', () => {
        this.closeMenu();
        anchor.focus();
        action();
      });
      menu.append(button);
    };
    add('Open in split view', () => this.callbacks.onSplit?.(conversation.id));
    add('Rename', () => this.rename(conversation));
    add(conversation.pinned ? 'Unpin' : 'Pin', () => this.pin(conversation));
    add('Move to folder', async () => {
      const updated = await moveToFolderDialog(conversation);
      if (updated) this.load(true);
    });
    add('Tags', async () => {
      const tags = await tagsDialog(conversation);
      if (tags) {
        conversation.tags = tags;
        this.callbacks.onTagsChanged?.();
        if (this.filter.tag) this.load(true);
      }
    });
    add('Share link', () => shareDialog(conversation));
    add('Archive', () => this.archive(conversation));
    add('Delete', () => this.delete(conversation), true);
    menu.anchor = anchor;
    anchor.setAttribute('aria-expanded', 'true');
    anchor.parentElement.append(menu);
    this.menu = menu;
    menu.addEventListener('keydown', (event) => {
      const items = [...menu.querySelectorAll('[role="menuitem"]')];
      const index = items.indexOf(document.activeElement);
      let next = null;
      if (event.key === 'ArrowDown') next = items[(index + 1 + items.length) % items.length];
      else if (event.key === 'ArrowUp') next = items[(index - 1 + items.length) % items.length];
      else if (event.key === 'Home') next = items[0];
      else if (event.key === 'End') next = items[items.length - 1];
      else if (event.key === 'Escape' || event.key === 'Tab') {
        event.preventDefault();
        event.stopPropagation();
        this.closeMenu(true);
        return;
      }
      if (next) {
        event.preventDefault();
        next.focus();
      }
    });
    menu.querySelector('button')?.focus();
  }

  closeMenu(restoreFocus = false) {
    if (!this.menu) return;
    const anchor = this.menu.anchor;
    if (anchor) anchor.setAttribute('aria-expanded', 'false');
    this.menu.remove();
    this.menu = null;
    if (restoreFocus) anchor?.focus();
  }

  rename(conversation) {
    const input = h('input', { class: 'input', type: 'text', value: conversation.title || '', 'aria-label': 'Chat title' });
    const body = h('div', {},
      h('label', { class: 'field' }, h('span', { text: 'Title' }), input),
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => modal.close() }),
        h('button', { class: 'btn primary', type: 'button', text: 'Save', onclick: () => save() }),
      ),
    );
    const modal = openModal({ title: 'Rename chat', content: body });
    const save = async () => {
      const title = input.value.trim();
      if (!title) return;
      try {
        const updated = await request(`/v1/conversations/${conversation.id}`, { method: 'PATCH', body: { title } });
        const next = updated?.conversation || { ...conversation, title };
        this.upsert(next);
        this.callbacks.onRenamed?.(conversation.id, title);
        modal.close();
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    };
    input.addEventListener('keydown', (event) => {
      if (event.key === 'Enter') { event.preventDefault(); save(); }
    });
  }

  async pin(conversation) {
    try {
      const updated = await request(`/v1/conversations/${conversation.id}`, {
        method: 'PATCH', body: { pinned: !conversation.pinned },
      });
      this.upsert(updated?.conversation || { ...conversation, pinned: !conversation.pinned });
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }

  async archive(conversation) {
    try {
      await request(`/v1/conversations/${conversation.id}`, { method: 'PATCH', body: { archived: true } });
      this.remove(conversation.id);
      this.callbacks.onArchived?.(conversation.id);
      toast('Archived', 'info');
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }

  async delete(conversation) {
    const ok = await confirmDialog({
      title: 'Delete chat?',
      message: `“${conversation.title || 'New chat'}” and its messages will be permanently deleted.`,
      confirmLabel: 'Delete',
    });
    if (!ok) return;
    try {
      await request(`/v1/conversations/${conversation.id}`, { method: 'DELETE' });
      this.remove(conversation.id);
      this.callbacks.onDeleted?.(conversation.id);
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }
}
