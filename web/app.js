import { ChatPanels } from './chat-panels.js';
import { installSplitWorkspace } from './split-workspace.js';
import { openProjects } from './projects.js';
import { request, getToken, setToken, clearToken, onUnauthorized } from './api.js';
import { Chat } from './chat.js';
import { Sidebar } from './sidebar.js';
import { openSettings } from './settings.js';
import { openMcp, resetMcp } from './mcp.js';
import { Remote } from './remote.js';
import { openInbox, openJobs, startInboxBadge } from './autonomy.js';
import { openShip } from './ship.js';
import { openKnowledge } from './knowledge.js';
import { startLearningEvents, openLearning } from './learning.js';
import { toast, browserName, FALLBACK_MODELS, h, openModal, closeAllModals, closeWorkspacePage } from './ui.js';
import { googleAvailable, startGoogleSignIn, completeGoogleSignIn } from './oauth.js';
import { openAdmin } from './admin.js';
import { openLibrary, loadPresets } from './library.js';
import { FolderBar } from './chatmeta.js';
import { SlashPrompts } from './slash.js';
import { requirePasswordChange } from './passwordgate.js';
import { Artifacts } from './artifacts.js';
import { requestedArtifact } from './artifact-pwa.js';
import { openMeetings } from './meetings.js';
import { openPlan, openCaptures, resetLifeOS } from './lifeos.js';
import { openActivity } from './activity.js';

const authScreen = document.getElementById('auth-screen');
const authForm = document.getElementById('auth-form');
const authRegister = document.getElementById('auth-register-fields');
const authInvite = document.getElementById('auth-invite');
const authName = document.getElementById('auth-name');
const authEmail = document.getElementById('auth-email');
const authPassword = document.getElementById('auth-password');
const authSubmit = document.getElementById('auth-submit');
const authToggle = document.getElementById('auth-toggle');
const authError = document.getElementById('auth-error');
const authSub = document.getElementById('auth-sub');

const shell = document.getElementById('shell');
const main = document.querySelector('.main');
const newChatButton = document.getElementById('new-chat');
const artifactsButton = document.getElementById('artifacts-btn');
const settingsButton = document.getElementById('settings-btn');
const settingsTopButton = document.getElementById('settings-top-btn');
const searchInput = document.getElementById('search');
const menuButton = document.getElementById('menu-btn');
const drawerScrim = document.getElementById('drawer-scrim');
const inboxButton = document.getElementById('inbox-btn');
const inboxBadge = document.getElementById('inbox-badge');
const jobsButton = document.getElementById('jobs-btn');
let inboxPoll = null;
const authGoogle = document.getElementById('auth-google');
const authGoogleButton = document.getElementById('auth-google-btn');
const presetSelect = document.getElementById('preset-select');
const projectSelect = document.getElementById('project-select');

let user = null;
let sessionToken = getToken();
let sessionVersion = 0;
let authMode = 'signin';
let authBusy = false;
let artifactsOpen = false;
// Only an expired-session reauthentication keeps a draft, in memory and bound
// to the same account. Explicit sign-out still clears it.
let suspendedDraft = null;

const sidebar = new Sidebar({
  onOpen: (id) => {
    if (!showChat()) return;
    closeDrawer();
    chat.openConversation(id);
  },
  onRenamed: (id, title) => {
    if (!artifactsOpen && chat.conversationId === id) {
      chat.titleEl.textContent = title || 'New chat';
      setDocumentTitle(title);
    }
  },
  onArchived: (id) => {
    if (!artifactsOpen && chat.conversationId === id) chat.titleEl.textContent = chat.conversation?.title || 'New chat';
  },
  onDeleted: (id) => {
    if (chat.conversationId === id) {
      chat.newChat();
      if (artifactsOpen) artifacts.setTitle(artifacts.artifact?.title || 'Artifacts');
    }
  },
});

const chat = new Chat({
  onTitle: (id, title) => {
    if (id) sidebar.updateTitle(id, title);
    if (!artifactsOpen && chat.conversationId === id) {
      chat.titleEl.textContent = title || 'New chat';
      setDocumentTitle(title);
    }
  },
  onConversation: (conversation) => {
    if (!conversation) return;
    sidebar.upsert(conversation);
    if (!artifactsOpen && chat.conversationId === conversation.id) {
      chat.titleEl.textContent = conversation.title || 'New chat';
      setDocumentTitle(conversation.title);
    }
  },
  onActive: (id) => { projectSelect.hidden=!!id; sidebar.setActive(id); panels.setConversation(id); },
  onStreaming: () => {},
  onDetail: (detail) => remote.setDetail(detail),
  onNewChat: () => { presetSelect.value = ''; projectSelect.value=''; projectSelect.hidden=false; },
  newChatOptions: () => {
    const options = {};
    if(projectSelect.value) options.project_id = projectSelect.value;
    if (presetSelect.value) options.preset_id = presetSelect.value;
    const folder = folderBar.filter.folder_id;
    if (folder && folder !== 'none') options.folder_id = folder;
    return options;
  },
});

