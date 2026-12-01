import { request } from './api.js';
import { h, openModal, confirmDialog, toast, formatDate } from './ui.js';
import { cardNode } from './learning.js';

const drafts = new Map();
const dialogs = new Set();
const memoryPanels = new Set();
let accountEpoch = 0;
const forgetScope = 'Permanently forget this memory and its learning copies. Original chats, feedback, capture source records, independent skill history and backups remain.';
const validityHelp = 'Validity starts inclusively and ends exclusively. Leave a bound empty for no limit. Times are shown locally and sent in UTC.';
const labels = {user_attested:'Your confirmation',pass:'Passed',fail:'Failed',pending:'Pending review',in_progress:'In progress',work_item:'Work item',message:'Message evidence',run:'Run evidence',tool:'Successful tool result',test:'Successful shell test',none:'No evidence',user:'You',agent:'Assistant',review:'Background review',import:'Imported'};
const label = value => labels[value] || String(value || '').replaceAll('_',' ').replace(/^./,c=>c.toUpperCase());
const storeLabel = value => value === 'user' ? 'About me' : 'Note';
const sourceLabel = value => value === 'paste' ? 'Pasted text' : value;

const button = (text, action, extra = {}) => h('button', { type: 'button', class: 'btn', text, onclick: action, ...extra });
const note = (text) => h('p', { class: 'muted small', text });
const actions = (...nodes) => h('div', { class: 'life-actions' }, ...nodes);
const field = (name, label, type = 'text', options = {}) => ({ name, label, type, ...options });
const timestampFields = [field('valid_from', 'Valid from (inclusive)', 'datetime-local'), field('valid_until', 'Valid until (exclusive)', 'datetime-local')];
const localTime = value => { if (!value) return ''; const date = new Date(value); if (!Number.isFinite(+date)) return ''; return new Date(+date - date.getTimezoneOffset() * 60000).toISOString().slice(0, 16); };
const instant = value => value ? new Date(value).toISOString() : null;
const parseNumber = value => { if (!value.trim()) return null; const n = Number(value); if (!Number.isFinite(n)) throw new Error('Measurements must be finite numbers.'); return n; };
export const measurement = (value, unit = '') => value === null || value === undefined ? 'Unknown' : `${value}${unit ? ` ${unit}` : ''}`;
export function resetLifeOS() { accountEpoch++; drafts.clear(); for (const modal of [...dialogs]) modal.close(); for (const panel of memoryPanels) panel.replaceChildren(); memoryPanels.clear(); }
if (typeof window !== 'undefined') window.addEventListener('beforeunload', event => { if (drafts.size) { event.preventDefault(); event.returnValue = ''; } });

function modal(title, content, onClose) {
  const item = openModal({ title, content, wide: true, onClose: () => { dialogs.delete(item); onClose?.(); } });
  dialogs.add(item); return item;
}
async function act(action) { try { return await action(); } catch (error) { toast(error.message || 'Could not complete this action.'); } }
function download(name, value) {
  const url = URL.createObjectURL(new Blob([JSON.stringify(value, null, 2)], { type: 'application/json' }));
  const a = h('a', { href: url, download: name }); a.click(); setTimeout(() => URL.revokeObjectURL(url), 1000);
}

