import { openPlan } from './lifeos.js';
import { request, getToken } from './api.js';
import { h, openModal, confirmDialog } from './ui.js';
import { openProjectInstructions, openScopedArtifacts, openContextKnowledge, showCodeGraph, openProjectIntegrations } from './context.js';

const button = (text, onclick, disabled = false) => h('button', { class: 'btn', type: 'button', text, onclick, disabled });
const field = (label, input) => h('label', { class: 'field' }, h('span', { text: label }), input);
const input = (value = '', max = 120) => h('input', { value, maxlength: max, required: true });
const select = (values, value) => {
  const node = h('select', {}, values.map(([id, label]) => h('option', { value: id, text: label })));
  node.value = value;
  return node;
};
const connectionNames = { contains: 'Includes feature', implements: 'Implements', depends_on: 'Depends on', tests: 'Tests' };

export function openProjects({ onOpenConversation, onOpenArtifact, defaultModel, initialId, createNew = false } = {}) {
  const account = getToken(), controller = new AbortController();
  let closed = false, generation = 0, archived = false, dirty = false, busy = false;
  let project, map, capabilities;
  const alive = () => !closed && getToken() === account;
  const modal = openModal({ page: true, title: 'Projects', wide: true,
    beforeClose: async () => !busy && (!dirty || await confirmDialog({ title: 'Discard changes?', message: 'Your unsaved changes will be lost.', confirmLabel: 'Discard changes' })),
    onClose: () => { closed = true; controller.abort(); generation++; },
  });
  const body = modal.body;
  const api = (path, options = {}) => request(path, { ...options, signal: controller.signal });
  const path = suffix => `/v1/projects/${project.id}${suffix || ''}`;
  function screen(...nodes) { dirty = false; body.replaceChildren(...nodes.filter(node => node !== false && node !== null && node !== undefined)); }
  function error(node, e) { if (alive()) node.replaceChildren(h('p', { role: 'alert', text: e.message || String(e) })); }
  function back() { return button('All projects', () => list()); }
  async function list() {
    const turn = ++generation;
    const rows = h('div'), notice = h('div', { role: 'status', text: 'Loading projects…' });
    const toggle = button(archived ? 'Show active' : 'Show archived', () => { archived = !archived; list(); });
    screen(h('p', { class: 'muted', text: 'Keep your chats, files and feature map together.' }),
      h('div', { class: 'modal-actions' }, button('New project', create), toggle), notice, rows);
    async function load(before) {
      try {
        const v = await api('/v1/projects', { query: { archived, limit: 50, ...(before ? { before } : {}) } });
        if (!alive() || turn !== generation) return;
        capabilities = v.capabilities;
        notice.replaceChildren();
        for (const p of v.data) rows.append(h('section', { class: 'settings-section' },
          button(p.name, () => detail(p.id)), h('p', { class: 'muted small', text: p.access?.role === 'member' ? 'Shared project' : p.kind === 'agent' ? 'Connected workspace' : 'Private project' })));
        if (!rows.children.length) notice.textContent = archived ? 'No archived projects.' : 'No projects yet. Create one to get started.';
        if (v.next_before) {
          const more = button('Load more', async () => { more.disabled = true; await load(v.next_before); more.remove(); });
          notice.append(more);
        }
      } catch (e) { if (turn === generation) { error(notice, e); notice.append(button('Retry', () => load(before))); } }
    }
    await load();
  }
  async function create() {
    const turn = ++generation, name = input('', 200), source = select([['sandbox', 'New private project'], ['agent', 'Existing connected workspace']], 'sandbox');
    const agents = select([['', 'Choose a workspace']], ''), agentField = field('Workspace', agents), notice = h('div');
    agentField.hidden = true;
    const info = h('p', { class: 'muted', text: capabilities?.sandbox?.available ? 'Your project gets its own folder on the server.' : 'Coding is unavailable on this server. You can still plan and chat.' });
    source.addEventListener('change', () => { agentField.hidden = source.value !== 'agent'; info.hidden = source.value === 'agent'; agents.required = source.value === 'agent'; });
    const form = h('form', {}, field('Project name', name), field('Location', source), agentField, info, notice);
    const save = h('button', { class: 'btn primary', text: 'Create project', type: 'submit' });
    form.append(h('div', { class: 'modal-actions' }, save, button('Cancel', () => leave(list))));
    form.addEventListener('input', () => { dirty = true; });
    screen(form);
    form.addEventListener('submit', async e => {
      e.preventDefault(); if (busy) return; busy = true; save.disabled = true;
      try {
        const p = await api('/v1/projects', { method: 'POST', body: { name: name.value.trim(), kind: source.value, ...(source.value === 'agent' ? { agent_session_id: agents.value } : {}) } });
        if (alive() && generation === turn) { dirty = false; await detail(p.id); }
      } catch (e) { if (alive()) { error(notice, e); notice.append(h('p', { text: 'If the connection was lost, check your projects before creating another.' })); } }
      finally { busy = false; save.disabled = false; }
    });
    try {
      const v = await api('/v1/agent/sessions');
      if (!alive() || generation !== turn) return;
      for (const a of v.data) agents.append(h('option', { value: a.id, text: `${a.host} · ${a.cwd}${a.online ? '' : ' · Offline'}` }));
    } catch (e) { if (generation === turn) error(notice, e); }
  }
  async function leave(next) {
    if (busy) return;
    if (dirty && !await confirmDialog({ title: 'Discard changes?', message: 'Your unsaved changes will be lost.', confirmLabel: 'Discard changes' })) return;
    if (alive()) { dirty = false; next(); }
  }
  async function detail(id) {
    const turn = ++generation, notice = h('div', { role: 'status', text: 'Loading project…' });
    screen(back(), notice);
    try {
      const info = await api(`/v1/projects/${id}`);
      if (!alive() || turn !== generation) return;
      const v = info.access?.role === 'member' ? {project:info,nodes:[],edges:[]} : await api(`/v1/projects/${id}/map`);
      if (!alive() || turn !== generation) return;
      map = v; project = v.project; renderDetail();
    } catch (e) { if (turn === generation) { error(notice, e); notice.append(button('Retry', () => detail(id))); } }
  }
  function renderDetail() {
    const turn = generation, notice = h('div'), chats = h('div'), chatStatus = h('div');
    const newChat = button('New chat', async () => {
      if (busy) return; busy = true; newChat.disabled = true;
      try {
        const c = await api('/v1/conversations', { method: 'POST', body: { project_id: project.id, ...(defaultModel ? { model: defaultModel } : {}) } });
        if (alive() && turn === generation) { busy = false; modal.close(); onOpenConversation?.(c.id); }
      } catch (e) { error(notice, e); notice.append(h('p', { text: 'Refresh the chat list before trying again; the chat may already have been created.' })); }
      finally { busy = false; newChat.disabled = project.archived || project.access?.can_create_chat === false; }
    }, project.archived || project.access?.can_create_chat === false);
    screen(back(), h('h2', { text: project.name }),
      h('p', { class: 'muted', text: project.archived ? 'Archived · Your chats and files are kept.' : project.execution.state === 'ready' ? 'Ready to work' : (project.execution.reason || 'Coding is currently unavailable. You can still plan and chat.') }),
      h('div', { class: 'modal-actions' }, newChat, project.access?.role !== 'member' && button('Goals', () => openPlan({projectId:project.id})), project.access?.can_manage_members !== false && button('Sharing', () => sharing()), project.access?.role !== 'member' && button('Rename', rename), project.access?.role !== 'member' && button(project.archived ? 'Restore project' : 'Archive project', archive)), notice,
      project.access?.role !== 'member' && h('details', {}, h('summary', { text: 'Workspace details' }), h('p', { text: project.workspace_root }), h('p', { class: 'muted small', text: 'Project folders organize files. Commands use your workspace permissions.' })),
      h('section', { class: 'settings-section' }, h('h3', { text: 'Chats' }), button('Refresh chats', () => { chats.replaceChildren(); loadChats(); }), chatStatus, chats),
      h('section', { class: 'settings-section' }, h('h3', { text: 'Project context' }),
        h('p', { class: 'muted small', text: project.access?.role !== 'member' ? 'Instructions and knowledge apply to every chat in this project.' : 'Artifacts made in this project.' }),
        h('div', { class: 'modal-actions' },
          project.access?.role !== 'member' && button((project.instructions || '') ? 'Instructions · set' : 'Instructions', () => openProjectInstructions(project, (p) => { project = p; map.project = p; })),
          button('Artifacts', () => openScopedArtifacts({ projectId: project.id }, { onOpenArtifact: async (id) => { modal.close(); await onOpenArtifact?.(id); } })),
          project.access?.role !== 'member' && button('Knowledge', () => openContextKnowledge({ projectId: project.id })),
          project.access?.role !== 'member' && button('Codebase diagram', () => showCodeGraph(project, map)),
          project.access?.role !== 'member' && button('Skills & connectors', () => openProjectIntegrations(project)))),
      project.access?.role !== 'member' && h('section', { class: 'settings-section' }, h('h3', { text: 'Feature and file map' }), h('p', { class: 'muted', text: `Known connections · ${project.map_freshness}. Some connections may be missing.` }),
        h('div', { class: 'modal-actions' }, button('Add feature', () => editNode('feature'), project.archived), button('Add file', () => editNode('file'), project.archived), button('Add connection', () => editEdge(), project.archived)), ...mapRows()));
    async function loadChats(before) {
      chatStatus.textContent = 'Loading chats…';
      try {
        const v = await api(path('/conversations'), { query: { limit: 50, ...(before ? { before } : {}) } });
        if (!alive() || generation !== turn) return;
        chatStatus.replaceChildren();
        for (const c of v.data) chats.append(h('p', {}, button(c.title || 'New chat', () => { modal.close(); onOpenConversation?.(c.id); })));
        if (!chats.children.length) chatStatus.textContent = 'No chats yet.';
        if (v.next_before) chatStatus.append(button('Load more chats', () => loadChats(v.next_before)));
      } catch (e) { if (generation === turn) error(chatStatus, e); }
    }
    loadChats();
  }
  async function sharing() {
    const id=project.id, turn=++generation, notice=h('p',{role:'status',text:'Loading sharing…'});
    screen(button('Back to project',()=>detail(id)),h('h2',{text:'Share '+project.name}),notice);
    try {
      const members=await api(`/v1/projects/${id}/members`);
      if(!alive()||generation!==turn)return;
      notice.replaceChildren();
      if(!members.access?.can_manage_members){notice.textContent='Only the project owner can manage sharing.';return;}
      const chats=[];let before;
      do {const page=await api(`/v1/projects/${id}/conversations`,{query:{limit:200,...(before?{before}:{})}});chats.push(...page.data);before=page.next_before;}while(before&&alive()&&generation===turn);
      if(!alive()||generation!==turn)return;
      const email=h('input',{type:'email',required:true,placeholder:'person@example.com','aria-label':'Member email'});
      const visibility=select([['all','All project chats, including future chats'],['selected','Only selected chats']],'all');
      const choices=h('div',{hidden:true});
      for(const c of chats)choices.append(h('label',{class:'field'},h('input',{type:'checkbox',value:c.id}),h('span',{text:c.title||'New chat'})));
      visibility.onchange=()=>{choices.hidden=visibility.value!=='selected';};
      const save=h('button',{class:'btn primary',type:'submit',text:'Save sharing'});
      const form=h('form',{},field('Harness account email',email),field('Chat access',visibility),choices,save);
      form.onsubmit=async e=>{e.preventDefault();save.disabled=true;try{await api(`/v1/projects/${id}/members`,{method:'POST',body:{email:email.value.trim(),visibility:visibility.value,conversation_ids:visibility.value==='selected'?[...choices.querySelectorAll('input:checked')].map(n=>n.value):[]}});if(alive()&&generation===turn)await sharing();}catch(e){error(notice,e);}finally{save.disabled=false;}};
      const rows=h('div');
      for(const m of members.data)rows.append(h('section',{class:'settings-section'},h('strong',{text:m.name||m.email}),h('p',{text:`${m.email} · ${m.visibility==='all'?'All project chats':m.conversation_ids.length+' selected chats'}`}),button('Edit access',()=>{email.value=m.email;visibility.value=m.visibility;choices.hidden=m.visibility!=='selected';for(const n of choices.querySelectorAll('input'))n.checked=m.conversation_ids.includes(n.value);email.focus();}),button('Remove access',async()=>{if(!await confirmDialog({title:'Remove project access?',message:m.email+' will lose access to these chats.',confirmLabel:'Remove access'}))return;try{await api(`/v1/projects/${id}/members/${m.user_id}`,{method:'DELETE'});if(alive()&&generation===turn)await sharing();}catch(e){error(notice,e);}})));
      body.append(h('p',{class:'muted',text:'Members can read and reply in shared chats. Your personal connectors, account files and coding runtime are not shared.'}),rows,form);
    }catch(e){error(notice,e);}
  }
  function mapRows() {
    const nodes = new Map(map.nodes.map(n => [n.id, n]));
    return ['core', 'feature', 'file'].map(kind => h('section', {}, h('h4', { text: { core: 'Core', feature: 'Features', file: 'Files' }[kind] }),
      ...map.nodes.filter(n => n.kind === kind).map(n => h('div', { class: 'settings-section' }, h('strong', { text: n.label }), n.path && h('p', { text: n.path }),
        h('details', {}, h('summary', { text: 'Details & evidence' }), h('p', { text: n.description }), h('p', { text: `${n.basis} · ${n.freshness}` }), h('pre', { text: JSON.stringify(n.evidence || {}, null, 2) })),
        h('div', { class: 'modal-actions' }, button('Edit', () => editNode(kind, n), project.archived), button('Impact', () => impact(n)), kind !== 'core' && button('Delete', () => remove('node', n), project.archived))))))
      .concat(h('section', {}, h('h4', { text: 'Connections' }), ...map.edges.map(e => h('div', { class: 'settings-section' },
        h('p', { text: `${nodes.get(e.from_id)?.label || 'Unknown'} → ${connectionNames[e.kind] || e.kind} → ${nodes.get(e.to_id)?.label || 'Unknown'}` }),
        h('p', { class: 'muted small', text: `${e.basis} · ${e.freshness}${e.note ? ' · ' + e.note : ''}` }),
        h('div', { class: 'modal-actions' }, button('Edit connection', () => editEdge(e), project.archived), button('Delete connection', () => remove('edge', e), project.archived))))));
  }
  function editor(title, fields, mutation, route = '/map') {
    let revision = project.revision;
    const id = project.id, turn = ++generation, notice = h('div'), form = h('form', {}, h('h3', { text: title }), ...fields, notice);
    const save = h('button', { class: 'btn primary', type: 'submit', text: 'Save changes' });
    form.append(h('div', { class: 'modal-actions' }, save, button('Cancel', () => leave(() => detail(id)))));
    screen(form); form.addEventListener('input', () => { dirty = true; });
    form.addEventListener('submit', async event => {
      event.preventDefault(); if (busy) return; busy = true; save.disabled = true;
      try {
        await api(`/v1/projects/${id}${route}`, { method: 'PATCH', body: { expected_revision: revision, ...mutation() } });
        if (alive() && generation === turn) { dirty = false; await detail(id); }
      } catch (e) {
        if (alive() && generation === turn) {
          error(notice, e);
          if (e.status === 409) notice.append(h('p', { text: 'Your draft is kept. Review the latest project before saving again.' }), button('Review latest project', async () => {
            try {
              const latest = await api(`/v1/projects/${id}/map`);
              if (!alive() || generation !== turn) return;
              notice.replaceChildren(h('h4', { text: 'Latest saved version' }), h('p', { text: `${latest.project.name} · Revision ${latest.project.revision}${latest.project.archived ? ' · Archived' : ''}` }),
                h('ul', {}, latest.nodes.map(n => h('li', { text: `${n.label}${n.path ? ' · ' + n.path : ''} · ${n.description || ''}` }))),
                h('ul', {}, latest.edges.map(e => h('li', { text: `${latest.nodes.find(n => n.id === e.from_id)?.label || e.from_id} → ${connectionNames[e.kind]} → ${latest.nodes.find(n => n.id === e.to_id)?.label || e.to_id}${e.note ? ' · ' + e.note : ''}` }))),
                button('Use this revision for my draft', () => { revision = latest.project.revision; notice.textContent = 'Latest version reviewed. Check your draft, then choose Save changes.'; }));
            } catch (e) { error(notice, e); }
          }));
        }
      } finally { busy = false; save.disabled = false; }
    });
  }
  function rename() { const name = input(project.name, 200); editor('Rename project', [field('Name', name)], () => ({ name: name.value.trim() }), ''); }
  function editNode(kind, node) {
    const label = input(node?.label || ''), description = h('textarea', { maxlength: 5000, rows: 4 }, node?.description || ''), file = input(node?.path || '', 512);
    const basis = select([['declared', 'Planned or confirmed by you'], ['inferred', 'Inferred · needs checking']], node?.basis === 'inferred' ? 'inferred' : 'declared');
    const id = node?.id || crypto.randomUUID();
    editor(node ? 'Edit ' + node.label : 'Add ' + kind, [field('Name', label), field('Description', description), ...(kind === 'file' ? [field('File path within project', file)] : []), field('Evidence', basis)],
      () => ({ upsert_nodes: [{ id, kind, label: label.value.trim(), description: description.value, ...(kind === 'file' ? { path: file.value.trim() } : {}), basis: basis.value }] }));
  }
  function editEdge(edge) {
    const options = map.nodes.map(n => [n.id, `${n.label}${n.path ? ' · ' + n.path : ''}`]);
    const from = select(options, edge?.from_id || options[0]?.[0]), to = select(options, edge?.to_id || options[1]?.[0]);
    const kind = select(Object.entries(connectionNames), edge?.kind || 'contains'), note = h('textarea', { maxlength: 5000, rows: 3 }, edge?.note || '');
    const basis = select([['declared', 'Planned or confirmed by you'], ['inferred', 'Inferred · needs checking']], edge?.basis === 'inferred' ? 'inferred' : 'declared');
    const id = edge?.id || crypto.randomUUID();
    editor(edge ? 'Edit connection' : 'Add connection', [field('From', from), field('Relationship', kind), field('To', to), field('Notes', note), field('Evidence', basis)],
      () => ({ upsert_edges: [{ id, from_id: from.value, to_id: to.value, kind: kind.value, basis: basis.value, note: note.value }] }));
  }
  function remove(kind, item) {
    editor(item.label ? 'Delete ' + item.label : 'Delete connection', [h('p', { text: kind === 'node' ? 'Deleting this entry also removes its map connections. Your files are kept.' : 'Remove this map connection?' })],
      () => ({ [kind === 'node' ? 'delete_node_ids' : 'delete_edge_ids']: [item.id] }));
  }
  function archive() {
    const restore = project.archived;
    editor(restore ? 'Restore project' : 'Archive project', [h('p', { text: restore ? 'Restore this project to start new work.' : 'Chats and files are kept. Restore the project to start new work or edit its map.' })], () => ({ archived: !restore }), '');
  }
  async function impact(node) {
    const turn = ++generation, id = project.id, revision = project.revision, notice = h('div', { text: 'Loading impact…' });
    screen(button('Back to project', () => detail(id)), h('h3', { text: 'Impact of ' + node.label }), notice);
    try {
      const result = await api(`/v1/projects/${id}/impact`, { query: { node_id: node.id, limit: 100 } });
      if (!alive() || generation !== turn) return;
      if (result.revision !== revision) { notice.replaceChildren(h('p', { text: 'The map changed. Refresh the project and check impact again.' }), button('Refresh project', () => detail(id))); return; }
      notice.replaceChildren(h('p', { class: 'muted', text: `Known impact only · ${result.freshness}. Other connections may be missing.${result.truncated ? ' More results exist.' : ''}` }),
        h('ul', {}, result.node_ids.map(id => { const n = map.nodes.find(n => n.id === id); return h('li', { text: n ? `${n.label}${n.path ? ' · ' + n.path : ''}` : id }); })));
    } catch (e) { if (generation === turn) error(notice, e); }
  }
  if (initialId) detail(initialId); else if(createNew) create(); else list();
}
