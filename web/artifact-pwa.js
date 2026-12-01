import { h, openModal } from './ui.js';

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
let installEvent = null;
let manifestId = null;
let registration = null;
const initialArtifact = requestedArtifact();
let nativePromptEligible = Boolean(initialArtifact);

export function requestedArtifact() {
  const match = /^\/artifact-app\/([^/]+)$/.exec(location.pathname);
  return match && UUID.test(match[1]) ? match[1].toLowerCase() : null;
}

export function setArtifactApp(id) {
  if (!UUID.test(id)) return;
  id = id.toLowerCase();
  if (manifestId !== id) {
    if (id !== initialArtifact) nativePromptEligible = false;
    installEvent = null;
    manifestId = id;
    let link = document.querySelector('link[rel="manifest"]');
    if (!link) { link = h('link', { rel: 'manifest' }); document.head.append(link); }
    link.href = `/artifact-app/${id}/manifest.webmanifest`;
  }
  // Replace the URL without unloading the editor or its unsaved in-memory draft.
  history.replaceState(null, '', `/artifact-app/${id}#/chats/artifacts/${id}`);
  if (isSecureContext && 'serviceWorker' in navigator && !registration) {
    registration = navigator.serviceWorker.register('/artifact-sw.js', { scope: '/artifact-app/', updateViaCache: 'none' }).catch(() => { registration = null; });
  }
}

window.addEventListener('beforeinstallprompt', (event) => {
  // An event has no manifest identity. Never relabel a late event from a
  // previously selected artifact; a fresh page pins the native prompt target.
  if (!nativePromptEligible || !manifestId || requestedArtifact() !== manifestId) return;
  event.preventDefault();
  installEvent = { id: manifestId, event };
});
window.addEventListener('appinstalled', () => { installEvent = null; });

export function installArtifact(id) {
  const prompt = installEvent;
  if (prompt?.id === id.toLowerCase()) {
    installEvent = null;
    prompt.event.prompt();
    return;
  }
  openModal({ title: 'Install this artifact', content: h('div', {},
    h('p', { text: 'Use your browser’s Install app or Add to Home Screen action for this page. If it is unavailable, continue in this browser. Installation support varies by browser.' }),
    h('p', { class: 'muted', text: 'This app opens this artifact after sign-in. A connection is required to view, save or edit it.' }),
    h('a', { class: 'btn', href: `/artifact-app/${id}`, target: '_blank', rel: 'noopener', text: 'Open artifact in its own window' }),
  ) });
}

if (initialArtifact) setArtifactApp(initialArtifact);
