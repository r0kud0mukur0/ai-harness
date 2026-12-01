// The Burrow web app shell: sign-in, the five destinations (Chats,
// Automations, Memory, Integrations, Settings) and hash routing between them.
import { ChatPanels } from './chat-panels.js';
import { installSplitWorkspace } from './split-workspace.js';
import { renderProjectPage, renderProjectsLibrary, openCreateProject } from './projects.js';
import { request, getToken, setToken, clearToken, onUnauthorized } from './api.js';
import { Chat } from './chat.js';
import { Sidebar } from './sidebar.js';
import { renderSettings, privacyContent } from './settings.js';
import { resetMcp } from './mcp.js';
import { Remote } from './remote.js';
import { openInbox, startInboxBadge } from './autonomy.js';
import { renderAutomations } from './automations.js';
import { renderMemory } from './memory.js';
import { renderIntegrations } from './integrations.js';
import { openKnowledge } from './knowledge.js';
import { startLearningEvents } from './learning.js';
import { toast, browserName, FALLBACK_MODELS, h, openModal, closeAllModals, icon, segmented, popoverMenu, mountView } from './ui.js';
import { googleAvailable, startGoogleSignIn, completeGoogleSignIn } from './oauth.js';
import { loadPresets } from './library.js';
import { FolderBar } from './chatmeta.js';
import { SlashPrompts } from './slash.js';
import { requirePasswordChange } from './passwordgate.js';
import { Artifacts } from './artifacts.js';
import { requestedArtifact } from './artifact-pwa.js';
import { resetLifeOS } from './lifeos.js';
import { startRouter, href } from './router.js';

const $ = id => document.getElementById(id);
const authScreen = $('auth-screen');
const authForm = $('auth-form');
const authRegister = $('auth-register-fields');
const authInvite = $('auth-invite');
const authName = $('auth-name');
const authEmail = $('auth-email');
const authPassword = $('auth-password');
const authSubmit = $('auth-submit');
const authToggle = $('auth-toggle');
const authError = $('auth-error');
const authSub = $('auth-sub');
const authHint = $('auth-hint');
const authGoogle = $('auth-google');
const authGoogleButton = $('auth-google-btn');

const shell = $('shell');
const main = document.querySelector('.main');
const destEl = $('dest-view');
const searchInput = $('search');
const inboxBadge = $('inbox-badge');
const integrationsBadge = $('integrations-badge');
const contextEl = $('new-chat-context');

// Fill the icon placeholders in the static markup from the shared icon set.
for (const node of document.querySelectorAll('[data-icon]')) node.replaceWith(icon(node.dataset.icon, node.classList.contains('rail-icon') ? 22 : 20));

// Build | Plan: a two-segment control that behaves like the <select> chat.js expects.
const modeHost = $('chat-mode');
let modeValue = 'build';
const modeControl = segmented([{ value: 'build', label: 'Build' }, { value: 'plan', label: 'Plan' }], 'build', value => {
  modeValue = value;
  modeControl.dispatchEvent(new Event('change'));
}, { role: 'radiogroup', label: 'Mode', compact: true });
modeControl.id = 'chat-mode';
modeControl.classList.add('mode-toggle');
modeControl.title = modeHost.title;
modeHost.replaceWith(modeControl);
Object.defineProperty(modeControl, 'value', { get: () => modeValue, set: value => { modeValue = value === 'plan' ? 'plan' : 'build'; modeControl.set(modeValue); } });
Object.defineProperty(modeControl, 'disabled', { get: () => modeControl.buttons[0].disabled, set: value => { for (const b of modeControl.buttons) b.disabled = !!value; } });

let user = null;
let sessionToken = getToken();
let sessionVersion = 0;
let authMode = 'signin';
let authBusy = false;
let artifactsOpen = false;
let inboxPoll = null;
let integrationsPoll = 0;
let currentPage = null;   // { key, mod } for whatever fills #dest-view
let currentRoute = { dest: 'chats', parts: [] };
let artifactReturn = null; // where "Back" in the artifact editor goes
// Only an expired-session reauthentication keeps a draft, in memory and bound
// to the same account. Explicit sign-out still clears it.
let suspendedDraft = null;

