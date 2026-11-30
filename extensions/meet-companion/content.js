(() => {
  'use strict';

  if (window.__harnessMeetCompanion) return;
  window.__harnessMeetCompanion = true;

  const { CaptionReducer, clean, bytes } = window.HarnessMeetCaptions;
  let reducer = new CaptionReducer(crypto.randomUUID());
  let generation = 0;
  let sessionId = '';
  const nodeKeys = new WeakMap();
  let nodeSequence = 0;
  let observer = null;
  let container = null;
  let selecting = false;
  let capturing = false;
  let started = false;
  let hovered = null;
  let selected = null;
  let history = [];
  let pairedUrl = '';
  let expiresAt = 0;
  let queue = [];
  let inFlight = false;
  let retryTimer = 0;
  let mutationTimer = 0;
  let retryCount = 0;
  let dropped = 0;

  const MAX_QUEUE = 100;
  const MAX_QUEUE_BYTES = 200_000;

  const host = document.createElement('div');
  host.dataset.harnessMeetCompanion = '';
  const shadow = host.attachShadow({ mode: 'open' });
  const style = document.createElement('style');
  style.textContent = `
    :host { all: initial; }
    .control { position: fixed; right: 18px; bottom: 18px; z-index: 2147483647; max-width: min(430px, calc(100vw - 36px)); box-sizing: border-box; padding: 12px; border: 1px solid #7c84ff; border-radius: 12px; background: #141517; color: #ececf1; box-shadow: 0 8px 30px #0007; font: 14px/1.4 system-ui, sans-serif; }
    .title { font-weight: 650; margin-bottom: 4px; }
    .status { margin-bottom: 9px; white-space: pre-wrap; }
    .error { color: #ff9b92; }
    .buttons { display: flex; flex-wrap: wrap; gap: 6px; }
    button { padding: 6px 9px; border: 1px solid #a0a3ad; border-radius: 7px; background: #292a30; color: #ececf1; font: 13px system-ui, sans-serif; cursor: pointer; }
    button.stop { border-color: #ff7b72; color: #ffb4ae; }
    button:focus-visible { outline: 2px solid #a8adff; outline-offset: 2px; }
    button[hidden] { display: none; }
    .highlight { display: none; position: fixed; z-index: 2147483646; pointer-events: none; border: 3px solid #7c84ff; border-radius: 5px; box-sizing: border-box; background: #7c84ff18; }
  `;
  const control = document.createElement('div');
  control.className = 'control';
  control.setAttribute('role', 'region');
  control.setAttribute('aria-label', 'Harness caption capture');
  const title = document.createElement('div');
  title.className = 'title';
  title.textContent = 'Harness Meet Companion';
  const status = document.createElement('div');
  status.className = 'status';
  status.setAttribute('role', 'status');
  status.setAttribute('aria-live', 'polite');
  const buttons = document.createElement('div');
  buttons.className = 'buttons';
  const parentButton = button('Parent');
  const backButton = button('Back');
  const confirmButton = button('Confirm captions');
  const selectButton = button('Select captions area');
  const cancelButton = button('Cancel');
  const stopButton = button('Stop');
  stopButton.className = 'stop';
  buttons.append(parentButton, backButton, confirmButton, selectButton, cancelButton, stopButton);
  control.append(title, status, buttons);
  const highlight = document.createElement('div');
  highlight.className = 'highlight';
  shadow.append(style, control, highlight);
  document.documentElement.append(host);

  function button(label) {
    const value = document.createElement('button');
    value.type = 'button';
    value.textContent = label;
    return value;
  }

  function setStatus(message, error = false) {
    status.textContent = message;
    status.classList.toggle('error', error);
  }

  function showSelectionControls() {
    for (const value of [parentButton, backButton, confirmButton, cancelButton]) value.hidden = !selecting;
    selectButton.hidden = selecting || !started;
    stopButton.hidden = !started && !capturing;
    title.textContent = capturing ? 'Harness capturing captions' : 'Harness Meet Companion';
  }

  function normalizedMeetUrl(value) {
    const url = new URL(value);
    const path = url.pathname.replace(/\/$/, '');
    if (url.protocol !== 'https:' || url.hostname !== 'meet.google.com' || url.port
        || !/^\/[a-z]{3}-[a-z]{4}-[a-z]{3}$/.test(path)) throw new Error('Not a Google Meet meeting.');
    return `${url.origin}${path}`;
  }

  function visible(element) {
    if (!element?.isConnected) return false;
    const rect = element.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0 || rect.bottom <= 0 || rect.right <= 0
        || rect.top >= innerHeight || rect.left >= innerWidth) return false;
    for (let node = element; node; node = node.parentElement) {
      const css = getComputedStyle(node);
      if (node.hidden || node.getAttribute('aria-hidden') === 'true' || css.display === 'none'
          || ['hidden', 'collapse'].includes(css.visibility) || css.opacity === '0') return false;
    }
    return true;
  }

  function visibleText(element) {
    if (!element || !visible(element)) return '';
    const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
    const text = [];
    while (walker.nextNode()) {
      const node = walker.currentNode;
      if (!visible(node.parentElement)) continue;
      const range = document.createRange();
      range.selectNodeContents(node);
      if ([...range.getClientRects()].some((rect) => {
        let left = Math.max(0, rect.left), right = Math.min(innerWidth, rect.right);
        let top = Math.max(0, rect.top), bottom = Math.min(innerHeight, rect.bottom);
        for (let parent = node.parentElement; parent; parent = parent.parentElement) {
          const css = getComputedStyle(parent);
          const bounds = parent.getBoundingClientRect();
          if (css.overflowX !== 'visible') { left = Math.max(left, bounds.left); right = Math.min(right, bounds.right); }
          if (css.overflowY !== 'visible') { top = Math.max(top, bounds.top); bottom = Math.min(bottom, bounds.bottom); }
        }
        return right > left && bottom > top;
      })) text.push(node.textContent);
    }
    return clean(text.join(''));
  }

  function acceptable(element) {
    if (!element || !visible(element) || ['BODY', 'HTML'].includes(element.tagName)
        || element === host || element.contains(host) || host.contains(element)) return false;
    const rect = element.getBoundingClientRect();
    const viewport = Math.max(1, innerWidth * innerHeight);
    const area = rect.width * rect.height;
    if (area / viewport > 0.7 || (rect.width > innerWidth * 0.95 && rect.height > innerHeight * 0.4)) return false;
    return (element.textContent || '').length <= 12_000;
  }

  function outline(element) {
    if (!element || !visible(element)) { highlight.style.display = 'none'; return; }
    const rect = element.getBoundingClientRect();
    highlight.style.display = 'block';
    highlight.style.left = `${rect.left}px`;
    highlight.style.top = `${rect.top}px`;
    highlight.style.width = `${rect.width}px`;
    highlight.style.height = `${rect.height}px`;
  }

  function insideControl(event) {
    return event.composedPath().includes(host);
  }

  function onOver(event) {
    if (!selecting || insideControl(event) || !(event.target instanceof Element)) return;
    hovered = event.target;
    outline(hovered);
    if (!acceptable(hovered)) setStatus('That element is not a bounded captions area. Hover another element or click then use Parent.', true);
  }

  function onClick(event) {
    if (!selecting || insideControl(event)) return;
    event.preventDefault();
    event.stopPropagation();
    if (!(event.target instanceof Element)) return;
    if (!acceptable(event.target)) { setStatus('Select a visible captions container, not body/html or a page-wide region.', true); return; }
    if (selected && selected !== event.target) history.push(selected);
    selected = event.target;
    outline(selected);
    setStatus('Selected. Use Parent or Back if needed, then Confirm captions.');
  }

  function onKey(event) {
    if (!selecting) return;
    if (event.key === 'Escape') { event.preventDefault(); cancelSelection(); }
  }

  function beginSelection() {
    if (!started) return;
    disconnectObserver();
    capturing = false;
    selecting = true;
    selected = null;
    hovered = null;
    history = [];
    document.addEventListener('mouseover', onOver, true);
    document.addEventListener('click', onClick, true);
    document.addEventListener('keydown', onKey, true);
    setStatus('Enable Meet captions. Hover and click the live captions container, then Confirm. Nothing else on the page is observed.');
    showSelectionControls();
  }

  function cancelSelection() {
    selecting = false;
    selected = null;
    history = [];
    highlight.style.display = 'none';
    document.removeEventListener('mouseover', onOver, true);
    document.removeEventListener('click', onClick, true);
    document.removeEventListener('keydown', onKey, true);
    setStatus('Caption selection canceled. No captions are being captured.');
    showSelectionControls();
  }

  function confirmSelection() {
    if (!selecting || !acceptable(selected)) { setStatus('Choose a visible, bounded captions element before confirming.', true); return; }
    selecting = false;
    container = selected;
    selected = null;
    history = [];
    highlight.style.display = 'none';
    document.removeEventListener('mouseover', onOver, true);
    document.removeEventListener('click', onClick, true);
    document.removeEventListener('keydown', onKey, true);
    observer = new MutationObserver(scheduleCapture);
    observer.observe(container, { subtree: true, childList: true, characterData: true });
    capturing = true;
    retryCount = 0;
    setStatus('Capturing only displayed captions. Speaker names are included only when explicitly known.');
    showSelectionControls();
    captureNow();
  }

  function disconnectObserver() {
    observer?.disconnect();
    observer = null;
    window.clearTimeout(mutationTimer);
  }

  function blocks() {
    if (!container) return [];
    let elements = [...container.children].filter((element) => element instanceof Element && visibleText(element));
    if (!elements.length && visibleText(container)) elements = [container];
    return elements.map((element) => {
      if (!nodeKeys.has(element)) nodeKeys.set(element, `node-${++nodeSequence}`);
      const knownText = element.querySelector('[data-caption-text]');
      const knownSpeaker = element.getAttribute('data-caption-speaker');
      return {
        key: nodeKeys.get(element),
        text: visibleText(knownText || element),
        speaker: knownSpeaker && knownText && visibleText(knownText) ? clean(knownSpeaker) : null,
      };
    });
  }

  function scheduleCapture() {
    if (!capturing) return;
    window.clearTimeout(mutationTimer);
    mutationTimer = window.setTimeout(captureNow, 60);
  }

  function captureNow() {
    if (!capturing || !started || Date.now() >= expiresAt) return;
    if (!container?.isConnected || !visible(container) || normalizedMeetUrl(location.href) !== pairedUrl) {
      pause('Captions disappeared or the meeting changed. Start again and reselect; nothing is capturing.');
      return;
    }
    const result = reducer.update(blocks());
    dropped += result.dropped;
    const now = new Date().toISOString();
    enqueue(result.changed.map((segment) => ({ ...segment, captured_at: now })));
  }

  function queueBytes() {
    return queue.reduce((total, segment) => total + bytes(segment.text) + (segment.speaker ? bytes(segment.speaker) : 0) + 180, 0);
  }

  function enqueue(changes) {
    for (const segment of changes) {
      const index = queue.findIndex((item) => item.client_id === segment.client_id);
      if (index >= 0) queue[index] = segment;
      else queue.push(segment);
    }
    while (queue.length > MAX_QUEUE || queueBytes() > MAX_QUEUE_BYTES) { queue.shift(); dropped++; }
    updateQueueStatus();
    flush();
  }

  function updateQueueStatus(prefix = '') {
    const suffix = `${queue.length} unsent · ${dropped} dropped/invalid`;
    setStatus(`${prefix || (capturing ? 'Harness capturing captions' : 'Capture paused')} · ${suffix}`, dropped > 0 || queue.length > 0);
  }

  function restoreBatch(batch) {
    const byId = new Map();
    for (const segment of [...batch, ...queue]) {
      const old = byId.get(segment.client_id);
      if (!old || old.revision <= segment.revision) byId.set(segment.client_id, segment);
    }
    queue = [...byId.values()];
    while (queue.length > MAX_QUEUE || queueBytes() > MAX_QUEUE_BYTES) { queue.shift(); dropped++; }
  }

  async function flush() {
    if (inFlight || !capturing || !started || !queue.length || Date.now() >= expiresAt) return;
    window.clearTimeout(retryTimer);
    inFlight = true;
    const ownGeneration = generation;
    const batch = queue.splice(0, 25);
    try {
      const response = await chrome.runtime.sendMessage({ type: 'ingest', sessionId, segments: batch });
      if (ownGeneration !== generation) return;
      if (!response?.ok) {
        const error = new Error(response?.error || 'Caption upload failed.');
        error.code = response?.code;
        throw error;
      }
      retryCount = 0;
      inFlight = false;
      updateQueueStatus();
      flush();
    } catch (error) {
      if (ownGeneration !== generation) return;
      restoreBatch(batch);
      inFlight = false;
      if (error.code === 'revoked') {
        chrome.runtime.sendMessage({ type: 'expire', sessionId }).catch(() => {});
        localStop(`Capture stopped/expired. ${queue.length} captions were not sent.`);
        return;
      }
      retryCount++;
      const delay = Math.min(30, 2 ** Math.min(retryCount - 1, 5));
      updateQueueStatus(`${error.message} Retrying in ${delay}s`);
      retryTimer = window.setTimeout(flush, delay * 1000);
    }
  }

  function pause(message) {
    generation++;
    inFlight = false;
    disconnectObserver();
    capturing = false;
    selecting = false;
    started = false;
    container = null;
    dropped += queue.length;
    queue = [];
    window.clearTimeout(retryTimer);
    setStatus(`${message} ${dropped} dropped/unsent.`, true);
    showSelectionControls();
    chrome.runtime.sendMessage({ type: 'paused', sessionId }).catch(() => {});
  }

  function localStop(message = 'Stopped. Capture authorization and local pairing were cleared.') {
    generation++;
    inFlight = false;
    disconnectObserver();
    capturing = false;
    selecting = false;
    started = false;
    container = null;
    window.clearTimeout(retryTimer);
    dropped += queue.length;
    queue = [];
    highlight.style.display = 'none';
    setStatus(dropped ? `${message} ${dropped} captions were unsent/dropped.` : message, dropped > 0);
    showSelectionControls();
  }

  parentButton.addEventListener('click', () => {
    const parent = selected?.parentElement || hovered?.parentElement;
    if (!acceptable(parent)) { setStatus('That parent is body/html or too large. Keep the current selection or choose another element.', true); return; }
    if (selected) history.push(selected);
    selected = parent;
    outline(selected);
    setStatus('Moved to parent. Confirm or choose Back.');
  });
  backButton.addEventListener('click', () => {
    const previous = history.pop();
    if (!previous) { setStatus('No earlier selection.'); return; }
    selected = previous;
    outline(selected);
  });
  confirmButton.addEventListener('click', confirmSelection);
  cancelButton.addEventListener('click', cancelSelection);
  selectButton.addEventListener('click', beginSelection);
  stopButton.addEventListener('click', async () => {
    localStop('Stopping…');
    const stoppedSession = sessionId;
    try {
      const response = await chrome.runtime.sendMessage({ type: 'stop', sessionId });
      if (stoppedSession !== sessionId) return;
      if (!response?.ok) throw new Error(response.error || 'Stop failed.');
      setStatus('Stopped and revoked. No captions are capturing.');
    } catch (error) {
      if (stoppedSession !== sessionId) return;
      setStatus(`Stopped locally, but Harness could not confirm revocation: ${error.message} Use Stop/revoke in Harness.`, true);
    }
  });

  chrome.runtime.onMessage.addListener((message) => {
    if (message?.type === 'start') {
      try {
        pairedUrl = normalizedMeetUrl(location.href);
        if (message.meetUrl !== pairedUrl) throw new Error('The active Meet URL changed. Start again.');
        expiresAt = new Date(message.expiresAt).getTime();
        if (!Number.isFinite(expiresAt) || expiresAt <= Date.now()) throw new Error('Pairing expired. Start again in Harness.');
        if (typeof message.sessionId !== 'string' || !message.sessionId) throw new Error('Start a fresh capture from the extension popup.');
        localStop();
        sessionId = message.sessionId;
        reducer = new CaptionReducer(crypto.randomUUID());
        started = true;
        dropped = 0;
        retryCount = 0;
        beginSelection();
      } catch (error) { localStop(error.message); }
    } else if (message?.type === 'stopped' && message.sessionId === sessionId) {
      localStop();
    }
  });

  window.setInterval(() => {
    if (!started) return;
    if (Date.now() >= expiresAt) {
      chrome.runtime.sendMessage({ type: 'expire', sessionId }).catch(() => {});
      localStop('Capture expired. Pair again from Harness to restart.');
      return;
    }
    let currentUrl = '';
    try { currentUrl = normalizedMeetUrl(location.href); } catch { /* handled below */ }
    if (currentUrl !== pairedUrl) pause('Meeting navigation detected. Explicitly start again on the new meeting.');
    else if (capturing && (!container?.isConnected || !visible(container))) pause('The selected captions area disappeared. Start again and reselect it.');
    else if (selecting) outline(selected || hovered);
  }, 1000);

  setStatus('Paired. Use the extension popup Start button on this Meet tab; no captions are capturing yet.');
  showSelectionControls();
})();