const splitWorkspace = installSplitWorkspace({ main, chat });
sidebar.callbacks.onSplit = id => splitWorkspace.add(id);
const panels = new ChatPanels({ main, chat, onSplit: id => splitWorkspace.add(id) });

const artifacts = new Artifacts({
  onTitle: (title) => {
    if (!artifactsOpen) return;
    chat.titleEl.textContent = title;
    setDocumentTitle(title);
  },
});

function showArtifacts() {
  closeDrawer();
  artifactsOpen = true;
  main.classList.add('artifacts-open');
  artifacts.open();
}

function showChat(force = false) {
  if (!artifacts.stop(force)) return false;
  artifactsOpen = false;
  main.classList.remove('artifacts-open');
  const title = chat.conversation?.title || 'New chat';
  chat.titleEl.textContent = title;
  setDocumentTitle(chat.conversation?.title || '');
  return true;
}

const remote = new Remote({
  chat,
  sidebar,
  onOpen: (id) => { if (!showChat()) return; closeDrawer(); chat.openConversation(id); },
});

const folderBar = new FolderBar({
  container: document.getElementById('folder-bar'),
  onChange: (filter) => sidebar.setFilter(filter),
});
sidebar.callbacks.onTagsChanged = () => folderBar.load();

const slash = new SlashPrompts({
  textarea: document.getElementById('composer-input'),
  form: document.getElementById('composer'),
  commands: [
    { command: 'help', title: 'Explore tools and integrations', action: () => openTools() },
    { command: 'new', title: 'Start a new chat', action: () => newChatButton.click() },
    { command: 'chats', title: 'Find a conversation', action: () => { openDrawer(); searchInput.focus(); } },
    { command: 'projects', title: 'Browse projects', action: () => document.getElementById('projects-btn').click() },
    { command: 'model', title: 'Choose your model', action: () => { chat.modelEl.focus(); try { chat.modelEl.showPicker(); } catch {} } },
    { command: 'connectors', title: 'Connect your apps', action: () => document.getElementById('mcp-btn').click() },
    { command: 'meetings', title: 'Meeting notes and recordings', action: () => document.getElementById('meetings-btn').click() },
    { command: 'artifacts', title: 'Documents, boards and sheets', action: () => artifactsButton.click() },
    { command: 'knowledge', title: 'Your reference documents', action: () => document.getElementById('knowledge-btn').click() },
    { command: 'plan', title: 'Goals and plans', action: () => document.getElementById('plan-btn').click() },
    { command: 'jobs', title: 'Scheduled work', action: () => jobsButton.click() },
    { command: 'inbox', title: 'Notifications and approvals', action: () => inboxButton.click() },
    { command: 'cancel', title: 'Stop the current reply', action: () => chat.stop() },
    { command: 'settings', title: 'Account and preferences', action: () => openSettingsModal() },
  ],
});

async function loadPresetOptions() {
  const presets = await loadPresets();
  const current = presetSelect.value;
  presetSelect.replaceChildren(
    h('option', { value: '', text: 'No preset' }),
    ...presets.map((preset) => h('option', { value: preset.id, text: preset.name })),
  );
  presetSelect.value = presets.some((preset) => preset.id === current) ? current : '';
  presetSelect.hidden = presets.length === 0;
}

// A preset only applies when the chat is created; hide the picker once it exists.
presetSelect.addEventListener('change', () => {
  if (chat.conversationId && presetSelect.value) {
    toast('Presets apply to new chats. Start a new chat to use this one.', 'info');
  }
});

onUnauthorized(() => showAuth(true));
window.addEventListener('harness-account-changed', event => {
  if (event.detail?.reason === 'expired' || getToken() === sessionToken) return;
  const replacement = getToken();
  showAuth(false, false);
  if (replacement) bootstrap();
});
window.addEventListener('beforeunload', (event) => {
  if (suspendedDraft) { event.preventDefault(); event.returnValue = ''; }
});