// What a new chat starts with, shown as removable chips above the composer.
let pending = {};
let queuedContext = null;
let projects = [];
let presets = [];

const sidebar = new Sidebar({
  onOpen: id => router.go(href('chats', id)),
  onRenamed: (id, title) => { if (chat.conversationId === id) setChatTitle(title); },
  onArchived: id => { if (chat.conversationId === id) setChatTitle(chat.conversation?.title); },
  onDeleted: id => { if (chat.conversationId === id) router.go('#/chats/new', { replace: true }); },
  onSelecting: on => { $('select-btn').setAttribute('aria-pressed', String(on)); },
});

const chat = new Chat({
  getUserId: () => user?.id,
  onTitle: (id, title) => {
    if (id) sidebar.updateTitle(id, title);
    if (chat.conversationId === id) setChatTitle(title);
  },
  onConversation: conversation => {
    if (!conversation) return;
    sidebar.upsert(conversation);
    if (chat.conversationId === conversation.id) setChatTitle(conversation.title);
  },
  onActive: id => {
    sidebar.setActive(id);
    panels.setConversation(id);
    renderContext();
    // A new chat gets its address once the server creates it.
    if (id && currentRoute.dest === 'chats' && !currentRoute.library && !currentRoute.projectId && !artifactsOpen) {
      router.silent(href('chats', id));
      currentRoute = { ...currentRoute, chatId: id, newChat: false, parts: [id] };
    }
  },
  onStreaming: () => {},
  onDetail: detail => remote.setDetail(detail),
  onNewChat: () => { pending = queuedContext || {}; queuedContext = null; renderContext(); },
  newChatOptions: () => {
    const options = {};
    if (pending.projectId) options.project_id = pending.projectId;
    if (pending.presetId) options.preset_id = pending.presetId;
    const folder = folderBar.filter.folder_id;
    if (folder && folder !== 'none') options.folder_id = folder;
    return options;
  },
});
// The attach button (added by the chat) and Build | Plan share the left of the row.
document.querySelector('.composer-left')?.append(modeControl);

const splitWorkspace = installSplitWorkspace({ main, chat });
sidebar.callbacks.onSplit = id => splitWorkspace.add(id);
const panels = new ChatPanels({ main, chat, onSplit: id => splitWorkspace.add(id), onOpenArtifact: (id, from) => openArtifactById(id, from) });

const artifacts = new Artifacts({
  onTitle: title => { if (artifactsOpen) { $('chat-title').textContent = title; setDocumentTitle(title); } },
  onBack: () => router.go(artifactReturn || '#/chats/artifacts'),
  backLabel: () => (artifactReturn ? (artifactReturn.includes('/project/') ? 'Project' : 'Chat') : 'Library'),
});

const remote = new Remote({ chat, sidebar, onOpen: id => router.go(href('chats', id)) });

const folderBar = new FolderBar({ container: $('folder-bar'), onChange: filter => sidebar.setFilter(filter) });
sidebar.callbacks.onTagsChanged = () => folderBar.load();
sidebar.callbacks.onProjects = list => { projects = list.filter(p => !p.archived); renderContext(); };
sidebar.callbacks.onNewProjectChat = id => startNewChat({ projectId: id });

const slash = new SlashPrompts({
  textarea: $('composer-input'),
  form: $('composer'),
  commands: [
    { command: 'new', title: 'Start a new chat', action: () => startNewChat() },
    { command: 'chats', title: 'Find a conversation', action: () => { router.go('#/chats'); searchInput.focus(); } },
    { command: 'projects', title: 'Browse projects', action: () => router.go('#/chats/projects') },
    { command: 'artifacts', title: 'Documents, boards and sheets', action: () => router.go('#/chats/artifacts') },
    { command: 'knowledge', title: 'Your reference documents', action: () => router.go('#/chats/knowledge') },
    { command: 'model', title: 'Choose your model', action: () => { chat.modelEl.focus(); try { chat.modelEl.showPicker(); } catch {} } },
    { command: 'notes', title: 'Quick notes', action: () => panels.open('notes') },
    { command: 'automations', title: 'Scheduled work', action: () => router.go('#/automations') },
    { command: 'memory', title: 'What Burrow remembers', action: () => router.go('#/memory') },
    { command: 'integrations', title: 'Connect your apps', action: () => router.go('#/integrations') },
    { command: 'notifications', title: 'Notifications', action: () => openNotifications() },
    { command: 'cancel', title: 'Stop the current reply', action: () => chat.stop() },
    { command: 'settings', title: 'Account and preferences', action: () => router.go('#/settings') },
  ],
});

