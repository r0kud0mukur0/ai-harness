import { openIntegrationScope } from './integration-scopes.js';
import { request, getToken, uploadFile, downloadFile } from './api.js';
import { h, mountView, emptyState } from './ui.js';
import { fields, choices, initialDraft, answerContent, safeRequestURL, isPending } from './mcp-forms.js';

const activeTask = row => ['working', 'input_required', 'cancel_requested'].includes(row.status);
const text = value => typeof value === 'string' ? value : JSON.stringify(value, null, 2);
const note = value => h('p', { class: 'muted', text: value });
const pre = value => h('pre', { class: 'mcp-content', text: text(value) });
const actions = (...nodes) => h('div', { class: 'life-actions' }, ...nodes);
let fieldSequence = 0;
const label = (title, control) => {
  control.id = `mcp-field-${++fieldSequence}`;
  return h('div', { class: 'life-field' }, h('label', { for: control.id, text: title }), control);
};
const origin = row => note(`${row.origin?.name || row.server_name || 'Connector'} · External content`);
const buttons = (title, run) => h('button', { class: 'btn', type: 'button', text: title, onclick: run });
const windows = new Set();
export function resetMcp() { for (const win of [...windows]) win.close(); }

// Every modal owns its reads, mutations and timers. A late response cannot render
// after close, tab change or account change. Mutations are never replayed.
function surface(title, container = null) {
  const controller = new AbortController(), account = getToken();
  const body = h('div', { class: 'mcp-panel' }), error = h('p', { role: 'alert', hidden: true });
  let timer;
  const valid = () => !controller.signal.aborted && account === getToken();
  const closeAccount = () => modal.close();
  const modal = mountView({ container, page: title === 'Connectors', title, content: h('div', {}, error, body), wide: true, onClose: () => {
    controller.abort(); clearInterval(timer); windows.delete(modal);
    window.removeEventListener('harness-account-changed', closeAccount);
    window.removeEventListener('storage', closeAccount);
  } });
  windows.add(modal);
  window.addEventListener('harness-account-changed', closeAccount);
  window.addEventListener('storage', closeAccount);
  const work = async (fn, background = false) => {
    if (!background) error.hidden = true;
    try { return await fn(); }
    catch (e) { if (valid() && e.name !== 'AbortError') { error.textContent = e.message; error.hidden = false; } }
  };
  const call = async (path, options = {}) => {
    if (!valid()) throw new DOMException('Closed', 'AbortError');
    const data = await request(path, { ...options, signal: controller.signal });
    if (!valid()) throw new DOMException('Closed', 'AbortError');
    return data;
  };
  const button = (title, fn) => {
    const node = buttons(title, async () => {
      node.disabled = true;
      await work(fn);
      if (valid()) { node.disabled = false; node.dispatchEvent(new Event('mcp-action-complete', { bubbles: true })); }
    });
    return node;
  };
  const poll = fn => { clearInterval(timer); let busy = false; timer = setInterval(async () => {
    if (!valid() || document.visibilityState !== 'visible' || busy) return;
    busy = true; try { await work(fn, true); } finally { busy = false; }
  }, 4000); };
  return { ...modal, body, call, work, button, poll, valid, signal: controller.signal };
}

