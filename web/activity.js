// Unified activity view and monthly recap: every kind of work (chat, remote,
// scheduled, subagent, MCP task, capture, meeting) with truthful statuses,
// plus a measured month-over-month recap. Read-only.

import { request } from './api.js';
import { h, toast, mountView } from './ui.js';

const SOURCES = ['chat', 'remote', 'schedule', 'subagent', 'mcp', 'capture', 'meeting'];
const STATUSES = ['running', 'waiting-approval', 'queued', 'completed', 'failed', 'canceled', 'unknown'];

const STATUS_LABEL = {
  running: 'Running',
  'waiting-approval': 'Waiting for approval',
  queued: 'Queued',
  completed: 'Completed',
  failed: 'Failed',
  canceled: 'Canceled',
  unknown: 'Unknown',
};

const SOURCE_LABEL = {
  chat: 'Chat',
  remote: 'Remote',
  schedule: 'Scheduled',
  subagent: 'Subagent',
  mcp: 'MCP task',
  capture: 'Capture',
  meeting: 'Meeting',
};

function when(value) {
  if (!value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return date.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

function num(value) {
  const n = Number(value);
  return Number.isFinite(n) ? n.toLocaleString() : '0';
}

function fmtSeconds(value) {
  const s = Number(value) || 0;
  if (s < 60) return `${Math.round(s)} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  return `${(s / 3600).toFixed(1)} h`;
}

// Status is text + marker, never color alone.
function statusBadge(status, sourceStatus) {
  const color = status === 'failed' ? 'var(--danger)'
    : status === 'waiting-approval' || status === 'queued' ? 'var(--warning)'
    : status === 'running' ? 'var(--accent)'
    : status === 'completed' ? 'var(--ok)'
    : 'var(--text-soft)';
  const marker = status === 'failed' ? '✗'
    : status === 'waiting-approval' ? '✋'
    : status === 'queued' ? '…'
    : status === 'running' ? '►'
    : status === 'completed' ? '✓'
    : '?';
  const label = STATUS_LABEL[status] || status;
  const text = sourceStatus && sourceStatus !== status ? `${label} (${sourceStatus})` : label;
  return h('span', { class: 'small', style: `color: ${color}; white-space: nowrap; font-variant-numeric: tabular-nums;` }, `${marker} ${text}`);
}

export function openActivity({ container, onOpenConversation, onOpenMeetings, onOpenCaptures } = {}) {
  let controller = new AbortController();
  const modal = mountView({ container, page: true, title: 'Activity', wide: true, onClose: () => controller.abort() });
  const body = modal.body;

  const tabActivity = h('button', { class: 'tab active', type: 'button', role: 'tab', text: 'Everything' });
  const tabRecap = h('button', { class: 'tab', type: 'button', role: 'tab', text: 'Monthly recap' });
  const tabBar = h('div', { class: 'tab-bar', role: 'tablist' }, tabActivity, tabRecap);
  const panel = h('div', { class: 'tab-panel' });
  body.append(tabBar, panel);

  function select(tab) {
    controller.abort(); controller = new AbortController();
    tabActivity.classList.toggle('active', tab === 'activity');
    tabActivity.setAttribute('aria-selected', String(tab === 'activity'));
    tabRecap.classList.toggle('active', tab === 'recap');
    tabRecap.setAttribute('aria-selected', String(tab === 'recap'));
    panel.replaceChildren();
    if (tab === 'activity') renderActivity();
    else renderRecap();
  }
  tabActivity.addEventListener('click', () => select('activity'));
  tabRecap.addEventListener('click', () => select('recap'));

  // ---------- Activity list ----------

  function renderActivity() {
    const sourceSel = h('select', { 'aria-label': 'Filter by source' },
      h('option', { value: '', text: 'All sources' }),
      ...SOURCES.map((s) => h('option', { value: s, text: SOURCE_LABEL[s] })));
    const statusSel = h('select', { 'aria-label': 'Filter by status' },
      h('option', { value: '', text: 'All statuses' }),
      ...STATUSES.map((s) => h('option', { value: s, text: STATUS_LABEL[s] })));
    const filters = h('div', { class: 'settings-row', style: 'justify-content: flex-start; gap: 8px;' }, sourceSel, statusSel);
    const list = h('div', {});
    const footer = h('div', {});
    panel.append(filters, list, footer);

    let next = null;
    let loading = false;
    let generation = 0;
    let read;
    const screenSignal = controller.signal;

    function openItem(item) {
      if (item.conversation_id) {
        onOpenConversation?.(item.conversation_id);
        modal.close();
      } else if (item.meeting_id && onOpenMeetings) {
        modal.close();
        onOpenMeetings();
      } else if (item.capture_id && onOpenCaptures) {
        modal.close();
        onOpenCaptures();
      }
    }

    function renderItem(item) {
      const title = h('span', { class: 'small', style: 'font-weight: 500; overflow-wrap: anywhere;', text: item.title || '(untitled)' });
      const meta = h('span', { class: 'muted small', text: `${SOURCE_LABEL[item.source] || item.source} · ${when(item.sort_at)}` });
      const head = h('div', { style: 'display: flex; gap: 8px; align-items: baseline; justify-content: space-between; flex-wrap: wrap;' },
        h('div', { style: 'display: flex; gap: 8px; align-items: baseline; min-width: 0;' }, title, meta),
        statusBadge(item.status, item.source_status));
      const children = [head];
      if (item.detail) children.push(h('div', { class: 'muted small', style: 'margin-top: 2px; overflow-wrap: anywhere;', text: String(item.detail) }));
      const row = h('div', { class: 'settings-row', style: 'display: block; padding: 10px 0; border-bottom: 1px solid var(--border);' }, ...children);
      const navigable = item.conversation_id || item.meeting_id || item.capture_id;
      if (navigable) {
        const openBtn = h('button', { class: 'link-btn small', type: 'button', text: 'Open' });
        openBtn.addEventListener('click', () => openItem(item));
        head.append(openBtn);
      }
      return row;
    }

    function renderFooter() {
      footer.replaceChildren();
      if (!next) return;
      const more = h('button', { class: 'btn', type: 'button', text: 'Load more' });
      more.addEventListener('click', () => load(false));
      footer.append(more);
    }

    async function load(reset) {
      if (screenSignal.aborted || (loading && !reset)) return;
      read?.abort(); read = new AbortController();
      const ownGeneration = ++generation;
      loading = true;
      if (reset) {
        next = null;
        footer.replaceChildren();
        list.replaceChildren(h('div', { class: 'muted small', text: 'Loading…' }));
      }
      try {
        const query = { limit: 50 };
        if (sourceSel.value) query.source = sourceSel.value;
        if (statusSel.value) query.status = statusSel.value;
        if (next) {
          query.before = next.before;
          query.before_id = next.before_id;
        }
        const result = await request('/v1/activity', { query, signal: AbortSignal.any([screenSignal, read.signal]) });
        if (screenSignal.aborted || ownGeneration !== generation) return;
        if (reset) list.replaceChildren();
        const items = Array.isArray(result?.data) ? result.data : [];
        if (reset && items.length === 0) {
          list.append(h('div', { class: 'muted small', text: 'No activity yet. Start a chat, schedule a job, or connect a remote session.' }));
        }
        for (const item of items) list.append(renderItem(item));
        next = result?.next || null;
        renderFooter();
      } catch (error) {
        if (error.name === 'AbortError' || ownGeneration !== generation) return;
        if (reset) list.replaceChildren(h('div', { class: 'small', style: 'color: var(--danger);', text: error.message || "Can't load activity" }));
        else toast(error.message || "Can't load activity");
        footer.replaceChildren(h('button', { class: 'btn', type: 'button', text: 'Retry', onclick: () => load(reset) }));
      } finally {
        if (ownGeneration === generation) loading = false;
      }
    }

    sourceSel.addEventListener('change', () => load(true));
    statusSel.addEventListener('change', () => load(true));
    load(true);
  }

  // ---------- Monthly recap ----------

  function recapRow(label, a, b, format = num) {
    return h('tr', {},
      h('td', { class: 'small', text: label }),
      h('td', { class: 'small', style: 'text-align: end; font-variant-numeric: tabular-nums;', text: format(a) }),
      h('td', { class: 'small', style: 'text-align: end; font-variant-numeric: tabular-nums;', text: format(b) }));
  }

  function renderRecap() {
    const screenSignal = controller.signal;
    const now = new Date();
    const defaultMonth = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, '0')}`;
    const browserTz = Intl.DateTimeFormat().resolvedOptions().timeZone || 'UTC';
    const monthInput = h('input', { type: 'month', value: defaultMonth, 'aria-label': 'Month' });
    monthInput.id = 'recap-month';
    const tzInput = h('input', { type: 'text', value: browserTz, 'aria-label': 'Time zone (IANA name)', list: 'recap-tz-list', placeholder: 'UTC' });
    monthInput.className = 'input';
    tzInput.className = 'input';
    const tzList = h('datalist', { id: 'recap-tz-list' },
      ...['UTC', browserTz, 'Europe/London', 'Europe/Berlin', 'America/New_York', 'America/Los_Angeles', 'Asia/Tokyo']
        .filter((v, i, a) => a.indexOf(v) === i)
        .map((tz) => h('option', { value: tz })));
    const goBtn = h('button', { class: 'btn', type: 'button', text: 'Show recap' });
    const exportBtn = h('button', { class: 'btn', type: 'button', text: 'Export JSON', disabled: true });
    const form = h('div', { class: 'settings-row', style: 'justify-content: flex-start; gap: 8px; flex-wrap: wrap;' },
      h('label', { class: 'label', for: 'recap-month', text: 'Month' }), monthInput, tzInput, goBtn, exportBtn, tzList);
    const result = h('div', {});
    panel.append(form, result);

    let currentQuery = null;

    async function load() {
      const month = monthInput.value;
      if (!/^\d{4}-\d{2}$/.test(month)) {
        result.replaceChildren(h('div', { class: 'small', style: 'color: var(--danger);', text: 'Pick a month first.' }));
        return;
      }
      result.replaceChildren(h('div', { class: 'muted small', text: 'Loading…' }));
      goBtn.disabled = true;
      try {
        const query = { month };
        if (tzInput.value.trim()) query.tz = tzInput.value.trim();
        const r = await request('/v1/activity/recap', { query, signal: screenSignal });
        currentQuery = query;
        exportBtn.disabled = false;
        const c = r.current || {};
        const p = r.previous || {};
        const table = h('table', { class: 'small', style: 'width: 100%; border-collapse: collapse;' },
          h('thead', {}, h('tr', {},
            h('th', { class: 'small', style: 'text-align: start;', text: '' }),
            h('th', { class: 'small', style: 'text-align: end;', text: r.month }),
            h('th', { class: 'small', style: 'text-align: end;', text: r.previous_period?.month || 'previous' }))),
          h('tbody', {},
            recapRow('Runs', c.runs, p.runs),
            recapRow('Messages (user)', c.messages_user, p.messages_user),
            recapRow('Messages (assistant)', c.messages_assistant, p.messages_assistant),
            recapRow('Tool calls', c.tool_calls, p.tool_calls),
            recapRow('Tokens (measured)', c.tokens_measured, p.tokens_measured),
            recapRow('Tokens (estimated)', c.tokens_estimated, p.tokens_estimated),
            recapRow('Tokens (unknown)', c.tokens_unknown, p.tokens_unknown),
            recapRow('Messages without usage', c.messages_without_usage, p.messages_without_usage),
            recapRow('Elapsed run time', c.elapsed_seconds, p.elapsed_seconds, fmtSeconds),
            recapRow('Meetings', c.meetings, p.meetings),
            recapRow('Captures', c.captures, p.captures),
            recapRow('MCP tasks', c.mcp_tasks, p.mcp_tasks)));
        const bounds = h('div', { class: 'muted small', style: 'margin-top: 4px;' },
          `${r.period?.start} – ${r.period?.end} (${r.tz}), compared with ${r.previous_period?.month}. Estimated and unknown usage are never merged into measured totals.`);
        const sources = h('details', { class: 'small', style: 'margin-top: 8px;' },
          h('summary', { text: 'Included sources' }),
          h('ul', {}, ...Object.entries(r.sources || {}).map(([k, v]) => h('li', { class: 'small', text: `${k}: ${num(v)}` }))),
          h('ul', {}, ...(r.method || []).map((note) => h('li', { class: 'muted small', text: note }))));
        const empty = Number(c.runs) === 0 && Number(c.meetings) === 0 && Number(c.captures) === 0 && Number(c.mcp_tasks) === 0;
        result.replaceChildren(
          ...(empty ? [h('div', { class: 'muted small', text: 'No recorded work in this month.' })] : []),
          table, bounds, sources);
      } catch (error) {
        if (error.name === 'AbortError') return;
        result.replaceChildren(h('div', { class: 'small', style: 'color: var(--danger);', text: error.message || "Can't load recap" }));
        exportBtn.disabled = true;
      } finally {
        goBtn.disabled = false;
      }
    }

    goBtn.addEventListener('click', load);
    exportBtn.addEventListener('click', async () => {
      if (!currentQuery) return;
      exportBtn.disabled = true;
      try {
        const data = await request('/v1/activity/export', { query: currentQuery, signal: screenSignal });
        const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
        const url = URL.createObjectURL(blob);
        const a = h('a', { href: url, download: `harness-recap-${currentQuery.month}.json` });
        document.body.append(a);
        a.click();
        a.remove();
        URL.revokeObjectURL(url);
      } catch (error) {
        toast(error.message || "Can't export recap");
      } finally {
        exportBtn.disabled = false;
      }
    });
    load();
  }

  select('activity');
}