// Forms own their inputs. Background list refreshes never reconstruct an open form.
// Drafts remain in this account's memory across closing/reopening, and reset at auth boundaries.
function formDialog(key, title, fields, initial, save, help = '', after) {
  const epoch = accountEpoch;
  const values = { ...initial, ...(drafts.get(key) || {}) };
  const form = h('form', { class: 'life-form' });
  const error = h('p', { class: 'form-error', role: 'alert' });
  const inputs = new Map();
  if (help) form.append(note(help));
  for (const spec of fields) {
    const id = `life-${crypto.randomUUID()}`;
    let input;
    if (spec.type === 'select') input = h('select', { class: 'input', id }, ...spec.options.map(([value, text]) => h('option', { value, text })));
    else if (spec.type === 'textarea') input = h('textarea', { class: 'input', id, rows: 4 });
    else input = h('input', { class: 'input', id, type: spec.type, step: spec.type === 'number' ? 'any' : undefined });
    if (spec.type === 'checkbox') { input.checked = !!values[spec.name]; input.className = ''; }
    else input.value = values[spec.name] ?? (spec.type === 'select' ? spec.options[0]?.[0] ?? '' : '');
    if (spec.required) input.required = true;
    if (spec.max) input.maxLength = spec.max;
    input.setAttribute('aria-labelledby', `${id}-label`);
    inputs.set(spec.name, input);
    form.append(h('label', { class: spec.type === 'checkbox' ? 'life-checkbox' : 'life-field', for: id }, h('span', { id: `${id}-label`, text: spec.label }), input));
  }
  const read = () => Object.fromEntries(fields.map(s => [s.name, s.type === 'checkbox' ? inputs.get(s.name).checked : inputs.get(s.name).value]));
  form.addEventListener('input', () => drafts.set(key, read()));
  form.addEventListener('change', () => drafts.set(key, read()));
  const submit = h('button', { type: 'submit', class: 'btn primary', text: 'Save' });
  const status = note(drafts.has(key) ? 'Your local draft has been restored.' : 'Unsaved changes stay in this account’s memory if you close this form.');
  const dialog = modal(title, form);
  form.append(error, status, actions(submit, button('Discard draft', async () => {
    if (!drafts.has(key) || await confirmDialog({ title: 'Discard this draft?', message: 'Unsaved changes will be lost.', confirmLabel: 'Discard' })) { drafts.delete(key); dialog.close(); }
  })));
  form.addEventListener('submit', async event => {
    event.preventDefault(); if (submit.disabled) return;
    const body = read(); drafts.set(key, body); submit.disabled = true; error.textContent = '';
    try { const result = await save(body); if (epoch !== accountEpoch) return; drafts.delete(key); dialog.close(); await after?.(result); }
    catch (e) { error.textContent = e.message || 'Save failed. Your draft is still here.'; }
    finally { submit.disabled = false; }
  });
  return dialog;
}

