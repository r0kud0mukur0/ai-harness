// Hash routing for the five destinations. Routes look like #/chats/<id>,
// #/automations, #/memory/<section>, #/integrations/<section>,
// #/settings/<section>. The legacy #c=<id> deep link still opens a chat.

export const DESTINATIONS = ['chats', 'automations', 'memory', 'integrations', 'settings'];
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function parseRoute(hash = window.location.hash) {
  const raw = String(hash || '').replace(/^#/, '');
  const legacy = /(?:^|&)c=([0-9a-f-]{36})/i.exec(raw);
  if (legacy) return { dest: 'chats', parts: [legacy[1]], chatId: legacy[1], legacy: true };
  const parts = raw.replace(/^\/+/, '').split('/').filter(Boolean).map(decodeURIComponent);
  const dest = DESTINATIONS.includes(parts[0]) ? parts.shift() : 'chats';
  const route = { dest, parts };
  if (dest === 'chats') {
    if (parts[0] && UUID.test(parts[0])) route.chatId = parts[0];
    else if (parts[0] === 'new') route.newChat = true;
    else if (parts[0] === 'project' && parts[1]) { route.projectId = parts[1]; route.tab = parts[2] || 'chats'; }
    else if (['projects', 'artifacts', 'knowledge'].includes(parts[0])) { route.library = parts[0]; route.itemId = parts[1] || ''; }
  }
  return route;
}

export function href(...parts) {
  return `#/${parts.filter(part => part !== undefined && part !== null && part !== '').map(part => encodeURIComponent(String(part))).join('/')}`;
}

/**
 * Starts listening. `guard(next)` may return false (or a promise of false) to
 * keep the current page — the address bar is put back without a reload.
 */
export function startRouter({ onRoute, guard }) {
  let current = window.location.hash;
  let busy = false;
  async function handle() {
    const next = window.location.hash;
    if (busy) return;
    const route = parseRoute(next);
    if (guard) {
      busy = true;
      let ok = true;
      try { ok = await guard(route); } finally { busy = false; }
      if (!ok) { history.replaceState(null, '', current || '#/chats'); return; }
    }
    if (route.legacy) { history.replaceState(null, '', href('chats', route.chatId)); }
    current = window.location.hash;
    onRoute(route);
  }
  window.addEventListener('hashchange', handle);
  return {
    go(path, { replace = false } = {}) {
      if (window.location.hash === path) { handle(); return; }
      if (replace) { history.replaceState(null, '', path); handle(); } else window.location.hash = path;
    },
    // Update the address without running the route (the view already shows it).
    silent(path) { if (window.location.hash !== path) { history.replaceState(null, '', path); current = path; } },
    refresh: handle,
    get current() { return current; },
  };
}
