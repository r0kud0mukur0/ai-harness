import { request, getToken, setToken, clearToken, onUnauthorized } from './api.js';
import { Chat } from './chat.js';
import { Sidebar } from './sidebar.js';
import { openSettings } from './settings.js';
import { toast, browserName, FALLBACK_MODELS } from './ui.js';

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
const newChatButton = document.getElementById('new-chat');
const settingsButton = document.getElementById('settings-btn');
const settingsTopButton = document.getElementById('settings-top-btn');
const searchInput = document.getElementById('search');
const menuButton = document.getElementById('menu-btn');
const drawerScrim = document.getElementById('drawer-scrim');

let user = null;
let authMode = 'signin';
let authBusy = false;

const sidebar = new Sidebar({
  onOpen: (id) => {
    closeDrawer();
    chat.openConversation(id);
  },
  onRenamed: (id, title) => {
    if (chat.conversationId === id) {
      chat.titleEl.textContent = title || 'New chat';
      setDocumentTitle(title);
    }
  },
  onArchived: (id) => {
    if (chat.conversationId === id) chat.titleEl.textContent = chat.conversation?.title || 'New chat';
  },
  onDeleted: (id) => {
    if (chat.conversationId === id) chat.newChat();
  },
});

const chat = new Chat({
  onTitle: (id, title) => {
    if (id) sidebar.updateTitle(id, title);
    if (chat.conversationId === id) {
      chat.titleEl.textContent = title || 'New chat';
      setDocumentTitle(title);
    }
  },
  onConversation: (conversation) => {
    if (!conversation) return;
    sidebar.upsert(conversation);
    if (chat.conversationId === conversation.id) {
      chat.titleEl.textContent = conversation.title || 'New chat';
      setDocumentTitle(conversation.title);
    }
  },
  onActive: (id) => sidebar.setActive(id),
  onStreaming: () => {},
});

onUnauthorized(() => showAuth());

function setDocumentTitle(title) {
  document.title = title ? `${title} · AI Harness` : 'AI Harness';
}

function setAuthMode(mode) {
  authMode = mode;
  const register = mode === 'register';
  authRegister.hidden = !register;
  authSub.textContent = register ? 'Redeem an invite to create your account' : 'Sign in to continue';
  authSubmit.textContent = register ? 'Create account' : 'Sign in';
  authToggle.textContent = register ? 'Already have an account?' : 'Have an invite?';
  authPassword.autocomplete = register ? 'new-password' : 'current-password';
  authPassword.minLength = register ? 10 : 0;
  authError.textContent = '';
}

function showAuth() {
  clearToken();
  user = null;
  window.clearTimeout(chat.reloadTimer);
  chat.abortStream();
  sidebar.conversations = [];
  sidebar.nextBefore = null;
  sidebar.render();
  shell.hidden = true;
  authScreen.hidden = false;
  setAuthMode('signin');
  setDocumentTitle('');
  authEmail.focus();
}

async function bootstrap() {
  try {
    const me = await request('/v1/me');
    user = me.user;
    let models = FALLBACK_MODELS;
    let defaultModel = '';
    try {
      const list = await request('/v1/models');
      if (Array.isArray(list?.data) && list.data.length) models = list.data;
      defaultModel = list?.default || '';
    } catch {
      // Without the list, new chats use the server's default model.
    }
    chat.setModels(models, defaultModel);
    authScreen.hidden = true;
    shell.hidden = false;
    chat.newChat();
    await sidebar.load(true);
  } catch (error) {
    if (error && error.name === 'AbortError') return;
    showAuth();
    if (error && error.status !== 401) toast(error.message || "Can't reach Harness");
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
    setToken(grant.token);
    authPassword.value = '';
    await bootstrap();
  } catch (error) {
    authError.textContent = error.message || "Can't reach Harness";
  } finally {
    authBusy = false;
    authSubmit.disabled = false;
    authSubmit.textContent = authMode === 'register' ? 'Create account' : 'Sign in';
  }
});

newChatButton.addEventListener('click', () => {
  closeDrawer();
  chat.newChat();
});

function openSettingsModal() {
  openSettings({
    user,
    onSignOut: () => showAuth(),
    onDeleted: () => showAuth(),
    onUserChanged: (updated) => { user = updated; },
  });
}

settingsButton.addEventListener('click', openSettingsModal);
settingsTopButton.addEventListener('click', openSettingsModal);

function openDrawer() {
  shell.classList.add('sidebar-open');
  menuButton.setAttribute('aria-expanded', 'true');
}

function closeDrawer() {
  shell.classList.remove('sidebar-open');
  menuButton.setAttribute('aria-expanded', 'false');
}

menuButton.addEventListener('click', () => {
  if (shell.classList.contains('sidebar-open')) closeDrawer();
  else openDrawer();
});
drawerScrim.addEventListener('click', closeDrawer);

document.addEventListener('keydown', (event) => {
  const mod = event.metaKey || event.ctrlKey;
  if (mod && event.key.toLowerCase() === 'k') {
    event.preventDefault();
    if (shell.hidden) return;
    if (window.matchMedia('(max-width: 800px)').matches) openDrawer();
    searchInput.focus();
    searchInput.select();
    return;
  }
  if (mod && event.shiftKey && event.key.toLowerCase() === 'o') {
    event.preventDefault();
    if (shell.hidden) return;
    closeDrawer();
    chat.newChat();
    return;
  }
  if (event.key === 'Escape') {
    closeDrawer();
    sidebar.closeMenu();
  }
});

if (getToken()) bootstrap();
else showAuth();
