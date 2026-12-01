// Integrations: what is waiting on you, connected apps, the catalog, the
// work connectors do, and (under Advanced) network rules and secrets.
import { request, getToken } from './api.js';
import { h, pageFrame, navList, emptyState, mountView } from './ui.js';
import { openMcp } from './mcp.js';
import { mcpSection, catalogGrid, egressSection, secretsSection } from './sandbox-settings.js';

const SECTIONS = {
  approvals: { title: 'Approvals', mcp: 'Approvals' },
  questions: { title: 'Questions from connectors', mcp: 'Input requests' },
  connected: { title: 'Connected' },
  catalog: { title: 'Browse integrations' },
  tasks: { title: 'Background tasks', mcp: 'Tasks' },
  files: { title: 'Shared files', mcp: 'Files' },
  skills: { title: 'Skills from connectors', mcp: 'Skills' },
  network: { title: 'Network rules' },
  secrets: { title: 'Secrets' },
};

export function renderIntegrations(container, { user, onAttach, onCounts } = {}) {
  const account = getToken();
  let closed = false, current = '', counts = { approvals: 0, questions: 0, servers: null };
  const view = mountView({ container, title: 'Integrations', onClose: () => { closed = true; } });
  const frame = pageFrame({ title: 'Integrations', dest: 'integrations' });
  view.body.append(frame.root);
  const nav = h('div');
  frame.listBody.append(nav);

  function renderNav() {
    nav.replaceChildren(navList([
      { title: 'Waiting on you', items: [
        { id: 'approvals', href: '#/integrations/approvals', icon: 'hand', title: 'Approvals', subtitle: 'Actions a connector wants to take', count: counts.approvals || '', countTone: counts.approvals ? 'warn' : '' },
        { id: 'questions', href: '#/integrations/questions', icon: 'question', title: 'Questions from connectors', subtitle: 'Details a connector needs from you', count: counts.questions || '', countTone: counts.questions ? 'warn' : '' },
      ] },
      { title: 'Your integrations', items: [
        { id: 'connected', href: '#/integrations/connected', icon: 'integrations', title: 'Connected', subtitle: 'Apps Burrow can use, and adding your own', count: counts.servers ?? '' },
        { id: 'catalog', href: '#/integrations/catalog', icon: 'plus', title: 'Add integration', subtitle: 'Pick a service, sign in, and you’re done' },
      ] },
      { title: 'Activity', items: [
        { id: 'tasks', href: '#/integrations/tasks', icon: 'tasks', title: 'Background tasks', subtitle: 'Long-running work connectors are doing' },
        { id: 'files', href: '#/integrations/files', icon: 'files', title: 'Shared files', subtitle: 'Files connectors gave you or you imported' },
        { id: 'skills', href: '#/integrations/skills', icon: 'sparkles', title: 'Skills from connectors', subtitle: 'Instructions that come with a connector' },
      ] },
      { title: 'Advanced', items: [
        { id: 'network', href: '#/integrations/network', icon: 'globe', title: 'Network rules', subtitle: 'Which sites your sandbox may reach' },
        { id: 'secrets', href: '#/integrations/secrets', icon: 'key', title: 'Secrets', subtitle: 'API keys connectors and your sandbox can use' },
      ], footer: 'Burrow asks you before a connector does anything sensitive.' },
    ], current));
  }

  async function loadCounts() {
    const [approvals, questions, servers] = await Promise.all([
      request('/v1/approvals').catch(() => null), request('/v1/mcp/elicitations').catch(() => null), request('/v1/mcp/servers').catch(() => null)]);
    if (closed || account !== getToken()) return;
    counts = { approvals: approvals?.data?.length || 0, questions: questions?.data?.length || 0, servers: Array.isArray(servers?.servers) ? servers.servers.length : null };
    onCounts?.(counts.approvals + counts.questions);
    renderNav();
    if (!current && counts.servers === 0) showEmpty();
  }

  function showEmpty() {
    if (current) return;
    frame.setDetail('');
    frame.detailBody.replaceChildren(emptyState({ icon: 'integrations', title: 'Connect your apps', text: 'Let Burrow use tools from services like Linear, Notion or Sentry. Pick one, sign in, and you’re done.',
      action: h('a', { class: 'btn primary', href: '#/integrations/catalog', text: 'Browse integrations' }) }));
  }

  function show(section) {
    const wide = window.matchMedia('(min-width: 800px)').matches;
    const key = SECTIONS[section] ? section : wide && counts.servers !== 0 ? (counts.approvals ? 'approvals' : 'connected') : '';
    current = SECTIONS[section] ? section : '';
    nav.firstChild?.setCurrent?.(key);
    frame.showDetail(!!SECTIONS[section]);
    if (!key) { frame.setDetail(''); frame.detailBody.replaceChildren(); if (wide) showEmpty(); return; }
    frame.setDetail(SECTIONS[key].title);
    const host = h('div', { class: 'detail-content' });
    frame.detailBody.replaceChildren(host);
    const isAdmin = user?.role === 'admin';
    if (SECTIONS[key].mcp) openMcp({ user, onAttach, initial: SECTIONS[key].mcp, container: host, hideNav: true });
    else if (key === 'connected') host.append(mcpSection(isAdmin));
    else if (key === 'catalog') { host.append(h('p', { class: 'muted', text: 'Let Burrow use tools from services like Linear, Notion or Sentry. Pick one, sign in, and you’re done.' })); const grid = h('div'); host.append(grid); catalogGrid(grid, { onAdded: loadCounts }); }
    else if (key === 'network') host.append(egressSection(user, isAdmin, null));
    else if (key === 'secrets') host.append(secretsSection());
    // Approving or answering changes the counts.
    host.addEventListener('mcp-action-complete', () => loadCounts());
  }

  renderNav();
  loadCounts();
  return { view, update: route => show(route[0] || '') };
}