function setDocumentTitle(title) {
  document.title = title ? `${title} · AI Harness` : 'AI Harness';
}

function setAuthMode(mode) {
  authMode = mode;
  const register = mode === 'register';
  authRegister.hidden = !register;
  authSub.textContent = register ? 'Redeem an invite to create your account' : 'Sign in to continue';
  authSubmit.textContent = register ? 'Create account' : 'Sign in';
  authToggle.textContent = register ? 'Already have an account?' : 'Have an invite code?';
  authPassword.autocomplete = register ? 'new-password' : 'current-password';
  authPassword.minLength = register ? 10 : 0;
  authError.textContent = '';
  authGoogleButton.textContent = register ? 'Create account with Google' : 'Continue with Google';
}

googleAvailable().then((available) => { authGoogle.hidden = !available; });

authGoogleButton.addEventListener('click', async () => {
  const invite = authInvite.value.trim();
  if (authMode === 'register' && !invite) {
    authError.textContent = 'Enter the invite code first.';
    return;
  }
  try {
    await startGoogleSignIn({ invite: authMode === 'register' ? invite : undefined });
  } catch (error) {
    authError.textContent = error.message || "Can't start Google sign-in";
  }
});

function showAuth(reauthenticate = false, removeToken = true) {
  sessionVersion++;
  if (reauthenticate && user && artifacts.dirty && artifacts.artifact) {
    suspendedDraft = { owner: user.id, id: artifacts.artifact.id, document: structuredClone(artifacts.document), revision: artifacts.baseRevision };
  } else if (!reauthenticate) suspendedDraft = null;
  sessionToken = removeToken ? null : getToken();
  closeAllModals();
  closeDrawer(false);
  resetLifeOS();
  resetMcp();
  inboxPoll?.stop();
  inboxPoll = null;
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
  sidebar.filter = {}; sidebar.query = ''; searchInput.value = '';
  sidebar.conversations = [];
  sidebar.nextBefore = null;
  sidebar.render();
  presetSelect.replaceChildren(); presetSelect.hidden = true;
  document.getElementById('toast-stack').replaceChildren();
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
  if(window.parent!==window || document.querySelector('.chat-pane-frame'))return;
  stopLearning = startLearningEvents((card, kind) => {
    if (card.conversation_id && card.conversation_id === chat.conversationId) chat.addLearned(card);
    else if (kind === 'learning.learned' && card.status === 'pending') toast('Harness has something to remember that needs your approval (Settings → Memory & skills).', 'info');
  });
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
    document.getElementById("sidebar-account").textContent = user.name || "Account";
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
    } catch {
      // Without the list, new chats use the server's default model.
    }
    if (!current()) return;
    chat.setModels(models, defaultModel);
    authScreen.hidden = true;
    shell.hidden = false;
    chat.newChat();
    remote.start();
    followLearning();
    inboxPoll?.stop();
    inboxPoll = startInboxBadge(inboxBadge, () => {});
    openFromLocation();
    folderBar.load();
    loadPresetOptions();
    await sidebar.load(true);
    if (!current()) return;
    const artifactId = requestedArtifact();
    if (artifactId) {
      artifactsOpen = true;
      main.classList.add('artifacts-open');
      artifacts.root.hidden = false;
      await artifacts.openArtifact(artifactId);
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
  if (authMode === 'register') authInvite.focus();
  else authEmail.focus();
});