export async function openPlan({ container, projectId } = {}) {
  const root = h('div', { class: 'life-panel' }, note('Loading plan…'));
  const dialog = container ? (container.replaceChildren(root), { dialog: root }) : modal('Goals', root);
  let snapshot;
  const load = async () => {
    snapshot = await request('/v1/plan', {query: projectId ? {project_id:projectId} : undefined}); if (!dialog.dialog.isConnected) return;
    const profile = snapshot.profile;
    const list = h('div', { class: 'life-list' });
    root.replaceChildren(note(projectId ? 'Goals for this project. Selected goals are included only in this project’s chats.' : 'Personal goals. Open a project to manage its goals.'),
      actions(!projectId && button('Edit profile', () => editProfile()), button('New item', () => editItem()), button('Refresh', () => act(load)),
        !projectId && button('Export plan', () => act(async () => { const value = await request('/v1/plan/export'); if (dialog.dialog.isConnected) download('harness-plan.json', value); })), !projectId && button('Import plan', importPlan)),
      !projectId && h('section', {}, h('h3', { text: 'Profile' }), h('p', { text: profile.mission || 'No mission yet.' }), note(profile.include_in_chat ? 'Profile included in chat' : 'Profile excluded from chat')), list);
    const seen = new Set();
    const append = (item, depth) => {
      if (seen.has(item.id)) return; seen.add(item.id);
      const parent = snapshot.items.find(p => p.id === item.parent_id);
      list.append(h('section', { class: 'life-row' },
        h('h3', { text: item.title }), note(`${label(item.kind)} · ${label(item.status)}${parent ? ` · Within ${parent.title}` : ''}`),
        h('p', { text: `Actual: ${measurement(item.actual_value, item.unit)} · Target: ${measurement(item.target_value, item.unit)}` }),
        note(`${item.criteria_passed || 0} of ${item.criteria_total || 0} criteria passed${item.due_date ? ` · Due ${item.due_date}` : ''} · ${item.include_in_chat ? 'Included in chat' : 'Excluded from chat'}`),
        actions(button('Edit', () => editItem(item)), button('Criteria', () => openCriteria(item)),
          button(item.status === 'archived' ? 'Restore' : 'Archive', () => act(async () => { await request(`/v1/plan/items/${item.id}`, { method: 'PATCH', body: { status: item.status === 'archived' ? 'active' : 'archived' } }); await load(); })),
          button('Delete', () => remove(item), { class: 'btn danger' }))));
      if (depth < 1000) snapshot.items.filter(child => child.parent_id === item.id).forEach(child => append(child, depth + 1));
    };
    snapshot.items.filter(i => !i.parent_id).forEach(i => append(i, 0)); snapshot.items.forEach(i => append(i, 0));
    if (!snapshot.items.length) list.append(note('No items yet. Add a goal, project or work item.'));
  };
  function editProfile() {
    formDialog('plan-profile', 'Plan profile', [field('mission', 'Mission', 'textarea', { max: 4000 }), field('values', 'Values', 'textarea', { max: 4000 }), field('current_situation', 'Current situation', 'textarea', { max: 4000 }), field('desired_state', 'Desired state', 'textarea', { max: 4000 }), field('constraints', 'Constraints', 'textarea', { max: 4000 }), field('include_in_chat', 'Include profile in chat', 'checkbox')], snapshot.profile,
      body => request('/v1/plan/profile', { method: 'PUT', body }), 'Chat context is off until you explicitly select it.', load);
  }
  function editItem(item) {
    const initial = { kind: 'goal', status: 'active', include_in_chat: false, ...item };
    formDialog(`plan-item-${item?.id || 'new'}`, item ? 'Edit item' : 'New item', [
      field('title', 'Title', 'text', { required: true, max: 160 }), field('kind', 'Kind', 'select', { options: [['goal','Goal'],['project','Project'],['work_item','Work item']] }),
      field('current_state', 'Current state', 'textarea', { max: 4000 }), field('desired_state', 'Desired state', 'textarea', { max: 4000 }),
      field('actual_value', 'Actual measurement (empty means Unknown)', 'number'), field('target_value', 'Target measurement (empty means Unknown)', 'number'), field('unit', 'Unit', 'text', { max: 40 }), field('due_date', 'Due date', 'date'),
      field('parent_id', 'Parent', 'select', { options: [['','No parent'], ...snapshot.items.filter(i => i.id !== item?.id).map(i => [i.id,i.title])] }),
      field('status', 'Status', 'select', { options: [['active','Active'],['in_progress','In progress'],['completed','Completed'],['archived','Archived']] }), field('include_in_chat', 'Include item in chat', 'checkbox'),
    ], initial, body => request(`/v1/plan/items${item ? `/${item.id}` : ''}`, { method: item ? 'PATCH' : 'POST', body: { ...body, project_id:projectId || item?.project_id || null, actual_value: parseNumber(body.actual_value), target_value: parseNumber(body.target_value), due_date: body.due_date || null, parent_id: body.parent_id || null } }),
    'Changing measured or output fields makes previous criterion reviews stale. Empty measurements remain Unknown.', load);
  }
  async function remove(item) {
    const ids = new Set([item.id]); let previous;
    do { previous = ids.size; snapshot.items.forEach(i => { if (ids.has(i.parent_id)) ids.add(i.id); }); } while (ids.size !== previous);
    const affected = snapshot.items.filter(i => ids.has(i.id));
    if (!await confirmDialog({ title: 'Delete item and descendants?', message: `This permanently deletes ${affected.map(i => `“${i.title}”`).join(', ')} and ${affected.reduce((n,i) => n + (i.criteria_total || 0), 0)} criteria. A retained capture source prevents deletion. Archive keeps these records.`, confirmLabel: 'Delete cascade' })) return;
    await act(async () => { await request(`/v1/plan/items/${item.id}`, { method: 'DELETE' }); await load(); });
  }
  function importPlan() {
    formDialog('plan-import', 'Import plan', [field('json','Exported plan JSON','textarea',{required:true})], {}, async body => {
      const value = JSON.parse(body.json); if (body.json.length > 2 * 1024 * 1024) throw new Error('Import exceeds 2 MiB.');
      return request('/v1/plan/import', { method: 'POST', body: value });
    }, 'Creates fresh items; imported item opt-ins and evidence reset. Existing profile opt-in is preserved. Nothing is overwritten.', async result => { toast(`Imported ${result.items} items and ${result.criteria} criteria.`, 'info'); await load(); });
  }
  await act(load);
}

