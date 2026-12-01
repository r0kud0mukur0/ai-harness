// Settings sections for sandbox egress, secrets and MCP servers.
import { request } from './api.js';
import { h, toast, confirmDialog, formatDate } from './ui.js';

export async function sandboxSections(user) {
  const isAdmin = user?.role === 'admin';
  let info = null;
  try {
    info = await request('/v1/sandbox');
  } catch {
    // Let the sections below show the error.
  }
  if (info && info.available === false) {
    return [unavailableSection(), mcpSection(isAdmin)];
  }
  const sections = [sandboxSection(info), egressSection(user, isAdmin, info)];
  if (info?.secrets) sections.push(secretsSection());
  sections.push(mcpSection(isAdmin));
  return sections;
}

function section(title) { return h('section', { class: 'settings-section' }, h('h3', { text: title })); }
function loading() { return h('p', { class: 'muted small', text: 'Loading…' }); }
function errorLine(error) { return h('p', { class: 'muted small', text: error?.message || "Can't reach the server" }); }
function unavailableSection() {
  return h('section', { class: 'settings-section' },
    h('h3', { text: 'Sandbox' }),
    h('p', { class: 'muted small', text: 'Sandboxes are not enabled on this server.' }),
  );
}
function sandboxSection(info) {
  const node = section('Sandbox');
  if (info) {
    node.append(sandboxInfo(info));
    return node;
  }
  const placeholder = loading();
  node.append(placeholder);
  (async () => {
    try {
      const fetched = await request('/v1/sandbox');
      if (fetched && fetched.available === false) {
        placeholder.replaceWith(h('p', { class: 'muted small', text: 'Sandboxes are not enabled on this server.' }));
        return;
      }
      placeholder.replaceWith(sandboxInfo(fetched || {}));
    } catch (error) {
      placeholder.replaceWith(errorLine(error));
      toast(error.message || "Can't reach the server");
    }
  })();
  return node;
}
function sandboxInfo(info) {
  const mode = info?.egress?.mode === 'denylist'
    ? 'Your sandbox can reach any public site except blocked ones'
    : 'Your sandbox can reach only the sites on the allow list';
  return h('div', {},
    h('p', { class: 'muted small', text: info?.allowed ? 'Your sandbox is enabled.' : 'Your sandbox is not enabled.' }),
    h('p', { class: 'muted small', text: mode }),
    h('p', { class: 'muted small', text: 'Your home network is never reachable from the sandbox.' }),
  );
}

