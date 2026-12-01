// Memory: what Burrow remembers, what it learned, skills and quick notes.
// A list of sections on the left (iOS-style), the open section on the right.
import { request, getToken } from './api.js';
import { h, pageFrame, navList, statTiles, mountView } from './ui.js';
import { openLearning } from './learning.js';
import { openCaptures } from './lifeos.js';

const SECTIONS = {
  review: { title: 'To review', learning: 'review' },
  remembers: { title: 'What Burrow remembers', learning: 'memory' },
  recent: { title: 'Recently learned', learning: 'recent' },
  skills: { title: 'My skills', learning: 'skills' },
  library: { title: 'Skill library', learning: 'library' },
  options: { title: 'Learning options', learning: 'options' },
  notes: { title: 'Quick notes' },
};

export function renderMemory(container, { onLearned } = {}) {
  const account = getToken();
  let closed = false;
  const view = mountView({ container, title: 'Memory', onClose: () => { closed = true; } });
  const frame = pageFrame({ title: 'Memory', dest: 'memory' });
  view.body.append(frame.root);
  const tiles = h('div', { class: 'list-tiles' }, statTiles([{ icon: 'memory', caption: 'Memories' }, { icon: 'sparkles', caption: 'Skills' }, { icon: 'check', caption: 'To review' }]));
  let counts = { memories: null, skills: null, review: null };
  const nav = h('div');
  frame.listBody.append(tiles, nav);
  let current = '';

  function renderNav() {
    nav.replaceChildren(navList([
      counts.review ? { title: 'Waiting for you', items: [{ id: 'review', href: '#/memory/review', icon: 'check', title: 'To review', subtitle: 'Things Burrow wants to remember from outside content', count: counts.review, countTone: 'warn' }] } : null,
      { title: 'Memory', items: [
        { id: 'remembers', href: '#/memory/remembers', icon: 'memory', title: 'What Burrow remembers', subtitle: 'Facts about you, your work and preferences', count: counts.memories ?? '' },
        { id: 'recent', href: '#/memory/recent', icon: 'automations', title: 'Recently learned', subtitle: 'What was saved from your chats, with undo' },
      ] },
      { title: 'Skills', items: [
        { id: 'skills', href: '#/memory/skills', icon: 'sparkles', title: 'My skills', subtitle: 'Procedures you have added or Burrow learned', count: counts.skills ?? '' },
        { id: 'library', href: '#/memory/library', icon: 'books', title: 'Skill library', subtitle: 'Ready-made skills to add and customize' },
      ] },
      { title: 'More', items: [
        { id: 'notes', href: '#/memory/notes', icon: 'notes', title: 'Quick notes', subtitle: 'Things you jotted down to deal with later' },
        { id: 'options', href: '#/memory/options', icon: 'sliders', title: 'Learning options', subtitle: 'What Burrow may save on its own' },
      ], footer: 'Memories are facts about you. Skills are step-by-step procedures Burrow follows. Both are used in every chat.' },
    ], current));
  }

  async function loadCounts() {
    const [memories, skills, review] = await Promise.all([
      request('/v1/memory', { query: { status: 'active', limit: 200 } }).catch(() => null),
      request('/v1/skills', { query: { summary: true } }).catch(() => null),
      request('/v1/learning/cards', { query: { status: 'pending', limit: 100 } }).catch(() => null),
    ]);
    if (closed || account !== getToken()) return;
    const n = (v, cap) => (Array.isArray(v?.data) ? (v.data.length >= cap ? `${cap}+` : String(v.data.length)) : null);
    counts = { memories: n(memories, 200), skills: n(skills, 1000), review: Array.isArray(review?.data) ? review.data.length : 0 };
    tiles.replaceChildren(statTiles([
      { icon: 'memory', value: counts.memories ?? '–', caption: 'Memories' },
      { icon: 'sparkles', value: counts.skills ?? '–', caption: 'Skills' },
      { icon: 'check', value: String(counts.review), caption: 'To review', tone: counts.review ? 'warn' : '' },
    ]));
    renderNav();
  }

  function show(section) {
    const wide = window.matchMedia('(min-width: 800px)').matches;
    // On a wide screen the first section opens beside the list.
    const key = SECTIONS[section] ? section : wide ? 'remembers' : '';
    current = key;
    nav.firstChild?.setCurrent?.(key);
    frame.showDetail(!!SECTIONS[section]);
    if (!key) { frame.detailBody.replaceChildren(); frame.setDetail(''); return; }
    frame.setDetail(SECTIONS[key].title);
    const host = h('div', { class: 'detail-content' });
    frame.detailBody.replaceChildren(host);
    if (key === 'notes') openCaptures({ container: host });
    else openLearning({ container: host, section: SECTIONS[key].learning, onChanged: card => { onLearned?.(card); loadCounts(); } });
  }

  renderNav();
  loadCounts();
  return { view, update: route => show(route[0] || '') };
}
