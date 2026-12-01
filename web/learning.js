import { openIntegrationScope } from './integration-scopes.js';
// Memory, skills and "Learned" cards: the screens for the learning loop,
// the inline cards in a chat, and the per-user live events stream.

import { request, stream } from './api.js';
import { h, toast, openModal, confirmDialog, formatDate } from './ui.js';
import { memoryManager } from './lifeos.js';

// ---------- cards ----------

const STATUS_LABEL = {
  applied: 'Saved',
  pending: 'Needs approval',
  rejected: 'Rejected',
  undone: 'Undone',
  expired: 'Expired',
};

const KIND_LABEL = { memory: 'Memory', skill: 'Skill' };

function reasonsOf(card) {
  return Array.isArray(card.taint_reasons) ? card.taint_reasons : [];
}

/** One "Learned" card. `onChange(card)` gets the updated card after an action. */
export function cardNode(card, onChange) {
  const node = h('div', { class: `learned-card status-${card.status}`, dataset: { cardId: card.id } });
  node.append(h('div', { class: 'learned-head' },
    h('span', { class: 'learned-kind', text: `Learned · ${KIND_LABEL[card.kind] || card.kind}` }),
    h('span', { class: `chip chip-${card.status}`, text: STATUS_LABEL[card.status] || card.status }),
  ));
  node.append(h('div', { class: 'learned-summary', text: card.summary || '' }));

  const reasons = reasonsOf(card);
  if (card.status === 'pending' && reasons.length) {
    node.append(h('div', { class: 'learned-why muted small', text: `Held for review: ${reasons.join(', ')}` }));
  }
  const detail = proposalDetail(card);
  if (detail) {
    node.append(h('details', { class: 'learned-detail' }, h('summary', { text: 'Details' }), h('pre', { text: detail })));
  }

  const actions = h('div', { class: 'learned-actions' });
  if (reasons.some((reason) => reason.startsWith('Text comparison '))) {
    actions.append(h('button', { class: 'btn small', type: 'button', text: 'Compare evidence', onclick: async () => {
      try {
        const { data } = await request('/v1/learning/experiments', { query: { card_id: card.id } });
        const evidence = data?.[0]?.evidence;
        if (!evidence) { toast('Comparison evidence is no longer available.'); return; }
        const content = h('div', {},
          h('p', { text: evidence.limit }),
          h('p', { text: evidence.comparison?.lesson || '' }),
          h('details', {}, h('summary', { text: 'Task' }), h('pre', { text: evidence.task })),
          h('details', {}, h('summary', { text: 'Original guidance' }), h('pre', { text: evidence.baseline })),
          h('details', {}, h('summary', { text: 'Proposed guidance' }), h('pre', { text: evidence.candidate })));
        openModal({ title: 'Learning comparison', content });
      } catch (error) { toast(error.message); }
    } }));
  }
  const act = async (what) => {
    actions.querySelectorAll('button').forEach((b) => { b.disabled = true; });
    try {
      const updated = await request(`/v1/learning/cards/${card.id}/${what}`, { method: 'POST' });
      onChange?.(updated);
    } catch (error) {
      toast(error.message || "Can't reach the server");
      actions.querySelectorAll('button').forEach((b) => { b.disabled = false; });
    }
  };
  if (card.status === 'pending') {
    actions.append(
      h('button', { class: 'btn small primary', type: 'button', text: 'Approve', onclick: () => act('approve') }),
      h('button', { class: 'btn small', type: 'button', text: 'Reject', onclick: () => act('reject') }),
    );
  } else if (card.status === 'applied') {
    actions.append(h('button', { class: 'btn small', type: 'button', text: 'Undo', onclick: () => act('undo') }));
  }
  if (actions.children.length) node.append(actions);
  return node;
}