export function openMcp({ user, onAttach, initial = 'Input requests', container = null, hideNav = false } = {}) {
  const s = surface('Connectors', container), nav = h('div', { class: 'life-actions', 'aria-label': 'Connector views', hidden: hideNav });
  const content = h('div', { class: 'mcp-panel' });
  s.body.append(hideNav ? '' : note('Tasks, requests and resources from your connected servers.'), nav, content);
  let current, version = 0, rows = [], cursor = null, busy = false;
  async function list(tab, append = false) {
    const turn = ++version;
    current = tab;
    for (const b of nav.children) b.setAttribute('aria-pressed', String(b.textContent === tab));
    if (!append) { rows = []; cursor = null; content.replaceChildren(note('Loading…')); }
    await s.work(async () => {
      const path = tab === 'Tasks' ? '/v1/mcp/tasks' : tab === 'Input requests' ? '/v1/mcp/elicitations' : tab === 'Approvals' ? '/v1/approvals' : tab === 'Files' ? '/v1/files' : '/v1/mcp/servers';
      const data = await s.call(path, { query: tab === 'Tasks' ? { limit: 50, ...(append ? cursor : {}) } : tab === 'Files' ? { limit: 200, ...(append ? cursor : {}) } : undefined });
      if (turn !== version) return;
      rows = append ? [...rows, ...data.data] : data.data || data.servers || [];
      cursor = tab === 'Files' ? (data.next_before ? { before: data.next_before } : null) : data.next_cursor;
      render();
    });
  }
  function render() {
    content.replaceChildren();
    if (current === 'Files') {
      const input = h('input', { type: 'file', 'aria-label': 'Import file into Burrow' });
      input.addEventListener('change', () => s.work(async () => {
        const file = input.files[0]; if (!file) return;
        input.disabled = true;
        try { await uploadFile(file, { opaque: true, signal: s.signal }); if (s.valid()) await list('Files'); }
        finally { input.disabled = false; }
      }));
      content.append(note('Imported files are stored privately without indexing. Sending them to a connector requires a separate approval.'), input);
    }
    if (current === 'Connectors') content.append(s.button('Add connector', () => addConnector(user, () => list(current))));
    if (!rows.length) content.append(current === 'Approvals' ? emptyState({ icon: 'check', title: 'Nothing to approve', text: 'When a connector wants to do something sensitive, Burrow asks you here first.' })
      : current === 'Input requests' ? emptyState({ icon: 'question', title: 'No questions', text: 'Connectors sometimes need a detail from you to finish a task. Their questions show up here.' })
      : note('Nothing here yet.'));
    for (const row of rows) {
      const item = h('section', { class: 'life-row' });
      if (current === 'Tasks') item.append(h('h3', { text: row.tool_name }), note(`${row.server_name} · ${row.status}`), s.button('Details', () => taskDetail(row.id)));
      else if (current === 'Input requests') item.append(h('h3', { text: row.server_name }), note(row.message), note(`Expires ${row.expires_at}`), s.button('Review request', () => elicitationDetail(row.elicitation_id, () => list(current))));
      else if (current === 'Approvals') item.append(h('h3', { text: row.summary || row.tool }), pre(row.arguments), h('div', { class: 'button-pair' }, ...['approve', 'deny'].map(decision => s.button(decision === 'approve' ? 'Approve once' : 'Deny', async () => {
        await s.call(`/v1/runs/${row.run_id}/approvals/${row.approval_id}`, { method: 'POST', body: { decision } }); await list(current);
      }))));
      else if (current === 'Skills') item.append(h('h3', { text: row.name }), note(`${row.transport} · ${row.scope}`), s.button('Browse skills', () => skillList(row)));
      else if (current === 'Files') {
        item.append(h('h3', { text: row.name }), note(`${row.kind} · ${row.size_bytes} bytes · ${row.status}`), actions(
          s.button('Details', () => fileDetail(row.id)),
          s.button('Download', async () => saveFile(s, row)),
          onAttach && row.status === 'ready' ? s.button('Attach to chat', () => { onAttach(row); s.close(); }) : null,
          s.button('Delete…', () => confirmDelete('Delete file?', row.name, async () => { await s.call(`/v1/files/${row.id}`, { method: 'DELETE' }); await list(current); })),
        ));
      } else {
        const editable = user?.role === 'admin' || row.scope === 'mine';
        item.append(h('div', {}, h('h3', { text: row.name }), note(`${row.scope} · ${row.transport} · ${row.enabled ? 'Enabled' : 'Disabled'} · ${row.tools?.length || 0} tools`), row.last_error ? note('Connection error. Refresh or inspect configuration.') : null,
          actions(s.button('Refresh', async () => { await s.call(`/v1/mcp/servers/${row.id}/refresh`, { method: 'POST' }); await list(current); }),
            editable ? s.button(row.enabled ? 'Disable' : 'Enable', async () => { await s.call(`/v1/mcp/servers/${row.id}`, { method: 'PATCH', body: { enabled: !row.enabled } }); await list(current); }) : null,
            row.scope === 'mine' ? s.button('Projects', () => openIntegrationScope('mcp', row.id, row.name)) : null,
            editable ? s.button('Configuration', () => { const detail = surface(row.name); detail.body.append(note('Configuration is visible only to its owner and administrators.'), pre({ transport: row.transport, url: row.url, command: row.command, header_names: row.headers })); }) : null,
            editable ? s.button('Delete…', () => confirmDelete('Delete connector?', row.name, async () => { await s.call(`/v1/mcp/servers/${row.id}`, { method: 'DELETE' }); await list(current); })) : null)));
      }
      content.append(item);
    }
    if (cursor) content.append(s.button('Load more', () => list(current, true)));
  }
  for (const tab of ['Input requests', 'Approvals', 'Tasks', 'Skills', 'Files', 'Connectors']) nav.append(s.button(tab, () => list(tab)));
  s.poll(async () => {
    if (busy || content.contains(document.activeElement) || !['Tasks', 'Input requests'].includes(current) || (current === 'Tasks' && !rows.some(activeTask))) return;
    // Refresh only visible status text, retaining the loaded page and its cursor.
    busy = true;
    try {
      if (current === 'Input requests') { const data = await s.call('/v1/mcp/elicitations'); if (current === 'Input requests') { rows = data.data; render(); } }
      else { const turn = version; const updated = await Promise.all(rows.map(r => activeTask(r) ? s.call(`/v1/mcp/tasks/${r.id}`) : r)); if (turn === version) { rows = updated; render(); } }
    } finally { busy = false; }
  });
  list(initial);
}

