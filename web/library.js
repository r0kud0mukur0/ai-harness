// Prompt library and model presets.

import { request } from './api.js';
import { h, toast, openModal, confirmDialog, formatDate, modelLabel, FALLBACK_MODELS } from './ui.js';

const TABS = [
  { id: 'prompts', label: 'Prompts' },
  { id: 'presets', label: 'Presets' },
];

function errorText(error) {
  return error?.message || "Can't reach the server";
}

function parseTags(value) {
  return String(value || '')
    .split(',')
    .map((tag) => tag.trim().toLowerCase())
    .filter(Boolean);
}

function loadingRow(text = 'Loading…') {
  return h('p', { class: 'muted small', text });
}

function field(label, control) {
  return h('label', { class: 'field' }, h('span', { text: label }), control);
}

function backButton(onclick) {
  return h('button', { class: 'btn', type: 'button', text: '← Back', onclick });
}

function sharedBadge(ownerName) {
  return h('span', { class: 'badge', text: `Shared by ${ownerName || 'someone'}` });
}

export async function loadPresets() {
  try {
    const result = await request('/v1/presets');
    return Array.isArray(result?.data) ? result.data : [];
  } catch {
    return [];
  }
}

export function openLibrary({ tab = 'prompts', onChanged, container = null } = {}) {
  const content = h('div', { class: 'library' });
  const tablist = h('div', { class: 'library-tabs', role: 'tablist', 'aria-label': 'Library sections' });
  const panel = h('div', { class: 'library-panel', role: 'tabpanel' });
  content.append(tablist, panel);

  if (container) { tablist.hidden = true; container.replaceChildren(content); }
  const modal = container ? { close() {}, body: container, dialog: container } : openModal({ title: 'Library', wide: true, content });
  if (!container) modal.dialog.classList.add('modal-wide');

  let active = tab === 'presets' ? 'presets' : 'prompts';
  const tabButtons = new Map();

  for (const item of TABS) {
    const button = h('button', {
      class: 'library-tab',
      type: 'button',
      role: 'tab',
      id: `library-tab-${item.id}`,
      'aria-controls': `library-panel-${item.id}`,
      'aria-selected': String(item.id === active),
      text: item.label,
    });
    button.addEventListener('click', () => selectTab(item.id));
    tabButtons.set(item.id, button);
    tablist.append(button);
  }

  function selectTab(id) {
    active = id;
    for (const [key, button] of tabButtons) {
      button.classList.toggle('active', key === id);
      button.setAttribute('aria-selected', String(key === id));
    }
    panel.id = `library-panel-${id}`;
    panel.setAttribute('aria-labelledby', `library-tab-${id}`);
    if (id === 'prompts') showPromptList();
    else showPresetList();
  }

  function changed() {
    onChanged?.();
  }

  // ---------- prompts ----------

  async function showPromptList() {
    panel.replaceChildren(loadingRow());
    let prompts;
    try {
      const result = await request('/v1/prompts');
      prompts = Array.isArray(result?.data) ? result.data : [];
    } catch (error) {
      panel.replaceChildren(h('p', { class: 'muted small', text: errorText(error) }));
      return;
    }
    const list = h('div', { class: 'library-list' });
    if (!prompts.length) {
      list.append(h('p', { class: 'muted small', text: 'No prompts yet. Create one to use /commands in chat.' }));
    }
    for (const prompt of prompts) list.append(promptRow(prompt));
    panel.replaceChildren(
      h('div', { class: 'library-head' },
        h('h3', { text: 'Prompts' }),
        h('button', { class: 'btn primary', type: 'button', text: 'New prompt', onclick: () => showPromptEditor(null) }),
      ),
      list,
    );
  }

  function promptRow(prompt) {
    const owned = !!prompt.owned;
    const actions = h('div', { class: 'library-actions' });
    if (owned) {
      actions.append(
        h('button', { class: 'btn small', type: 'button', text: 'Edit', onclick: () => showPromptEditor(prompt) }),
        h('button', { class: 'btn small', type: 'button', text: 'History', onclick: () => showPromptHistory(prompt) }),
        h('button', { class: 'btn small', type: 'button', text: 'Share', onclick: () => showPromptShare(prompt) }),
        h('button', { class: 'btn small danger', type: 'button', text: 'Delete', onclick: () => deletePrompt(prompt) }),
      );
    } else {
      actions.append(h('span', { class: 'muted small', text: `Use /${prompt.command} in chat` }));
    }
    return h('div', { class: 'library-row' },
      h('div', { class: 'library-main' },
        h('div', { class: 'library-title' },
          h('span', { class: 'slash-command', text: `/${prompt.command}` }),
          h('span', { class: 'library-name', text: prompt.title || '' }),
          owned ? null : sharedBadge(prompt.owner_name),
        ),
        prompt.content ? h('div', { class: 'library-desc', text: prompt.content }) : null,
        Array.isArray(prompt.tags) && prompt.tags.length
          ? h('div', { class: 'library-tags' }, prompt.tags.map((tag) => h('span', { class: 'chip small', text: tag })))
          : null,
      ),
      actions,
    );
  }

  function showPromptEditor(prompt) {
    const editing = !!prompt;
    const commandInput = h('input', {
      class: 'input',
      type: 'text',
      value: prompt?.command || '',
      placeholder: 'command',
      autocomplete: 'off',
      required: true,
    });
    const titleInput = h('input', {
      class: 'input',
      type: 'text',
      value: prompt?.title || '',
      placeholder: 'Short title',
      required: true,
    });
    const contentInput = h('textarea', {
      class: 'input library-textarea',
      rows: '10',
      placeholder: 'Prompt text. Use {{VARIABLE}} placeholders if you like.',
      text: prompt?.content || '',
    });
    const tagsInput = h('input', {
      class: 'input',
      type: 'text',
      value: Array.isArray(prompt?.tags) ? prompt.tags.join(', ') : '',
      placeholder: 'work, research',
    });
    const noteInput = editing
      ? h('input', { class: 'input', type: 'text', placeholder: 'What changed?', autocomplete: 'off' })
      : null;
    const error = h('p', { class: 'form-error' });

    const form = h('form', { class: 'library-form' },
      field('Command', h('div', { class: 'input-prefix' },
        h('span', { text: '/', 'aria-hidden': 'true' }),
        commandInput,
      )),
      field('Title', titleInput),
      field('Content', contentInput),
      field('Tags', tagsInput),
      editing ? field('Change note', noteInput) : null,
      error,
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => showPromptList() }),
        h('button', { class: 'btn primary', type: 'submit', text: editing ? 'Save changes' : 'Create prompt' }),
      ),
    );

    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const command = commandInput.value.trim().replace(/^\//, '');
      if (!/^[a-z0-9][a-z0-9_-]*$/i.test(command)) {
        error.textContent = 'Command must start with a letter or number and use only letters, numbers, _ and -.';
        return;
      }
      const title = titleInput.value.trim();
      if (!title) {
        error.textContent = 'Enter a title.';
        return;
      }
      const promptContent = contentInput.value;
      if (!promptContent.trim()) {
        error.textContent = 'Enter the prompt content.';
        return;
      }
      const body = {
        command,
        title,
        content: promptContent,
        tags: parseTags(tagsInput.value),
      };
      if (editing) {
        const note = noteInput.value.trim();
        if (note) body.note = note;
      }
      try {
        if (editing) await request(`/v1/prompts/${prompt.id}`, { method: 'PATCH', body });
        else await request('/v1/prompts', { method: 'POST', body });
        changed();
        toast(editing ? 'Prompt updated' : 'Prompt created', 'info');
        showPromptList();
      } catch (err) {
        error.textContent = errorText(err);
      }
    });

    panel.replaceChildren(
      backButton(showPromptList),
      h('h3', { text: editing ? 'Edit prompt' : 'New prompt' }),
      form,
    );
  }

  async function showPromptHistory(prompt) {
    const back = backButton(showPromptList);
    panel.replaceChildren(back, h('h3', { text: `History — /${prompt.command}` }), loadingRow());
    let versions;
    try {
      const result = await request(`/v1/prompts/${prompt.id}/versions`);
      versions = Array.isArray(result?.data) ? result.data : [];
    } catch (error) {
      panel.replaceChildren(back, h('h3', { text: `History — /${prompt.command}` }), h('p', { class: 'muted small', text: errorText(error) }));
      return;
    }
    const list = h('div', { class: 'library-list' });
    if (!versions.length) list.append(h('p', { class: 'muted small', text: 'No versions yet.' }));
    for (const version of versions) {
      list.append(h('div', { class: 'library-row' },
        h('div', { class: 'library-main' },
          h('div', { class: 'library-title' },
            h('span', { class: 'library-name', text: version.title || prompt.title || '' }),
            h('span', { class: 'muted small', text: formatDate(version.created_at) }),
          ),
          version.note ? h('div', { class: 'library-desc', text: version.note }) : null,
          h('details', { class: 'library-version' },
            h('summary', { text: 'Content' }),
            h('pre', { class: 'library-pre', text: version.content || '' }),
          ),
        ),
        h('button', { class: 'btn small', type: 'button', text: 'Restore', onclick: () => restoreVersion(prompt, version) }),
      ));
    }
    panel.replaceChildren(back, h('h3', { text: `History — /${prompt.command}` }), list);
  }

  async function restoreVersion(prompt, version) {
    try {
      await request(`/v1/prompts/${prompt.id}`, {
        method: 'PATCH',
        body: { content: version.content, note: `restored version from ${formatDate(version.created_at)}` },
      });
      changed();
      toast('Version restored', 'info');
      showPromptHistory(prompt);
    } catch (error) {
      toast(errorText(error));
    }
  }

  async function deletePrompt(prompt) {
    const ok = await confirmDialog({
      title: 'Delete prompt?',
      message: `/${prompt.command} will be deleted for everyone it is shared with.`,
      confirmLabel: 'Delete',
    });
    if (!ok) return;
    try {
      await request(`/v1/prompts/${prompt.id}`, { method: 'DELETE' });
      changed();
      toast('Prompt deleted', 'info');
      showPromptList();
    } catch (error) {
      toast(errorText(error));
    }
  }

  function showPromptShare(prompt) {
    showShare({
      resourceType: 'prompt',
      resourceId: prompt.id,
      title: `Share /${prompt.command}`,
      back: showPromptList,
    });
  }

  // ---------- presets ----------

  async function showPresetList() {
    panel.replaceChildren(loadingRow());
    let presets;
    try {
      const result = await request('/v1/presets');
      presets = Array.isArray(result?.data) ? result.data : [];
    } catch (error) {
      panel.replaceChildren(h('p', { class: 'muted small', text: errorText(error) }));
      return;
    }
    const list = h('div', { class: 'library-list' });
    if (!presets.length) {
      list.append(h('p', { class: 'muted small', text: 'No presets yet. Create one to start chats with a model and system prompt.' }));
    }
    for (const preset of presets) list.append(presetRow(preset));
    panel.replaceChildren(
      h('div', { class: 'library-head' },
        h('h3', { text: 'Presets' }),
        h('button', { class: 'btn primary', type: 'button', text: 'New preset', onclick: () => showPresetEditor(null) }),
      ),
      list,
    );
  }

  function presetRow(preset) {
    const owned = !!preset.owned;
    const actions = h('div', { class: 'library-actions' });
    if (owned) {
      actions.append(
        h('button', { class: 'btn small', type: 'button', text: 'Edit', onclick: () => showPresetEditor(preset) }),
        h('button', { class: 'btn small', type: 'button', text: 'Share', onclick: () => showPresetShare(preset) }),
        h('button', { class: 'btn small danger', type: 'button', text: 'Delete', onclick: () => deletePreset(preset) }),
      );
    } else {
      actions.append(h('span', { class: 'muted small', text: 'Shared with you' }));
    }
    return h('div', { class: 'library-row' },
      h('div', { class: 'library-main' },
        h('div', { class: 'library-title' },
          h('span', { class: 'library-name', text: preset.name || '' }),
          h('span', { class: 'badge info', text: modelLabel(preset.base_model) }),
          owned ? null : sharedBadge(preset.owner_name),
        ),
        preset.description ? h('div', { class: 'library-desc', text: preset.description }) : null,
      ),
      actions,
    );
  }

  async function showPresetEditor(preset) {
    const editing = !!preset;
    panel.replaceChildren(loadingRow());
    let models = [];
    try {
      const result = await request('/v1/models');
      models = Array.isArray(result?.data) ? result.data : [];
    } catch {
      models = [];
    }
    if (!models.length) models = FALLBACK_MODELS;
    if (preset?.base_model && !models.some((model) => model.id === preset.base_model)) {
      models = [...models, { id: preset.base_model }];
    }

    const nameInput = h('input', {
      class: 'input',
      type: 'text',
      value: preset?.name || '',
      placeholder: 'Preset name',
      required: true,
    });
    const descriptionInput = h('input', {
      class: 'input',
      type: 'text',
      value: preset?.description || '',
      placeholder: 'What is this preset for?',
    });
    const modelSelect = h('select', { class: 'input' });
    for (const model of models) {
      modelSelect.append(h('option', { value: model.id, text: modelLabel(model.id) }));
    }
    modelSelect.value = preset?.base_model || models[0]?.id || '';
    const systemInput = h('textarea', {
      class: 'input library-textarea',
      rows: '7',
      placeholder: 'System prompt for every reply',
      text: preset?.system_prompt || '',
    });
    const params = preset?.params || {};
    const temperatureInput = h('input', {
      class: 'input',
      type: 'number',
      min: '0',
      max: '2',
      step: '0.1',
      value: params.temperature ?? '',
      placeholder: 'default',
    });
    const topPInput = h('input', {
      class: 'input',
      type: 'number',
      min: '0',
      max: '1',
      step: '0.05',
      value: params.top_p ?? '',
      placeholder: 'default',
    });
    const maxTokensInput = h('input', {
      class: 'input',
      type: 'number',
      min: '1',
      step: '1',
      value: params.max_tokens ?? '',
      placeholder: 'default',
    });
    const error = h('p', { class: 'form-error' });

    const form = h('form', { class: 'library-form' },
      field('Name', nameInput),
      field('Description', descriptionInput),
      field('Base model', modelSelect),
      field('System prompt', systemInput),
      h('div', { class: 'library-params' },
        field('Temperature', temperatureInput),
        field('Top P', topPInput),
        field('Max tokens', maxTokensInput),
      ),
      h('p', { class: 'muted small', text: 'Leave a parameter empty to use the model default.' }),
      error,
      h('div', { class: 'modal-actions' },
        h('button', { class: 'btn', type: 'button', text: 'Cancel', onclick: () => showPresetList() }),
        h('button', { class: 'btn primary', type: 'submit', text: editing ? 'Save changes' : 'Create preset' }),
      ),
    );

    form.addEventListener('submit', async (event) => {
      event.preventDefault();
      const name = nameInput.value.trim();
      if (!name) {
        error.textContent = 'Enter a name.';
        return;
      }
      const baseModel = modelSelect.value;
      if (!baseModel) {
        error.textContent = 'Choose a base model.';
        return;
      }
      const nextParams = {};
      const temperature = temperatureInput.value.trim();
      if (temperature !== '') {
        const value = Number(temperature);
        if (!Number.isFinite(value) || value < 0 || value > 2) {
          error.textContent = 'Temperature must be between 0 and 2.';
          return;
        }
        nextParams.temperature = value;
      }
      const topP = topPInput.value.trim();
      if (topP !== '') {
        const value = Number(topP);
        if (!Number.isFinite(value) || value < 0 || value > 1) {
          error.textContent = 'Top P must be between 0 and 1.';
          return;
        }
        nextParams.top_p = value;
      }
      const maxTokens = maxTokensInput.value.trim();
      if (maxTokens !== '') {
        const value = Number(maxTokens);
        if (!Number.isInteger(value) || value < 1) {
          error.textContent = 'Max tokens must be a whole number of at least 1.';
          return;
        }
        nextParams.max_tokens = value;
      }
      const body = {
        name,
        description: descriptionInput.value.trim(),
        base_model: baseModel,
        system_prompt: systemInput.value,
        params: nextParams,
      };
      try {
        if (editing) await request(`/v1/presets/${preset.id}`, { method: 'PATCH', body });
        else await request('/v1/presets', { method: 'POST', body });
        changed();
        toast(editing ? 'Preset updated' : 'Preset created', 'info');
        showPresetList();
      } catch (err) {
        error.textContent = errorText(err);
      }
    });

    panel.replaceChildren(
      backButton(showPresetList),
      h('h3', { text: editing ? 'Edit preset' : 'New preset' }),
      form,
    );
  }

  async function deletePreset(preset) {
    const ok = await confirmDialog({
      title: 'Delete preset?',
      message: `“${preset.name || 'This preset'}” will be deleted for everyone it is shared with.`,
      confirmLabel: 'Delete',
    });
    if (!ok) return;
    try {
      await request(`/v1/presets/${preset.id}`, { method: 'DELETE' });
      changed();
      toast('Preset deleted', 'info');
      showPresetList();
    } catch (error) {
      toast(errorText(error));
    }
  }

  function showPresetShare(preset) {
    showShare({
      resourceType: 'preset',
      resourceId: preset.id,
      title: `Share ${preset.name || 'preset'}`,
      back: showPresetList,
    });
  }

  // ---------- sharing ----------

  async function showShare({ resourceType, resourceId, title, back }) {
    const backEl = backButton(back);
    panel.replaceChildren(backEl, h('h3', { text: title }), loadingRow());
    const [grantsResult, groupsResult] = await Promise.allSettled([
      request('/v1/grants', { query: { resource_type: resourceType, resource_id: resourceId } }),
      request('/v1/groups'),
    ]);
    const grants = grantsResult.status === 'fulfilled' && Array.isArray(grantsResult.value?.data)
      ? grantsResult.value.data
      : [];
    const groups = groupsResult.status === 'fulfilled' && Array.isArray(groupsResult.value?.data)
      ? groupsResult.value.data
      : [];

    const list = h('div', { class: 'library-list' });
    if (!grants.length) {
      list.append(h('p', { class: 'muted small', text: 'Not shared with any group yet.' }));
    }
    for (const grant of grants) {
      list.append(h('div', { class: 'library-row' },
        h('div', { class: 'library-main' },
          h('div', { class: 'library-title' },
            h('span', { class: 'library-name', text: grant.principal_name || grant.principal_type || 'Group' }),
            h('span', { class: 'badge', text: grant.permission || 'read' }),
          ),
        ),
        h('button', { class: 'btn small danger', type: 'button', text: 'Remove', onclick: () => removeGrant(grant) }),
      ));
    }

    let addRow;
    if (groups.length) {
      const groupSelect = h('select', { class: 'input' });
      for (const group of groups) groupSelect.append(h('option', { value: group.id, text: group.name }));
      addRow = h('div', { class: 'library-add' },
        groupSelect,
        h('button', { class: 'btn primary', type: 'button', text: 'Add', onclick: () => addGrant(groupSelect.value) }),
      );
    } else {
      addRow = h('p', { class: 'muted small', text: 'No groups yet. An admin creates groups in Admin → Groups.' });
    }

    panel.replaceChildren(
      backEl,
      h('h3', { text: title }),
      h('p', { class: 'muted small', text: 'Members of a group can read this and use it in their chats.' }),
      list,
      addRow,
    );

    async function addGrant(principalId) {
      if (!principalId) return;
      try {
        await request('/v1/grants', {
          method: 'POST',
          body: {
            resource_type: resourceType,
            resource_id: resourceId,
            principal_type: 'group',
            principal_id: principalId,
          },
        });
        showShare({ resourceType, resourceId, title, back });
      } catch (error) {
        toast(errorText(error));
      }
    }

    async function removeGrant(grant) {
      try {
        await request(`/v1/grants/${grant.id}`, { method: 'DELETE' });
        showShare({ resourceType, resourceId, title, back });
      } catch (error) {
        toast(errorText(error));
      }
    }
  }

  selectTab(active);
  return modal;
}
