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

// Every destination is routed now, so a "page" request opens a wide dialog.
// `sheet` slides in from the trailing edge for longer edits (settings, editors).
export function openModal({ title, content, onClose, beforeClose, wide = false, page = false, sheet = false }) {
  if (page) wide = true;
  const root = document.getElementById('modal-root');
  if (!root) return { close() {}, body: document.createElement('div') };
  const previous = document.activeElement;
  const id = `modal-title-${++modalSeq}`;
  const closeButton = h('button', { class: 'modal-close', type: 'button', 'aria-label': 'Close', text: '×' });
  const body = h('div', { class: 'modal-body' });
  if (content) body.append(content);
  const dialog = h('div', { class: `modal${wide ? ' modal-wide' : ''}${sheet ? ' modal-sheet' : ''}`, role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': id },
    h('div', { class: 'modal-header' }, h('h2', { id, text: title || '' }), closeButton),
    body,
  );
  const overlay = h('div', { class: `modal-overlay${sheet ? ' sheet-overlay' : ''}` }, dialog);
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
      h('div', { class: 'modal-actions pair' },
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

// ---------- shared building blocks for routed pages ----------

// One outline icon set (24px grid, 1.7 stroke) so every control reads as a family.
const ICONS = {
  chats: 'M4 5h16v11H9l-5 4V5Z',
  automations: 'M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18ZM12 7v5l3 2',
  memory: 'M12 4.5c-3.6-3-8.6.6-6.6 4.4-3.7 2.6-1.4 8.4 3.1 7.4.6 4.3 6.4 4.3 7 0 4.5 1 6.8-4.8 3.1-7.4 2-3.8-3-7.4-6.6-4.4ZM12 4.5V20',
  integrations: 'M8 3v5M16 3v5M6 8h12v4a6 6 0 0 1-12 0V8ZM12 18v3',
  settings: 'M12 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6ZM12 2.5v2.6M12 18.9v2.6M2.5 12h2.6M18.9 12h2.6M5.3 5.3l1.8 1.8M16.9 16.9l1.8 1.8M5.3 18.7l1.8-1.8M16.9 7.1l1.8-1.8',
  bell: 'M6 16V11a6 6 0 1 1 12 0v5l1.5 2h-15L6 16ZM10 20.5a2 2 0 0 0 4 0',
  library: 'M4 4h4v16H4zM10 4h4v16h-4zM16.2 4.6l3.8-.9 3 15.6-3.8.8z',
  plus: 'M12 5v14M5 12h14',
  compose: 'M4 20h4L19 9l-4-4L4 16v4ZM13.5 6.5l4 4',
  filter: 'M4 6h16M7 12h10M10 18h4',
  back: 'M15 5l-7 7 7 7',
  chevron: 'M9 6l6 6-6 6',
  more: 'M5 12h.01M12 12h.01M19 12h.01',
  search: 'M11 4a7 7 0 1 0 0 14 7 7 0 0 0 0-14ZM20 20l-3.5-3.5',
  close: 'M6 6l12 12M18 6 6 18',
  pause: 'M8 5v14M16 5v14',
  folder: 'M3 6h7l2 2h9v11H3V6Z',
  artifacts: 'M5 4h10l4 4v12H5V4ZM15 4v4h4M8 12h8M8 16h5',
  knowledge: 'M3 5h7l2 2 2-2h7v14h-7l-2 2-2-2H3V5ZM12 7v14',
  files: 'M3 6h7l2 2h9v11H3V6Z',
  changes: 'M6 3h9l3 3v15H6V3ZM9 10h6M12 7v6M9 17h6',
  terminal: 'M4 6l6 6-6 6M13 18h7',
  browser: 'M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM3 12h18M12 3c5 5 5 13 0 18M12 3c-5 5-5 13 0 18',
  tasks: 'M4 6h3M4 12h3M4 18h3M10 6h10M10 12h10M10 18h10',
  notes: 'M6 3h9l4 4v14H6V3ZM9 11h7M9 15h5',
  side: 'M3 5h18v14H3V5ZM12 5v14',
  person: 'M12 12a4 4 0 1 0 0-8 4 4 0 0 0 0 8ZM4 21a8 8 0 0 1 16 0',
  shield: 'M12 3l8 3v6c0 4.5-3.4 8-8 9-4.6-1-8-4.5-8-9V6l8-3Z',
  key: 'M14 10a4 4 0 1 0-3.5 4L8 16.5V19h2.5l.5-.5V17h1.5l1.5-1.5v-1.6A4 4 0 0 0 14 10ZM15.5 8.5h.01',
  globe: 'M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM3 12h18M12 3c3 3.5 3 14.5 0 18',
  check: 'M5 12.5l4.5 4.5L19 7',
  hand: 'M8 11V5.5a1.5 1.5 0 0 1 3 0V11M11 10V4.5a1.5 1.5 0 0 1 3 0V11M14 10.5V6a1.5 1.5 0 0 1 3 0v8a7 7 0 0 1-7 7h-.5A6.5 6.5 0 0 1 4 15.5V12a1.5 1.5 0 0 1 3 0v2',
  question: 'M9.5 9a2.5 2.5 0 1 1 3.5 2.3c-.6.3-1 .9-1 1.6V14M12 17.5h.01M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0Z',
  sparkles: 'M12 3l1.8 4.7L18.5 9.5l-4.7 1.8L12 16l-1.8-4.7L5.5 9.5l4.7-1.8L12 3ZM18 15l.9 2.1L21 18l-2.1.9L18 21l-.9-2.1L15 18l2.1-.9L18 15Z',
  books: 'M5 4h4v16H5zM11 4h4v16h-4zM17 5l3 .5-2 14.5-3-.4',
  sliders: 'M4 7h10M18 7h2M4 17h4M12 17h8M14 5v4M8 15v4',
  upload: 'M12 16V4M7 9l5-5 5 5M4 20h16',
  users: 'M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8ZM2 21a7 7 0 0 1 14 0M16 3.5a4 4 0 0 1 0 7.5M22 21a7 7 0 0 0-4.5-6.5',
  mail: 'M3 6h18v12H3V6ZM3 7l9 6 9-6',
  chart: 'M4 20V10M10 20V4M16 20v-7M22 20H2',
  list: 'M8 6h12M8 12h12M8 18h12M4 6h.01M4 12h.01M4 18h.01',
  devices: 'M4 5h12v9H4V5ZM2 17h16M18 9h4v10h-4z',
  lock: 'M6 11h12v9H6v-9ZM8.5 11V8a3.5 3.5 0 0 1 7 0v3',
  info: 'M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM12 11v6M12 7.5h.01',
  logout: 'M15 4h4v16h-4M10 8l-4 4 4 4M6 12h10',
  trash: 'M5 7h14M10 7V4h4v3M7 7l1 13h8l1-13',
  play: 'M7 5l12 7-12 7V5Z',
  stop: 'M6 6h12v12H6z',
  map: 'M3 6l6-2 6 2 6-2v14l-6 2-6-2-6 2V6ZM9 4v14M15 6v14',
  goals: 'M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM12 16a4 4 0 1 0 0-8 4 4 0 0 0 0 8ZM12 12h.01',
  select: 'M4 6.5l2 2 3.5-3.5M4 15.5l2 2 3.5-3.5M13 7h7M13 16h7',
  pin: 'M9 4h6l-1 5 3 3H7l3-3-1-5ZM12 12v8',
  paperclip: 'M20 11.5l-8 8a5 5 0 0 1-7-7l8.5-8.5a3.5 3.5 0 0 1 5 5L10 17.5a2 2 0 0 1-3-3l7.5-7.5',
};

export function icon(name, size = 20) {
  const span = document.createElement('span');
  span.className = 'icon';
  span.setAttribute('aria-hidden', 'true');
  span.innerHTML = `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="${ICONS[name] || ICONS.more}"/></svg>`;
  return span;
}

/** An icon-only button that still has a name for assistive technology. */
export function iconButton(name, label, onclick, extra = {}) {
  return h('button', { class: 'icon-btn', type: 'button', 'aria-label': label, title: label, onclick, ...extra }, icon(name));
}

/**
 * Equal-width segmented control. `role` is 'tablist' for views and 'radiogroup'
 * for a choice. Arrow keys move between segments.
 */
export function segmented(options, value, onChange, { label = '', role = 'tablist', compact = false } = {}) {
  const root = h('div', { class: `segmented${compact ? ' compact' : ''}`, role, 'aria-label': label });
  const buttons = options.map(option => {
    const b = h('button', { type: 'button', class: 'segment', role: role === 'tablist' ? 'tab' : 'radio', dataset: { value: option.value }, title: option.title || option.label },
      option.icon ? icon(option.icon, 18) : null, h('span', { class: 'segment-label', text: option.label }),
      option.count ? h('span', { class: 'count-badge', text: String(option.count) }) : null);
    b.addEventListener('click', () => { if (!b.disabled) { set(option.value); onChange?.(option.value); } });
    return b;
  });
  root.append(...buttons);
  root.style.setProperty('--segments', String(options.length));
  function set(next, { focus = false } = {}) {
    value = next;
    for (const b of buttons) {
      const on = b.dataset.value === String(next);
      b.setAttribute(role === 'tablist' ? 'aria-selected' : 'aria-checked', String(on));
      b.classList.toggle('on', on);
      b.tabIndex = on || ((next === null || next === undefined) && b === buttons[0]) ? 0 : -1;
      if (on && focus) b.focus();
    }
  }
  root.addEventListener('keydown', event => {
    const index = buttons.indexOf(document.activeElement);
    if (index < 0) return;
    let next = null;
    if (event.key === 'ArrowRight' || event.key === 'ArrowDown') next = (index + 1) % buttons.length;
    else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') next = (index - 1 + buttons.length) % buttons.length;
    else if (event.key === 'Home') next = 0;
    else if (event.key === 'End') next = buttons.length - 1;
    if (next === null) return;
    event.preventDefault();
    buttons[next].focus();
    buttons[next].click();
  });
  set(value);
  root.set = set;
  root.buttons = buttons;
  return root;
}

/** A row of equal-size statistic tiles: icon, value, caption — always in that order. */
export function statTiles(tiles) {
  return h('div', { class: 'stat-tiles', style: `--tiles:${tiles.length}` }, ...tiles.map(tile => h('div', { class: `stat-tile${tile.tone ? ` tone-${tile.tone}` : ''}` },
    icon(tile.icon, 22), h('strong', { class: 'stat-value', text: tile.value ?? '–' }), h('span', { class: 'stat-caption', text: tile.caption }))));
}

/** A centred empty state: icon, title, one sentence and at most one action. */
export function emptyState({ icon: name = 'sparkles', title, text, action, secondary }) {
  return h('div', { class: 'empty-block' }, h('div', { class: 'empty-icon' }, icon(name, 28)), h('h3', { text: title }),
    text ? h('p', { text }) : null, action || secondary ? h('div', { class: 'empty-actions' }, action, secondary) : null);
}

/**
 * An iOS-style inset grouped navigation list. Items with `href` are links so
 * Back, middle-click and copy link work; `current` marks the open item.
 */
export function navList(groups, current = '') {
  const root = h('div', { class: 'nav-list' });
  for (const group of groups) {
    if (!group || !group.items?.filter(Boolean).length) continue;
    const list = h('ul', { class: 'nav-group', role: 'list' });
    for (const item of group.items.filter(Boolean)) {
      const tag = item.href ? 'a' : 'button';
      const node = h(tag, {
        class: `nav-row${item.danger ? ' danger' : ''}${item.tone ? ` tone-${item.tone}` : ''}`,
        ...(item.href ? { href: item.href } : { type: 'button' }),
        'aria-current': item.id && item.id === current ? 'page' : undefined,
        onclick: item.onclick,
      },
      item.icon ? h('span', { class: 'nav-row-icon' }, icon(item.icon, 20)) : null,
      h('span', { class: 'nav-row-text' }, h('span', { class: 'nav-row-title', text: item.title }), item.subtitle ? h('span', { class: 'nav-row-sub', text: item.subtitle }) : null),
      item.count !== undefined && item.count !== null && item.count !== '' ? h('span', { class: `nav-row-count${item.countTone ? ` tone-${item.countTone}` : ''}`, text: String(item.count) }) : null,
      item.trailing || null,
      item.href ? h('span', { class: 'nav-row-chevron' }, icon('chevron', 16)) : null);
      if (item.id) node.dataset.id = item.id;
      list.append(h('li', {}, node));
    }
    root.append(h('section', { class: 'nav-section' }, group.title ? h('h2', { class: 'nav-section-title', text: group.title }) : null, list,
      group.footer ? h('p', { class: 'nav-section-footer', text: group.footer }) : null));
  }
  root.setCurrent = id => { for (const row of root.querySelectorAll('.nav-row')) { if (row.dataset.id === id) row.setAttribute('aria-current', 'page'); else row.removeAttribute('aria-current'); } };
  return root;
}

/** An on/off switch with a visible label (a checkbox with role="switch"). */
export function switchControl(label, checked, onchange, { help = '', disabled = false } = {}) {
  const input = h('input', { type: 'checkbox', role: 'switch', disabled });
  input.checked = !!checked;
  input.addEventListener('change', () => onchange?.(input.checked, input));
  const node = h('label', { class: 'switch-row' }, h('span', { class: 'switch-text' }, h('span', { text: label }), help ? h('span', { class: 'switch-help', text: help }) : null), input);
  node.input = input;
  return node;
}

let openPopover = null;
/** A small anchored menu. Items: { label, icon, onclick, danger, separator, heading, disabled }. */
export function popoverMenu(anchor, items, { label = 'Menu', align = 'end' } = {}) {
  if (openPopover?.anchor === anchor) { openPopover.close(); return null; }
  openPopover?.close();
  const menu = h('div', { class: `popover-menu align-${align}`, role: 'menu', 'aria-label': label });
  for (const item of items.filter(Boolean)) {
    if (item.separator) { menu.append(h('div', { class: 'popover-separator', role: 'separator' })); continue; }
    if (item.heading) { menu.append(h('div', { class: 'popover-heading', text: item.heading })); continue; }
    menu.append(h('button', { type: 'button', role: 'menuitem', class: item.danger ? 'danger' : '', disabled: item.disabled, onclick: () => { close(); item.onclick?.(); } },
      item.icon ? icon(item.icon, 18) : null, h('span', { text: item.label }), item.count ? h('span', { class: 'count-badge', text: String(item.count) }) : null));
  }
  document.body.append(menu);
  const a = anchor.getBoundingClientRect(), m = menu.getBoundingClientRect();
  let left = align === 'end' ? a.right - m.width : a.left;
  left = Math.max(8, Math.min(left, window.innerWidth - m.width - 8));
  let top = a.bottom + 6;
  if (top + m.height + 8 > window.innerHeight) top = Math.max(8, a.top - m.height - 6);
  menu.style.left = `${left}px`; menu.style.top = `${top}px`;
  anchor.setAttribute('aria-expanded', 'true');
  const onDoc = event => { if (!menu.contains(event.target) && !anchor.contains(event.target)) close(); };
  const onKey = event => {
    const buttons = [...menu.querySelectorAll('button:not(:disabled)')];
    const index = buttons.indexOf(document.activeElement);
    if (event.key === 'Escape' || event.key === 'Tab') { event.preventDefault(); close(); anchor.focus(); }
    else if (event.key === 'ArrowDown') { event.preventDefault(); buttons[(index + 1) % buttons.length]?.focus(); }
    else if (event.key === 'ArrowUp') { event.preventDefault(); buttons[(index - 1 + buttons.length) % buttons.length]?.focus(); }
  };
  function close() {
    menu.remove(); anchor.setAttribute('aria-expanded', 'false');
    document.removeEventListener('mousedown', onDoc, true); menu.removeEventListener('keydown', onKey);
    window.removeEventListener('resize', close); window.removeEventListener('hashchange', close);
    if (openPopover?.menu === menu) openPopover = null;
  }
  document.addEventListener('mousedown', onDoc, true);
  menu.addEventListener('keydown', onKey);
  window.addEventListener('resize', close);
  window.addEventListener('hashchange', close);
  menu.querySelector('button:not(:disabled)')?.focus();
  openPopover = { anchor, menu, close };
  return openPopover;
}

/**
 * The list/detail frame every destination uses. The list column and the
 * detail column share one header height and one left edge. Below 800px the
 * frame becomes a push stack: `showDetail(true)` hides the list.
 */
export function pageFrame({ title, actions = [], dest }) {
  const listTitle = h('h1', { class: 'list-title', text: title });
  const listActions = h('div', { class: 'icon-set' }, ...actions);
  const listBody = h('div', { class: 'list-body' });
  const list = h('div', { class: 'list-column', 'aria-label': title }, h('header', { class: 'list-header' }, listTitle, listActions), listBody);
  const detailTitle = h('h2', { class: 'detail-title', tabindex: '-1' });
  const detailActions = h('div', { class: 'detail-actions' });
  const back = h('a', { class: 'icon-btn back-btn', href: `#/${dest}`, 'aria-label': `Back to ${title}`, title: `Back to ${title}` }, icon('back'));
  const detailHeader = h('header', { class: 'detail-header' }, back, detailTitle, detailActions);
  const detailBody = h('div', { class: 'detail-body' });
  const detail = h('div', { class: 'detail-column' }, detailHeader, detailBody);
  const root = h('section', { class: 'dest-page', dataset: { dest } }, list, detail);
  return {
    root, list, listBody, listActions, detail, detailBody, detailActions, detailHeader, detailTitle, back,
    setDetail(text, actions = []) { detailTitle.textContent = text || ''; detailActions.replaceChildren(...actions.filter(Boolean)); },
    showDetail(open) { root.classList.toggle('has-detail', !!open); },
  };
}

/**
 * Render a view either into a routed container or, without one, a dialog.
 * The returned object matches openModal's so existing views need no other
 * change. The router calls `container._view.leave()` before navigating away.
 */
export function mountView({ container, title, content, onClose, beforeClose, ...rest }) {
  if (!container) return openModal({ title, content, onClose, beforeClose, ...rest });
  const previous = container._view;
  if (previous) previous.dispose();
  const body = h('div', { class: 'view-body' });
  if (content) body.append(content);
  container.replaceChildren(body);
  let closed = false;
  const dispose = () => { if (closed) return; closed = true; onClose?.(); };
  const view = {
    dispose,
    async leave() { if (closed) return true; if (beforeClose && !(await beforeClose())) return false; dispose(); return true; },
  };
  container._view = view;
  // An embedded view has no window to close; navigation replaces it.
  const close = () => view.leave();
  return { close, body, dialog: body, embedded: true };
}

/** Loading / error placeholders that keep the column's layout. */
export function loadingRow(text = 'Loading…') { return h('p', { class: 'muted pad', role: 'status', text }); }
export function errorRow(error, retry) {
  return h('div', { class: 'inline-error', role: 'alert' }, h('span', { text: error?.message || "Can't reach the server." }),
    retry ? h('button', { class: 'btn', type: 'button', text: 'Try again', onclick: retry }) : null);
}
