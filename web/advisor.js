// Advisor: opt-in second opinion from a user-chosen model, shown with its
// attribution. Settings section plus the advice card rendered under a message.
import { request } from './api.js';
import { h, toast, formatDate } from './ui.js';

function section(title) { return h('section', { class: 'settings-section' }, h('h3', { text: title })); }

/** The Advisor settings section (opt-in toggle, model choice, bounds). */
export function advisorSection() {
  const node = section('Advisor');
  const placeholder = h('p', { class: 'muted small', text: 'Loading…' });
  node.append(placeholder);
  (async () => {
    let settings;
    let models;
    try {
      [settings, models] = await Promise.all([request('/v1/advisor/settings'), request('/v1/advisor/models')]);
    } catch (error) {
      placeholder.replaceWith(h('p', { class: 'muted small', text: error.message || "Can't reach the server" }));
      return;
    }
    const ids = Array.isArray(models?.data) ? models.data : [];
    const enabled = h('input', { type: 'checkbox' });
    enabled.checked = !!settings?.enabled;
    const select = h('select', { 'aria-label': 'Advisor model' });
    select.append(h('option', { value: '', text: ids.length ? 'Choose a model' : 'No models discovered' }));
    for (const id of ids) select.append(h('option', { value: id, text: id }));
    select.value = settings?.model || '';
    const tokens = h('input', { type: 'number', min: '256', max: '8192', step: '256', 'aria-label': 'Maximum tokens per review' });
    tokens.value = String(settings?.max_tokens ?? 2048);
    const save = h('button', { class: 'btn', type: 'button', text: 'Save' });
    const status = h('p', { class: 'muted small', role: 'status' });
    const options = h('div', {},
      h('label', { class: 'field' }, h('span', { text: 'Advisor model' }), select),
      h('details', {}, h('summary', { text: 'Advanced: review length' }), h('label', { class: 'field' }, h('span', { text: 'Maximum tokens per review' }), tokens)),
    );
    const form = h('div', {},
      h('p', { class: 'muted', text: 'Get a second opinion on a reply from another model you choose. You decide whether to use its advice; it does not change your work or memory.' }),
      h('div', { class: 'settings-row' }, h('label', { class: 'toggle' }, enabled, 'Enable second opinions')),
      options,
      h('div', { class: 'settings-row' }, save),
      status,
    );
    const sync = () => {
      options.hidden = !enabled.checked;
      select.disabled = tokens.disabled = !enabled.checked;
      save.disabled = enabled.checked && !ids.length;
      if (enabled.checked && !ids.length) status.textContent = 'No models are available. You can turn this off or try Settings again after reconnecting.';
    };
    enabled.addEventListener('change', sync);
    placeholder.replaceWith(form);
    sync();
    save.addEventListener('click', async () => {
      if (enabled.checked && (!select.value || !tokens.reportValidity())) { status.textContent = 'Choose a model and a valid review length.'; return; }
      save.disabled = true;
      status.textContent = '';
      try {
        const body = {
          enabled: enabled.checked,
          model: select.value || null,
          max_tokens: Number(tokens.value) || undefined,
        };
        await request('/v1/advisor/settings', { method: 'PATCH', body });
        status.textContent = enabled.checked
          ? (select.value ? `Advisor on · ${select.value}` : 'Advisor is on, but no model is chosen yet.')
          : 'Advisor off.';
        toast('Advisor settings saved', 'info');
      } catch (error) {
        status.textContent = error.message || "Can't reach the server. Nothing changed.";
      } finally {
        sync();
      }
    });
    node.append(await recentReviews());
  })();
  return node;
}

/** Recent advice with model attribution (newest first). */
async function recentReviews() {
  const wrap = h('div', {});
  try {
    const res = await request('/v1/advisor/reviews', { query: { limit: 10 } });
    const list = Array.isArray(res?.data) ? res.data : [];
    if (!list.length) return wrap;
    wrap.append(h('div', { class: 'settings-row' }, h('span', { class: 'label', text: 'Recent advice' })));
    for (const r of list) {
      wrap.append(h('div', { class: 'card-row' },
        adviceCard(r),
        h('div', { class: 'muted tiny', text: formatDate(r.created_at) }),
      ));
    }
  } catch {
    // The settings section stays usable without the history.
  }
  return wrap;
}

/** One advice card: labeled opinion, model attribution, reviewed revision. */
export function adviceCard(review) {
  const ok = review.status === 'done';
  const node = h('div', { class: `learned-card advisor-card ${ok ? '' : 'status-rejected'}`, dataset: { reviewId: review.id } });
  const reviewed = review.reviewed || {};
  node.append(h('div', { class: 'learned-head' },
    h('span', { class: 'learned-kind', text: `Advisor · ${review.model || 'unknown model'}` }),
    h('span', { class: `chip ${ok ? '' : 'chip-rejected'}`, text: ok ? 'Opinion' : 'Failed' }),
  ));
  if (ok) {
    node.append(h('div', { class: 'learned-summary', text: review.advice || '' }));
  } else {
    node.append(h('div', { class: 'learned-summary', text: review.error || 'The review failed.' }));
  }
  const refs = [
    reviewed.message_id ? `message ${String(reviewed.message_id).slice(0, 8)}…` : null,
    reviewed.run_id ? `run ${String(reviewed.run_id).slice(0, 8)}…` : null,
  ].filter(Boolean).join(' · ');
  node.append(h('div', { class: 'learned-why muted small', text: `Opinion only — nothing was applied or remembered. Reviewed ${refs || 'the selected message'}.` }));
  return node;
}

/** Ask the advisor about one message; render the attributed advice under it. */
export async function askAdvisor(message, messageEl) {
  const actions = messageEl.querySelectorAll('[data-action="advisor"]');
  actions.forEach((b) => { b.disabled = true; });
  let list = messageEl.querySelector('.advisor-list');
  if (!list) {
    list = h('div', { class: 'learned-list advisor-list' });
    const anchor = messageEl.querySelector('.message-actions');
    messageEl.insertBefore(list, anchor);
  }
  const pending = h('div', { class: 'learned-card advisor-card' },
    h('div', { class: 'learned-head' }, h('span', { class: 'learned-kind', text: 'Advisor' })),
    h('div', { class: 'learned-why muted small', text: 'Asking the advisor… (foreground chat goes first)' }));
  list.append(pending);
  try {
    const review = await request('/v1/advisor/reviews', { method: 'POST', body: { message_id: message.id } });
    pending.replaceWith(adviceCard(review));
  } catch (error) {
    pending.remove();
    toast(error.message || "Can't reach the server");
  } finally {
    actions.forEach((b) => { b.disabled = false; });
  }
}