function egressSection(user, isAdmin, info) {
  const node = section('Sandbox internet access');
  const content = h('div', {}, loading());
  let currentInfo = info || null;
  async function load() {
    content.replaceChildren(loading());
    try {
      const tasks = [request('/v1/sandbox/egress/rules')];
      if (!currentInfo) tasks.push(request('/v1/sandbox'));
      const [rules, fetched] = await Promise.all(tasks);
      if (fetched) currentInfo = fetched;
      render(rules);
    } catch (error) {
      content.replaceChildren(errorLine(error));
      toast(error.message || "Can't reach the server");
    }
  }
  function render(rules) {
    const global = Array.isArray(rules?.global) ? rules.global : [];
    const mine = Array.isArray(rules?.mine) ? rules.mine : [];
    const nodes = [
      h('p', { class: 'muted small', text: rules?.mode === 'denylist' ? 'Mode: block list' : 'Mode: allow list' }),
      h('p', { class: 'muted small', text: 'Everyone (set by an admin)' }),
    ];
    if (!global.length) nodes.push(h('p', { class: 'muted small', text: 'No rules.' }));
    else for (const rule of global) nodes.push(ruleRow(rule, isAdmin, () => removeRule(rule)));
    nodes.push(h('p', { class: 'muted small', text: 'Yours' }));
    if (!mine.length) nodes.push(h('p', { class: 'muted small', text: 'No rules of your own.' }));
    else for (const rule of mine) nodes.push(ruleRow(rule, true, () => removeRule(rule)));
    if (isAdmin || currentInfo?.egress?.user_rules) nodes.push(addRuleForm());
    content.replaceChildren(...nodes);
  }
  async function removeRule(rule) {
    try {
      await request(`/v1/sandbox/egress/rules/${encodeURIComponent(rule.id)}`, { method: 'DELETE' });
      await load();
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }
  function addRuleForm() {
    const form = h('form', { class: 'settings-form' });
    const pattern = h('input', { type: 'text', placeholder: 'example.com or *.example.com', required: true });
    const action = h('select', {},
      h('option', { value: 'allow', text: 'Allow' }),
      h('option', { value: 'deny', text: 'Block' }),
    );
    const scope = isAdmin ? h('select', {},
      h('option', { value: 'mine', text: 'Just me' }),
      h('option', { value: 'global', text: 'Everyone' }),
    ) : null;
    form.append(
      h('label', { class: 'field' }, h('span', { text: 'Pattern' }), pattern),
      h('label', { class: 'field' }, h('span', { text: 'Action' }), action),
      scope ? h('label', { class: 'field' }, h('span', { text: 'Scope' }), scope) : null,
      h('button', { class: 'btn', type: 'submit', text: 'Add rule' }),
    );
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const value = pattern.value.trim();
      if (!value) return;
      try {
        await request('/v1/sandbox/egress/rules', {
          method: 'POST',
          body: { pattern: value, action: action.value, scope: scope ? scope.value : 'mine' },
        });
        pattern.value = '';
        await load();
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    });
    return form;
  }
  node.append(content, egressLogDetails());
  load();
  return node;
}
function ruleRow(rule, canRemove, onRemove) {
  const remove = h('button', { class: 'btn', type: 'button', text: 'Remove' });
  remove.addEventListener('click', onRemove);
  return h('div', { class: 'device' },
    h('div', { class: 'device-info' },
      h('div', { class: 'device-label', text: rule.pattern }),
      h('div', { class: 'device-meta', text: rule.action === 'allow' ? 'allowed' : 'blocked' }),
    ),
    canRemove ? remove : null,
  );
}
function egressLogDetails() {
  const refresh = h('button', { class: 'btn', type: 'button', text: 'Refresh' });
  const body = h('div', {});
  const details = h('details', { class: 'thinking' },
    h('summary', { text: 'Recent requests' }),
    h('div', { class: 'thinking-body' }, refresh, body),
  );
  let loaded = false;
  const loadLog = async () => {
    body.replaceChildren(loading());
    try {
      const result = await request('/v1/sandbox/egress/log?limit=100');
      const entries = Array.isArray(result?.entries) ? result.entries : [];
      if (!entries.length) {
        body.replaceChildren(h('p', { class: 'muted small', text: 'No recent requests.' }));
        return;
      }
      body.replaceChildren(h('div', { class: 'table-wrap answer' }, logTable(entries)));
    } catch (error) {
      body.replaceChildren(errorLine(error));
      toast(error.message || "Can't reach the server");
    }
  };
  details.addEventListener('toggle', () => {
    if (details.open && !loaded) {
      loaded = true;
      loadLog();
    }
  });
  refresh.addEventListener('click', () => {
    loaded = true;
    loadLog();
  });
  return details;
}
function logTable(entries) {
  const head = h('tr', {}, ...['Time', 'Method', 'Host', 'Decision', 'Down'].map((label) => h('th', { text: label })));
  const rows = entries.map((entry) => h('tr', {},
    h('td', { text: formatDate(entry.at) }),
    h('td', { text: entry.method || '' }),
    h('td', { text: `${entry.host || ''}:${entry.port ?? ''}` }),
    h('td', { text: entry.decision === 'denied' ? `denied — ${entry.reason || ''}` : (entry.decision || '') }),
    h('td', { text: humanBytes(entry.bytes_down) }),
  ));
  return h('table', {}, h('thead', {}, head), h('tbody', {}, ...rows));
}
function humanBytes(value) {
  const bytes = Number(value) || 0;
  if (bytes < 1024) return `${bytes} B`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let size = bytes / 1024;
  let index = 0;
  while (size >= 1024 && index < units.length - 1) {
    size /= 1024;
    index += 1;
  }
  return `${size >= 10 ? Math.round(size) : size.toFixed(1)} ${units[index]}`;
}