// ---------- new chat context ----------

function startNewChat(context = {}) {
  queuedContext = context;
  if (currentRoute.dest === 'chats' && currentRoute.newChat && !artifactsOpen && !chat.conversationId) {
    // Already on a blank chat: apply the context in place.
    pending = queuedContext; queuedContext = null; renderContext();
    chat.inputEl.focus();
    return;
  }
  router.go('#/chats/new');
}

function renderContext() {
  const chips = [];
  if (!chat.conversationId) {
    const project = pending.projectId && projects.find(p => p.id === pending.projectId);
    if (pending.projectId) chips.push(chip(`Project · ${project?.name || 'Project'}`, () => { pending = { ...pending, projectId: '' }; renderContext(); }));
    const preset = pending.presetId && presets.find(p => p.id === pending.presetId);
    if (pending.presetId) chips.push(chip(`Preset · ${preset?.name || 'Preset'}`, () => { pending = { ...pending, presetId: '' }; renderContext(); }));
  }
  contextEl.replaceChildren(...chips);
  contextEl.hidden = !chips.length;
}
function chip(text, remove) {
  return h('span', { class: 'context-chip' }, h('span', { text }), h('button', { type: 'button', class: 'chip-remove', 'aria-label': `Remove ${text}`, title: 'Remove', onclick: remove }, icon('close', 14)));
}

// ---------- header menus ----------

$('new-btn').addEventListener('click', event => popoverMenu(event.currentTarget, [
  { label: 'New chat', icon: 'compose', onclick: () => startNewChat() },
  { label: 'New chat in project…', icon: 'folder', disabled: !projects.length, onclick: () => choose('New chat in project', projects.map(p => ({ label: p.name, onclick: () => startNewChat({ projectId: p.id }) }))) },
  { label: 'New chat from preset…', icon: 'sliders', disabled: !presets.length, onclick: () => choose('New chat from preset', presets.map(p => ({ label: p.name, onclick: () => startNewChat({ presetId: p.id }) }))) },
  { separator: true },
  { label: 'New project', icon: 'plus', onclick: () => createProject() },
], { label: 'New' }));

$('library-btn').addEventListener('click', event => popoverMenu(event.currentTarget, [
  { label: 'Projects', icon: 'folder', onclick: () => router.go('#/chats/projects') },
  { label: 'Artifacts', icon: 'artifacts', onclick: () => router.go('#/chats/artifacts') },
  { label: 'Knowledge', icon: 'knowledge', onclick: () => router.go('#/chats/knowledge') },
], { label: 'Library' }));

$('bell-btn').addEventListener('click', () => openNotifications());
$('select-btn').addEventListener('click', () => sidebar.setSelecting(!sidebar.selecting));
$('chat-title').addEventListener('click', () => {
  const c = chat.conversation;
  if (!artifactsOpen && c && (!c.owner_id || c.owner_id === user?.id)) sidebar.rename(c);
});

function choose(title, items) {
  const list = h('div', { class: 'choice-list' }, ...items.map(item => h('button', { class: 'card-row', type: 'button', onclick: () => { modal.close(); item.onclick(); } }, h('span', { class: 'card-row-title', text: item.label }))));
  const modal = openModal({ title, content: list });
}
function createProject() { openCreateProject({ onCreated: p => { sidebar.load(true); router.go(`#/chats/project/${encodeURIComponent(p.id)}`); } }); }
function openNotifications() {
  openInbox({ onOpenConversation: id => router.go(href('chats', id)), onUnreadChanged: () => inboxPoll?.refresh() });
}

// ---------- routing ----------

function pageKey(route) {
  if (route.dest === 'chats') {
    if (route.projectId) return `project:${route.projectId}`; // tabs switch in place
    if (route.library === 'projects') return 'lib:projects';
    if (route.library === 'knowledge') return `lib:knowledge:${route.itemId}`;
    return null;
  }
  if (route.dest === 'automations') return `automations:${route.parts.join('/')}`;
  return route.dest;
}