authForm.addEventListener('submit', async (event) => {
  event.preventDefault();
  if (authBusy) return;
  const email = authEmail.value.trim();
  const password = authPassword.value;
  const invite = authInvite.value.trim();
  const name = authName.value.trim();
  if (!email || !password) {
    authError.textContent = 'Enter your email and password.';
    return;
  }
  if (authMode === 'register') {
    if (!invite || !name) {
      authError.textContent = 'Enter the invite code and your name.';
      return;
    }
    if (password.length < 10) {
      authError.textContent = 'The password needs at least 10 characters.';
      return;
    }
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

artifactsButton.addEventListener('click', showArtifacts);

newChatButton.addEventListener('click', () => {
  if (!showChat()) return;
  closeDrawer();
  chat.newChat();
});

document.getElementById('meetings-btn').addEventListener('click', () => {
  closeDrawer();
  openMeetings({ models: chat.models, defaultModel: chat.defaultModel, onOpenArtifact: async (id) => {
    if (artifacts.artifact?.id !== id && !artifacts.canReplace()) return false;
    closeDrawer(); artifactsOpen = true; main.classList.add('artifacts-open'); artifacts.root.hidden = false;
    await artifacts.openArtifact(id, { force: true });
    return artifacts.artifact?.id === id;
  } });
});

function openSettingsModal() {
  closeDrawer();
  openSettings({
    user,
    onMcp: () => openMcp({ user, onAttach: file => { showChat(); chat.attachments.addStoredFile(file); } }),
    onGoogle: !authGoogle.hidden,
    onLibrary: () => openLibrary({ onChanged: () => { slash.refresh(); loadPresetOptions(); } }),
    onAdmin: () => openAdmin({ currentUser: user }),
    onSignOut: () => showAuth(),
    onDeleted: () => showAuth(),
    onUserChanged: (updated) => { user = updated; },
    onLearned: (card) => chat.addLearned(card),
  });
}

function openConversationById(id) {
  if (!showChat()) return;
  closeDrawer();
  chat.openConversation(id);
}

// Deep link: /#c=<conversation id> (used by notifications and the inbox).
function openFromLocation() {
  const m = /[#&]c=([0-9a-f-]{36})/i.exec(window.location.hash || '');
  if (m) {
    history.replaceState(null, '', window.location.pathname + window.location.search);
    openConversationById(m[1]);
  }
}
window.addEventListener('hashchange', () => { if (user) openFromLocation(); });

inboxButton.addEventListener('click', () => {
  closeDrawer();
  openInbox({
    onOpenConversation: openConversationById,
    onUnreadChanged: () => inboxPoll?.refresh(),
  });
});
jobsButton.addEventListener('click', () => {
  closeDrawer();
  openJobs({ user, onOpenConversation: openConversationById });
});
document.getElementById('ship-btn').addEventListener('click', () => { closeDrawer(); openShip(); });
document.getElementById('plan-btn').addEventListener('click', () => { closeDrawer(); openPlan(); });
document.getElementById('captures-btn').addEventListener('click', () => { closeDrawer(); openCaptures(); });
document.getElementById('mcp-btn').addEventListener('click', () => { closeDrawer(); openMcp({ user, onAttach: file => { showChat(); chat.attachments.addStoredFile(file); } }); });
document.getElementById('activity-btn').addEventListener('click', () => {
  closeDrawer();
  openActivity({
    onOpenConversation: openConversationById,
    onOpenMeetings: () => openMeetings({ models: chat.models, defaultModel: chat.defaultModel }),
    onOpenCaptures: () => openCaptures(),
  });
});

settingsButton.addEventListener('click', openSettingsModal);
document.getElementById('knowledge-btn').addEventListener('click', () => {
  closeDrawer();
  openKnowledge({ user });
});
settingsTopButton.addEventListener('click', openSettingsModal);

const compactView = window.matchMedia('(max-width: 800px)');
const sidebarEl = document.getElementById('sidebar');
const railEl = document.getElementById('app-rail');
const mainEl = document.querySelector('.main');

function syncDrawer() {
  const compact = compactView.matches;
  const open = compact && shell.classList.contains('sidebar-open');
  sidebarEl.inert = compact && !open;
  railEl.inert = compact && !open;
  mainEl.inert = open;
  if (compact && !open) sidebarEl.setAttribute('aria-hidden', 'true');
  else sidebarEl.removeAttribute('aria-hidden');
  menuButton.setAttribute('aria-expanded', String(open));
  menuButton.setAttribute('aria-label', open ? 'Close sidebar' : 'Open sidebar');
  if (open) {
    sidebarEl.setAttribute('role', 'dialog');
    sidebarEl.setAttribute('aria-modal', 'true');
    sidebarEl.setAttribute('aria-owns', 'app-rail');
  } else {
    sidebarEl.removeAttribute('role');
    sidebarEl.removeAttribute('aria-modal');
    sidebarEl.removeAttribute('aria-owns');
  }
}

function openDrawer() {
  if (!compactView.matches) return;
  shell.classList.add('sidebar-open');
  syncDrawer();
  searchInput.focus();
}

function closeDrawer(restoreFocus = true) {
  const wasOpen = shell.classList.contains('sidebar-open');
  shell.classList.remove('sidebar-open');
  syncDrawer();
  if (wasOpen && restoreFocus && compactView.matches) menuButton.focus();
}

menuButton.addEventListener('click', () => {
  if (shell.classList.contains('sidebar-open')) closeDrawer();
  else openDrawer();
});
drawerScrim.addEventListener('click', () => closeDrawer());
document.getElementById('close-drawer').addEventListener('click', () => closeDrawer());
compactView.addEventListener('change', () => {
  if (!compactView.matches) shell.classList.remove('sidebar-open');
  syncDrawer();
});
syncDrawer();

document.addEventListener('keydown', (event) => {
  if (!document.getElementById('modal-root').hidden) return;
  const mod = event.metaKey || event.ctrlKey;
  if (mod && event.key.toLowerCase() === 'k') {
    event.preventDefault();
    if (shell.hidden) return;
    if (compactView.matches) openDrawer();
    searchInput.focus();
    searchInput.select();
    return;
  }
  if (mod && event.shiftKey && event.key.toLowerCase() === 'o') {
    event.preventDefault();
    if (shell.hidden || !showChat()) return;
    closeDrawer();
    chat.newChat();
    return;
  }
  if (event.key === 'Tab' && compactView.matches && shell.classList.contains('sidebar-open') && document.getElementById('modal-root').hidden) {
    const items = [railEl,sidebarEl].flatMap(region=>[...region.querySelectorAll('button:not(:disabled), input:not(:disabled), select:not(:disabled), summary, a[href], [tabindex]:not([tabindex="-1"])')])
      .filter((el) => !el.closest('[inert]') && el.offsetParent !== null);
    const first = items[0];
    const last = items[items.length - 1];
    if (!sidebarEl.contains(document.activeElement) && !railEl.contains(document.activeElement)) {
      event.preventDefault();
      (event.shiftKey ? last : first)?.focus();
    } else if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last?.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first?.focus();
    }
  }
  if (event.key === 'Escape') {
    closeDrawer();
    sidebar.closeMenu();
  }
});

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
  if (getToken()) bootstrap();
  else showAuth();
}

start();

document.getElementById('projects-btn').addEventListener('click', () => { closeDrawer(); openProjects({ onOpenConversation: openConversationById, defaultModel: chat.defaultModel }); });

function openTools() {
  closeDrawer();
  const entries = [
    ['Create', 'artifacts-btn', 'Documents & boards', 'Write, sketch, or work with a spreadsheet'],
    ['Create', 'meetings-btn', 'Meetings', 'Capture a meeting and turn it into next steps'],
    ['Organize', 'plan-btn', 'Plans', 'Set goals and track the next step'],
    ['Organize', 'captures-btn', 'Quick notes', 'Save an idea for later'],
    ['Organize', 'knowledge-btn', 'Reference documents', 'Give your chats useful sources'],
    ['Automate', 'jobs-btn', 'Scheduled tasks', 'Run useful work on a schedule'],
    ['Automate', 'activity-btn', 'Activity', 'See what Harness has been doing'],
    ['Connect', 'mcp-btn', 'Integrations', 'Connect apps, browse skills and manage requests'],
    ['Develop', 'ship-btn', 'Publish changes', 'Review code before sharing it'],
  ];
  const search = h('input', {type:'search', placeholder:'Find a tool…', 'aria-label':'Search tools'});
  const list = h('div', {class:'tool-directory'});
  const modal = openModal({title:'Tools & integrations', content:h('div',{},search,list),wide:true});
  function render() {
    const matches=entries.filter(e=>e.join(' ').toLowerCase().includes(search.value.toLowerCase()));
    list.replaceChildren();
    for(const category of [...new Set(matches.map(e=>e[0]))]) {
      list.append(h('section', {}, h('h3',{text:category}), ...matches.filter(e=>e[0]===category).map(([,id,title,description])=>h('button',{class:'tool-directory-item',type:'button',onclick:()=>{modal.close();document.getElementById(id).click();}}, h('strong',{text:title}),h('span',{text:description})))));
    }
    if(!matches.length) list.append(h('p',{text:'No tools match your search.'}));
  }
  search.addEventListener('input',render);render();search.focus();
}
document.getElementById('tools-btn').addEventListener('click',openTools);

for (const [rail,target] of [['inbox','inbox-btn'],['projects','projects-btn'],['tools','tools-btn'],['settings','settings-btn']]) document.getElementById('rail-'+rail).addEventListener('click',()=>document.getElementById(target).click());
document.getElementById('rail-chats').addEventListener('click',()=>{if(!showChat())return;closeDrawer();if(!compactView.matches)searchInput.focus();});
document.getElementById('sidebar-account').addEventListener('click',openSettingsModal);
document.getElementById('rail-home').addEventListener('click',()=>document.getElementById('rail-chats').click());
sidebar.callbacks.onProjects=projects=>{
  const selected=projectSelect.value;
  projectSelect.replaceChildren(h('option',{value:'',text:'Personal chat'}),...projects.map(p=>h('option',{value:p.id,text:p.name})));
  if(projects.some(p=>p.id===selected))projectSelect.value=selected;
};
sidebar.callbacks.onNewProjectChat=id=>{if(!showChat())return;closeDrawer();chat.newChat();projectSelect.value=id;chat.inputEl.focus();};
document.getElementById('create-menu').addEventListener('click',()=>{
  const modal=openModal({title:'Create',content:h('div',{class:'create-options'},
    h('button',{class:'btn',text:'New chat',onclick:()=>{modal.close();projectSelect.value='';newChatButton.click();}}),
    h('button',{class:'btn',text:'New project',onclick:()=>{modal.close();closeDrawer();openProjects({onOpenConversation:openConversationById,defaultModel:chat.defaultModel,createNew:true});}}))});
});
const railFeatures=[['artifacts','Artifacts','M4 4h12v16H4zM8 8h4M8 12h4M19 7v13'],['meetings','Meetings','M3 6h12v12H3zM15 10l6-4v12l-6-4'],['plan','Plans','M5 5h14v16H5zM9 3h6v4H9zM8 12h8M8 16h6'],['captures','Quick notes','M5 3h14v18H5zM8 8h8M8 12h8M8 16h4'],['knowledge','Knowledge','M3 5h7l2 2 2-2h7v15h-7l-2 2-2-2H3zM12 7v15'],['jobs','Scheduled tasks','M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18M12 7v5l3 2'],['activity','Activity','M3 12h4l3-7 4 14 3-7h4'],['mcp','Integrations','M8 3v5M16 3v5M6 8h12v4a6 6 0 0 1-12 0zM12 18v4'],['ship','Publish changes','M12 16V3M7 8l5-5 5 5M4 14v7h16v-7']];
for(const [id,title,path] of railFeatures){
  const button=h('button',{class:'rail-button',type:'button','aria-label':title,title,onclick:()=>document.getElementById(id+'-btn').click()});
  button.innerHTML=`<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round" stroke-linecap="round" aria-hidden="true"><path d="${path}"/></svg>`;
  document.getElementById('rail-settings').before(button);
}
document.getElementById('rail-tools').hidden=true;
sidebar.callbacks.onOpenProject=id=>openProjects({onOpenConversation:openConversationById,defaultModel:chat.defaultModel,initialId:id});

window.addEventListener("harness-pane-layout",()=>{if(user)followLearning();});

// Navigation waits for the current page's unsaved-change guard before switching.
let replayNavigation=false;
document.addEventListener('click',async event=>{
  if(replayNavigation)return;
  const target=event.target.closest('#app-rail button, #conversation-list .conv-open, #new-chat, #create-menu');
  if(!target || !document.querySelector('.workspace-page'))return;
  event.preventDefault();event.stopImmediatePropagation();
  if(await closeWorkspacePage()) { replayNavigation=true;try{target.click();}finally{replayNavigation=false;} }
},true);

const memoryButton=h('button',{class:'rail-button',type:'button','aria-label':'Memory & skills',title:'Memory & skills',onclick:()=>{closeDrawer();openLearning({page:true});}});
memoryButton.innerHTML='<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" aria-hidden="true"><path d="M12 5c-4-6-10 0-7 4-5 4 0 10 4 8 0 5 6 5 6 0 5 2 9-4 4-8 3-4-3-10-7-4ZM12 5v14M5 9l4 2m10-2-4 2"/></svg>';
document.getElementById('rail-settings').before(memoryButton);

const updateRailSelection=()=>{
  const title=document.querySelector('.workspace-page')?.getAttribute('aria-label');
  const aliases={'Scheduled jobs':'Scheduled tasks','Plan':'Plans','Captures':'Quick notes','Connectors':'Integrations'};
  const selected=aliases[title]||title||(artifactsOpen?'Artifacts':'Chats');
  for(const button of document.querySelectorAll('#app-rail button')) {
    if(button.getAttribute('aria-label')===selected)button.setAttribute('aria-current','page');else button.removeAttribute('aria-current');
  }
};
new MutationObserver(updateRailSelection).observe(shell,{childList:true,subtree:true});
updateRailSelection();