function secretsSection() {
  const node = section('Secrets for sandbox tools');
  node.append(h('p', { class: 'muted small', text: 'Secrets are never copied into the sandbox. Write {{secret:NAME}} in a request header; the Burrow proxy fills it in only for the hosts you list, and only for http:// URLs sent through the proxy (it upgrades them to HTTPS).' }));
  const content = h('div', {}, loading());
  node.append(content);
  async function load() {
    content.replaceChildren(loading());
    try {
      const result = await request('/v1/me/secrets');
      const list = Array.isArray(result?.secrets) ? result.secrets : [];
      if (!list.length) {
        content.replaceChildren(h('p', { class: 'muted small', text: 'No secrets yet.' }));
        return;
      }
      content.replaceChildren(...list.map((secret) => secretRow(secret, load)));
    } catch (error) {
      content.replaceChildren(errorLine(error));
      toast(error.message || "Can't reach the server");
    }
  }
  node.append(secretsForm(load));
  load();
  return node;
}
function secretRow(secret, reload) {
  const remove = h('button', { class: 'btn', type: 'button', text: 'Delete' });
  remove.addEventListener('click', async () => {
    const ok = await confirmDialog({ title: 'Delete secret?', message: `Delete ${secret.name}?`, confirmLabel: 'Delete' });
    if (!ok) return;
    try {
      await request(`/v1/me/secrets/${encodeURIComponent(secret.name)}`, { method: 'DELETE' });
      await reload();
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  });
  const hosts = Array.isArray(secret.hosts) ? secret.hosts.join(', ') : '';
  return h('div', { class: 'device' },
    h('div', { class: 'device-info' },
      h('div', { class: 'device-label', text: secret.name }),
      h('div', { class: 'device-meta', text: `${hosts || 'No hosts'} · updated ${formatDate(secret.updated_at)}` }),
    ),
    remove,
  );
}
function secretsForm(reload) {
  const form = h('form', { class: 'settings-form' });
  const name = h('input', { type: 'text', pattern: '[A-Za-z0-9_]{1,64}', required: true, placeholder: 'OPENAI_API_KEY' });
  const value = h('input', { type: 'password', autocomplete: 'off', required: true });
  const hosts = h('input', { type: 'text', required: true, placeholder: 'api.openai.com, *.openai.com' });
  form.append(
    h('label', { class: 'field' }, h('span', { text: 'Name' }), name),
    h('label', { class: 'field' }, h('span', { text: 'Value' }), value),
    h('label', { class: 'field' }, h('span', { text: 'Hosts' }), hosts),
    h('button', { class: 'btn', type: 'submit', text: 'Save secret' }),
  );
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    const secretName = name.value.trim();
    const hostList = hosts.value.split(',').map((part) => part.trim()).filter(Boolean);
    if (!secretName || !hostList.length) return;
    try {
      await request(`/v1/me/secrets/${encodeURIComponent(secretName)}`, {
        method: 'PUT',
        body: { value: value.value, hosts: hostList },
      });
      value.value = '';
      await reload();
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  });
  return form;
}