async function openCriteria(item) {
  const root = h('div', { class: 'life-panel' }); const dialog = modal(`Criteria · ${item.title}`, root);
  const load = async () => {
    const { data } = await request(`/v1/plan/items/${item.id}/criteria`); if (!dialog.dialog.isConnected) return;
    root.replaceChildren(actions(button('Add criterion', () => edit()), button('Refresh', () => act(load))), note('Pass/fail records an explicit review with evidence. Stale reviews do not count as passes.'));
    for (const c of data) root.append(h('section', { class: 'life-row' }, h('h3', { text: c.text }),
      note(`${label(c.kind)} · ${label(c.status)}${c.stale ? ` · Stale (previous ${label(c.previous_status || 'review')})` : ''} · ${label(c.source_kind) || 'No evidence'}`),
      h('p', { text: c.evidence || 'No evidence recorded.' }), note(c.observed_at ? `Observed ${formatDate(c.observed_at)}` : 'Not reviewed'),
      note([c.conversation_id && `Conversation ${c.conversation_id}`, c.evidence_message_id && `Message ${c.evidence_message_id}`, c.evidence_run_id && `Run ${c.evidence_run_id}`].filter(Boolean).join(' · ')),
      actions(button('Edit', () => edit(c)), button('Review', () => review(c)), button('Reset', () => act(async () => { if (await confirmDialog({ title: 'Reset review?', message: 'Clears status, evidence and references.', confirmLabel: 'Reset' })) { await request(`/v1/plan/criteria/${c.id}/reset`, { method: 'POST' }); await load(); } })),
        button('Delete', () => act(async () => { if (await confirmDialog({ title: 'Delete criterion?', message: c.text })) { await request(`/v1/plan/criteria/${c.id}`, { method: 'DELETE' }); await load(); } }), { class: 'btn danger' }))));
    if (!data.length) root.append(note('No criteria yet.'));
  };
  function edit(c) {
    formDialog(`criterion-${c?.id || item.id + '-new'}`, c ? 'Edit criterion' : 'New criterion', [field('text', 'Criterion text', 'textarea', { required:true,max:1000 }), field('kind','Kind','select',{options:[['criterion','Criterion'],['constraint','Constraint']]}), field('conversation_id','Linked conversation ID (optional)')], { kind:'criterion', ...c },
      body => request(c ? `/v1/plan/criteria/${c.id}` : `/v1/plan/items/${item.id}/criteria`, { method: c ? 'PATCH' : 'POST', body: { ...body, conversation_id:body.conversation_id || null } }), 'Editing text, kind or link makes prior reviews stale.', load);
  }
  function review(c) {
    formDialog(`review-${c.id}`, 'Review criterion', [field('status','Result','select',{options:[['pass','Pass'],['fail','Fail']]}), field('evidence','Evidence','textarea',{required:true,max:4000}), field('source_kind','Evidence source','select',{options:[['user_attested','Your confirmation'],['message','Message'],['run','Run'],['tool','Successful tool result'],['test','Successful shell test']]}), field('observed_at','Observed at','datetime-local',{required:true}), field('message_id','Exact message ID'), field('run_id','Exact run ID')], { status:'pass', source_kind:'user_attested', observed_at:localTime(new Date()) },
      body => request(`/v1/plan/criteria/${c.id}/review`, { method:'POST', body:{...body,observed_at:instant(body.observed_at),message_id:body.message_id||null,run_id:body.run_id||null} }),
      'Message/run evidence must reference your exact response. Tool/test evidence requires a persisted successful result; model prose is not test evidence.', load);
  }
  await act(load);
}

