// Forced password change after an admin created the account or reset its
// password. The server refuses other endpoints until this is done.

import { request } from './api.js';
import { h, openModal } from './ui.js';

/** Resolves true once the password was changed, false if the user backed out. */
export function requirePasswordChange() {
  return new Promise((resolve) => {
    let done = false;
    const current = h('input', { class: 'input', type: 'password', autocomplete: 'current-password', required: true });
    const next = h('input', { class: 'input', type: 'password', autocomplete: 'new-password', minlength: '10', required: true });
    const again = h('input', { class: 'input', type: 'password', autocomplete: 'new-password', minlength: '10', required: true });
    const error = h('p', { class: 'form-error', role: 'alert' });
    const submit = h('button', { class: 'btn primary', type: 'submit', text: 'Set password' });
    const form = h('form', { class: 'pwgate-form' },
      h('p', { class: 'muted', text: 'Your admin gave you a temporary password. Choose your own to continue.' }),
      h('label', { class: 'field' }, h('span', { text: 'Temporary password' }), current),
      h('label', { class: 'field' }, h('span', { text: 'New password' }), next),
      h('label', { class: 'field' }, h('span', { text: 'New password again' }), again),
      error,
      h('div', { class: 'modal-actions' }, submit),
    );
    const modal = openModal({
      title: 'Set a new password',
      content: form,
      onClose: () => { if (!done) resolve(false); },
    });
    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      error.textContent = '';
      if (next.value.length < 10) {
        error.textContent = 'The new password needs at least 10 characters.';
        return;
      }
      if (next.value !== again.value) {
        error.textContent = 'The new passwords do not match.';
        return;
      }
      submit.disabled = true;
      try {
        await request('/v1/me/password', { method: 'POST', body: { current: current.value, new: next.value } });
        done = true;
        modal.close();
        resolve(true);
      } catch (err) {
        error.textContent = err.message || "Can't reach the server";
      } finally {
        submit.disabled = false;
      }
    });
    current.focus();
  });
}
