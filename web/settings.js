import { request } from './api.js';
import { h, toast, openModal, copyText, formatDate } from './ui.js';
import { sandboxSections } from './sandbox-settings.js';
import { openLearning } from './learning.js';
import { advisorSection } from './advisor.js';
import { instructionsSection, codingAgentsSection } from './context.js';

export function openSettings(options = {}) {
  const { user, onSignOut, onDeleted, onUserChanged, onLibrary, onAdmin, onGoogle } = options;
  const body = h('div', { class: 'modal-body' });
  const modal = openModal({ page: true, title: 'Settings', content: body });

  if (user) {
    body.append(h('section', { class: 'settings-section' },
      h('h3', { text: 'Account' }),
      row('Name', user.name || '—'),
      row('Email', user.email || '—'),
      row('Role', user.role || '—'),
    ));
  }

  body.append(h('section', { class: 'settings-section' },
    h('h3', { text: 'Memory & skills' }),
    h('div', { class: 'settings-row' },
      h('span', { class: 'label', text: 'What Harness remembers and has learned' }),
      h('button', { class: 'btn', type: 'button', text: 'Open', onclick: () => openLearning({ onChanged: options.onLearned }) }),
    ),
  ));
  body.append(instructionsSection());
  body.append(advisorSection());
  body.append(codingAgentsSection());
  const workspace = h('section', { class: 'settings-section' },
    h('h3', { text: 'Workspace' }),
    h('div', { class: 'settings-row' },
      h('button', { class: 'btn', type: 'button', text: 'Prompt & preset library', onclick: () => { modal.close(); onLibrary?.(); } }),
      user?.role === 'admin'
        ? h('button', { class: 'btn', type: 'button', text: 'Admin panel', onclick: () => { modal.close(); onAdmin?.(); } })
        : '',
    ),
  );
  body.append(workspace);
  workspace.append(h('button', { class: 'btn', type: 'button', text: 'Connectors · tasks, requests, skills & files', onclick: () => { modal.close(); options.onMcp?.(); } }));

  if (user && onGoogle) {
    const google = h('section', { class: 'settings-section' }, h('h3', { text: 'Google sign-in' }));
    if (user.google_linked) {
      google.append(
        h('p', { class: 'muted small', text: 'Your Google account is linked. Set a password before unlinking, or you will not be able to sign in.' }),
        h('button', { class: 'btn', type: 'button', text: 'Unlink Google', onclick: async () => {
          try {
            await request('/v1/me/google', { method: 'DELETE' });
            user.google_linked = false;
            onUserChanged?.(user);
            toast('Google unlinked', 'info');
            modal.close();
          } catch (error) {
            toast(error.message || "Can't reach the server");
          }
        } }),
      );
    } else {
      google.append(h('p', { class: 'muted small', text: 'Sign in with Google using the same email as this account to link it.' }));
    }
    body.append(google);
  }

  const devices = h('section', { class: 'settings-section' },
    h('h3', { text: 'Signed-in devices' }),
    h('p', { class: 'muted small', text: 'Loading…' }),
  );
  body.append(devices);

  const passwordError = h('p', { class: 'form-error', role: 'alert', id: 'password-error' });
  const currentInput = h('input', { type: 'password', autocomplete: 'current-password', placeholder: user?.google_linked ? 'Leave empty if you only use Google' : '', 'aria-describedby': 'password-error' });
  const nextInput = h('input', { type: 'password', autocomplete: 'new-password', minlength: '10', required: true, 'aria-describedby': 'password-error' });
  const passwordButton = h('button', { class: 'btn', type: 'submit', text: 'Change password' });
  const password = h('section', { class: 'settings-section' },
    h('h3', { text: 'Change password' }),
    h('form', { class: 'settings-form' },
      h('label', { class: 'field' }, h('span', { text: 'Current password' }), currentInput),
      h('label', { class: 'field' }, h('span', { text: 'New password' }), nextInput),
      passwordButton,
      passwordError,
    ),
  );
  body.append(password);
  const passwordForm = password.querySelector('form');
  passwordForm.addEventListener('submit', async (event) => {
    event.preventDefault();
    const current = currentInput.value;
    const next = nextInput.value;
    passwordError.textContent = '';
    if (next.length < 10) {
      passwordError.textContent = 'The new password needs at least 10 characters.';
      nextInput.focus();
      return;
    }
    passwordButton.disabled = true;
    passwordButton.textContent = 'Changing…';
    passwordForm.setAttribute('aria-busy', 'true');
    try {
      await request('/v1/me/password', { method: 'POST', body: { current, new: next } });
      currentInput.value = '';
      nextInput.value = '';
      toast('Password changed. Other devices were signed out.', 'info');
      loadDevices();
    } catch (error) {
      passwordError.textContent = error.message || "Can't reach the server. Your entries are unchanged; try again.";
    } finally {
      passwordButton.disabled = false;
      passwordButton.textContent = 'Change password';
      passwordForm.removeAttribute('aria-busy');
    }
  });

  if (user?.role === 'admin') {
    const admin = h('section', { class: 'settings-section' },
      h('h3', { text: 'Admin' }),
      h('button', { class: 'btn', type: 'button', text: 'Create invite code' }),
    );
    const inviteWrap = h('div', {});
    admin.append(inviteWrap);
    const users = h('div', { class: 'admin-users' });
    admin.append(users);
    body.append(admin);

    admin.querySelector('button').addEventListener('click', async () => {
      try {
        const created = await request('/v1/admin/invites', { method: 'POST', body: { role: 'user' } });
        const code = created?.code || '';
        inviteWrap.replaceChildren(h('div', { class: 'invite-code' },
          h('code', { text: code }),
          h('button', { class: 'btn', type: 'button', text: 'Copy' }),
        ));
        inviteWrap.querySelector('button').addEventListener('click', () => {
          copyText(code).then(() => toast('Invite code copied', 'info')).catch(() => toast('Copy failed'));
        });
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    });
    loadUsers(users);
  }

  // Sandbox internet access, secrets and MCP servers (filled in once loaded).
  const sandboxWrap = h('div', {});
  body.append(sandboxWrap);
  sandboxSections(user || {}).then((sections) => sandboxWrap.replaceChildren(...sections)).catch(() => {});

  body.append(h('section', { class: 'settings-section' },
    h('h3', { text: 'Session' }),
    h('div', { class: 'settings-row' },
      h('button', { class: 'btn', type: 'button', text: 'Sign out' }),
      h('button', { class: 'btn danger', type: 'button', text: 'Delete account' }),
    ),
  ));
  const sessionSection = body.querySelector('.settings-section:last-child');
  const signOut = sessionSection.querySelector('button');
  const deleteButton = sessionSection.querySelectorAll('button')[1];
  signOut.addEventListener('click', async () => {
    try { await request('/v1/auth/logout', { method: 'POST' }); } catch { /* token may already be gone */ }
    modal.close();
    onSignOut?.();
  });
  deleteButton.addEventListener('click', () => askDelete());

  function askDelete() {
    const input = h('input', { class: 'input', type: 'password', autocomplete: 'current-password', 'aria-label': 'Password' });
    const emailInput = h('input', { class: 'input', type: 'email', autocomplete: 'off', 'aria-label': 'Email' });
    const content = h('div', {},
      h('p', { class: 'muted', text: 'This permanently deletes your account, chats, devices and sandbox.' }),
      h('label', { class: 'field' }, h('span', { text: 'Password' }), input),
      user?.google_linked
        ? h('label', { class: 'field' }, h('span', { text: 'Or, without a password, type your email' }), emailInput)
        : '',
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => confirm.close() }),
        h('button', { class: 'btn primary danger', type: 'button', text: 'Delete account', onclick: () => remove() }),
      ),
    );
    const confirm = openModal({ title: 'Delete account?', content });
    const remove = async () => {
      const password = input.value;
      const confirmEmail = emailInput.value.trim();
      if (!password && !confirmEmail) return;
      try {
        await request('/v1/me', { method: 'DELETE', body: { password, confirm_email: confirmEmail } });
        confirm.close();
        modal.close();
        onDeleted?.();
      } catch (error) {
        toast(error.message || "Can't reach the server");
      }
    };
    input.addEventListener('keydown', (event) => {
      if (event.key === 'Enter') { event.preventDefault(); remove(); }
    });
  }

  async function loadDevices() {
    try {
      const result = await request('/v1/auth/sessions');
      const list = Array.isArray(result?.data) ? result.data : [];
      const current = result?.current || null;
      devices.replaceChildren(h('h3', { text: 'Signed-in devices' }));
      if (!list.length) {
        devices.append(h('p', { class: 'muted small', text: 'No active devices.' }));
        return;
      }
      for (const device of list) {
        const isCurrent = device.id === current;
        const button = h('button', { class: 'btn', type: 'button', text: 'Sign out' });
        button.addEventListener('click', async () => {
          try {
            await request(`/v1/auth/sessions/${device.id}`, { method: 'DELETE' });
            if (isCurrent) {
              modal.close();
              onSignOut?.();
            } else {
              loadDevices();
            }
          } catch (error) {
            toast(error.message || "Can't reach the server");
          }
        });
        devices.append(h('div', { class: 'device' },
          h('div', { class: 'device-info' },
            h('div', { class: 'device-label', text: `${device.label || 'Device'}${isCurrent ? ' (this device)' : ''}` }),
            h('div', { class: 'device-meta', text: `Last seen ${formatDate(device.last_seen_at)}` }),
          ),
          button,
        ));
      }
    } catch (error) {
      devices.replaceChildren(h('h3', { text: 'Signed-in devices' }), h('p', { class: 'muted small', text: error.message || "Can't reach the server" }));
    }
  }

  async function loadUsers(container) {
    try {
      const result = await request('/v1/admin/users');
      const list = Array.isArray(result?.data) ? result.data : [];
      container.replaceChildren();
      for (const item of list) {
        const self = item.id === user?.id;
        const role = h('select', { 'aria-label': `Role for ${item.name || item.email}` });
        for (const value of ['admin', 'user', 'pending']) {
          role.append(h('option', { value, text: value }));
        }
        role.value = item.role;
        role.disabled = self;
        const disabled = h('input', { type: 'checkbox' });
        disabled.checked = !!item.disabled;
        disabled.disabled = self;
        const toggle = h('label', { class: 'toggle' }, disabled, 'Disabled');
        const row = h('div', { class: 'user-row' },
          h('div', { class: 'user-main' },
            h('div', { class: 'user-name', text: item.name || '—' }),
            h('div', { class: 'user-email', text: item.email || '' }),
          ),
          role, toggle,
        );
        const patch = async (payload) => {
          try {
            const updated = await request(`/v1/admin/users/${item.id}`, { method: 'PATCH', body: payload });
            if (self && updated) onUserChanged?.(updated);
            loadUsers(container);
          } catch (error) {
            toast(error.message || "Can't reach the server");
            role.value = item.role;
            disabled.checked = !!item.disabled;
          }
        };
        role.addEventListener('change', () => patch({ role: role.value }));
        disabled.addEventListener('change', () => patch({ disabled: disabled.checked }));
        container.append(row);
      }
    } catch (error) {
      container.replaceChildren(h('p', { class: 'muted small', text: error.message || "Can't reach the server" }));
    }
  }

  loadDevices();
  return modal;
}

function row(label, value) {
  return h('div', { class: 'settings-row' },
    h('span', { class: 'label', text: label }),
    h('span', { class: 'value', text: value }),
  );
}