function confirmDelete(title, name, action) {
  const s = surface(title);
  s.body.append(note(name), s.button('Delete', async () => { await action(); if (s.valid()) s.close(); }), buttons('Keep', () => s.close()));
}

function taskDetail(id) {
  const s = surface('Connector task'); let row;
  const load = async () => {
    row = await s.call(`/v1/mcp/tasks/${id}`);
    const result = await s.call(`/v1/mcp/tasks/${id}/result`);
    s.body.replaceChildren(h('div', { class: 'mcp-panel' }, origin(row), h('h3', { text: row.tool_name }), note(`Status: ${row.status}`),
      note(row.status_message || ''), note(`Run: ${row.run_id || '—'} · Conversation: ${row.conversation_id || '—'}`),
      note(`Expires: ${row.expires_at || '—'}`), row.error ? pre(row.error) : null,
      h('h3', { text: result.result_truncated ? 'Result preview — truncated' : 'Result' }),
      pre(result.result ?? result.result_preview ?? 'No result yet.'),
      activeTask(row) && row.status !== 'cancel_requested' ? s.button('Request cancellation', async () => {
        await s.call(`/v1/mcp/tasks/${id}/cancel`, { method: 'POST' }); await load();
      }) : note(row.status === 'cancel_requested' ? 'Cancellation requested; waiting for connector confirmation.' : '')));
  };
  s.work(load); s.poll(async () => { if (row && activeTask(row)) await load(); });
}