async function guard(route) {
  if (!user) return true;
  const toArtifacts = route.dest === 'chats' && route.library === 'artifacts';
  if (artifactsOpen && !toArtifacts && !artifacts.stop()) return false;
  const key = pageKey(route);
  if (currentPage && currentPage.key !== key && destEl._view) {
    if (!await destEl._view.leave()) return false;
    destEl._view = null;
  }
  return true;
}

function onRoute(route) {
  if (!user) return;
  currentRoute = route;
  shell.dataset.dest = route.dest;
  for (const link of document.querySelectorAll('.rail-link')) {
    if (link.dataset.dest === route.dest) link.setAttribute('aria-current', 'page'); else link.removeAttribute('aria-current');
  }
  if (!(route.dest === 'chats' && route.library === 'artifacts') && location.pathname.startsWith('/artifact-app/')) history.replaceState(null, '', `/${location.hash}`);
  shell.classList.remove('chat-open', 'page-open');
  if (route.dest !== 'chats') {
    showPage(route, pageKey(route));
    setDocumentTitle({ automations: 'Automations', memory: 'Memory', integrations: 'Integrations', settings: 'Settings' }[route.dest]);
    return;
  }
  if (route.projectId || route.library === 'projects' || route.library === 'knowledge') {
    shell.classList.add('page-open');
    showPage(route, pageKey(route));
    return;
  }
  hidePage();
  if (route.library === 'artifacts') { showArtifactsRoute(route.itemId); return; }
  leaveArtifacts();
  if (route.chatId) {
    shell.classList.add('chat-open');
    if (chat.conversationId !== route.chatId) chat.openConversation(route.chatId);
    else chat.inputEl.focus();
  } else if (route.newChat) {
    shell.classList.add('chat-open');
    // Keep a draft typed into a blank chat unless a new context was asked for.
    if (chat.conversationId || queuedContext || !chat.inputEl.value) chat.newChat();
    chat.inputEl.focus();
  }
  setDocumentTitle(chat.conversation?.title || '');
}

function showPage(route, key) {
  destEl.hidden = false;
  if (currentPage?.key !== key) {
    destEl._view?.dispose();
    destEl._view = null;
    destEl.replaceChildren();
    currentPage = { key, mod: buildPage(route) };
    destEl.scrollTop = 0;
  }
  currentPage.mod?.update?.(route.parts, route);
}

function hidePage() {
  if (currentPage) { destEl._view?.dispose(); destEl._view = null; destEl.replaceChildren(); currentPage = null; }
  destEl.hidden = true;
}

function pageWithHeader(title, actions = []) {
  const view = mountView({ container: destEl, title });
  view.body.classList.add('page');
  const body = h('div', { class: 'page-body' });
  view.body.append(h('header', { class: 'page-header' },
    h('a', { class: 'icon-btn back-btn', href: '#/chats', 'aria-label': 'Back to Chats', title: 'Back to Chats' }, icon('back')),
    h('div', { class: 'page-title-block' }, h('h1', { class: 'page-title', text: title })),
    h('div', { class: 'page-actions' }, ...actions)), body);
  return { view, body };
}

function buildPage(route) {
  const openChat = id => router.go(href('chats', id));
  if (route.dest === 'automations') return renderAutomations(destEl, { route: route.parts, user, onOpenConversation: openChat, go: path => router.go(path) });
  if (route.dest === 'memory') return renderMemory(destEl, { onLearned: card => chat.addLearned(card) });
  if (route.dest === 'integrations') return renderIntegrations(destEl, { user, onAttach: file => { router.go('#/chats/new'); chat.attachments.addStoredFile(file); }, onCounts: setIntegrationsBadge });
  if (route.dest === 'settings') return renderSettings(destEl, {
    user, googleAvailable: !authGoogle.hidden,
    onSignOut: () => showAuth(), onDeleted: () => showAuth(),
    onUserChanged: updated => { user = updated; },
    onLibraryChanged: () => { slash.refresh(); loadPresetOptions(); },
  });
  if (route.projectId) return renderProjectPage(destEl, {
    projectId: route.projectId, tab: route.tab,
    onOpenConversation: openChat,
    onOpenArtifact: (id, from) => openArtifactById(id, from),
    onNewChat: id => startNewChat({ projectId: id }),
    onChanged: () => sidebar.load(true),
  });
  if (route.library === 'projects') {
    const { body } = pageWithHeader('Projects', [h('button', { class: 'btn primary', type: 'button', onclick: createProject }, icon('plus', 18), h('span', { text: 'New project' }))]);
    renderProjectsLibrary(body, { onCreate: createProject });
    return null;
  }
  if (route.library === 'knowledge') {
    const inner = h('div');
    const { view, body } = pageWithHeader('Knowledge');
    body.append(inner);
    const nested = openKnowledge({ user, container: inner, initialId: route.itemId });
    // Leaving the page stops the knowledge view's polling too.
    const dispose = destEl._view.dispose;
    destEl._view.dispose = () => { inner._view?.dispose(); dispose(); };
    void view; void nested;
    return null;
  }
  return null;
}

