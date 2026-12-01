// Automations: scheduled jobs (Scheduled), what ran (History, which also
// holds the activity feed and monthly recap) and the stop controls.
import { request, getToken } from './api.js';
import { h, toast, openModal, confirmDialog, debounce, segmented, statTiles, emptyState, icon, mountView, switchControl } from './ui.js';
import { scheduleFields } from './schedule-form.js';
import { openActivity } from './activity.js';

function when(value) {
  if (!value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}
const compact = n => (Number(n) >= 10000 ? `${Math.round(Number(n) / 1000)}k` : String(n ?? 0));
const scheduleText = job => {
  if (job.kind === 'once') return `Once · ${when(job.expr) || job.expr || ''}`;
  if (job.kind === 'interval') return `Every ${job.expr}`;
  if (job.kind === 'cron') return cronText(job.expr) || `Repeats · ${job.expr || ''}`;
  return `${job.kind || 'Schedule'} · ${job.expr || ''}`;
};
// Plain words for the daily and weekly schedules the editor makes.
const DAYS = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
function cronText(expr) {
  const parts = String(expr || '').trim().split(/\s+/);
  if (parts.length !== 5 || !/^\d+$/.test(parts[0]) || !/^\d+$/.test(parts[1]) || parts[2] !== '*' || parts[3] !== '*') return '';
  const time = new Date(2000, 0, 1, Number(parts[1]), Number(parts[0])).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
  if (parts[4] === '*') return `Every day at ${time}`;
  if (/^[0-7]$/.test(parts[4])) return `Every ${DAYS[Number(parts[4]) % 7]} at ${time}`;
  if (parts[4] === '1-5') return `Weekdays at ${time}`;
  return '';
}
const STATUS = { ok: 'Succeeded', success: 'Succeeded', completed: 'Succeeded', failed: 'Failed', error: 'Failed', running: 'Running', cancelled: 'Cancelled', skipped: 'Skipped' };

/**
 * #/automations[/history|/<jobId>]. `go(path)` navigates within the app.
 */
export function renderAutomations(container, { route = [], user, onOpenConversation, go } = {}) {
  const account = getToken(), controller = new AbortController();
  let closed = false, status = null, jobs = null;
  const alive = () => !closed && account === getToken();
  const view = mountView({ container, title: 'Automations', onClose: () => { closed = true; controller.abort(); } });
  const root = view.body;
  root.classList.add('page', 'automations-page');
  const section = route[0] === 'history' ? 'history' : route[0] ? 'job' : 'scheduled';

  if (section === 'job') return renderJobDetail(route[0]);

  const add = h('button', { class: 'btn primary', type: 'button', onclick: () => openJobEditor({ onSaved: () => loadJobs() }) }, icon('plus', 18), h('span', { text: 'Add automation' }));
  const header = h('header', { class: 'page-header' }, h('div', { class: 'page-title-block' }, h('h1', { class: 'page-title', text: 'Automations' }),
    h('p', { class: 'muted', text: 'Work Burrow does on a schedule, and what it has done.' })), h('div', { class: 'page-actions' }, add));
  const tiles = h('div', {}, statTiles([{ icon: 'play', value: '–', caption: 'Runs today' }, { icon: 'chart', value: '–', caption: 'Tokens today' }, { icon: 'automations', value: '–', caption: 'Next run' }]));
  const tabs = segmented([{ value: 'scheduled', label: 'Scheduled' }, { value: 'history', label: 'History' }], section, value => go?.(value === 'history' ? '#/automations/history' : '#/automations'), { label: 'Automations view' });
  const banner = h('div');
  const content = h('div', { class: 'page-body' });
  const controls = h('section', { class: 'sheet-section controls-section' });
  root.replaceChildren(header, banner, tiles, tabs, content, section === 'scheduled' ? controls : '');

  async function loadStatus() {
    try {
      status = await request('/v1/autonomy', { signal: controller.signal });
      if (!alive()) return;
      renderStatus();
    } catch (e) { if (alive() && e.name !== 'AbortError') banner.replaceChildren(h('p', { class: 'form-error', role: 'alert', text: e.message })); }
  }
  function nextRun() {
    const upcoming = (jobs || []).filter(j => j.enabled && j.next_run_at).map(j => new Date(j.next_run_at)).filter(d => !Number.isNaN(d.getTime())).sort((a, b) => a - b)[0];
    if (!upcoming) return '–';
    const today = new Date().toDateString() === upcoming.toDateString();
    return today ? upcoming.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' }) : upcoming.toLocaleDateString(undefined, { month: 'short', day: 'numeric' });
  }
  function renderStatus() {
    const a = status?.autonomy || {};
    tiles.replaceChildren(statTiles([
      { icon: 'play', value: a.daily_runs ? `${a.runs_today ?? 0} / ${a.daily_runs}` : String(a.runs_today ?? 0), caption: 'Runs today' },
      { icon: 'chart', value: a.daily_tokens ? `${compact(a.used_tokens_today)} / ${compact(a.daily_tokens)}` : compact(a.used_tokens_today), caption: 'Tokens today' },
      { icon: 'automations', value: nextRun(), caption: 'Next run' },
    ]));
    const notes = [];
    if (a.global_paused) notes.push(h('div', { class: 'notice tone-warn', role: 'status' }, icon('pause', 18), h('span', { text: 'An admin has paused automations for everyone on this server.' })));
    else if (a.paused) notes.push(h('div', { class: 'notice tone-warn', role: 'status' }, icon('pause', 18), h('span', { text: 'Your automations are paused. They won’t run until you resume them.' })));
    banner.replaceChildren(...notes);
    const pause = h('button', { class: 'btn', type: 'button', text: a.paused ? 'Resume my automations' : 'Pause my automations', onclick: async () => {
      pause.disabled = true;
      try { status = await request('/v1/autonomy/estop', { method: 'POST', body: { action: a.paused ? 'resume' : 'pause' } }); if (alive()) renderStatus(); }
      catch (e) { toast(e.message); pause.disabled = false; }
    } });
    const stop = h('button', { class: 'btn danger', type: 'button', text: 'Stop everything', onclick: async () => {
      if (!await confirmDialog({ title: 'Stop everything?', message: 'Cancels every running reply and job, pauses jobs, and stops your sandbox. Other people are unaffected.', confirmLabel: 'Stop everything' })) return;
      stop.disabled = true;
      try { status = await request('/v1/autonomy/estop', { method: 'POST', body: { action: 'kill' } }); toast('Stopped everything.', 'info'); if (alive()) renderStatus(); }
      catch (e) { toast(e.message); stop.disabled = false; }
    } });
    controls.replaceChildren(h('h2', { class: 'section-title', text: 'Controls' }), h('div', { class: 'button-pair' }, pause, stop),
      h('p', { class: 'muted small', text: 'These affect only your account.' }));
  }

  async function loadJobs() {
    // History still loads the list quietly so the Next run tile is right.
    const listed = section === 'scheduled';
    if (listed) content.replaceChildren(h('p', { class: 'muted pad', role: 'status', text: 'Loading automations…' }));
    try {
      const result = await request('/v1/schedules', { signal: controller.signal });
      if (!alive()) return;
      jobs = Array.isArray(result?.data) ? result.data : [];
      if (listed) renderJobs();
      if (status) renderStatus();
    } catch (e) { if (listed && alive() && e.name !== 'AbortError') content.replaceChildren(h('p', { class: 'form-error', role: 'alert', text: e.message }), h('button', { class: 'btn', type: 'button', text: 'Try again', onclick: loadJobs })); }
  }
  function renderJobs() {
    if (!jobs.length) {
      content.replaceChildren(emptyState({ icon: 'automations', title: 'No automations yet', text: 'No automations yet. Add one, or ask Burrow in chat to remind you or check something on a schedule.',
        action: h('button', { class: 'btn primary', type: 'button', text: 'Add automation', onclick: () => openJobEditor({ onSaved: () => loadJobs() }) }) }));
      return;
    }
    content.replaceChildren(h('div', { class: 'card-list' }, ...jobs.map(job => h('a', { class: 'card-row job-row', href: `#/automations/${encodeURIComponent(job.id)}` },
      h('span', { class: `card-row-icon${job.enabled ? '' : ' off'}` }, icon(job.enabled ? 'automations' : 'pause', 20)),
      h('span', { class: 'card-row-text' }, h('span', { class: 'card-row-title', text: job.name || 'Automation' }),
        h('span', { class: 'card-row-sub', text: job.running_run_id ? 'Running now' : job.enabled ? `Next ${when(job.next_run_at) || '—'} · ${scheduleText(job)}` : `Paused · ${scheduleText(job)}` })),
      job.failure_streak > 0 ? h('span', { class: 'status-chip tone-danger', text: `Failed ${job.failure_streak}×` }) : job.last_status ? h('span', { class: 'status-chip', text: STATUS[job.last_status] || job.last_status }) : null,
      h('span', { class: 'nav-row-chevron' }, icon('chevron', 16))))));
  }

  if (section === 'history') {
    const host = h('div');
    content.replaceChildren(host);
    openActivity({ container: host, onOpenConversation });
  }
  loadStatus();
  loadJobs();
  return view;

  // ---------- one job ----------
  async function renderJobDetail(id) {
    root.classList.add('page', 'automations-page');
    const head = h('header', { class: 'page-header' }, h('a', { class: 'icon-btn back-btn', href: '#/automations', 'aria-label': 'Back to Automations', title: 'Back to Automations' }, icon('back')),
      h('div', { class: 'page-title-block' }, h('h1', { class: 'page-title', text: 'Automation' })));
    const body = h('div', { class: 'page-body' }, h('p', { class: 'muted pad', role: 'status', text: 'Loading…' }));
    root.replaceChildren(head, body);
    let job;
    try {
      const result = await request('/v1/schedules', { signal: controller.signal });
      job = (result?.data || []).find(j => j.id === id);
    } catch (e) { if (alive()) body.replaceChildren(h('p', { class: 'form-error', role: 'alert', text: e.message })); return view; }
    if (!alive()) return view;
    if (!job) { body.replaceChildren(emptyState({ icon: 'automations', title: 'Automation not found', text: 'It may have been deleted.', action: h('a', { class: 'btn', href: '#/automations', text: 'All automations' }) })); return view; }
    head.querySelector('.page-title').textContent = job.name || 'Automation';
    const runNow = h('button', { class: 'btn primary', type: 'button', onclick: async () => {
      runNow.disabled = true;
      try { const r = await request(`/v1/schedules/${job.id}/run`, { method: 'POST' }); toast('Started.', 'info'); if (r?.conversation_id) onOpenConversation?.(r.conversation_id); }
      catch (e) { toast(e.message); } finally { runNow.disabled = false; }
    } }, icon('play', 18), h('span', { text: 'Run now' }));
    const edit = h('button', { class: 'btn', type: 'button', onclick: () => openJobEditor({ job, onSaved: () => renderJobDetail(id) }) }, icon('compose', 18), h('span', { text: 'Edit' }));
    head.append(h('div', { class: 'page-actions' }, edit, runNow));
    const enabled = switchControl('On', job.enabled, async (on, input) => {
      input.disabled = true;
      try { await request(`/v1/schedules/${job.id}`, { method: 'PATCH', body: { enabled: on } }); job.enabled = on; renderJobDetail(id); }
      catch (e) { toast(e.message); input.checked = !on; input.disabled = false; }
    }, { help: 'Turn off to pause this automation without deleting it.' });
    const runs = h('div', { class: 'card-list' }, h('p', { class: 'muted pad', text: 'Loading runs…' }));
    const del = h('button', { class: 'btn danger', type: 'button', text: 'Delete automation', onclick: async () => {
      if (!await confirmDialog({ title: 'Delete automation?', message: `“${job.name || 'This automation'}” stops and is removed. Past results stay in Notifications.`, confirmLabel: 'Delete' })) return;
      try { await request(`/v1/schedules/${job.id}`, { method: 'DELETE' }); go?.('#/automations'); } catch (e) { toast(e.message); }
    } });
    body.replaceChildren(
      h('section', { class: 'sheet-section' }, enabled,
        h('dl', { class: 'facts' },
          h('dt', { text: 'Schedule' }), h('dd', { text: `${scheduleText(job)} (${job.tz || 'UTC'})` }),
          h('dt', { text: 'Next run' }), h('dd', { text: job.enabled ? when(job.next_run_at) || '—' : 'Paused' }),
          h('dt', { text: 'Last result' }), h('dd', { text: `${STATUS[job.last_status] || job.last_status || '—'}${job.failure_streak > 0 ? ` · failed ${job.failure_streak} in a row` : ''}` }),
          h('dt', { text: 'Notifies' }), h('dd', { text: job.notify === false ? 'No' : 'Yes, in Notifications and on your phone' }))),
      h('section', { class: 'sheet-section' }, h('h2', { class: 'section-title', text: 'What Burrow does' }), h('p', { class: 'prewrap', text: job.prompt || '' })),
      h('section', { class: 'sheet-section' }, h('h2', { class: 'section-title', text: 'Recent runs' }), runs),
      h('section', { class: 'sheet-section danger-zone' }, del));
    try {
      const result = await request(`/v1/schedules/${job.id}/runs`, { query: { limit: 20 }, signal: controller.signal });
      if (!alive()) return view;
      const list = Array.isArray(result?.data) ? result.data : [];
      runs.replaceChildren(...(list.length ? list.map(run => h(run.conversation_id ? 'button' : 'div', { class: 'card-row', type: run.conversation_id ? 'button' : undefined, onclick: run.conversation_id ? () => onOpenConversation?.(run.conversation_id) : undefined },
        h('span', { class: 'card-row-text' }, h('span', { class: 'card-row-title', text: when(run.started_at) }),
          h('span', { class: 'card-row-sub', text: `${compact(run.tokens)} tokens · ${Math.round(Number(run.seconds) || 0)}s${run.error ? ` · ${run.error}` : ''}` })),
        h('span', { class: `status-chip${/fail|error/.test(run.status) ? ' tone-danger' : ''}`, text: STATUS[run.status] || run.status || '—' })))
        : [h('p', { class: 'muted pad', text: 'No runs yet.' })]));
    } catch (e) { if (alive()) runs.replaceChildren(h('p', { class: 'form-error', text: e.message })); }
    return view;
  }
}

// ---------- editor sheet ----------

export function openJobEditor({ job = null, onSaved } = {}) {
  const defaultTz = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
  const controller = new AbortController();
  let dirty = false;
  const nameInput = h('input', { type: 'text', required: true, maxlength: '120', autocomplete: 'off' });
  const schedule = scheduleFields(() => runPreview());
  const tzInput = h('input', { type: 'text', autocomplete: 'off' });
  const preview = h('p', { class: 'muted small', role: 'status' });
  const promptInput = h('textarea', { rows: '5', required: true, placeholder: 'What should Burrow do each time? For example: Check the weather in Kuwait City and tell me if I need a jacket.' });
  const notify = switchControl('Notify me', true, () => {}, { help: 'Results go to Notifications and your phone.' });
  const maxSteps = h('input', { type: 'number', min: '1', step: '1' });
  const maxTokens = h('input', { type: 'number', min: '1', step: '1' });
  const maxSeconds = h('input', { type: 'number', min: '1', step: '1' });
  const formError = h('p', { class: 'form-error', role: 'alert' });
  const submit = h('button', { class: 'btn primary', type: 'submit', text: job ? 'Save' : 'Add automation' });
  const field = (label, node) => h('label', { class: 'field' }, h('span', { text: label }), node);
  const form = h('form', { class: 'sheet-form' },
    field('Name', nameInput), schedule.element, field('Time zone', tzInput), preview,
    field('What should Burrow do?', promptInput), notify,
    h('details', {}, h('summary', { text: 'Work limits' }), field('Max steps', maxSteps), field('Max tokens', maxTokens), field('Max seconds', maxSeconds)),
    formError, h('div', { class: 'modal-actions pair' }, h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => modal.close() }), submit));
  form.addEventListener('input', () => { dirty = true; });
  const modal = openModal({ title: job ? 'Edit automation' : 'New automation', content: form, sheet: true,
    beforeClose: async () => !dirty || await confirmDialog({ title: 'Discard changes?', message: 'Your unsaved changes will be lost.', confirmLabel: 'Discard changes' }),
    onClose: () => controller.abort() });
  const numOrNull = value => { const t = String(value ?? '').trim(); if (!t) return null; const n = Number(t); return Number.isFinite(n) ? n : null; };
  let previewVersion = 0;
  const previewRequest = debounce(async turn => {
    if (controller.signal.aborted) return;
    try {
      const result = await request('/v1/schedules/preview', { method: 'POST', body: { ...schedule.get(), tz: tzInput.value.trim() }, signal: controller.signal });
      if (turn !== previewVersion) return;
      const next = Array.isArray(result?.next_local) ? result.next_local : [];
      preview.textContent = next.length ? `Next runs: ${next.join(' · ')}` : '';
    } catch (e) { if (turn === previewVersion && e.name !== 'AbortError') preview.textContent = e.message || 'Could not preview this schedule.'; }
  }, 400);
  function runPreview() { previewRequest(++previewVersion); }
  tzInput.addEventListener('input', runPreview);
  tzInput.value = job?.tz || defaultTz;
  if (job) {
    nameInput.value = job.name || ''; schedule.set(job); promptInput.value = job.prompt || ''; notify.input.checked = job.notify !== false;
    maxSteps.value = job.max_steps ?? ''; maxTokens.value = job.max_tokens ?? ''; maxSeconds.value = job.max_seconds ?? '';
  }
  request('/v1/autonomy', { signal: controller.signal }).then(v => {
    const d = v?.defaults?.job || {};
    maxSteps.placeholder = d.max_steps != null ? String(d.max_steps) : ''; maxTokens.placeholder = d.max_tokens != null ? String(d.max_tokens) : ''; maxSeconds.placeholder = d.max_seconds != null ? String(d.max_seconds) : '';
  }).catch(() => {});
  runPreview();
  form.addEventListener('submit', async event => {
    event.preventDefault();
    formError.textContent = '';
    const name = nameInput.value.trim(), prompt = promptInput.value.trim();
    let timing;
    try { timing = schedule.get(); } catch (e) { formError.textContent = e.message; return; }
    if (!name || !prompt) { formError.textContent = 'Enter a name and what you want Burrow to do.'; return; }
    const payload = { name, ...timing, tz: tzInput.value.trim(), prompt, notify: notify.input.checked };
    const budget = { max_steps: numOrNull(maxSteps.value), max_tokens: numOrNull(maxTokens.value), max_seconds: numOrNull(maxSeconds.value) };
    for (const [key, value] of Object.entries(budget)) if (job || value !== null) payload[key] = value;
    submit.disabled = true;
    try {
      if (job) await request(`/v1/schedules/${job.id}`, { method: 'PATCH', body: payload });
      else await request('/v1/schedules', { method: 'POST', body: payload });
      dirty = false; modal.close(); onSaved?.();
    } catch (e) { formError.textContent = e.message || "Can't reach the server"; }
    finally { submit.disabled = false; }
  });
  return modal;
}

