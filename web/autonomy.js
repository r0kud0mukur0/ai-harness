// Inbox, scheduled jobs and ESTOP controls for the Harness web UI.

import { request } from './api.js';
import { h, toast, openModal, confirmDialog, debounce } from './ui.js';
import { scheduleFields } from './schedule-form.js';

/** Date and time, short (job times matter to the minute, unlike conversation dates). */
function when(value) {
  if (!value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

export function openInbox({ onOpenConversation, onUnreadChanged } = {}) {
  const modal = openModal({ page: true, title: 'Inbox', wide: true });
  const body = modal.body;
  let unread = 0;
  let before = null;

  const unreadText = h('span', { class: 'muted small' });
  const markAll = h('button', { class: 'btn', type: 'button', text: 'Mark all read' });
  const header = h('div', { class: 'settings-row', style: 'justify-content: space-between; align-items: center;' }, unreadText, markAll);
  const list = h('div', {});
  const footer = h('div', {});
  body.append(header, list, footer);

  const setUnread = (count) => {
    unread = Number(count) || 0;
    unreadText.textContent = `${unread} unread`;
    onUnreadChanged?.(unread);
  };

  async function refreshUnread() {
    try {
      const result = await request('/v1/inbox', { query: { unread: true, limit: 1 } });
      setUnread(result?.unread_count ?? unread);
    } catch {
      // Keep the last known count.
    }
  }

  function renderFooter() {
    footer.replaceChildren();
    if (!before) return;
    const button = h('button', { class: 'btn', type: 'button', text: 'Load more' });
    button.addEventListener('click', async () => {
      button.disabled = true;
      try {
        const result = await request('/v1/inbox', { query: { before, limit: 50 } });
        const items = Array.isArray(result?.data) ? result.data : [];
        for (const item of items) list.append(renderItem(item));
        before = result?.next_before || null;
        setUnread(result?.unread_count ?? unread);
        renderFooter();
      } catch (error) {
        toast(error.message || "Can't reach the server");
        button.disabled = false;
      }
    });
    footer.append(button);
  }

  function renderItem(item) {
    const isUnread = !item.read_at;
    const titleText = `${item.kind === 'job_failed' ? '⚠ ' : ''}${item.title || ''}`;
    const rawBody = String(item.body || '');
    const bodyText = rawBody.length > 300 ? `${rawBody.slice(0, 300)}…` : rawBody;
    const title = h('div', { class: 'small', style: `font-weight: ${isUnread ? '600' : '400'};`, text: titleText });
    const date = h('span', { class: 'muted small', text: when(item.created_at) });
    const head = h('div', { style: 'display: flex; gap: 8px; align-items: baseline; justify-content: space-between;' }, title, date);
    const bodyNode = bodyText ? h('div', { class: 'small', style: 'white-space: pre-wrap; margin-top: 4px;', text: bodyText }) : null;
    const actions = h('div', { style: 'display: flex; gap: 8px; margin-top: 6px;' });
    const del = h('button', { class: 'link-btn', type: 'button', text: 'Delete' });
    actions.append(del);
    let unreadBtn = null;
    if (!isUnread) {
      unreadBtn = h('button', { class: 'link-btn', type: 'button', text: 'Mark unread' });
      actions.append(unreadBtn);
    }
    const node = h('div', { class: 'settings-row', style: 'display: block; padding: 10px 0; border-bottom: 1px solid var(--border);' }, head, bodyNode, actions);
    const open = h('button', { class: 'btn', type: 'button', text: item.conversation_id ? 'Open conversation' : 'Mark read' });
    actions.prepend(open);

    open.addEventListener('click', async () => {
      open.disabled = true;
      let nextItem = item;
      try {
        const result = await request(`/v1/inbox/${item.id}`, { method: 'PATCH', body: { read: true } });
        setUnread(result?.unread_count ?? unread);
        nextItem = result?.item || { ...item, read_at: item.read_at || new Date().toISOString() };
      } catch (error) {
        toast(error.message || "Can't reach the server");
        open.disabled = false;
      }
      if (item.conversation_id) {
        onOpenConversation?.(item.conversation_id);
        modal.close();
        return;
      }
      node.replaceWith(renderItem(nextItem));
    });

    del.addEventListener('click', async (event) => {
      event.stopPropagation();
      del.disabled = true;
      try {
        const result = await request(`/v1/inbox/${item.id}`, { method: 'DELETE' });
        node.remove();
        if (result && typeof result.unread_count === 'number') setUnread(result.unread_count);
        else await refreshUnread();
      } catch (error) {
        toast(error.message || "Can't reach the server");
        del.disabled = false;
      }
    });

    if (unreadBtn) {
      unreadBtn.addEventListener('click', async (event) => {
        event.stopPropagation();
        unreadBtn.disabled = true;
        try {
          const result = await request(`/v1/inbox/${item.id}`, { method: 'PATCH', body: { read: false } });
          setUnread(result?.unread_count ?? unread);
          node.replaceWith(renderItem(result?.item || { ...item, read_at: null }));
        } catch (error) {
          toast(error.message || "Can't reach the server");
          unreadBtn.disabled = false;
        }
      });
    }

    return node;
  }

  async function load() {
    list.replaceChildren(h('p', { class: 'muted small', text: 'Loading…' }));
    footer.replaceChildren();
    try {
      const result = await request('/v1/inbox', { query: { limit: 50 } });
      const items = Array.isArray(result?.data) ? result.data : [];
      setUnread(result?.unread_count ?? 0);
      list.replaceChildren();
      if (!items.length) {
        list.append(h('p', { class: 'muted small', text: 'Nothing here yet. Results of scheduled jobs show up here.' }));
      }
      for (const item of items) list.append(renderItem(item));
      before = result?.next_before || null;
      renderFooter();
    } catch (error) {
      list.replaceChildren(h('p', { class: 'muted small', text: error.message || "Can't reach the server" }));
    }
  }

  markAll.addEventListener('click', async () => {
    markAll.disabled = true;
    try {
      const result = await request('/v1/inbox/read-all', { method: 'POST' });
      setUnread(result?.unread_count ?? 0);
      await load();
    } catch (error) {
      toast(error.message || "Can't reach the server");
    } finally {
      markAll.disabled = false;
    }
  });

  load();
  return modal;
}

export function openJobs({ user, onOpenConversation } = {}) {
  const controller = new AbortController();
  const modal = openModal({ page: true, title: 'Scheduled jobs', wide: true, onClose: () => controller.abort() });
  const body = modal.body;
  const defaultTz = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
  let defaults = { job: {}, subagent: {}, tz: defaultTz };
  let editing = null;

  const statusSection = h('section', { class: 'settings-section' },
    h('h3', { text: 'Background work' }),
    h('p', { class: 'muted small', text: 'Loading…' }),
  );
  const jobsSection = h('section', { class: 'settings-section' },
    h('h3', { text: 'Your jobs' }),
    h('p', { class: 'muted small', text: 'Loading…' }),
  );
  const formSection = h('section', { class: 'settings-section' }, h('h3', { text: 'New job' }));
  const userControls = h('div');
  body.append(jobsSection, formSection,
    h('details', { class: 'settings-section' }, h('summary', { text: 'Manage scheduled work' }), userControls),
    h('details', { class: 'settings-section' }, h('summary', { text: 'Advanced: usage limits and administration' }), statusSection));

  const nameInput = h('input', { type: 'text', required: true, maxlength: '120', autocomplete: 'off' });
  const schedule = scheduleFields(() => runPreview());
  const tzInput = h('input', { type: 'text', autocomplete: 'off' });
  tzInput.value = defaultTz;
  const preview = h('div', { class: 'muted small', style: 'margin-top: 4px;' });
  const promptInput = h('textarea', {
    rows: '4',
    required: true,
    placeholder: 'What should Harness do each time? e.g. Check the weather in Kuwait City and tell me if I need a jacket.',
  });
  const notifyInput = h('input', { type: 'checkbox' });
  notifyInput.checked = true;
  const maxSteps = h('input', { type: 'number', min: '1', step: '1' });
  const maxTokens = h('input', { type: 'number', min: '1', step: '1' });
  const maxSeconds = h('input', { type: 'number', min: '1', step: '1' });
  const formError = h('div', { class: 'form-error' });
  const submitBtn = h('button', { class: 'btn primary', type: 'submit', text: 'Create job' });
  const cancelBtn = h('button', { class: 'btn', type: 'button', text: 'Cancel' });
  cancelBtn.hidden = true;

  const form = h('form', { class: 'settings-form' },
    h('label', { class: 'field' }, h('span', { text: 'Name' }), nameInput),
    schedule.element,
    h('label', { class: 'field' }, h('span', { text: 'Time zone' }), tzInput),
    preview,
    h('label', { class: 'field' }, h('span', { text: 'What should Harness do?' }), promptInput),
    h('label', { class: 'toggle' }, notifyInput, 'Notify my phone'),
    h('details', {},
      h('summary', { text: 'Advanced: work limits' }),
      h('label', { class: 'field' }, h('span', { text: 'Max steps' }), maxSteps),
      h('label', { class: 'field' }, h('span', { text: 'Max tokens' }), maxTokens),
      h('label', { class: 'field' }, h('span', { text: 'Max seconds' }), maxSeconds),
    ),
    formError,
    h('div', { class: 'modal-actions' }, submitBtn, cancelBtn),
  );
  formSection.append(form);

  function numOrNull(value) {
    const trimmed = String(value ?? '').trim();
    if (!trimmed) return null;
    const number = Number(trimmed);
    return Number.isFinite(number) ? number : null;
  }

  function applyDefaults(value) {
    const job = value?.job || {};
    maxSteps.placeholder = job.max_steps != null ? String(job.max_steps) : '';
    maxTokens.placeholder = job.max_tokens != null ? String(job.max_tokens) : '';
    maxSeconds.placeholder = job.max_seconds != null ? String(job.max_seconds) : '';
  }

  let previewVersion = 0;
  const previewRequest = debounce(async turn => {
    if (controller.signal.aborted) return;
    try {
      const result = await request('/v1/schedules/preview', {
        method: 'POST',
        body: { ...schedule.get(), tz: tzInput.value.trim() },
        signal: controller.signal,
      });
      if (turn !== previewVersion) return;
      const next = Array.isArray(result?.next_local) ? result.next_local : [];
      preview.textContent = next.length ? `Next runs: ${next.join(' · ')}` : '';
    } catch (error) {
      if (turn !== previewVersion || error.name === 'AbortError') return;
      preview.textContent = error.message || 'Could not preview this schedule. Try again after reconnecting.';
    }
  }, 400);
  function runPreview() { previewRequest(++previewVersion); }
  tzInput.addEventListener('input', runPreview);

  function startEdit(job) {
    editing = job;
    nameInput.value = job.name || '';
    schedule.set(job);
    tzInput.value = job.tz || defaultTz;
    promptInput.value = job.prompt || '';
    notifyInput.checked = job.notify !== false;
    maxSteps.value = job.max_steps ?? '';
    maxTokens.value = job.max_tokens ?? '';
    maxSeconds.value = job.max_seconds ?? '';
    formSection.querySelector('h3').textContent = 'Edit job';
    submitBtn.textContent = 'Save';
    cancelBtn.hidden = false;
    formError.textContent = '';
    preview.textContent = '';
    runPreview();
  }

  function resetForm() {
    editing = null;
    form.reset();
    schedule.reset();
    tzInput.value = defaultTz;
    promptInput.value = '';
    notifyInput.checked = true;
    maxSteps.value = '';
    maxTokens.value = '';
    maxSeconds.value = '';
    formSection.querySelector('h3').textContent = 'New job';
    submitBtn.textContent = 'Create job';
    cancelBtn.hidden = true;
    formError.textContent = '';
    preview.textContent = '';
    runPreview();
  }

  form.addEventListener('submit', async (event) => {
    event.preventDefault();
    formError.textContent = '';
    const name = nameInput.value.trim();
    let timing;
    try { timing = schedule.get(); } catch (error) { formError.textContent = error.message; return; }
    const prompt = promptInput.value.trim();
    if (!name || !prompt) {
      formError.textContent = 'Enter a name and what you want Harness to do.';
      return;
    }
    const payload = {
      name,
      ...timing,
      tz: tzInput.value.trim(),
      prompt,
      notify: notifyInput.checked,
    };
    const budget = {
      max_steps: numOrNull(maxSteps.value),
      max_tokens: numOrNull(maxTokens.value),
      max_seconds: numOrNull(maxSeconds.value),
    };
    if (editing) {
      payload.max_steps = budget.max_steps;
      payload.max_tokens = budget.max_tokens;
      payload.max_seconds = budget.max_seconds;
    } else {
      if (budget.max_steps !== null) payload.max_steps = budget.max_steps;
      if (budget.max_tokens !== null) payload.max_tokens = budget.max_tokens;
      if (budget.max_seconds !== null) payload.max_seconds = budget.max_seconds;
    }
    submitBtn.disabled = true;
    try {
      if (editing) {
        await request(`/v1/schedules/${editing.id}`, { method: 'PATCH', body: payload });
      } else {
        await request('/v1/schedules', { method: 'POST', body: payload });
      }
      resetForm();
      await loadJobs();
    } catch (error) {
      formError.textContent = error.message || "Can't reach the server";
    } finally {
      submitBtn.disabled = false;
    }
  });

  cancelBtn.addEventListener('click', () => resetForm());

  async function loadStatus() {
    try {
      const result = await request('/v1/autonomy');
      if (result?.defaults) defaults = result.defaults;
      applyDefaults(result?.defaults || defaults);
      renderStatus(result);
    } catch (error) {
      statusSection.replaceChildren(
        h('h3', { text: 'Autonomy status' }),
        h('p', { class: 'muted small', text: error.message || "Can't reach the server" }),
      );
    }
  }

  function adminRow() {
    const row = h('div', { class: 'settings-row' }, h('span', { class: 'label', text: 'Server-wide' }));
    const pauseAll = h('button', { class: 'btn', type: 'button', text: 'Pause all' });
    const resumeAll = h('button', { class: 'btn', type: 'button', text: 'Resume all' });
    const killAll = h('button', { class: 'btn danger', type: 'button', text: 'Stop work for every user' });
    row.append(pauseAll, resumeAll, killAll);

    const run = async (action, button) => {
      if (action === 'kill') {
        const ok = await confirmDialog({
          title: 'Stop work for every user?',
          message: 'Cancels every running reply and job for every user, pauses jobs server-wide, and stops all sandboxes.',
          confirmLabel: 'Stop every user’s work',
          danger: true,
        });
        if (!ok) return;
      }
      button.disabled = true;
      try {
        const result = await request('/v1/admin/estop', { method: 'POST', body: { action } });
        const cancelled = result?.cancelled_runs ?? 0;
        const message = action === 'pause'
          ? 'Paused server-wide'
          : action === 'resume'
            ? 'Resumed server-wide'
            : `Killed all (${cancelled} run${cancelled === 1 ? '' : 's'} cancelled)`;
        toast(message, 'info');
        await loadStatus();
      } catch (error) {
        toast(error.message || "Can't reach the server");
        button.disabled = false;
      }
    };

    pauseAll.addEventListener('click', () => run('pause', pauseAll));
    resumeAll.addEventListener('click', () => run('resume', resumeAll));
    killAll.addEventListener('click', () => run('kill', killAll));
    return row;
  }

  function renderStatus(result) {
    const autonomy = result?.autonomy || {};
    const paused = !!autonomy.paused;
    const globalPaused = !!autonomy.global_paused;
    const usedTokens = autonomy.used_tokens_today ?? 0;
    const dailyTokens = autonomy.daily_tokens ?? 0;
    const runsToday = autonomy.runs_today ?? 0;
    const dailyRuns = autonomy.daily_runs ?? 0;

    const pauseBtn = h('button', { class: 'btn', type: 'button', text: paused ? 'Resume my jobs' : 'Pause my jobs' });
    const stopBtn = h('button', { class: 'btn danger', type: 'button', text: 'Stop my work' });

    pauseBtn.addEventListener('click', async () => {
      pauseBtn.disabled = true;
      try {
        const next = await request('/v1/autonomy/estop', {
          method: 'POST',
          body: { action: paused ? 'resume' : 'pause' },
        });
        if (next?.defaults) defaults = next.defaults;
        applyDefaults(next?.defaults || defaults);
        renderStatus(next);
      } catch (error) {
        toast(error.message || "Can't reach the server");
        pauseBtn.disabled = false;
      }
    });

    stopBtn.addEventListener('click', async () => {
      const ok = await confirmDialog({
        title: 'Stop all of your current work?',
        message: 'Cancels your running replies and jobs, pauses your jobs, and stops your sandbox. Other users are unaffected.',
        confirmLabel: 'Stop my work',
        danger: true,
      });
      if (!ok) return;
      stopBtn.disabled = true;
      try {
        const next = await request('/v1/autonomy/estop', { method: 'POST', body: { action: 'kill' } });
        if (next?.defaults) defaults = next.defaults;
        applyDefaults(next?.defaults || defaults);
        renderStatus(next);
        toast('Stopped everything.', 'info');
      } catch (error) {
        toast(error.message || "Can't reach the server");
        stopBtn.disabled = false;
      }
    });

    const children = [
      h('h3', { text: 'Background work' }),
      h('div', { class: 'settings-row' },
        h('span', { class: 'label', text: paused ? 'Paused' : 'Running' }),
        h('span', { class: 'value', text: paused ? 'Jobs are paused' : 'Jobs are running' }),
      ),
      h('div', { class: 'settings-row' },
        h('span', { class: 'label', text: 'Tokens today' }),
        h('span', { class: 'value', text: `${usedTokens} / ${dailyTokens}` }),
      ),
      h('div', { class: 'settings-row' },
        h('span', { class: 'label', text: 'Runs today' }),
        h('span', { class: 'value', text: `${runsToday} / ${dailyRuns}` }),
      ),
    ];
    if (globalPaused) {
      children.push(h('p', { class: 'muted small', text: 'Paused server-wide by an admin' }));
    }
    if (user?.role === 'admin') children.push(h('details', {}, h('summary', { text: 'Administrator controls — affects every user' }), adminRow()));
    statusSection.replaceChildren(...children);
    userControls.replaceChildren(h('p', { class: 'muted small', text: paused ? 'Your scheduled jobs are paused.' : 'Controls below affect only your account.' }), h('div', { class: 'settings-row' }, pauseBtn, stopBtn));
  }

  async function loadJobs() {
    try {
      const result = await request('/v1/schedules');
      const list = Array.isArray(result?.data) ? result.data : [];
      renderJobs(list);
    } catch (error) {
      jobsSection.replaceChildren(
        h('h3', { text: 'Your jobs' }),
        h('p', { class: 'muted small', text: error.message || "Can't reach the server" }),
      );
    }
  }

  function renderJobs(list) {
    const children = [h('h3', { text: 'Your jobs' })];
    if (!list.length) {
      children.push(h('p', { class: 'muted small', text: 'No jobs yet. Create one below, or ask Harness in chat to remind you or check something on a schedule.' }));
      jobsSection.replaceChildren(...children);
      return;
    }
    const wrap = h('div', { class: 'table-wrap' });
    for (const job of list) wrap.append(renderJob(job));
    children.push(wrap);
    jobsSection.replaceChildren(...children);
  }

  function renderRun(run) {
    const seconds = Math.round(Number(run.seconds) || 0);
    const tokens = run.tokens ?? 0;
    const text = `${when(run.started_at)} · ${run.status || '—'} · ${tokens} tokens · ${seconds}s${run.error ? ` · ${run.error}` : ''}`;
    const node = h('div', { class: 'muted small', style: 'padding: 4px 0;', text });
    if (run.conversation_id) {
      node.append(h('button', { class: 'btn', type: 'button', text: 'Open conversation', onclick: () => {
        onOpenConversation?.(run.conversation_id);
        modal.close();
      } }));
    }
    return node;
  }

  function renderJob(job) {
    const enable = h('input', { type: 'checkbox' });
    enable.checked = !!job.enabled;
    const enableLabel = h('label', { class: 'toggle' }, enable, 'Enabled');
    enable.addEventListener('change', async () => {
      enable.disabled = true;
      try {
        await request(`/v1/schedules/${job.id}`, { method: 'PATCH', body: { enabled: enable.checked } });
        await loadJobs();
      } catch (error) {
        toast(error.message || "Can't reach the server");
        enable.checked = !enable.checked;
        enable.disabled = false;
      }
    });

    const runBtn = h('button', { class: 'btn', type: 'button', text: 'Run now' });
    const historyBtn = h('button', { class: 'btn', type: 'button', text: 'History' });
    const editBtn = h('button', { class: 'btn', type: 'button', text: 'Edit' });
    const deleteBtn = h('button', { class: 'btn danger', type: 'button', text: 'Delete' });
    const actions = h('div', { class: 'settings-row' }, enableLabel, runBtn, historyBtn, editBtn, deleteBtn);
    const historyWrap = h('div', {});

    const name = h('div', { class: 'small', style: 'font-weight: 600;', text: job.name || 'Job' });
    const schedule = h('div', { class: 'muted small', text: `${job.kind || ''} ${job.expr || ''} (${job.tz || ''})` });
    const next = h('div', { class: 'muted small', text: job.enabled ? `Next: ${when(job.next_run_at) || '—'}` : 'Paused' });
    const last = h('div', { class: 'muted small', text: `Last: ${job.last_status || '—'}${job.failure_streak > 0 ? ` · ${job.failure_streak} in a row` : ''}` });
    const running = job.running_run_id ? h('div', { class: 'muted small', text: 'running…' }) : null;
    const info = h('div', { style: 'display: flex; flex-direction: column; gap: 2px;' }, name, schedule, next, last, running);
    const node = h('div', { style: 'padding: 10px 0; border-bottom: 1px solid rgba(0, 0, 0, 0.06);' }, info, actions, historyWrap);

    runBtn.addEventListener('click', async () => {
      runBtn.disabled = true;
      try {
        const result = await request(`/v1/schedules/${job.id}/run`, { method: 'POST' });
        toast('Started', 'info');
        if (result?.conversation_id) {
          const open = h('button', { class: 'link-btn', type: 'button', text: 'Open conversation' });
          open.addEventListener('click', () => {
            onOpenConversation?.(result.conversation_id);
            modal.close();
          });
          actions.append(open);
        }
      } catch (error) {
        toast(error.message || "Can't reach the server");
      } finally {
        runBtn.disabled = false;
      }
    });

    historyBtn.addEventListener('click', async () => {
      if (historyWrap.childElementCount) {
        historyWrap.replaceChildren();
        return;
      }
      historyBtn.disabled = true;
      historyWrap.replaceChildren(h('p', { class: 'muted small', text: 'Loading…' }));
      try {
        const result = await request(`/v1/schedules/${job.id}/runs`, { query: { limit: 10 } });
        const runs = Array.isArray(result?.data) ? result.data : [];
        historyWrap.replaceChildren();
        if (!runs.length) historyWrap.append(h('p', { class: 'muted small', text: 'No runs yet.' }));
        for (const run of runs) historyWrap.append(renderRun(run));
      } catch (error) {
        historyWrap.replaceChildren(h('p', { class: 'muted small', text: error.message || "Can't reach the server" }));
      } finally {
        historyBtn.disabled = false;
      }
    });

    editBtn.addEventListener('click', () => startEdit(job));

    deleteBtn.addEventListener('click', async () => {
      const ok = await confirmDialog({
        title: 'Delete job?',
        message: `Delete “${job.name || 'this job'}”?`,
        confirmLabel: 'Delete',
        danger: true,
      });
      if (!ok) return;
      deleteBtn.disabled = true;
      try {
        await request(`/v1/schedules/${job.id}`, { method: 'DELETE' });
        if (editing?.id === job.id) resetForm();
        await loadJobs();
      } catch (error) {
        toast(error.message || "Can't reach the server");
        deleteBtn.disabled = false;
      }
    });

    return node;
  }

  loadStatus();
  loadJobs();
  runPreview();
  return modal;
}

export function startInboxBadge(badgeEl, onCount) {
  let timer = 0;
  let stopped = false;

  const poll = async () => {
    if (stopped) return;
    try {
      const result = await request('/v1/inbox', { query: { unread: true, limit: 1 } });
      if (stopped) return;
      const count = Number(result?.unread_count) || 0;
      if (badgeEl) {
        if (count > 0) {
          badgeEl.hidden = false;
          badgeEl.textContent = count > 99 ? '99+' : String(count);
        } else {
          badgeEl.hidden = true;
          badgeEl.textContent = '';
        }
      }
      onCount?.(count);
    } catch {
      // Badge polling is best-effort.
    }
  };

  const onFocus = () => { poll(); };
  window.addEventListener('focus', onFocus);
  poll();
  timer = window.setInterval(poll, 30000);

  return {
    refresh() {
      poll();
    },
    stop() {
      stopped = true;
      window.clearInterval(timer);
      timer = 0;
      window.removeEventListener('focus', onFocus);
    },
  };
}
