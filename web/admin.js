// Admin modal: users, usage, groups, invites, Google sign-in settings and audit.

import { request } from './api.js';
import { h, toast, openModal, confirmDialog, copyText, formatDate, debounce } from './ui.js';

const TABS = [
  { id: 'users', label: 'Users' },
  { id: 'usage', label: 'Usage' },
  { id: 'groups', label: 'Groups' },
  { id: 'invites', label: 'Invites' },
  { id: 'signin', label: 'Sign-in' },
  { id: 'audit', label: 'Audit' },
];

function ensureStyles() {
  if (document.querySelector('link[data-admin-css]')) return;
  const link = document.createElement('link');
  link.rel = 'stylesheet';
  link.href = '/admin.css';
  link.dataset.adminCss = '';
  document.head.append(link);
}

function panel(id, label) {
  return h('div', {
    class: 'admin-panel',
    role: 'tabpanel',
    id: `admin-panel-${id}`,
    'aria-labelledby': `admin-tab-${id}`,
    hidden: true,
  });
}

function number(value) {
  return Number(value || 0).toLocaleString();
}

function errorText(error) {
  return error?.message || "Can't reach the server";
}

function formatStamp(value) {
  if (!value) return '—';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return String(value);
  return `${formatDate(value)}, ${date.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })}`;
}

function detailText(detail) {
  if (detail === undefined || detail === null || detail === '') return '';
  if (typeof detail === 'string') return detail;
  try {
    return JSON.stringify(detail);
  } catch {
    return String(detail);
  }
}

function compactDetail(detail) {
  const text = detailText(detail);
  if (!text) return '—';
  return text.length > 90 ? `${text.slice(0, 87)}…` : text;
}

function roleBadge(role) {
  const value = role || 'user';
  return h('span', { class: `badge role-${value}`, text: value });
}

function statusBadges(user) {
  const badges = h('div', { class: 'badges' });
  if (user.disabled) badges.append(h('span', { class: 'badge danger', text: 'Disabled' }));
  if (user.must_change_password) badges.append(h('span', { class: 'badge warn', text: 'Must change password' }));
  if (user.placeholder) badges.append(h('span', { class: 'badge', text: 'Placeholder' }));
  if (!badges.children.length) badges.append(h('span', { class: 'badge ok', text: 'Active' }));
  return badges;
}

function passwordFields({ mustChange = true } = {}) {
  const generate = h('input', { type: 'radio', name: 'password-mode', value: 'generate', checked: true });
  const type = h('input', { type: 'radio', name: 'password-mode', value: 'type' });
  const input = h('input', {
    class: 'input',
    type: 'password',
    autocomplete: 'new-password',
    minlength: '10',
    placeholder: 'At least 10 characters',
    hidden: true,
    disabled: true,
  });
  const modes = h('div', { class: 'admin-radio-group' },
    h('label', { class: 'radio-row' }, generate, h('span', { text: 'Generate' })),
    h('label', { class: 'radio-row' }, type, h('span', { text: 'Type one' })),
  );
  const update = () => {
    input.hidden = !type.checked;
    input.disabled = !type.checked;
    if (type.checked) input.focus();
  };
  generate.addEventListener('change', update);
  type.addEventListener('change', update);

  const must = h('input', { type: 'checkbox' });
  must.checked = mustChange;

  const field = h('div', { class: 'admin-password-field' },
    h('div', { class: 'field' }, h('span', { text: 'Password' }), modes, input),
    h('label', { class: 'admin-check' }, must, h('span', { text: 'Must change password at next sign-in' })),
  );

  const read = () => {
    if (type.checked) {
      const password = input.value;
      if (password.length < 10) return { error: 'Password must be at least 10 characters.' };
      return { body: { password, must_change_password: must.checked } };
    }
    return { body: { must_change_password: must.checked } };
  };

  return { field, read };
}