function proposalDetail(card) {
  const p = card.proposal || {};
  switch (p.op) {
    case 'memory_add': return p.content || '';
    case 'memory_replace': return `Before:\n${p.old || ''}\n\nAfter:\n${p.new || ''}`;
    case 'memory_remove': return p.content || '';
    case 'skill_upsert': {
      const s = p.snapshot || {};
      return `${s.name || ''}: ${s.description || ''}\n\n${s.body || ''}`.trim();
    }
    case 'skill_delete': return p.name || card.skill_name || '';
    default: return '';
  }
}

/**
 * Place each card under the assistant message it belongs to: the last
 * assistant message created before the card. Returns Map(messageId -> cards).
 */
export function anchorCards(messages, cards) {
  const map = new Map();
  const assistants = messages.filter((m) => m.role === 'assistant');
  if (!assistants.length) return map;
  const sorted = [...cards].sort((a, b) => String(a.created_at).localeCompare(String(b.created_at)));
  for (const card of sorted) {
    let anchor = assistants[assistants.length - 1];
    for (const m of assistants) {
      if (m.created_at && card.created_at && String(m.created_at) <= String(card.created_at)) anchor = m;
    }
    const list = map.get(anchor.id) || [];
    list.push(card);
    map.set(anchor.id, list);
  }
  return map;
}

// ---------- live events ----------

/**
 * Follow /v1/learning/events (background review results, decisions made on
 * other devices). Reconnects with backoff. Returns a stop function.
 */
export function startLearningEvents(onCard) {
  let stopped = false;
  let abort = null;
  (async () => {
    let delay = 1000;
    while (!stopped) {
      abort = new AbortController();
      try {
        await stream('/v1/learning/events', {
          signal: abort.signal,
          onEvent: (event) => {
            delay = 1000;
            if (event.event === 'learning.learned' || event.event === 'learning.updated') onCard(event.data, event.event);
          },
        });
      } catch (error) {
        if (stopped || (error && error.name === 'AbortError')) return;
        if (error && error.status === 401) return;
      }
      if (stopped) return;
      await new Promise((resolve) => window.setTimeout(resolve, delay));
      delay = Math.min(delay * 2, 30000);
    }
  })();
  return () => {
    stopped = true;
    abort?.abort();
  };
}

// ---------- the Memory & skills screen ----------

