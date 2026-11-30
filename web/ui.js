// Small DOM and browser helpers shared by the chat, sidebar and settings.

export function h(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs || {})) {
    if (value === undefined || value === null || value === false) continue;
    if (key === 'class') node.className = value;
    else if (key === 'text') node.textContent = value;
    else if (key === 'html') node.innerHTML = value;
    else if (key === 'dataset') Object.assign(node.dataset, value);
    else if (key.startsWith('on') && typeof value === 'function') {
      node.addEventListener(key.slice(2).toLowerCase(), value);
    } else if (value === true) node.setAttribute(key, '');
    else node.setAttribute(key, String(value));
  }
  for (const child of children.flat()) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

export function toast(message, type = 'error') {
  const stack = document.getElementById('toast-stack');
  if (!stack) return;
  const node = h('div', { class: `toast ${type === 'error' ? 'error' : ''}`, role: type === 'error' ? 'alert' : 'status' },
    h('div', { class: 'toast-msg', text: String(message || 'Something went wrong.') }),
    h('button', { class: 'toast-close', type: 'button', 'aria-label': 'Dismiss', text: '×' }),
  );
  node.querySelector('.toast-close').addEventListener('click', () => node.remove());
  stack.append(node);
  if (type !== 'error') window.setTimeout(() => node.remove(), 7000);
}

export function debounce(fn, wait = 250) {
  let timer = 0;
  return (...args) => {
    window.clearTimeout(timer);
    timer = window.setTimeout(() => fn(...args), wait);
  };
}

export async function copyText(text) {
  try {
    await navigator.clipboard.writeText(String(text ?? ''));
    return true;
  } catch {
    const area = document.createElement('textarea');
    area.value = String(text ?? '');
    area.setAttribute('readonly', '');
    area.style.position = 'fixed';
    area.style.opacity = '0';
    document.body.append(area);
    area.select();
    let ok = false;
    try { ok = document.execCommand('copy'); } catch { ok = false; }
    area.remove();
    if (!ok) throw new Error('Copy failed');
    return true;
  }
}