export async function openCaptures({ container } = {}) {
  const list = h('div', { class:'life-list' }); const status = h('select',{class:'input','aria-label':'Capture state'}, ...['','new','processing','ready','failed','quarantined','routed'].map(v=>h('option',{value:v,text:label(v)||'All states'})));
  const root=h('div',{class:'life-panel'},note('Your personal quick notes across chats. Save an idea or reference, then link it to a goal or propose it as memory. URLs are saved as references; their pages are not fetched.'),actions(button('New note',add),button('Refresh',()=>act(load)),status),list);
  const dialog=container ? (container.replaceChildren(root), { dialog: root }) : modal('Quick notes',root);let generation=0;
  async function load(){const current=++generation;const {data}=await request('/v1/captures',{query:{state:status.value||undefined,limit:100}});if(!dialog.dialog.isConnected||current!==generation)return;list.replaceChildren(...data.map(c=>h('section',{class:'life-row'},h('h3',{text:c.summary||c.content?.slice(0,120)||c.source_url||'Capture'}),note(`${label(c.state)} · ${sourceLabel(c.source)} · ${formatDate(c.captured_at)}`),button('Details',()=>openCapture(c.id,load)))));if(!data.length)list.append(note('No captures in this state.'));}
  status.onchange=()=>act(load);
  function add(){formDialog('capture-new','New capture',[field('content','Text','textarea',{max:20000}),field('source_url','URL reference','url'),field('source','Source label','text',{max:80}),field('source_timestamp','Source timestamp','datetime-local'),...timestampFields],{source:'paste'},body=>request('/v1/captures',{method:'POST',body:{...body,source_timestamp:instant(body.source_timestamp),valid_from:instant(body.valid_from),valid_until:instant(body.valid_until)}}),`Private spans such as <private>…</private> are stripped before storage. URLs are not fetched. ${validityHelp}`,async result=>{toast(result.deduplicated?'Already captured; existing record returned.':'Capture saved for processing.','info');await load();});}
  await act(load);
}

async function openCapture(id,changed){
  const root=h('div',{class:'life-panel'});let timer;const dialog=modal('Capture details',root,()=>clearTimeout(timer));
  async function load(){
    const c=await request(`/v1/captures/${id}`);if(!dialog.dialog.isConnected)return;
    root.replaceChildren(h('h3',{text:c.summary||'Captured source'}),note(`${label(c.state)} · ${sourceLabel(c.source)} · captured ${formatDate(c.captured_at)}`),h('p',{class:'life-text',text:c.content||'No text'}),note(c.source_url?`URL reference (not fetched): ${c.source_url}`:'No URL reference'),
      note(`Source timestamp: ${c.source_timestamp?formatDate(c.source_timestamp):'Unknown'}`),note(`Valid from ${c.valid_from?formatDate(c.valid_from):'unbounded'} (inclusive) until ${c.valid_until?formatDate(c.valid_until):'unbounded'} (exclusive)`),
      note(`Retries: ${c.retry_count} · Suggested destination: ${c.suggested_destination ? JSON.stringify(c.suggested_destination) : 'None'}`),note(c.error||''),note(c.quarantine_flags?.length?`Quarantined: ${c.quarantine_flags.map(label).join(', ')}. Routing and release are unavailable.`:''),
      note(c.routed_item_id?`Linked to item ${c.routed_item_id}`:c.routed_card_id?`Pending memory card ${c.routed_card_id}`:''));
    const row=actions(button('Refresh',()=>act(load)));
    if(c.state==='failed')row.append(button('Retry processing',()=>act(async()=>{await request(`/v1/captures/${id}/retry`,{method:'POST'});await load();await changed();})));
    if(c.state==='ready')row.append(button('Route to item',()=>act(async()=>{const {items}=await request('/v1/plan');if(!dialog.dialog.isConnected)return;formDialog(`capture-route-${id}`,'Route to item',[field('item_id','Destination item','select',{required:true,options:items.map(i=>[i.id,i.title])})],{},body=>request(`/v1/captures/${id}/route`,{method:'POST',body:{kind:'item',...body}}),'Links this capture as evidence. It does not edit the goal.',async()=>{await load();await changed();});})),button('Propose memory',()=>formDialog(`capture-memory-${id}`,'Propose captured memory',[field('store','Store','select',{options:[['memory','Note'],['user','About me']]}),field('memory_text','Intended memory text (optional)','textarea')],{},body=>request(`/v1/captures/${id}/route`,{method:'POST',body:{kind:'memory',...body,memory_text:body.memory_text||null}}),'Creates a tainted pending card for your approval, preserving source and validity.',async result=>{await load();await changed();if(dialog.dialog.isConnected&&result.card)showCard(result.card);} )));
    if(c.state!=='routed')row.append(button('Delete',()=>act(async()=>{if(await confirmDialog({title:'Delete capture?',message:'Deletes this un-routed capture. Other source records are unchanged.'})){await request(`/v1/captures/${id}`,{method:'DELETE'});dialog.close();await changed();}}),{class:'btn danger'}));
    root.append(row);clearTimeout(timer);if(['new','processing'].includes(c.state))timer=setTimeout(()=>act(load),5000);
  }await act(load);
}