function elicitationDetail(id, changed) {
  const s = surface('Input request'); let row, draft, schemaFields, posting = false;
  const heading = h('div'), form = h('form', { class: 'mcp-panel', novalidate: true }), status = note('Loading…');
  s.body.append(heading, status, form);
  const controls = [], fieldErrors = new Map();
  form.addEventListener('mcp-action-complete', () => sync());
  let accept, decline, cancel;
  function sync() {
    const pending = row && isPending(row);
    status.textContent = row ? `${pending ? row.status : row.status === 'pending' ? 'expired' : row.status} · Expires ${row.expires_at}` : 'Loading…';
    for (const c of controls) c.disabled = !pending || posting;
    if (accept) accept.disabled = !pending || posting || (row.mode === 'form' && !schemaFields);
    if (decline) decline.disabled = !pending || posting;
    if (cancel) cancel.disabled = !pending || posting;
  }
  async function answer(action) {
    if (!isPending(row) || posting) return;
    const body = { action };
    if (action === 'accept' && row.mode === 'form') {
      const checked = answerContent(row.schema, draft);
      for (const [name, node] of fieldErrors) node.textContent = checked.errors[name] || '';
      if (Object.keys(checked.errors).length) { form.querySelector('[role=alert]:not(:empty)')?.scrollIntoView({ block: 'nearest' }); return; }
      body.content = checked.content;
    }
    posting = true; sync();
    try {
      // Fetch current state before posting; server still arbitrates concurrent responses.
      row = await s.call(`/v1/mcp/elicitations/${id}`);
      if (!isPending(row)) return;
      await s.call(`/v1/mcp/elicitations/${id}/answer`, { method: 'POST', body });
      row = await s.call(`/v1/mcp/elicitations/${id}`); changed?.();
    } finally { posting = false; sync(); }
  }
  s.work(async () => {
    row = await s.call(`/v1/mcp/elicitations/${id}`);
    heading.append(origin(row), h('p', { class: 'life-text', text: row.message }));
    if (row.mode === 'url') {
      const url = safeRequestURL(row.url);
      form.append(note('Open this request only if you recognize the connector. Opening the page does not accept or complete this request.'),
        url ? h('a', { class: 'btn', href: url, target: '_blank', rel: 'noopener noreferrer', text: 'Open connector request' }) : note('This request has an unsupported or unsafe URL.'));
    } else if (row.mode === 'form') {
      try { schemaFields = fields(row.schema); draft = initialDraft(row.schema); }
      catch (e) { form.append(note(e.message)); }
      for (const f of schemaFields || []) {
        const d = draft[f.name], group = h('fieldset', { class: 'mcp-field' }, h('legend', { text: `${f.title || f.name}${f.required ? ' (required)' : ' (optional)'}` }));
        if (f.description) group.append(note(f.description));
        if (!f.required) {
          const include = h('input', { type: 'checkbox' }); include.checked = d.included;
          include.addEventListener('change', () => { d.included = include.checked; }); controls.push(include);
          group.append(h('label', { class: 'life-checkbox' }, include, 'Include an answer'));
        }
        let input;
        if (f.type === 'boolean') {
          input = h('input', { type: 'checkbox' }); input.checked = d.value;
          input.addEventListener('change', () => { d.value = input.checked; });
          group.append(h('label', { class: 'life-checkbox' }, input, f.title || f.name));
        } else if (f.type === 'array') {
          for (const option of choices(f.items)) {
            const check = h('input', { type: 'checkbox' }); check.checked = d.value.includes(option.value);
            check.addEventListener('change', () => { d.value = check.checked ? [...d.value, option.value] : d.value.filter(v => v !== option.value); });
            controls.push(check); group.append(h('label', { class: 'life-checkbox' }, check, option.label));
          }
        } else {
          input = choices(f).length ? h('select', {}, h('option', { value: '', text: 'Choose…' }), ...choices(f).map(o => h('option', { value: o.value, text: o.label })))
            : h('input', { type: 'text', inputmode: ['number', 'integer'].includes(f.type) ? 'decimal' : 'text', autocomplete: 'off' });
          input.value = d.value; input.addEventListener('input', () => { d.value = input.value; });
          group.append(label(f.title || f.name, input));
        }
        if (input) controls.push(input);
        const error = h('p', { role: 'alert', class: 'mcp-field-error' }); fieldErrors.set(f.name, error); group.append(error);
        if (f.minimum !== undefined || f.maximum !== undefined) group.append(note(`Range: ${f.minimum ?? 'no minimum'} to ${f.maximum ?? 'no maximum'}`));
        if (f.format) group.append(note(`Format: ${f.format}`));
        form.append(group);
      }
    } else form.append(note('Unsupported request mode.'));
    accept = s.button(row.mode === 'url' ? 'Accept request' : 'Submit answers', () => answer('accept'));
    decline = s.button('Decline', () => answer('decline')); cancel = s.button('Cancel request', () => answer('cancel'));
    if (!['url', 'form'].includes(row.mode)) accept.hidden = true;
    form.append(actions(accept, decline, cancel));
    form.addEventListener('submit', e => { e.preventDefault(); }); sync();
  });
  s.poll(async () => { if (!row || posting) return; sync(); if (row.status === 'pending') { row = await s.call(`/v1/mcp/elicitations/${id}`); sync(); } });
}