function leaveArtifacts() {
  if (!artifactsOpen) return;
  artifactsOpen = false;
  main.classList.remove('artifacts-open');
  artifacts.root.hidden = true;
  setChatTitle(chat.conversation?.title);
}

async function showArtifactsRoute(id) {
  shell.classList.add('chat-open');
  const wasOpen = artifactsOpen;
  artifactsOpen = true;
  main.classList.add('artifacts-open');
  artifacts.root.hidden = false;
  if (id) {
    if (!wasOpen || artifacts.artifact?.id !== id) await artifacts.openArtifact(id, { force: true });
  } else {
    artifactReturn = null;
    if (!wasOpen || artifacts.artifact || !artifacts.root.childElementCount) await artifacts.showLibrary(true);
  }
}

async function openArtifactById(id, from = {}) {
  if (artifacts.artifact?.id !== id && !artifacts.canReplace()) return false;
  artifactReturn = from?.fromChat ? href('chats', from.fromChat) : from?.fromProject ? `#/chats/project/${encodeURIComponent(from.fromProject)}/artifacts` : null;
  router.go(href('chats', 'artifacts', id));
  return true;
}

const router = startRouter({ onRoute, guard });

// ---------- auth ----------

onUnauthorized(() => showAuth(true));
window.addEventListener('harness-account-changed', event => {
  if (event.detail?.reason === 'expired' || getToken() === sessionToken) return;
  const replacement = getToken();
  showAuth(false, false);
  if (replacement) bootstrap();
});
window.addEventListener('beforeunload', event => { if (suspendedDraft) { event.preventDefault(); event.returnValue = ''; } });

function setDocumentTitle(title) { document.title = title ? `${title} · Burrow` : 'Burrow'; }
function setChatTitle(title) {
  if (artifactsOpen) return;
  $('chat-title').textContent = title || 'New chat';
  if (currentRoute.dest === 'chats' && !currentPage) setDocumentTitle(title || '');
}

function setAuthMode(mode) {
  authMode = mode;
  const register = mode === 'register';
  authRegister.hidden = !register;
  authSub.textContent = register ? 'Redeem an invite to create your account' : 'Sign in to your Burrow server';
  authSubmit.textContent = register ? 'Create account' : 'Sign in';
  authToggle.textContent = register ? 'Already have an account?' : 'Have an invite code?';
  authHint.hidden = register;
  authPassword.autocomplete = register ? 'new-password' : 'current-password';
  authPassword.minLength = register ? 10 : 0;
  authError.textContent = '';
  authGoogleButton.textContent = register ? 'Create account with Google' : 'Continue with Google';
}

googleAvailable().then(available => { authGoogle.hidden = !available; });
authGoogleButton.addEventListener('click', async () => {
  const invite = authInvite.value.trim();
  if (authMode === 'register' && !invite) { authError.textContent = 'Enter the invite code first.'; return; }
  try { await startGoogleSignIn({ invite: authMode === 'register' ? invite : undefined }); }
  catch (error) { authError.textContent = error.message || "Can't start Google sign-in"; }
});
$('auth-privacy').addEventListener('click', () => openModal({ title: 'Privacy', content: privacyContent(), sheet: true }));