// ---------- Settings → Admin → Automations for everyone ----------

export function renderAdminAutomations(container) {
  const state = h('p', { class: 'muted', role: 'status', text: 'Loading…' });
  const button = (text, action, cls = 'btn') => h('button', { class: cls, type: 'button', text, onclick: async event => {
    if (action === 'kill' && !await confirmDialog({ title: 'Stop all runs now?', message: 'Cancels every running reply and job for every user, pauses jobs server-wide, and stops all sandboxes.', confirmLabel: 'Stop all runs' })) return;
    event.currentTarget.disabled = true;
    try {
      const result = await request('/v1/admin/estop', { method: 'POST', body: { action } });
      const cancelled = result?.cancelled_runs ?? 0;
      toast(action === 'pause' ? 'Paused automations for everyone.' : action === 'resume' ? 'Resumed automations for everyone.' : `Stopped all runs (${cancelled} cancelled).`, 'info');
    } catch (e) { toast(e.message); }
    load();
  } });
  container.replaceChildren(h('p', { class: 'muted small', text: 'Affects every user on this server. Use these if something is running away or the server needs a quiet moment.' }), state,
    h('div', { class: 'stack-buttons' }, button('Pause everyone’s automations', 'pause'), button('Resume everyone’s automations', 'resume'), button('Stop all runs now', 'kill', 'btn danger-solid')));
  async function load() {
    try { const v = await request('/v1/autonomy'); state.textContent = v?.autonomy?.global_paused ? 'Automations are paused for everyone.' : 'Automations are running normally.'; }
    catch (e) { state.textContent = e.message; }
  }
  load();
}