function mcpSection(isAdmin) {
  const node = section('MCP servers');
  node.append(h('p', { class: 'muted small', text: 'Tools from these servers are offered to the assistant in your chats. Command servers run inside your sandbox; URL servers are called from the Burrow server.' }));
  const content = h('div', {}, loading());
  node.append(content);
  async function load() {
    content.replaceChildren(loading());
    try {
      const [result, catalog] = await Promise.all([
        request('/v1/mcp/servers'),
        request('/v1/mcp/catalog').catch(() => ({ data: [] })),
      ]);
      const servers = Array.isArray(result?.servers) ? result.servers : [];
      const signin = !!result?.signin_available;
      const names = new Set(servers.map((s) => s.name));
      const addable = (catalog?.data || []).filter((e) => !names.has(e.id));
      content.replaceChildren(
        ...(servers.length ? servers.map((server) => serverRow(server, isAdmin, load, signin)) : [h('p', { class: 'muted small', text: 'No connectors yet.' })]),
        ...(addable.length ? [h('h3', { class: 'sub', text: 'Add a connector' }), ...addable.map((entry) => catalogRow(entry, signin, load))] : []),
      );
    } catch (error) {
      content.replaceChildren(errorLine(error));
      toast(error.message || "Can't reach the server");
    }
  }
  node.append(mcpForm(isAdmin, load));
  load();
  return node;
}
/** What a connector needs, in words a person can act on. */
export function connectorHealth(server, signinAvailable) {
  if (!server.enabled) return { label: 'Turned off', tone: 'muted', action: null };
  const err = server.last_error || '';
  const mine = server.scope === 'mine';
  const tools = (server.tools || []).length;
  if (server.account?.connected) return err ? { label: 'Sign in again', tone: 'warn', action: mine ? 'signin' : null } : { label: `Connected · ${tools} tools`, tone: 'ok', action: null };
  if (!err) return server.checked_at ? { label: `Connected · ${tools} tools`, tone: 'ok', action: null } : { label: 'Checking…', tone: 'muted', action: null };
  if (err.includes('no secret named')) return { label: 'Needs an API key', tone: 'warn', action: null };
  if (server.transport === 'http' && mine && !(server.headers || []).length && signinAvailable) return { label: 'Sign in needed', tone: 'warn', action: 'signin' };
  return { label: "Can't connect", tone: 'error', action: null };
}

async function startSignIn(id) {
  // Open the window first so the browser does not block it as a pop-up.
  const win = window.open('', '_blank');
  try {
    const { url } = await request(`/v1/mcp/servers/${encodeURIComponent(id)}/signin`, { method: 'POST' });
    if (win) { win.opener = null; win.location.href = url; } else window.location.assign(url);
  } catch (error) {
    win?.close();
    toast(error.message || "Can't start sign-in");
  }
}

function catalogRow(entry, signin, reload) {
  const oauth = entry.auth === 'oauth';
  const key = entry.auth.startsWith('key:') ? entry.auth.slice(4) : null;
  const button = h('button', { class: 'btn small', type: 'button', text: oauth ? 'Connect' : 'Add', disabled: oauth && !signin });
  button.addEventListener('click', async () => {
    if (key) {
      toast(`Save the API key as a secret for ${new URL(entry.url).host} above, then add ${entry.name} below with the header ${key}: {{secret:NAME}}.`);
      return;
    }
    button.disabled = true;
    try {
      const server = await request('/v1/mcp/servers', { method: 'POST', body: { name: entry.id, transport: 'http', url: entry.url } });
      if (oauth && !server.account?.connected) await startSignIn(server.id);
      await reload();
    } catch (error) {
      button.disabled = false;
      toast(error.message || "Can't reach the server");
    }
  });
  return h('div', { class: 'device' },
    h('div', { class: 'device-info' },
      h('div', { class: 'device-label', text: entry.name }),
      h('div', { class: 'muted small', text: entry.description }),
    ),
    h('div', { class: 'settings-row' }, button),
  );
}