export function openLearning({ onChanged, page = false, container = null, section = 'learned' } = {}) {
  const tabs = [
    ['learned', 'Learned'],
    ['memory', 'Memory'],
    ['skills', 'Skills'],
    ['library', 'Skill library'],
    ['options', 'Options'],
  ];
  const tabBar = h('div', { class: 'tab-bar', role: 'tablist', 'aria-label': 'Memory and skills sections' });
  // With a container (the Memory destination) one section renders without tabs.
  const panel = container || h('div', { class: 'tab-panel', role: 'tabpanel', id: 'learning-panel' });
  // A routed container stays where it is; only the dialog wraps the panel.
  const content = container ? null : h('div', { class: 'learning' }, tabBar, panel);
  const modal = container ? { close() {}, body: container, dialog: container } : openModal({ page, title: 'Memory & skills', content });
  if (!container) modal.dialog.classList.add('modal-wide');

  let current = section;
  const buttons = new Map();
  for (const [key, label] of container ? [] : tabs) {
    const b = h('button', {
      class: 'tab', type: 'button', role: 'tab', text: label, id: `learning-tab-${key}`,
      'aria-controls': 'learning-panel', tabindex: key === current ? '0' : '-1', onclick: () => show(key),
    });
    buttons.set(key, b);
    tabBar.append(b);
  }
  tabBar.addEventListener('keydown', (event) => {
    const index = tabs.findIndex(([key]) => key === current);
    let next = null;
    if (event.key === 'ArrowRight') next = (index + 1) % tabs.length;
    else if (event.key === 'ArrowLeft') next = (index - 1 + tabs.length) % tabs.length;
    else if (event.key === 'Home') next = 0;
    else if (event.key === 'End') next = tabs.length - 1;
    if (next === null) return;
    event.preventDefault();
    const key = tabs[next][0];
    show(key);
    buttons.get(key).focus();
  });

  const changed = (card) => { onChanged?.(card); show(current); };

  function show(key) {
    current = key;
    for (const [k, b] of buttons) {
      b.classList.toggle('active', k === key);
      b.setAttribute('aria-selected', k === key ? 'true' : 'false');
      b.setAttribute('tabindex', k === key ? '0' : '-1');
    }
    if (!container) panel.setAttribute('aria-labelledby', `learning-tab-${key}`);
    panel.replaceChildren(h('p', { class: 'muted small', role: 'status', text: 'Loading…' }));
    const loaders = { learned: loadLearned, review: () => loadLearned('review'), recent: () => loadLearned('recent'), memory: loadMemory, skills: loadSkills, library: loadLibrary, options: loadOptions };
    loaders[key]().catch((error) => {
      panel.replaceChildren(h('p', { class: 'form-error', role: 'alert', text: error.message || "Can't reach the server" }));
    });
  }

  async function loadLearned(only = '') {
    const [pending, recent] = await Promise.all([
      request('/v1/learning/cards', { query: { status: 'pending', limit: 100 } }),
      request('/v1/learning/cards', { query: { limit: 60 } }),
    ]);
    const p = pending?.data || [];
    const rest = (recent?.data || []).filter((c) => c.status !== 'pending');
    const learnedTab = buttons.get('learned');
    if (learnedTab) learnedTab.textContent = p.length ? `Learned (${p.length})` : 'Learned';
    const out = [];
    if (only === 'review') {
      out.push(h('p', { class: 'muted small', text: 'Anything learned from web pages or other outside content waits here until you approve it.' }));
      if (!p.length) out.push(h('div', { class: 'empty-block' }, h('h3', { text: 'Nothing to review' }), h('p', { text: 'When Burrow wants to remember something it found outside your chats, it asks here first.' })));
      for (const c of p) out.push(cardNode(c, changed));
      panel.replaceChildren(...out);
      return;
    }
    out.push(h('p', { class: 'muted small', text: 'What Burrow saved or proposed from your chats, with undo.' }));
    if (p.length && only !== 'recent') {
      out.push(h('h3', { class: 'sub', text: 'Waiting for approval' }));
      for (const c of p) out.push(cardNode(c, changed));
    }
    if (only !== 'recent') out.push(h('h3', { class: 'sub', text: 'Recent' }));
    if (!rest.length) out.push(h('p', { class: 'muted small', text: 'Nothing learned yet.' }));
    for (const c of rest) out.push(h('div', { class: 'learned-row' }, cardNode(c, changed), h('div', { class: 'muted tiny', text: formatDate(c.created_at) })));
    panel.replaceChildren(...out);
  }

  async function loadMemory() { panel.replaceChildren(memoryManager()); }

  async function loadLibrary() {
    const all = (await request('/v1/skills/catalog'))?.data || [];
    if (!all.length) {
      panel.replaceChildren(h('p', { class: 'muted small', text: 'This server has no skill library yet. An admin can add one (HARNESS_SKILL_CATALOG_DIR).' }));
      return;
    }
    const search = h('input', { type: 'search', class: 'input', placeholder: `Search ${all.length} skills`, 'aria-label': 'Search the skill library' });
    const list = h('div', { class: 'library-list' });
    const render = () => {
      const rows = filterCatalog(all, search.value);
      const shown = rows.slice(0, 150);
      list.replaceChildren(
        h('p', { class: 'muted tiny', role: 'status', text: search.value.trim() ? `${rows.length} found${rows.length > 150 ? ', showing 150' : ''}` : 'Popular skills. Search to see all of them.' }),
        ...shown.map(libraryRow),
      );
    };
    function libraryRow(s) {
      const add = h('button', { class: 'btn small', type: 'button', text: s.installed ? 'Added' : 'Add', disabled: s.installed });
      const edit = h('button', { class: 'btn small', type: 'button', text: s.installed ? 'Open' : 'Add and edit' });
      const install = async (open) => {
        if (!s.installed) {
          add.disabled = true; edit.disabled = true;
          try {
            await request('/v1/skills/catalog', { method: 'POST', body: { id: s.id } });
            s.installed = true;
          } catch (error) {
            toast(error.message || "Can't add that skill"); add.disabled = false; edit.disabled = false; return;
          }
          add.textContent = 'Added'; edit.textContent = 'Open'; edit.disabled = false;
        }
        if (open) skillDetail(s.name);
      };
      add.addEventListener('click', () => install(false));
      edit.addEventListener('click', () => install(true));
      return h('div', { class: 'skill-row' },
        h('div', { class: 'skill-name', text: s.name }),
        h('div', { class: 'skill-desc', text: s.description || '' }),
        h('div', { class: 'muted tiny', text: [s.featured ? 'Popular' : null, s.collection, s.source].filter(Boolean).join(' · ') }),
        h('div', { class: 'row-actions' }, add, edit),
      );
    }
    search.addEventListener('input', render);
    panel.replaceChildren(search, list);
    render();
  }

  async function loadSkills() {
    const [active, all] = await Promise.all([
      request('/v1/skills', { query: { summary: true } }),
      request('/v1/skills', { query: { archived: true, summary: true } }),
    ]);
    const live = active?.data || [];
    const archived = (all?.data || []).filter((s) => s.state === 'archived');
    const out = [h('div', { class: 'skills-top' },
      h('p', { class: 'muted small', text: 'Procedures Burrow has learned. Every change is versioned and can be rolled back.' }),
      h('button', { class: 'btn small', type: 'button', text: 'New skill', onclick: () => skillEditor(null) }),
    )];
    if (!live.length) out.push(h('p', { class: 'muted small', text: 'No skills yet.' }));
    for (const s of live) out.push(skillRow(s));
    if (archived.length) {
      out.push(h('h3', { class: 'sub', text: `Archived (${archived.length})` }));
      for (const s of archived) out.push(skillRow(s));
    }
    out.push(h('h3', { class: 'sub', text: 'Recent changes' }));
    const ledger = await request('/v1/skills/ledger', { query: { limit: 30 } });
    const entries = ledger?.data || [];
    if (!entries.length) out.push(h('p', { class: 'muted small', text: 'No changes yet.' }));
    for (const e of entries) out.push(ledgerRow(e));
    panel.replaceChildren(...out);
  }

  function skillRow(s) {
    const flags = [s.category, `v${s.version}`, s.origin === 'user' ? 'yours' : `learned (${s.origin})`];
    if (s.state !== 'active') flags.push(s.state);
    if (s.pinned) flags.push('pinned');
    if (s.locked) flags.push('locked');
    if (s.tainted) flags.push('from outside content');
    return h('button', { class: 'skill-row', type: 'button', onclick: () => skillDetail(s.name) },
      h('div', { class: 'skill-name', text: s.name }),
      h('div', { class: 'skill-desc', text: s.description || '' }),
      h('div', { class: 'muted tiny', text: flags.join(' · ') }),
    );
  }

  function ledgerRow(e) {
    const label = `${e.skill_name} · ${e.action} · v${e.version} · by ${e.actor}`;
    return h('div', { class: 'ledger-row' },
      h('div', {}, h('div', { text: label }), h('div', { class: 'muted tiny', text: formatDate(e.created_at) })),
      h('div', { class: 'row-actions' },
        h('button', { class: 'btn small', type: 'button', text: 'View', onclick: () => ledgerDetail(e) }),
        h('button', { class: 'btn small', type: 'button', text: 'Roll back', onclick: () => rollback(e) }),
      ),
    );
  }

  async function rollback(e) {
    const what = e.before_hash ? `Restore ${e.skill_name} to how it was before this ${e.action}.` : `This ${e.action} created ${e.skill_name}; rolling it back deletes the skill.`;
    const ok = await confirmDialog({ title: 'Roll back this change?', message: what, confirmLabel: 'Roll back', danger: !e.before_hash });
    if (!ok) return;
    try {
      await request(`/v1/skills/ledger/${e.id}/rollback`, { method: 'POST' });
      toast('Rolled back', 'info');
      show('skills');
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }

  async function ledgerDetail(e) {
    try {
      const d = await request(`/v1/skills/ledger/${e.id}`);
      const body = h('div', { class: 'ledger-diff' },
        h('div', {}, h('h3', { class: 'sub', text: 'Before' }), h('pre', { text: d.before ?? '(did not exist)' })),
        h('div', {}, h('h3', { class: 'sub', text: 'After' }), h('pre', { text: d.after ?? '(deleted)' })),
      );
      const m = openModal({ title: `${e.skill_name} · ${e.action}`, content: body });
      m.dialog.classList.add('modal-wide');
    } catch (error) {
      toast(error.message || "Can't reach the server");
    }
  }

  async function skillDetail(name) {
    let d;
    try {
      d = await request(`/v1/skills/${encodeURIComponent(name)}`);
    } catch (error) {
      toast(error.message || "Can't reach the server");
      return;
    }
    const s = d.skill;
    const out = [
      h('div', { class: 'skill-detail-head' },
        h('button', { class: 'link-btn', type: 'button', text: '‹ All skills', onclick: () => show('skills') }),
        h('div', { class: 'row-actions' },
          h('button', { class: 'btn small', type: 'button', text: 'Projects', onclick: () => openIntegrationScope('skill', s.id, s.name) }),
          h('button', { class: 'btn small', type: 'button', text: 'Edit', onclick: () => skillEditor(d) }),
          h('button', { class: 'btn small', type: 'button', text: s.pinned ? 'Unpin' : 'Pin', onclick: () => patchSkill({ pinned: !s.pinned }) }),
          h('button', { class: 'btn small', type: 'button', text: s.locked ? 'Unlock' : 'Lock', onclick: () => patchSkill({ locked: !s.locked }) }),
          h('button', { class: 'btn small', type: 'button', text: s.state === 'archived' ? 'Restore' : 'Archive', onclick: () => patchSkill({ state: s.state === 'archived' ? 'active' : 'archived' }) }),
          h('button', { class: 'btn small danger', type: 'button', text: 'Delete', onclick: () => removeSkill() }),
        ),
      ),
      h('p', { class: 'muted small', text: 'Pinned skills are never archived by the curator. Locked skills can only be changed by you.' }),
      h('pre', { class: 'skill-md', text: d.skill_md || '' }),
    ];
    if (Array.isArray(d.files) && d.files.length) {
      out.push(h('h3', { class: 'sub', text: 'Files' }));
      for (const path of d.files) {
        out.push(h('button', { class: 'link-btn', type: 'button', text: path, onclick: () => viewFile(path) }));
      }
    }
    out.push(h('h3', { class: 'sub', text: 'History' }));
    const ledger = await request(`/v1/skills/${encodeURIComponent(name)}/ledger`).catch(() => ({ data: [] }));
    for (const e of ledger?.data || []) out.push(ledgerRow(e));
    panel.replaceChildren(...out);

    async function patchSkill(body) {
      try {
        await request(`/v1/skills/${encodeURIComponent(name)}`, { method: 'PATCH', body });
        skillDetail(name);
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    }
    async function removeSkill() {
      const ok = await confirmDialog({ title: `Delete ${name}?`, message: 'The deletion is recorded in the history and can be rolled back.', confirmLabel: 'Delete' });
      if (!ok) return;
      try {
        await request(`/v1/skills/${encodeURIComponent(name)}`, { method: 'DELETE' });
        show('skills');
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    }
    async function viewFile(path) {
      try {
        const f = await request(`/v1/skills/${encodeURIComponent(name)}/file`, { query: { path } });
        const m = openModal({ title: path, content: h('pre', { class: 'skill-md', text: f.content || '' }) });
        m.dialog.classList.add('modal-wide');
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    }
  }

  function skillEditor(d) {
    const creating = !d;
    const name = h('input', { class: 'input', type: 'text', placeholder: 'skill-name', 'aria-label': 'Skill name', spellcheck: 'false' });
    const md = h('textarea', { class: 'input mono', rows: '18', 'aria-label': 'SKILL.md', spellcheck: 'false' });
    md.value = d ? d.skill_md : '---\nname: \ndescription: \ntags: []\n---\n\n## When to use\n\n## Steps\n1. \n';
    const save = h('button', { class: 'btn primary', type: 'button', text: 'Save', onclick: () => submit() });
    const cancel = h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => (d ? skillDetail(d.skill.name) : show('skills')) });
    const out = [h('h3', { class: 'sub', text: creating ? 'New skill' : `Edit ${d.skill.name}` })];
    if (creating) out.push(h('label', { class: 'field' }, h('span', { text: 'Name (lowercase, dashes)' }), name));
    out.push(h('label', { class: 'field' }, h('span', { text: 'SKILL.md' }), md), h('div', { class: 'modal-actions' }, cancel, save));
    panel.replaceChildren(...out);

    async function submit() {
      try {
        if (creating) {
          const created = await request('/v1/skills', { method: 'POST', body: { name: name.value.trim() || undefined, skill_md: md.value } });
          skillDetail(created.skill.name);
        } else {
          await request(`/v1/skills/${encodeURIComponent(d.skill.name)}`, { method: 'PATCH', body: { skill_md: md.value } });
          skillDetail(d.skill.name);
        }
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    }
  }

  async function loadOptions() {
    const s = await request('/v1/learning/settings');
    const toggle = (key, label, help) => {
      const input = h('input', { type: 'checkbox' });
      input.checked = !!s[key];
      input.addEventListener('change', async () => {
        try {
          await request('/v1/learning/settings', { method: 'PATCH', body: { [key]: input.checked } });
        } catch (error) {
          input.checked = !input.checked;
          toast(error.message || "Can't reach the server");
        }
      });
      return h('label', { class: 'option-row' }, input, h('div', {}, h('div', { text: label }), h('div', { class: 'muted tiny', text: help })));
    };
    const report = s.last_curator_report;
    const curate = h('button', { class: 'btn small', type: 'button', text: 'Tidy up now', onclick: async () => {
      try {
        await request('/v1/learning/curate', { method: 'POST' });
        toast('Memory and skills tidied', 'info');
        show('options');
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    } });
    panel.replaceChildren(
      toggle('memory_enabled', 'Use memory and skills', 'Relevant memories and skills are added to each chat, and Burrow can save new ones.'),
      toggle('review_enabled', 'Learn in the background', 'After some turns, Burrow looks back over the chat for things worth keeping. It only runs when the model is idle.'),
      toggle('auto_apply', 'Save without asking', 'When off, everything Burrow learns waits for your approval. Learning from outside content always waits.'),
      h('div', { class: 'option-row' },
        h('div', {},
          h('div', { text: 'Curator' }),
          h('div', { class: 'muted tiny', text: s.last_curated_at ? `Last run ${formatDate(s.last_curated_at)}${curatorSummary(report)}` : 'Merges duplicates and archives unused learned skills about once a week.' }),
        ),
        curate,
      ),
    );
  }

  show(current);
  return modal;
}

function curatorSummary(r) {
  if (!r) return '';
  const parts = [];
  const dedup = r.memory?.deduplicated?.length || 0;
  const archived = r.skills?.archived?.length || 0;
  const stale = r.skills?.marked_stale?.length || 0;
  if (dedup) parts.push(`${dedup} duplicate${dedup === 1 ? '' : 's'} merged`);
  if (stale) parts.push(`${stale} skill${stale === 1 ? '' : 's'} marked stale`);
  if (archived) parts.push(`${archived} archived`);
  return parts.length ? ` · ${parts.join(', ')}` : ' · nothing to change';
}

/** Search the skill library: popular first, then by name. */
export function filterCatalog(all, query) {
  const q = (query || '').trim().toLowerCase();
  const hits = q ? all.filter((s) => s.name.toLowerCase().includes(q) || (s.description || '').toLowerCase().includes(q)) : all.filter((s) => s.featured);
  return hits.slice().sort((a, b) => (b.featured - a.featured) || a.name.localeCompare(b.name));
}