function showCard(card){const root=h('div',{});const draw=c=>root.replaceChildren(cardNode(c,draw));draw(card);modal('Review memory proposal',root);}
export async function openFeedback(messageId){
  const epoch = accountEpoch;
  let existing;try{existing=(await request('/v1/learning/feedback',{query:{message_id:messageId}})).data[0];}catch(e){toast(e.message);return;}
  if (epoch !== accountEpoch) return;
  formDialog(`feedback-${messageId}`,'Response feedback',[field('rating','Rating','select',{options:[['','No rating'],['1','Helpful'],['0','Neutral'],['-1','Not helpful']]}),field('correction','Correction','textarea',{max:2000})],existing||{},body=>request('/v1/learning/feedback',{method:'POST',body:{message_id:messageId,rating:body.rating===''?null:Number(body.rating),correction:body.correction}}),'Feedback alone invokes no model and changes no durable instructions. Private spans are stripped.',feedback=>{
    const root=h('div',{class:'life-panel'},h('p',{text:feedback.correction||'Rating saved.'}),note(feedback.privacy_stripped?'Private spans were removed.':''),note(`Message ${feedback.message_id} · Run ${feedback.run_id}`));
    const proposal=(model)=>formDialog(`feedback-proposal-${feedback.id}-${model}`,'Propose a memory change',[field('store','Store','select',{options:[['memory','Note'],['user','About me']]}),...model?[]:[field('memory_text','Intended memory','textarea',{required:true})]],{},body=>request(`/v1/learning/feedback/${feedback.id}/improvement`,{method:'POST',body}),model?'This explicit action asks the review model to draft a pending proposal. It still needs your approval.':'Creates your intended memory proposal without invoking a model. Review and approve it before use.',showCard);
    root.append(actions(button('Propose intended memory',()=>proposal(false)),button('Ask model to draft proposal',()=>proposal(true))));modal('Feedback saved',root);
  });
}