function serverRow(server, isAdmin, reload, signin = false) {
  const endpoint = server.transport === 'http' ? (server.url || '') : (server.command || '');
  const transportLabel = server.transport === 'http' ? 'URL' : 'Command';
  const canDelete = isAdmin || server.scope === 'mine';
  const canEdit = canDelete;
  const enabled = h('input', { type: 'checkbox' });
  enabled.checked = !!server.enabled;
  enabled.addEventListener('change', async () => {
    try {
      await request(`/v1/mcp/servers/${encodeURIComponent(server.id)}`, { method: 'PATCH', body: { enabled: enabled.checked } });
      await reload();
    } catch (error) {
      enabled.checked = !!server.enabled;
      toast(error.message || "Can't reach the server");
    }
  });
  const refresh = h('button', { class: 'btn', type: 'button', text: 'Refresh' });
  refresh.addEventListener('click', async () => {
    try {
      await request(`/v1/mcp/servers/${encodeURIComponent(server.id)}/refresh`, { method: 'POST' });
      await reload();
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  });
  const remove = h('button', { class: 'btn', type: 'button', text: 'Delete' });
  remove.addEventListener('click', async () => {
    const ok = await confirmDialog({ title: 'Delete MCP server?', message: `Delete ${server.name}?`, confirmLabel: 'Delete' });
    if (!ok) return;
    try {
      await request(`/v1/mcp/servers/${encodeURIComponent(server.id)}`, { method: 'DELETE' });
      await reload();
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  });
  const tools = Array.isArray(server.tools) ? server.tools : [];
  const health = connectorHealth(server, signin);
  const detail = h('div', {},
    h('span', { class: `chip${health.tone === 'ok' ? '' : ' chip-pending'}`, text: health.label }),
    server.last_error && canEdit ? h('details', { class: 'muted small' }, h('summary', { text: 'Last error' }), h('code', { text: server.last_error })) : null,
    !server.last_error && tools.length ? h('div', { class: 'muted small', text: toolsLine(tools) }) : null,
  );
  const signInButton = server.scope === 'mine' && server.transport === 'http' && (health.action === 'signin' || server.account)
    ? h('button', { class: 'btn', type: 'button', text: server.account?.connected ? 'Sign in again' : 'Sign in', onclick: () => startSignIn(server.id) })
    : null;
  const signOutButton = server.scope === 'mine' && server.account
    ? h('button', { class: 'btn', type: 'button', text: 'Sign out', onclick: async () => {
      try { await request(`/v1/mcp/servers/${encodeURIComponent(server.id)}/signin`, { method: 'DELETE' }); await reload(); } catch (error) { toast(error.message || "Can't reach the server"); }
    } })
    : null;
  return h('div', { class: 'device' },
    h('div', { class: 'device-info' },
      h('div', { class: 'device-label' },
        h('span', { text: server.name }),
        ' ',
        h('span', { class: 'muted small', text: server.scope === 'global' ? 'everyone' : 'mine' }),
      ),
      canEdit ? h('details', { class: 'device-meta' }, h('summary', { text: 'Configuration' }), h('span', { text: `${transportLabel}: ` }), h('code', { text: endpoint }))
        : h('div', { class: 'device-meta', text: transportLabel }),
      detail,
    ),
    h('div', { class: 'settings-row' },
      canEdit ? h('label', { class: 'toggle' }, enabled, 'Enabled') : null,
      signInButton,
      signOutButton,
      refresh,
      canDelete ? remove : null,
    ),
  );
}

function mcpForm(isAdmin, reload) {
  const form = h('form', { class: 'settings-form' });
  const name = h('input', { type: 'text', pattern: '[a-z0-9_]{1,32}', required: true, placeholder: 'my_server' });
  const transport = h('select', {},
    h('option', { value: 'http', text: 'URL' }),
    h('option', { value: 'stdio', text: 'Command in sandbox' }),
  );
  const url = h('input', { type: 'text', placeholder: 'https://example.com/mcp', required: true });
  const command = h('input', { type: 'text', placeholder: 'python3 /workspace/mcp/server.py' });
  const headers = h('input', { type: 'text', placeholder: 'Authorization: Bearer {{secret:NAME}}' });
  const scope = isAdmin ? h('select', {},
    h('option', { value: 'mine', text: 'Just me' }),
    h('option', { value: 'global', text: 'Everyone' }),
  ) : null;
  const urlField = h('label', { class: 'field' }, h('span', { text: 'URL' }), url);
  const commandField = h('label', { class: 'field', hidden: true }, h('span', { text: 'Command' }), command);
  const sync = () => {
    const isHttp = transport.value === 'http';
    urlField.hidden = !isHttp;
    commandField.hidden = isHttp;
    url.required = isHttp;
    command.required = !isHttp;
  };
  transport.addEventListener('change', sync);
  sync();
  form.append(
    h('label', { class: 'field' }, h('span', { text: 'Name' }), name, h('div', { class: 'muted small', text: 'lowercase letters, digits, _' })),
    h('label', { class: 'field' }, h('span', { text: 'Transport' }), transport),
    urlField,
    commandField,
    h('label', { class: 'field' }, h('span', { text: 'Headers (optional)' }), headers),
    scope ? h('label', { class: 'field' }, h('span', { text: 'Scope' }), scope) : null,
    h('button', { class: 'btn', type: 'submit', text: 'Add server' }),
  );
  const button = form.querySelector('button');
  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    const headerText = headers.value.trim();
    let headerMap = null;
    if (headerText) {
      if (!/\{\{secret:[^{}]+\}\}/.test(headerText)) {
        toast('Use a saved secret reference, such as Authorization: Bearer {{secret:NAME}}.');
        return;
      }
      const colon = headerText.indexOf(':');
      if (colon === -1) {
        toast('Headers look like Name: value.');
        return;
      }
      const key = headerText.slice(0, colon).trim();
      if (!key) {
        toast('Headers look like Name: value.');
        return;
      }
      headerMap = { [key]: headerText.slice(colon + 1).trim() };
    }
    const body = { name: name.value.trim(), transport: transport.value };
    if (transport.value === 'http') body.url = url.value.trim();
    else body.command = command.value.trim();
    if (headerMap) body.headers = headerMap;
    if (scope) body.scope = scope.value;
    button.disabled = true;
    button.textContent = 'Connecting…';
    try {
      await request('/v1/mcp/servers', { method: 'POST', body });
      button.textContent = 'Add server';
      button.disabled = false;
      form.reset();
      sync();
      await reload();
    } catch (error) {
      button.textContent = 'Add server';
      button.disabled = false;
      toast(error.message || "Can't reach the server");
    }
  });
  return form;
}
function truncate(value, max = 60) { const text = String(value || ''); return text.length > max ? `${text.slice(0, max)}…` : text; }
function toolsLine(tools) {
  if (!tools.length) return '0 tools';
  const names = tools.slice(0, 8).map((tool) => tool.name).filter(Boolean);
  const more = tools.length > 8 ? ', …' : '';
  return `${tools.length} tools: ${names.join(', ')}${more}`;
}