function skillList(server) {
  const s = surface(`${server.name} skills`); let cursor = null, rows = [];
  const load = async () => {
    const data = await s.call(`/v1/mcp/servers/${server.id}/skills`, { query: { cursor } });
    rows.push(...data.data); cursor = data.next_cursor;
    s.body.replaceChildren(origin(data), note(data.supported ? 'Reading a skill does not install it or grant permission to execute it.' : 'This connector does not support remote skills.'));
    for (const skill of rows) s.body.append(h('section', { class: 'life-row' }, h('h3', { text: skill.name }), note(skill.description),
      s.button('Read skill', () => skillRead(server, skill)), ...((skill.resources || []).map(r => s.button(`Read ${r.uri}`, () => skillRead(server, skill, r.uri))))));
    if (cursor) s.body.append(s.button('Load more', load));
  }; s.work(load);
}
function skillRead(server, skill, resource) {
  const s = surface(skill.name);
  s.work(async () => { const data = await s.call(`/v1/mcp/servers/${server.id}/skills/read`, { query: { uri: skill.uri, resource } }); s.body.append(origin(data), note('Verified resource · External guidance · Read only'), pre(data.content)); });
}
function fileDetail(id) { const s = surface('File details'); s.work(async () => s.body.append(pre(await s.call(`/v1/files/${id}`)))); }
async function saveFile(s, row) {
  const blob = await downloadFile(row.id, { signal: s.signal }); if (!s.valid()) return;
  const url = URL.createObjectURL(blob), a = h('a', { href: url, download: row.name.replace(/[\\/\x00-\x1f\x7f]/g, '_') || 'download' });
  a.click(); setTimeout(() => URL.revokeObjectURL(url), 1000);
}
function addConnector(user, changed) {
  const s = surface('Add connector'), form = h('form', { class: 'mcp-panel' });
  const name = h('input', { required: true, pattern: '[a-z0-9_]{1,32}' }), endpoint = h('input', { required: true });
  const transport = h('select', {}, h('option', { value: 'http', text: 'HTTPS URL' }), h('option', { value: 'stdio', text: 'Command in sandbox' }));
  const header = h('input', { placeholder: 'Authorization' }), reference = h('input', { placeholder: 'Bearer {{secret:NAME}}' });
  const scope = h('select', {}, h('option', { value: 'mine', text: 'Just me' }), user?.role === 'admin' ? h('option', { value: 'global', text: 'Everyone' }) : null);
  const error = h('p', { role: 'alert' }), submit = h('button', { type: 'submit', class: 'btn', text: 'Add connector' });
  form.append(label('Name', name), label('Transport', transport), label('URL or sandbox command', endpoint), label('Header name (optional)', header), label('Header secret reference (optional)', reference), note('Use a saved secret reference such as Bearer {{secret:NAME}}. Manage saved secrets in Settings.'), label('Scope', scope), error, submit);
  form.addEventListener('submit', e => { e.preventDefault(); s.work(async () => {
    error.textContent = '';
    if (reference.value && !/\{\{secret:[^{}]+\}\}/.test(reference.value)) { error.textContent = 'Use a saved secret reference, not a token value.'; return; }
    if (Boolean(header.value.trim()) !== Boolean(reference.value.trim())) { error.textContent = 'Provide both header name and secret reference.'; return; }
    submit.disabled = true;
    try { await s.call('/v1/mcp/servers', { method: 'POST', body: { name: name.value, transport: transport.value, [transport.value === 'http' ? 'url' : 'command']: endpoint.value, scope: scope.value, ...(header.value ? { headers: { [header.value.trim()]: reference.value } } : {}) } }); changed(); s.close(); }
    finally { submit.disabled = false; }
  }); });
  s.body.append(form);
}
