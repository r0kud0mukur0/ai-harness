import { h } from './ui.js';

export function scheduleValue(mode, values) {
  if (mode === 'advanced') {
    if (!['cron', 'interval', 'once', 'rrule'].includes(values.kind) || !values.expr?.trim()) throw new Error('Enter a schedule expression.');
    return { kind: values.kind, expr: values.expr.trim() };
  }
  if (mode === 'once') {
    if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}$/.test(values.once || '')) throw new Error('Choose a date and time.');
    return { kind: 'once', expr: values.once };
  }
  if (mode === 'interval') {
    const n = Number(values.amount);
    if (!Number.isSafeInteger(n) || n < 1 || !['m', 'h', 'd'].includes(values.unit)) throw new Error('Enter a whole repeat interval of at least 1.');
    return { kind: 'interval', expr: `${n}${values.unit}` };
  }
  if (!['daily', 'weekly'].includes(mode) || !/^([01]\d|2[0-3]):[0-5]\d$/.test(values.time || '')) throw new Error('Choose a time.');
  const [hour, minute] = values.time.split(':').map(Number);
  if (mode === 'weekly' && !/^[0-6]$/.test(String(values.day))) throw new Error('Choose a day of the week.');
  return { kind: 'cron', expr: `${minute} ${hour} * * ${mode === 'weekly' ? values.day : '*'}` };
}

export function scheduleFields(changed) {
  const field = (title, control) => h('label', { class: 'field' }, h('span', { text: title }), control);
  const mode = h('select', {}, ...[['daily', 'Daily'], ['weekly', 'Weekly'], ['once', 'Once'], ['interval', 'Every…'], ['advanced', 'Advanced schedule']].map(([value, text]) => h('option', { value, text })));
  const time = h('input', { type: 'time', value: '09:00', required: true });
  const day = h('select', {}, ...['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'].map((text, value) => h('option', { value, text })));
  day.value = '1';
  const once = h('input', { type: 'datetime-local', required: true });
  const amount = h('input', { type: 'number', min: 1, step: 1, value: 6, required: true });
  const unit = h('select', {}, ...[['h', 'Hours'], ['m', 'Minutes'], ['d', 'Days']].map(([value, text]) => h('option', { value, text })));
  const kind = h('select', {}, ...['cron', 'interval', 'once', 'rrule'].map(value => h('option', { value, text: { cron: 'Cron', interval: 'Interval', once: 'Date and time', rrule: 'Calendar rule (RRULE)' }[value] })));
  const expr = h('input', { type: 'text', required: true, autocomplete: 'off' });
  const groups = [
    [field('Time', time), ['daily', 'weekly']], [field('Day', day), ['weekly']],
    [field('Date and time', once), ['once']], [field('Repeat every', amount), ['interval']], [field('Unit', unit), ['interval']],
    [field('Schedule format', kind), ['advanced']], [field('Expression', expr), ['advanced']],
  ];
  const help = h('p', { class: 'muted small', text: 'Times use the time zone below. Review the next run times before saving.' });
  const element = h('div', { class: 'schedule-fields' }, field('When', mode), ...groups.map(([node]) => node), help);
  function sync() {
    for (const [node, modes] of groups) {
      node.hidden = !modes.includes(mode.value);
      for (const input of node.querySelectorAll('input, select')) input.disabled = node.hidden;
    }
    expr.placeholder = { cron: '0 9 * * *', interval: '6h', once: '2026-12-01T09:00', rrule: 'FREQ=WEEKLY;BYDAY=MO;BYHOUR=9;BYMINUTE=0' }[kind.value];
  }
  element.addEventListener('input', () => { sync(); changed(); });
  element.addEventListener('change', () => { sync(); changed(); });
  const get = () => scheduleValue(mode.value, { time: time.value, day: day.value, once: once.value, amount: amount.value, unit: unit.value, kind: kind.value, expr: expr.value });
  const reset = () => { mode.value = 'daily'; time.value = '09:00'; day.value = '1'; amount.value = '6'; unit.value = 'h'; once.value = ''; kind.value = 'cron'; expr.value = ''; sync(); };
  // Existing expressions are preserved exactly, including schedules the simple controls cannot express.
  const set = job => { mode.value = 'advanced'; kind.value = job.kind; expr.value = job.expr; sync(); };
  sync();
  return { element, get, set, reset };
}