function showAuth(reauthenticate = false, removeToken = true) {
  sessionVersion++;
  if (reauthenticate && user && artifacts.dirty && artifacts.artifact) {
    suspendedDraft = { owner: user.id, id: artifacts.artifact.id, document: structuredClone(artifacts.document), revision: artifacts.baseRevision };
  } else if (!reauthenticate) suspendedDraft = null;
  sessionToken = removeToken ? null : getToken();
  closeAllModals();
  hidePage();
  resetLifeOS();
  resetMcp();
  inboxPoll?.stop();
  inboxPoll = null;
  window.clearInterval(integrationsPoll);
  stopLearning?.();
  stopLearning = null;
  if (removeToken) clearToken();
  user = null;
  artifacts.stop(true);
  artifactsOpen = false;
  main.classList.remove('artifacts-open');
  window.clearTimeout(chat.reloadTimer);
  chat.newChat();
  chat.inputEl.value = '';
  chat.sendAttachments = [];
  chat.autoGrow();
  remote.stop();
  slash.close();
  slash.refresh();
  folderBar.closeMenu();
  folderBar.folders = []; folderBar.tags = []; folderBar.folderById.clear();
  folderBar.selectedFolder = null; folderBar.selectedTag = null;
  folderBar.render();
  sidebar.closeMenu();
  sidebar.setSelecting(false);
  sidebar.filter = {}; sidebar.query = ''; searchInput.value = '';
  sidebar.conversations = [];
  sidebar.nextBefore = null;
  sidebar.render();
  pending = {}; queuedContext = null; presets = []; projects = []; renderContext();
  setIntegrationsBadge(0);
  $('toast-stack').replaceChildren();
  shell.hidden = true;
  authScreen.hidden = false;
  setAuthMode('signin');
  setDocumentTitle('');
  authEmail.focus();
}

let stopLearning = null;
function followLearning() {
  stopLearning?.();
  stopLearning = null;
  if (window.parent !== window || document.querySelector('.chat-pane-frame')) return;
  stopLearning = startLearningEvents((card, kind) => {
    if (card.conversation_id && card.conversation_id === chat.conversationId) chat.addLearned(card);
    else if (kind === 'learning.learned' && card.status === 'pending') toast('Burrow has something to remember that needs your approval. Open Memory → To review.', 'info');
  });
}

async function loadPresetOptions() { presets = await loadPresets(); renderContext(); }

function setIntegrationsBadge(count) {
  integrationsBadge.hidden = !count;
  integrationsBadge.textContent = count > 99 ? '99+' : String(count || '');
  const link = integrationsBadge.closest('.rail-link');
  link.setAttribute('aria-label', count ? `Integrations, ${count} waiting on you` : 'Integrations');
}
async function pollIntegrations() {
  if (!user) return;
  const [approvals, questions] = await Promise.all([request('/v1/approvals').catch(() => null), request('/v1/mcp/elicitations').catch(() => null)]);
  if (user) setIntegrationsBadge((approvals?.data?.length || 0) + (questions?.data?.length || 0));
}

async function bootstrap() {
  const version = ++sessionVersion;
  const account = getToken();
  sessionToken = account;
  const current = () => version === sessionVersion && account === getToken();
  try {
    const me = await request('/v1/me');
    if (!current()) return;
    user = me.user;
    if (user?.must_change_password) {
      authScreen.hidden = true;
      const changed = await requirePasswordChange();
      if (!current()) return;
      if (!changed) {
        try { await request('/v1/auth/logout', { method: 'POST' }); } catch { /* already gone */ }
        showAuth();
        return;
      }
      user = (await request('/v1/me')).user;
      if (!current()) return;
    }
    let models = FALLBACK_MODELS;
    let defaultModel = '';
    try {
      const list = await request('/v1/models');
      if (Array.isArray(list?.data) && list.data.length) models = list.data;
      defaultModel = list?.default || '';
    } catch { /* Without the list, new chats use the server's default model. */ }
    if (!current()) return;
    chat.setModels(models, defaultModel);
    authScreen.hidden = true;
    shell.hidden = false;
    chat.newChat();
    remote.start();
    followLearning();
    inboxPoll?.stop();
    inboxPoll = startInboxBadge(inboxBadge, count => { $('bell-btn').setAttribute('aria-label', count ? `Notifications, ${count} unread` : 'Notifications'); });
    window.clearInterval(integrationsPoll);
    pollIntegrations();
    integrationsPoll = window.setInterval(pollIntegrations, 60000);
    folderBar.load();
    loadPresetOptions();
    const artifactId = requestedArtifact();
    if (artifactId) history.replaceState(null, '', `/artifact-app/${artifactId}${href('chats', 'artifacts', artifactId)}`);
    router.refresh();
    await sidebar.load(true);
    if (!current()) return;
    if (artifactId) {
      if (artifacts.artifact?.id !== artifactId) await artifacts.openArtifact(artifactId);
      if (!current()) return;
      const draft = suspendedDraft;
      suspendedDraft = null;
      if (draft && draft.owner === user.id && draft.id === artifacts.artifact?.id) {
        artifacts.document = draft.document;
        artifacts.baseRevision = draft.revision;
        artifacts.dirty = true;
        artifacts.renderEditorPreservingDraft();
        await artifacts.poll();
      }
    }
  } catch (error) {
    if (!current()) return;
    if (error && error.name === 'AbortError') return;
    showAuth(true);
    if (error && error.status !== 401) toast(error.message || "Can't reach the server");
  }
}