export function browserName() {
  const ua = navigator.userAgent || '';
  if (/Edg\//.test(ua)) return 'Edge';
  if (/OPR\//.test(ua)) return 'Opera';
  if (/Firefox\//.test(ua)) return 'Firefox';
  if (/Chrome\//.test(ua)) return 'Chrome';
  if (/Safari\//.test(ua)) return 'Safari';
  return 'browser';
}

export function shortHost(url) {
  try {
    const parsed = new URL(url);
    return parsed.hostname.replace(/^www\./, '') || url;
  } catch {
    return url;
  }
}

export function formatDate(value) {
  if (!value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value).slice(0, 10);
  return date.toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
}

export function sortConversations(list) {
  return [...list].sort((a, b) => {
    if (!!a.pinned !== !!b.pinned) return a.pinned ? -1 : 1;
    return String(b.updated_at || '').localeCompare(String(a.updated_at || ''));
  });
}

let modalSeq = 0;
let modalBackground = [];
let modalOverflow = '';
let modalInvoker = null;
const modalClosers = new Set();

// Account teardown must bypass draft prompts and remove every stale layer.
export function closeAllModals() {
  for (const close of [...modalClosers].reverse()) close();
}

let workspacePage = null;
export async function closeWorkspacePage() {
  if (!workspacePage) return true;
  return workspacePage.close();
}
function openWorkspacePage({title,content,onClose,beforeClose}) {
  const host=document.querySelector('.chat-workspace') || document.querySelector('.main');
  const body=h('div',{class:'workspace-page-body'});
  if(content)body.append(content);
  const back=h('button',{class:'icon-btn',type:'button','aria-label':'Return to chat',text:'←'});
  const dialog=h('section',{class:'workspace-page','aria-label':title},h('header',{class:'workspace-page-header'},h('button',{class:'icon-btn menu-btn',type:'button','aria-label':'Open sidebar',text:'☰',onclick:()=>document.getElementById('menu-btn').click()}),back,h('h1',{text:title})),body);
  host.hidden=true;host.after(dialog);
  let closed=false,closing=false;
  const finish=()=>{if(closed)return;closed=true;dialog.remove();host.hidden=false;modalClosers.delete(finish);if(workspacePage?.dialog===dialog)workspacePage=null;onClose?.();};
  const close=async()=>{if(closed)return true;if(closing)return false;closing=true;try{if(beforeClose&&!await beforeClose())return false;finish();return true;}finally{closing=false;}};
  const page={body,dialog,close};workspacePage=page;modalClosers.add(finish);
  back.addEventListener('click',close);
  return page;
}

export function openModal({ title, content, onClose, beforeClose, wide = false, page = false }) {
  if(page && !workspacePage) return openWorkspacePage({title,content,onClose,beforeClose});
  const root = document.getElementById('modal-root');
  if (!root) return { close() {}, body: document.createElement('div') };
  const previous = document.activeElement;
  const id = `modal-title-${++modalSeq}`;
  const closeButton = h('button', { class: 'modal-close', type: 'button', 'aria-label': 'Close', text: '×' });
  const body = h('div', { class: 'modal-body' });
  if (content) body.append(content);
  const dialog = h('div', { class: `modal${wide ? ' modal-wide' : ''}`, role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': id },
    h('div', { class: 'modal-header' }, h('h2', { id, text: title || '' }), closeButton),
    body,
  );
  const overlay = h('div', { class: 'modal-overlay' }, dialog);
  if (!root.children.length) {
    modalInvoker = previous;
    modalOverflow = document.body.style.overflow;
    // Isolate every sibling along the path to the dialog root, preserving prior state.
    for (let branch = root; branch !== document.body; branch = branch.parentElement) {
      for (const sibling of branch.parentElement.children) {
        if (sibling === branch) continue;
        modalBackground.push([sibling, sibling.inert]);
        sibling.inert = true;
      }
    }
  }
  for (const layer of root.children) layer.inert = true;
  root.append(overlay);
  root.hidden = false;
  document.body.style.overflow = 'hidden';

  let closed = false;
  const finishClose = () => {
    if (closed) return;
    closed = true;
    modalClosers.delete(finishClose);
    const wasTop = root.lastElementChild === overlay;
    overlay.remove();
    if (!root.children.length) {
      root.hidden = true;
      document.body.style.overflow = modalOverflow;
      for (const [element, inert] of modalBackground) element.inert = inert;
      modalBackground = [];
    } else {
      root.lastElementChild.inert = false;
    }
    document.removeEventListener('keydown', onKey, true);
    root.removeEventListener('mousedown', onBackdrop);
    if (wasTop) {
      const target = previous?.isConnected && !previous.closest('[inert]') ? previous
        : root.lastElementChild?.querySelector('.modal-close') || modalInvoker;
      if (target?.isConnected && !target.closest('[inert]')) target.focus();
    }
    if (!root.children.length) modalInvoker = null;
    if (onClose) onClose();
  };
  modalClosers.add(finishClose);
  let closing = false;
  const close = async () => {
    if (closed || closing) return;
    if (!beforeClose) { finishClose(); return; }
    closing = true;
    try { if (await beforeClose()) finishClose(); }
    finally { closing = false; }
  };

  const focusables = () => [...dialog.querySelectorAll('button, input, select, textarea, summary, a[href], [tabindex]:not([tabindex="-1"])')]
    .filter((el) => !el.disabled && !el.closest('[inert]') && el.offsetParent !== null);

  const onKey = (event) => {
    if (root.lastElementChild !== overlay) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopImmediatePropagation();
      close();
      return;
    }
    if (event.key !== 'Tab') return;
    const items = focusables();
    if (!items.length) return;
    const first = items[0];
    const last = items[items.length - 1];
    if (!dialog.contains(document.activeElement)) {
      event.preventDefault();
      (event.shiftKey ? last : first).focus();
    } else if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first.focus();
    }
  };

  const onBackdrop = (event) => {
    if (root.lastElementChild === overlay && (event.target === root || event.target === overlay)) close();
  };

  closeButton.addEventListener('click', close);
  root.addEventListener('mousedown', onBackdrop);
  document.addEventListener('keydown', onKey, true);
  window.setTimeout(() => {
    if (closed || root.lastElementChild !== overlay) return;
    const items = focusables();
    (items[0] || closeButton).focus();
  }, 0);

  return { close, body, dialog };
}

export function confirmDialog({ title = 'Are you sure?', message = '', content, confirmLabel = 'Delete', danger = true }) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      modal.close();
      resolve(value);
    };
    const body = h('div', {},
      h('p', { class: 'muted', text: message }),
      content,
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => finish(false) }),
        h('button', { class: `btn ${danger ? 'primary danger' : 'primary'}`, type: 'button', text: confirmLabel, onclick: () => finish(true) }),
      ),
    );
    const modal = openModal({ title, content: body, onClose: () => finish(false) });
  });
}

export function confirmUnsaved(save) {
  return new Promise(resolve => {
    let settled = false;
    const finish = value => { if (settled) return; settled = true; modal.close(); resolve(value); };
    const modal = openModal({ title: 'Save your changes?', onClose: () => finish(false), content: h('div', {},
      h('p', { text: 'Keep editing, save your draft, or discard its unsaved changes.' }),
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Keep editing', onclick: () => finish(false) }),
        h('button', { class: 'btn danger', type: 'button', text: 'Discard changes', onclick: () => finish(true) }),
        h('button', { class: 'btn primary', type: 'button', text: 'Save changes', onclick: async event => {
          event.currentTarget.disabled = true;
          const saved = await save();
          finish(saved === true);
        } }),
      ),
    ) });
  });
}

export function modelLabel(id) {
  const labels = {
    'deepseek-instant': 'Instant',
    'deepseek-low': 'Fast',
    'deepseek-deep': 'Deep',
    'deepseek-max': 'Max',
  };
  return labels[id] || id || 'Model';
}

export const FALLBACK_MODELS = [];

export function effortRank(id) { return ({"deepseek-max": 4, "deepseek-deep": 3, "deepseek-low": 2, "deepseek-instant": 1})[id] ?? 0; }