function showPasswordDialog({ title, password, email }) {
  const input = h('input', { class: 'input', readonly: true, value: password, 'aria-label': 'Password' });
  const copy = h('button', { class: 'btn', type: 'button', text: 'Copy' });
  copy.addEventListener('click', () => {
    copyText(password).then(() => toast('Password copied', 'info')).catch(() => toast('Copy failed'));
  });
  const content = h('div', { class: 'admin-password-shown' },
    h('p', { class: 'muted small', text: email ? `Password for ${email}` : 'Password' }),
    h('div', { class: 'invite-code-row' }, input, copy),
    h('p', { class: 'muted small', text: 'Shown once. Give it to the user privately.' }),
  );
  openModal({ title, content });
}

export function openAdmin({ currentUser, container = null, section = 'users' } = {}) {
  ensureStyles();

  const content = h('div', { class: 'admin' });
  const tablist = h('div', { class: 'admin-tabs', role: 'tablist', 'aria-label': 'Admin sections' });
  const panels = h('div', { class: 'admin-panels' });
  content.append(tablist, panels);

  // Settings → Admin shows one section at a time in its own page.
  if (container) { tablist.hidden = true; container.replaceChildren(content); }
  const modal = container ? { close() {}, body: container, dialog: container } : openModal({ title: 'Admin', wide: true, content });
  if (!container) modal.dialog.classList.add('modal-wide');

  let usersCache = null;
  let groupsDirty = false;

  async function getUsers(force = false) {
    if (!usersCache || force) {
      const result = await request('/v1/admin/users');
      usersCache = Array.isArray(result?.data) ? result.data : [];
    }
    return usersCache;
  }

  function usersView() {
    const el = panel('users', 'Users');
    const search = h('input', {
      class: 'input admin-search',
      type: 'search',
      placeholder: 'Search name or email',
      'aria-label': 'Search users',
    });
    const add = h('button', { class: 'btn primary', type: 'button', text: 'Add user' });
    const toolbar = h('div', { class: 'admin-toolbar' }, search, add);
    const status = h('p', { class: 'muted small', text: 'Loading…' });
    const wrap = h('div', { class: 'admin-table-wrap' });
    el.append(toolbar, status, wrap);

    let query = '';
    let sequence = 0;

    async function refresh() {
      const token = ++sequence;
      status.hidden = false;
      status.textContent = 'Loading…';
      try {
        const result = await request('/v1/admin/users', { query: { q: query } });
        if (token !== sequence) return;
        const users = Array.isArray(result?.data) ? result.data : [];
        wrap.replaceChildren(users.length
          ? usersTable(users, refresh)
          : h('p', { class: 'muted small', text: query ? 'No matching users.' : 'No users.' }));
        status.hidden = true;
      } catch (error) {
        if (token !== sequence) return;
        status.textContent = errorText(error);
      }
    }

    function usersTable(users, reload) {
      const table = h('table', { class: 'admin-table admin-users-table' },
        h('thead', {},
          h('tr', {},
            h('th', { text: 'Name' }),
            h('th', { text: 'Email' }),
            h('th', { text: 'Role' }),
            h('th', { text: 'Status' }),
            h('th', { text: 'Last login' }),
            h('th', { class: 'admin-num', text: 'Messages 30d' }),
            h('th', { class: 'admin-num', text: 'Tokens 30d' }),
            h('th', { text: 'Actions' }),
          ),
        ),
      );
      const tbody = h('tbody', {});

      for (const user of users) {
        const self = !!currentUser && user.id === currentUser.id;
        tbody.append(h('tr', {},
          h('td', {}, h('div', { class: 'admin-user-name', text: user.name || '—' })),
          h('td', {}, h('div', { class: 'admin-user-email', text: user.email || '' })),
          h('td', {}, roleBadge(user.role)),
          h('td', {}, statusBadges(user)),
          h('td', { class: 'admin-nowrap', text: formatDate(user.last_login_at) || 'Never' }),
          h('td', { class: 'admin-num', text: number(user.messages_30d) }),
          h('td', { class: 'admin-num', text: number(user.tokens_30d) }),
          h('td', {}, rowActions(user, self, reload)),
        ));
      }

      table.append(tbody);
      return table;
    }

    function rowActions(user, self, reload) {
      const actions = h('div', { class: 'admin-row-actions' });

      const edit = h('button', { class: 'btn small', type: 'button', text: 'Edit' });
      edit.addEventListener('click', () => openEditUser(user, self, reload));
      actions.append(edit);

      const reset = h('button', { class: 'btn small', type: 'button', text: 'Reset password' });
      reset.addEventListener('click', () => openResetPassword(user, reload));
      actions.append(reset);

      if (!self) {
        const toggle = h('button', { class: 'btn small', type: 'button', text: user.disabled ? 'Enable' : 'Disable' });
        toggle.addEventListener('click', () => toggleUser(user, reload));
        actions.append(toggle);

        const remove = h('button', { class: 'btn small danger', type: 'button', text: 'Delete' });
        remove.addEventListener('click', () => deleteUser(user, reload));
        actions.append(remove);
      }

      return actions;
    }

    function openAddUserDialog(reload) {
      const email = h('input', { class: 'input', type: 'email', autocomplete: 'email', required: true, placeholder: 'person@example.com' });
      const name = h('input', { class: 'input', type: 'text', autocomplete: 'name', required: true, placeholder: 'Full name' });
      const role = h('select', { class: 'input' },
        h('option', { value: 'user', text: 'user' }),
        h('option', { value: 'admin', text: 'admin' }),
      );
      const password = passwordFields({ mustChange: true });

      const form = h('form', { class: 'admin-form' },
        h('label', { class: 'field' }, h('span', { text: 'Email' }), email),
        h('label', { class: 'field' }, h('span', { text: 'Name' }), name),
        h('label', { class: 'field' }, h('span', { text: 'Role' }), role),
        password.field,
        h('div', { class: 'modal-actions' },
          h('button', { class: 'btn primary', type: 'submit', text: 'Add user' }),
        ),
      );
      const dialog = openModal({ title: 'Add user', content: form });

      form.addEventListener('submit', async (event) => {
        event.preventDefault();
        const emailValue = email.value.trim();
        const nameValue = name.value.trim();
        if (!emailValue) {
          toast('Email is required.');
          email.focus();
          return;
        }
        if (!nameValue) {
          toast('Name is required.');
          name.focus();
          return;
        }
        const passwordValue = password.read();
        if (passwordValue.error) {
          toast(passwordValue.error);
          return;
        }
        try {
          const created = await request('/v1/admin/users', {
            method: 'POST',
            body: {
              email: emailValue,
              name: nameValue,
              role: role.value,
              ...passwordValue.body,
            },
          });
          dialog.close();
          usersCache = null;
          groupsDirty = true;
          await reload();
          if (created?.password) {
            showPasswordDialog({
              title: 'Password created',
              password: created.password,
              email: created.user?.email || emailValue,
            });
          } else {
            toast('User added', 'info');
          }
        } catch (error) {
          toast(errorText(error));
        }
      });
    }

    function openEditUser(user, self, reload) {
      const name = h('input', { class: 'input', type: 'text', value: user.name || '', required: true });
      const email = h('input', { class: 'input', type: 'email', value: user.email || '', required: true });
      const role = h('select', { class: 'input' },
        h('option', { value: 'admin', text: 'admin' }),
        h('option', { value: 'user', text: 'user' }),
        h('option', { value: 'pending', text: 'pending' }),
      );
      role.value = user.role || 'user';

      const must = h('input', { type: 'checkbox' });
      must.checked = !!user.must_change_password;

      const fields = [
        h('label', { class: 'field' }, h('span', { text: 'Name' }), name),
        h('label', { class: 'field' }, h('span', { text: 'Email' }), email),
      ];
      if (!self) fields.push(h('label', { class: 'field' }, h('span', { text: 'Role' }), role));
      fields.push(h('label', { class: 'admin-check' }, must, h('span', { text: 'Must change password at next sign-in' })));

      const form = h('form', { class: 'admin-form' },
        ...fields,
        h('div', { class: 'modal-actions' },
          h('button', { class: 'btn primary', type: 'submit', text: 'Save' }),
        ),
      );
      const dialog = openModal({ title: 'Edit user', content: form });

      form.addEventListener('submit', async (event) => {
        event.preventDefault();
        const nameValue = name.value.trim();
        const emailValue = email.value.trim();
        if (!nameValue) {
          toast('Name is required.');
          name.focus();
          return;
        }
        if (!emailValue) {
          toast('Email is required.');
          email.focus();
          return;
        }
        const body = {
          name: nameValue,
          email: emailValue,
          must_change_password: must.checked,
        };
        if (!self) body.role = role.value;
        try {
          await request(`/v1/admin/users/${user.id}`, { method: 'PATCH', body });
          dialog.close();
          usersCache = null;
          groupsDirty = true;
          await reload();
          toast('User updated', 'info');
        } catch (error) {
          toast(errorText(error));
        }
      });
    }

    function openResetPassword(user, reload) {
      const password = passwordFields({ mustChange: true });
      const form = h('form', { class: 'admin-form' },
        password.field,
        h('div', { class: 'modal-actions' },
          h('button', { class: 'btn primary', type: 'submit', text: 'Reset password' }),
        ),
      );
      const dialog = openModal({ title: 'Reset password', content: form });

      form.addEventListener('submit', async (event) => {
        event.preventDefault();
        const passwordValue = password.read();
        if (passwordValue.error) {
          toast(passwordValue.error);
          return;
        }
        try {
          const result = await request(`/v1/admin/users/${user.id}/password`, {
            method: 'POST',
            body: passwordValue.body,
          });
          dialog.close();
          if (result?.password) {
            showPasswordDialog({
              title: 'Password reset',
              password: result.password,
              email: user.email,
            });
          } else {
            toast('Password updated', 'info');
          }
          usersCache = null;
          if (user.id !== currentUser?.id) await reload();
        } catch (error) {
          toast(errorText(error));
        }
      });
    }

    async function toggleUser(user, reload) {
      if (!user.disabled) {
        const ok = await confirmDialog({
          title: 'Disable account?',
          message: 'Signs them out everywhere.',
          confirmLabel: 'Disable',
        });
        if (!ok) return;
      }
      try {
        await request(`/v1/admin/users/${user.id}`, {
          method: 'PATCH',
          body: { disabled: !user.disabled },
        });
        usersCache = null;
        groupsDirty = true;
        await reload();
      } catch (error) {
        toast(errorText(error));
      }
    }

    async function deleteUser(user, reload) {
      const ok = await confirmDialog({
        title: 'Delete account?',
        message: 'Deletes the account, chats and sandbox. This cannot be undone.',
        confirmLabel: 'Delete',
        danger: true,
      });
      if (!ok) return;
      try {
        await request(`/v1/admin/users/${user.id}`, { method: 'DELETE' });
        usersCache = null;
        groupsDirty = true;
        await reload();
      } catch (error) {
        toast(errorText(error));
      }
    }

    search.addEventListener('input', debounce(() => {
      query = search.value.trim();
      refresh();
    }, 250));
    add.addEventListener('click', () => openAddUserDialog(refresh));

    return { el, load: refresh };
  }

  function usageView() {
    const el = panel('usage', 'Usage');
    const status = h('p', { class: 'muted small', text: 'Loading…' });
    const body = h('div', { class: 'admin-usage' });
    el.append(status, body);

    function usageContent(stats) {
      const totals = stats.totals || {};
      const tiles = [
        ['Users', totals.users],
        ['Active users', totals.active_users],
        ['Conversations', totals.conversations],
        ['Messages', totals.messages],
        ['Prompt tokens', totals.prompt_tokens],
        ['Completion tokens', totals.completion_tokens],
      ];
      const tileWrap = h('div', { class: 'stat-tiles' });
      for (const [label, value] of tiles) {
        tileWrap.append(h('div', { class: 'stat-tile' },
          h('div', { class: 'stat-value', text: number(value) }),
          h('div', { class: 'stat-label', text: label }),
        ));
      }

      const daily = Array.isArray(stats.daily) ? stats.daily : [];
      const max = daily.reduce((highest, day) => Math.max(highest, Number(day.messages) || 0), 0) || 1;
      const chart = h('div', { class: 'bar-chart' });
      for (const day of daily) {
        const value = Number(day.messages) || 0;
        const bar = h('div', { class: 'bar', title: `${value} messages on ${day.day}` });
        bar.style.height = `${(value / max) * 100}%`;
        chart.append(bar);
      }

      const users = Array.isArray(stats.users) ? stats.users : [];
      const userRows = users.map((user) => h('tr', {},
        h('td', {},
          h('div', { class: 'admin-user-name', text: user.name || '—' }),
          h('div', { class: 'admin-user-email', text: user.email || '' }),
        ),
        h('td', { class: 'admin-num', text: number(user.conversations) }),
        h('td', { class: 'admin-num', text: number(user.messages) }),
        h('td', { class: 'admin-num', text: number(user.prompt_tokens) }),
        h('td', { class: 'admin-num', text: number(user.completion_tokens) }),
        h('td', { class: 'admin-nowrap', text: formatDate(user.last_message_at) || '—' }),
      ));

      return h('div', { class: 'admin-usage-body' },
        tileWrap,
        h('section', { class: 'admin-section' },
          h('h4', { class: 'admin-subhead', text: 'Messages per day' }),
          daily.length ? chart : h('p', { class: 'muted small', text: 'No messages in the last 30 days.' }),
        ),
        h('section', { class: 'admin-section' },
          h('h4', { class: 'admin-subhead', text: 'Per user' }),
          users.length
            ? h('div', { class: 'admin-table-wrap' },
              h('table', { class: 'admin-table' },
                h('thead', {},
                  h('tr', {},
                    h('th', { text: 'User' }),
                    h('th', { text: 'Conversations' }),
                    h('th', { text: 'Messages' }),
                    h('th', { text: 'Tokens in' }),
                    h('th', { text: 'Tokens out' }),
                    h('th', { text: 'Last message' }),
                  ),
                ),
                h('tbody', {}, userRows),
              ),
            )
            : h('p', { class: 'muted small', text: 'No usage in the last 30 days.' }),
        ),
      );
    }

    async function load() {
      status.hidden = false;
      status.textContent = 'Loading…';
      try {
        const stats = await request('/v1/admin/stats', { query: { days: 30 } });
        body.replaceChildren(usageContent(stats || {}));
        status.hidden = true;
      } catch (error) {
        status.textContent = errorText(error);
      }
    }

    return { el, load };
  }

  function groupsView() {
    const el = panel('groups', 'Groups');
    const status = h('p', { class: 'muted small', text: 'Loading…' });
    const body = h('div', { class: 'admin-groups' });
    el.append(status, body);

    async function refresh() {
      const result = await request('/v1/admin/groups');
      const groups = Array.isArray(result?.data) ? result.data : [];
      const users = await getUsers();
      body.replaceChildren(groupsContent(groups, users, refresh));
    }

    function groupsContent(groups, users, reload) {
      const wrap = h('div', { class: 'admin-groups-body' });

      const name = h('input', { class: 'input', name: 'name', required: true, placeholder: 'Group name' });
      const description = h('input', { class: 'input', name: 'description', placeholder: 'Description (optional)' });
      const form = h('form', { class: 'admin-form admin-form-inline' },
        h('label', { class: 'field' }, h('span', { text: 'Name' }), name),
        h('label', { class: 'field' }, h('span', { text: 'Description' }), description),
        h('button', { class: 'btn primary', type: 'submit', text: 'Create group' }),
      );
      form.addEventListener('submit', async (event) => {
        event.preventDefault();
        if (!name.value.trim()) {
          toast('Group name is required.');
          return;
        }
        try {
          await request('/v1/admin/groups', {
            method: 'POST',
            body: { name: name.value.trim(), description: description.value.trim() },
          });
          form.reset();
          await reload();
        } catch (error) {
          toast(errorText(error));
        }
      });
      wrap.append(form);

      if (!groups.length) wrap.append(h('p', { class: 'muted small', text: 'No groups yet.' }));
      for (const group of groups) wrap.append(groupRow(group, users, reload));
      return wrap;
    }

    function groupRow(group, users, reload) {
      const name = h('input', { class: 'input', value: group.name || '', 'aria-label': 'Group name' });
      const description = h('input', { class: 'input', value: group.description || '', 'aria-label': 'Group description' });

      const save = h('button', { class: 'btn', type: 'button', text: 'Save' });
      save.addEventListener('click', async () => {
        try {
          await request(`/v1/admin/groups/${group.id}`, {
            method: 'PATCH',
            body: { name: name.value.trim(), description: description.value.trim() },
          });
          await reload();
        } catch (error) {
          toast(errorText(error));
        }
      });

      const remove = h('button', { class: 'btn danger', type: 'button', text: 'Delete' });
      remove.addEventListener('click', async () => {
        const ok = await confirmDialog({
          title: 'Delete group?',
          message: `“${group.name}” will be removed. Grants to it stop applying.`,
          confirmLabel: 'Delete',
        });
        if (!ok) return;
        try {
          await request(`/v1/admin/groups/${group.id}`, { method: 'DELETE' });
          await reload();
        } catch (error) {
          toast(errorText(error));
        }
      });

      const members = h('div', { class: 'member-list' });
      const selected = Array.isArray(group.members) ? group.members : [];
      for (const user of users) {
        const checkbox = h('input', { type: 'checkbox', value: user.id });
        checkbox.checked = selected.includes(user.id);
        members.append(h('label', { class: 'member' }, checkbox, h('span', { text: user.name || user.email || '—' })));
      }
      if (!users.length) members.append(h('p', { class: 'muted small', text: 'No users.' }));

      const saveMembers = h('button', { class: 'btn', type: 'button', text: 'Save members' });
      saveMembers.addEventListener('click', async () => {
        const ids = [...members.querySelectorAll('input[type="checkbox"]')]
          .filter((checkbox) => checkbox.checked)
          .map((checkbox) => checkbox.value);
        try {
          await request(`/v1/admin/groups/${group.id}/members`, { method: 'PUT', body: { user_ids: ids } });
          toast('Members updated', 'info');
          await reload();
        } catch (error) {
          toast(errorText(error));
        }
      });

      const details = h('details', { class: 'group-members' },
        h('summary', { text: 'Members' }),
        members,
        saveMembers,
      );

      return h('div', { class: 'admin-group' },
        h('div', { class: 'group-row' },
          h('label', { class: 'field' }, h('span', { text: 'Name' }), name),
          h('label', { class: 'field' }, h('span', { text: 'Description' }), description),
          h('div', { class: 'group-actions' }, save, remove),
        ),
        details,
      );
    }

    async function load() {
      status.hidden = false;
      status.textContent = 'Loading…';
      try {
        await refresh();
        status.hidden = true;
      } catch (error) {
        status.textContent = errorText(error);
      }
    }

    return { el, load };
  }

  function invitesView() {
    const el = panel('invites', 'Invites');
    const status = h('p', { class: 'muted small', text: 'Loading…' });
    const body = h('div', { class: 'admin-invites' });
    el.append(status, body);
    let mounted = false;

    async function refreshList() {
      const result = await request('/v1/admin/invites');
      const invites = Array.isArray(result?.data) ? result.data : [];
      const list = body.querySelector('.admin-invite-list');
      if (list) list.replaceChildren(invitesTable(invites));
    }

    function invitesTable(invites) {
      if (!invites.length) return h('p', { class: 'muted small', text: 'No invites yet.' });
      return h('div', { class: 'admin-table-wrap' },
        h('table', { class: 'admin-table' },
          h('thead', {},
            h('tr', {},
              h('th', { text: 'Role' }),
              h('th', { text: 'Email' }),
              h('th', { text: 'Expires' }),
              h('th', { text: 'Used' }),
            ),
          ),
          h('tbody', {}, invites.map((invite) => h('tr', {},
            h('td', { text: invite.role || '—' }),
            h('td', { class: 'admin-email', text: invite.email || '—' }),
            h('td', { class: 'admin-nowrap', text: formatDate(invite.expires_at) || '—' }),
            h('td', { class: 'admin-nowrap', text: formatDate(invite.used_at) || '—' }),
          ))),
        ),
      );
    }

    function invitesContent() {
      const role = h('select', { class: 'input' },
        h('option', { value: 'user', text: 'user' }),
        h('option', { value: 'admin', text: 'admin' }),
      );
      const email = h('input', { class: 'input', type: 'email', autocomplete: 'email', placeholder: 'Email (optional)' });
      const days = h('input', { class: 'input', type: 'number', min: '1', max: '30', value: '7', required: true });
      const result = h('div', { class: 'invite-result' });

      const form = h('form', { class: 'admin-form admin-form-inline' },
        h('label', { class: 'field' }, h('span', { text: 'Role' }), role),
        h('label', { class: 'field' }, h('span', { text: 'Email' }), email),
        h('label', { class: 'field' }, h('span', { text: 'Days' }), days),
        h('button', { class: 'btn primary', type: 'submit', text: 'Create invite' }),
      );
      form.addEventListener('submit', async (event) => {
        event.preventDefault();
        try {
          const created = await request('/v1/admin/invites', {
            method: 'POST',
            body: {
              role: role.value,
              email: email.value.trim() || undefined,
              days: Number(days.value) || 7,
            },
          });
          const code = created?.code || '';
          const input = h('input', { class: 'input', readonly: true, value: code, 'aria-label': 'Invite code' });
          const copy = h('button', { class: 'btn', type: 'button', text: 'Copy' });
          copy.addEventListener('click', () => {
            copyText(code).then(() => toast('Invite code copied', 'info')).catch(() => toast('Copy failed'));
          });
          result.replaceChildren(
            h('div', { class: 'invite-code-row' }, input, copy),
            h('p', { class: 'muted small', text: 'Shown once. Send it to the person; it works on the sign-in screen under “Have an invite?”, with a password or with Google.' }),
          );
          email.value = '';
          await refreshList();
        } catch (error) {
          toast(errorText(error));
        }
      });

      return h('div', { class: 'admin-invites-body' },
        form,
        result,
        h('div', { class: 'admin-invite-list' }, invitesTable([])),
      );
    }

    async function load() {
      status.hidden = false;
      status.textContent = 'Loading…';
      try {
        if (!mounted) {
          body.replaceChildren(invitesContent());
          mounted = true;
        }
        await refreshList();
        status.hidden = true;
      } catch (error) {
        status.textContent = errorText(error);
      }
    }

    return { el, load };
  }

  function signinView() {
    const el = panel('signin', 'Sign-in');
    const status = h('p', { class: 'muted small', text: 'Loading…' });
    const body = h('div', { class: 'admin-signin' });
    el.append(status, body);

    function signinContent(settings) {
      const domains = h('textarea', { class: 'input', rows: '4', placeholder: 'example.com', 'aria-label': 'Allowed Google domains' });
      const emails = h('textarea', { class: 'input', rows: '4', placeholder: 'person@example.com', 'aria-label': 'Allowed Google emails' });
      domains.value = (Array.isArray(settings.google_allowed_domains) ? settings.google_allowed_domains : []).join('\n');
      emails.value = (Array.isArray(settings.google_allowed_emails) ? settings.google_allowed_emails : []).join('\n');

      const signup = h('select', { class: 'input' },
        h('option', { value: 'invite', text: 'Invite required for new accounts (recommended)' }),
        h('option', { value: 'pending', text: 'Allowed Google accounts can sign up; an admin approves them' }),
        h('option', { value: 'user', text: 'Allowed Google accounts can sign up directly' }),
      );
      signup.value = settings.google_signup || 'invite';

      const lines = (value) => value.split(/\r?\n/).map((line) => line.trim()).filter(Boolean);

      const form = h('form', { class: 'admin-form' },
        h('label', { class: 'field' },
          h('span', { text: 'Allowed Google domains' }),
          h('p', { class: 'muted small', text: 'One per line. Empty = anyone with a verified Google email.' }),
          domains,
        ),
        h('label', { class: 'field' },
          h('span', { text: 'Allowed Google emails' }),
          h('p', { class: 'muted small', text: 'One per line.' }),
          emails,
        ),
        h('label', { class: 'field' }, h('span', { text: 'New Google accounts' }), signup),
        h('button', { class: 'btn primary', type: 'submit', text: 'Save' }),
      );
      form.addEventListener('submit', async (event) => {
        event.preventDefault();
        try {
          await request('/v1/admin/settings/auth', {
            method: 'PUT',
            body: {
              google_allowed_domains: lines(domains.value),
              google_allowed_emails: lines(emails.value),
              google_signup: signup.value,
            },
          });
          toast('Sign-in settings saved', 'info');
        } catch (error) {
          toast(errorText(error));
        }
      });
      return form;
    }

    async function load() {
      status.hidden = false;
      status.textContent = 'Loading…';
      try {
        const settings = await request('/v1/admin/settings/auth');
        body.replaceChildren(signinContent(settings || {}));
        status.hidden = true;
      } catch (error) {
        status.textContent = errorText(error);
      }
    }

    return { el, load };
  }

  function auditView() {
    const el = panel('audit', 'Audit');
    const status = h('p', { class: 'muted small', text: 'Loading…' });
    const body = h('div', { class: 'admin-audit' });
    el.append(status, body);

    function auditTable(entries) {
      if (!entries.length) return h('p', { class: 'muted small', text: 'No audit entries yet.' });
      return h('div', { class: 'admin-table-wrap' },
        h('table', { class: 'admin-table admin-audit-table' },
          h('thead', {},
            h('tr', {},
              h('th', { text: 'Time' }),
              h('th', { text: 'Actor' }),
              h('th', { text: 'Action' }),
              h('th', { text: 'Target' }),
              h('th', { text: 'Detail' }),
            ),
          ),
          h('tbody', {}, entries.map((entry) => h('tr', {},
            h('td', { class: 'admin-nowrap', text: formatStamp(entry.created_at) }),
            h('td', { class: 'admin-email', text: entry.actor_email || '—' }),
            h('td', {}, h('span', { class: 'badge', text: entry.action || '—' })),
            h('td', { class: 'admin-email', text: entry.target_email || '—' }),
            h('td', { class: 'admin-detail', title: detailText(entry.detail), text: compactDetail(entry.detail) }),
          ))),
        ),
      );
    }

    async function load() {
      status.hidden = false;
      status.textContent = 'Loading…';
      try {
        const result = await request('/v1/admin/audit', { query: { limit: 100 } });
        const entries = Array.isArray(result?.data) ? result.data : [];
        body.replaceChildren(auditTable(entries));
        status.hidden = true;
      } catch (error) {
        status.textContent = errorText(error);
      }
    }

    return { el, load };
  }

  const views = new Map([
    ['users', usersView()],
    ['usage', usageView()],
    ['groups', groupsView()],
    ['invites', invitesView()],
    ['signin', signinView()],
    ['audit', auditView()],
  ]);
  const buttons = new Map();
  let active = null;

  function select(id) {
    if (active === id) return;
    active = id;
    for (const [tabId, button] of buttons) {
      const on = tabId === id;
      button.setAttribute('aria-selected', on ? 'true' : 'false');
      button.tabIndex = on ? 0 : -1;
      button.classList.toggle('active', on);
    }
    for (const [tabId, view] of views) {
      view.el.hidden = tabId !== id;
    }
    const view = views.get(id);
    if (view && (!view.loaded || id === 'audit' || (id === 'groups' && groupsDirty))) {
      if (id === 'groups') groupsDirty = false;
      view.loaded = true;
      view.load();
    }
  }

  for (const tab of TABS) {
    const button = h('button', {
      class: 'admin-tab',
      type: 'button',
      role: 'tab',
      id: `admin-tab-${tab.id}`,
      'aria-controls': `admin-panel-${tab.id}`,
      'aria-selected': 'false',
      tabindex: '-1',
      text: tab.label,
    });
    button.addEventListener('click', () => select(tab.id));
    tablist.append(button);
    buttons.set(tab.id, button);
  }

  for (const view of views.values()) panels.append(view.el);
  select(views.has(section) ? section : 'users');

  return modal;
}