authToggle.addEventListener('click', () => {
  setAuthMode(authMode === 'signin' ? 'register' : 'signin');
  if (authMode === 'register') authInvite.focus(); else authEmail.focus();
});

authForm.addEventListener('submit', async event => {
  event.preventDefault();
  if (authBusy) return;
  const email = authEmail.value.trim();
  const password = authPassword.value;
  const invite = authInvite.value.trim();
  const name = authName.value.trim();
  if (!email || !password) { authError.textContent = 'Enter your email and password.'; return; }
  if (authMode === 'register') {
    if (!invite || !name) { authError.textContent = 'Enter the invite code and your name.'; return; }
    if (password.length < 10) { authError.textContent = 'The password needs at least 10 characters.'; return; }
  }
  authBusy = true;
  authSubmit.disabled = true;
  authSubmit.textContent = authMode === 'register' ? 'Creating…' : 'Signing in…';
  authError.textContent = '';
  try {
    const path = authMode === 'register' ? '/v1/auth/register' : '/v1/auth/login';
    const body = authMode === 'register'
      ? { invite, email, name, password, device_name: `Web – ${browserName()}` }
      : { email, password, device_name: `Web – ${browserName()}` };
    const grant = await request(path, { method: 'POST', body });
    sessionToken = grant.token;
    setToken(grant.token);
    authPassword.value = '';
    await bootstrap();
  } catch (error) {
    authError.textContent = error.code === 'tailscale_required'
      ? (error.message || 'The server only accepts Tailscale connections. Use its .ts.net address with Tailscale on.')
      : (error.message || "Can't reach the server");
  } finally {
    authBusy = false;
    authSubmit.disabled = false;
    authSubmit.textContent = authMode === 'register' ? 'Create account' : 'Sign in';
  }
});

// ---------- keyboard ----------

document.addEventListener('keydown', event => {
  if (!$('modal-root').hidden || shell.hidden) return;
  const mod = event.metaKey || event.ctrlKey;
  if (mod && event.key.toLowerCase() === 'k') {
    event.preventDefault();
    if (currentRoute.dest !== 'chats' || currentPage || window.matchMedia('(max-width: 799px)').matches) router.go('#/chats');
    searchInput.focus();
    searchInput.select();
    return;
  }
  if (mod && event.shiftKey && event.key.toLowerCase() === 'o') { event.preventDefault(); startNewChat(); return; }
  if (event.key === 'Escape') sidebar.closeMenu();
});

window.addEventListener('harness-pane-layout', () => { if (user) followLearning(); });

async function start() {
  try {
    const grant = await completeGoogleSignIn();
    if (grant?.token) {
      sessionToken = grant.token;
      setToken(grant.token);
      await bootstrap();
      return;
    }
  } catch (error) {
    showAuth();
    authError.textContent = error.message || 'Google sign-in failed.';
    return;
  }
  if (getToken()) { authScreen.hidden = true; bootstrap(); } // no sign-in flash while the session loads
  else showAuth();
}

start();
