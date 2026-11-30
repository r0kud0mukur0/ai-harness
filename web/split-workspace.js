import { h, toast, confirmDialog } from './ui.js';

const CHAT_ID = /^[0-9a-f-]{36}$/i;
const MIME = 'application/x-harness-chat';

// Each pane runs the existing chat client, retaining its own draft, stream,
// approvals and scroll position without duplicating the chat implementation.
export function installSplitWorkspace({ main, chat }) {
  const embedded = new URLSearchParams(location.search).get('pane') === '1';
  if (embedded) {
    document.documentElement.classList.add('embedded-chat');
    return { reset() {}, add(id) { parent.postMessage({type:'harness-split-chat',id}, location.origin); } };
  }
  const host = h('div', { class: 'chat-workspace', 'aria-label': 'Chat workspace' });
  main.before(host); host.append(main);
  const panes = [];
  const targets = h('div', { class: 'split-targets', hidden: true });
  for (let slot = 0; slot < 4; slot++) targets.append(h('div', {
    class: 'split-target', text: `Open chat here · ${slot + 1}`,
    ondragover: event => { event.preventDefault(); event.dataTransfer.dropEffect = 'copy'; },
    ondrop: event => {
      event.preventDefault(); targets.hidden = true;
      const id = event.dataTransfer.getData(MIME);
      if (CHAT_ID.test(id)) add(id, slot);
    },
  }));
  host.append(targets);
  function layout() {
    host.dataset.count = String(panes.length + 1);
    window.dispatchEvent(new Event('harness-pane-layout'));
    host.querySelectorAll('.chat-pane').forEach((pane, index) => pane.dataset.position = String(index + 2));
  }
  function add(id, slot = 3) {
    if (!CHAT_ID.test(id)) return;
    const existing = panes.find(p => p.id === id);
    if (existing) { position(existing.pane,slot); existing.frame.focus(); return; }
    if (chat.conversationId === id) { position(main,slot); chat.inputEl.focus(); return; }
    if (panes.length === 3) { toast('Four chats are already open. Close a pane to open another.'); return; }
    const frame = h('iframe', { class: 'chat-pane-frame', title: 'Chat conversation', src: `/?pane=1#c=${encodeURIComponent(id)}` });
    const pane = h('section', { class: 'chat-pane', 'aria-label': 'Additional chat' });
    const handle = h('span', { text: 'Chat', class: 'pane-drag-handle', draggable: 'true', title: 'Drag to move this chat' });
    handle.addEventListener('dragstart', event => { event.dataTransfer.setData(MIME, id); event.dataTransfer.effectAllowed = 'move'; targets.hidden = false; });
    const close = h('button', { class: 'icon-btn', type: 'button', text: '×', 'aria-label': 'Close chat pane', onclick: async () => {
      if (!await confirmDialog({ title: 'Close this pane?', message: 'Unsent text in this pane will be lost. Running replies continue in the background.', confirmLabel: 'Close pane' })) return;
      pane.remove(); panes.splice(panes.findIndex(p => p.pane === pane), 1); layout();
    } });
    pane.append(h('header', { class: 'pane-controls' }, handle, close), frame);
    panes.push({ id, pane, frame });
    host.insertBefore(pane, targets);
    pane.style.order=String(panes.length);
    position(pane,slot);
    layout();
  }
  function position(pane,slot) {
    const cells=[main,...panes.map(p=>p.pane)].sort((a,b)=>Number(a.style.order)-Number(b.style.order));
    const old=cells.indexOf(pane), target=Math.min(slot,cells.length-1);
    [cells[old],cells[target]]=[cells[target],cells[old]];
    // CSS ordering keeps live iframe documents and unsent drafts intact.
    cells.forEach((cell,index)=>cell.style.order=String(index));
  }
  // Sidebar drags are deliberately distinct from file attachment drops.
  document.addEventListener('dragstart', event => {
    if (event.dataTransfer?.types.includes(MIME)) targets.hidden = false;
  });
  document.addEventListener('dragend', () => { targets.hidden = true; });
  window.addEventListener('message', event => {
    if(event.origin !== location.origin || !panes.some(p=>p.frame.contentWindow===event.source))return;
    if(event.data?.type==='harness-split-chat')add(event.data.id);
  });
  window.addEventListener('harness-account-changed', reset);
  function reset() { for (const p of panes) p.pane.remove(); panes.length = 0; targets.hidden = true; layout(); }
  layout();
  return { add, reset };
}