export function memoryManager(){
  const epoch = accountEpoch;
  const list=h('div',{class:'life-list'});const search=h('input',{class:'input',type:'search','aria-label':'Search memory',placeholder:'Search memory'});
  const status=h('select',{class:'input','aria-label':'Memory status'},...['active','archived','removed'].map(v=>h('option',{value:v,text:label(v)})));
  const mode=h('input',{type:'checkbox',checked:true});const compact=h('label',{class:'life-checkbox'},mode,'Compact current cards');
  const root=h('div',{class:'life-panel'},note(validityHelp),actions(button('New memory',()=>edit()),button('Export memory',()=>act(async()=>{const value=await request('/v1/memory/export');if(epoch===accountEpoch)download('harness-memory.json',value);}))),search,status,compact,button('Search',()=>act(load)),list);
  for (const panel of memoryPanels) if (!panel.isConnected) memoryPanels.delete(panel);
  memoryPanels.add(root);
  let generation=0;
  async function load(){const current=++generation;const {data}=await request('/v1/memory',{query:{q:search.value||undefined,status:status.value,compact:mode.checked?'true':undefined,limit:30}});if(current!==generation || epoch !== accountEpoch)return;list.replaceChildren(...data.map(entry=>h('section',{class:'life-row'},h('p',{class:'life-text',text:entry.content||entry.snippet||''}),note(`${storeLabel(entry.store)} · ${label(entry.status||'active')} · ${label(entry.origin)||'Unknown source'}`),note(`From ${entry.valid_from?formatDate(entry.valid_from):'unbounded'} until ${entry.valid_until?formatDate(entry.valid_until):'unbounded'}`),button('Details and actions',()=>act(async()=>edit(await request(`/v1/memory/${entry.id}`)))))));if(!data.length)list.append(note('No matching memory. Compact search excludes future and expired entries; turn it off to manage all records.'));}
  status.onchange=()=>{mode.checked=false;act(load);};mode.onchange=()=>act(load);search.addEventListener('keydown',e=>{if(e.key==='Enter'){e.preventDefault();act(load);}});
  function edit(entry){
    if (epoch !== accountEpoch) return;
    const fields=[field('content','Memory text','textarea',{required:true}),field('store','Store','select',{options:[['memory','Note'],['user','About me']]}),...timestampFields];
    const editor=formDialog(`memory-${entry?.id||'new'}`,entry?'Memory details':'New memory',fields,{store:'memory',...entry,valid_from:localTime(entry?.valid_from),valid_until:localTime(entry?.valid_until)},body=>{
      const patch={};
      // Content presence vouches for the text; unchanged dates retain full server precision.
      for(const name of ['content','store'])if(!entry||body[name]!==entry[name])patch[name]=body[name];
      for(const name of ['valid_from','valid_until'])if(!entry||body[name]!==localTime(entry[name]))patch[name]=instant(body[name]);
      return request(`/v1/memory${entry?`/${entry.id}`:''}`,{method:entry?'PATCH':'POST',body:patch});
    },`${validityHelp}${entry?` Source: ${label(entry.origin)}; ${entry.tainted?'outside content':'owner content'}. Status: ${label(entry.status)}.`:''}`,load);
    if(entry){
      editor.body.append(h('section',{class:'life-row'},h('h3',{text:'Provenance'}),
        ...[['Conversation',entry.source_conversation_id],['Run',entry.source_run_id],['Capture',entry.source_capture_id],['Feedback',entry.source_feedback_id]].filter(([,value])=>value).map(([label,value])=>note(`${label}: ${value}`)),
        note(`Created ${formatDate(entry.created_at)} · Updated ${formatDate(entry.updated_at)}`),
        note(entry.taint_reasons?.length?`Outside content: ${entry.taint_reasons.map(label).join(', ')}`:'No taint reasons recorded.'),
        note('Text corrections vouch for the content. Changing only validity preserves its existing taint mark and source provenance.')));
      const change=async(body)=>{await request(`/v1/memory/${entry.id}`,{method:'PATCH',body});editor.close();await load();};
      editor.body.append(actions(button(entry.status==='active'?'Archive':'Restore',()=>act(()=>change({status:entry.status==='active'?'archived':'active'}))),button('Remove (undoable)',()=>remove(false)),button('Permanently forget',()=>remove(true),{class:'btn danger'})));
      async function remove(permanent){if(!await confirmDialog({title:permanent?'Permanently forget this memory?':'Remove this memory (undoable)?',message:permanent?forgetScope:'Marks this memory removed; its learning card offers Undo. Original sources remain.',confirmLabel:permanent?'Permanently forget':'Remove'}))return;await act(async()=>{await request(`/v1/memory/${entry.id}`,{method:'DELETE',query:permanent?{permanent:true}:undefined});drafts.delete(`memory-${entry.id}`);editor.close();await load();});}
    }
  }
  act(load);return root;
}
