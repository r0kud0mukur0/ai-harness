// Elicitation values are user input, never instructions to execute.
export function choices(field) {
  if (field.enum) return field.enum.map((value, i) => ({ value, label: field.enumNames?.[i] ?? value }));
  return (field.oneOf || field.anyOf || []).map(v => ({ value: v.const, label: v.title ?? v.const }));
}

export function fields(schema) {
  const allowed = new Set(['type', 'title', 'description', 'default', 'format', 'minLength', 'maxLength', 'minimum', 'maximum', 'enum', 'enumNames', 'oneOf', 'items', 'minItems', 'maxItems']);
  if (schema?.type !== 'object' || !schema.properties || Array.isArray(schema.properties)
      || Object.keys(schema).some(k => !['$schema', 'type', 'properties', 'required'].includes(k))) throw new Error('This form uses an unsupported schema. You can decline or cancel it.');
  return Object.entries(schema.properties).map(([name, field]) => {
    if (!field || Object.keys(field).some(k => !allowed.has(k)) || !['string', 'boolean', 'integer', 'number', 'array'].includes(field.type)
        || (field.type === 'array' && (field.items?.type !== 'string' || !choices(field.items).length))) throw new Error(`Unsupported field: ${name}. You can decline or cancel this request.`);
    return { ...field, name, required: schema.required?.includes(name) ?? false };
  });
}

export function initialDraft(schema) {
  return Object.fromEntries(fields(schema).map(f => [f.name, {
    included: f.required || Object.hasOwn(f, 'default'),
    value: f.default ?? (f.type === 'boolean' ? false : f.type === 'array' ? [] : ''),
  }]));
}

export function answerContent(schema, draft) {
  const content = Object.create(null), errors = Object.create(null);
  for (const f of fields(schema)) {
    const d = draft[f.name];
    if (!f.required && !d?.included) continue;
    let v = d?.value;
    let error = '';
    if (f.type === 'number' || f.type === 'integer') {
      if (typeof v === 'boolean' || v === null || v === undefined || String(v).trim() === '') error = 'Enter a number.';
      else {
        v = Number(v);
        if (!Number.isFinite(v) || (f.type === 'integer' && !Number.isSafeInteger(v))) error = f.type === 'integer' ? 'Enter an integer in the safe numeric range.' : 'Enter a finite number.';
        else if ((f.minimum !== undefined && v < f.minimum) || (f.maximum !== undefined && v > f.maximum)) error = 'Value is outside the allowed range.';
      }
    } else if (f.type === 'boolean') {
      if (typeof v !== 'boolean') error = 'Choose true or false.';
    } else if (f.type === 'array') {
      const options = choices(f.items).map(o => o.value);
      if (!Array.isArray(v) || v.some(x => !options.includes(x)) || new Set(v).size !== v.length) error = 'Select valid, unique choices.';
      else if (v.length < (f.minItems ?? 0) || v.length > (f.maxItems ?? 100)) error = `Select ${f.minItems ?? 0} to ${f.maxItems ?? 100} choices.`;
    } else {
      if (typeof v !== 'string') error = 'Enter text.';
      else if ([...v].length < (f.minLength ?? 0) || [...v].length > Math.min(f.maxLength ?? 4000, 4000)) error = `Use ${f.minLength ?? 0} to ${Math.min(f.maxLength ?? 4000, 4000)} characters.`;
      else if (choices(f).length && !choices(f).some(o => o.value === v)) error = 'Choose an allowed value.';
      else if (f.format === 'email' && (!v.includes('@') || /\s/.test(v))) error = 'Enter an email address.';
      else if (f.format === 'uri') { try { new URL(v); } catch { error = 'Enter an absolute URI.'; } }
      else if (f.format === 'date' && (!/^\d{4}-\d{2}-\d{2}$/.test(v) || !Number.isFinite(Date.parse(v)) || new Date(v).toISOString().slice(0, 10) !== v)) error = 'Enter a valid YYYY-MM-DD date.';
      else if (f.format === 'date-time' && (!/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)$/i.test(v) || !Number.isFinite(Date.parse(v)))) error = 'Enter an RFC 3339 date-time with time zone.';
    }
    if (error) errors[f.name] = error;
    else content[f.name] = v;
  }
  return { content, errors };
}

export function safeRequestURL(value) {
  try { const u = new URL(value); return ['http:', 'https:'].includes(u.protocol) && !u.username && !u.password ? u.href : null; }
  catch { return null; }
}

export function isPending(row, now = Date.now()) {
  return row.status === 'pending' && Number.isFinite(Date.parse(row.expires_at)) && Date.parse(row.expires_at) > now;
}