// Pieces the Integrations destination shows on their own pages.
export { sandboxSection, egressSection, secretsSection, mcpSection };

/** The connector catalog as a grid of cards (Integrations → Browse). */
export function catalogGrid(container, { onAdded } = {}) {
  container.replaceChildren(loading());
  const load = async () => {
    try {
      const [result, catalog] = await Promise.all([request('/v1/mcp/servers'), request('/v1/mcp/catalog').catch(() => ({ data: [] }))]);
      const servers = Array.isArray(result?.servers) ? result.servers : [];
      const names = new Set(servers.map((s) => s.name));
      const entries = catalog?.data || [];
      const signin = !!result?.signin_available;
      if (!entries.length) { container.replaceChildren(h('p', { class: 'muted', text: 'This server has no integration catalog yet. Add a connector by address under Connected.' })); return; }
      container.replaceChildren(h('div', { class: 'catalog-grid' }, ...entries.map((entry) => {
        const card = catalogRow(entry, signin, async () => { await load(); onAdded?.(); });
        card.className = 'catalog-card';
        if (names.has(entry.id)) card.querySelector('button').replaceWith(h('span', { class: 'status-chip tone-ok', text: 'Added' }));
        return card;
      })));
    } catch (error) { container.replaceChildren(errorLine(error)); }
  };
  load();
}
