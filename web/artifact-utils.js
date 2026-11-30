export function clone(value) {
  return JSON.parse(JSON.stringify(value));
}

export function makeId(prefix = 'item') {
  return `${prefix}-${crypto.randomUUID()}`;
}

export function escapeXML(value) {
  return String(value ?? '').replace(/[&<>"']/g, (character) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&apos;',
  })[character]);
}

export function downloadText(filename, text, type = 'application/json') {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const link = document.createElement('a');
  link.href = url;
  link.download = filename;
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export function safeFilename(title) {
  return String(title || 'artifact').replace(/[^a-z0-9._-]+/gi, '-').replace(/^-+|-+$/g, '').slice(0, 80) || 'artifact';
}

export function importText(accept) {
  return new Promise((resolve, reject) => {
    const input = document.createElement('input');
    input.type = 'file';
    input.accept = accept;
    input.addEventListener('change', async () => {
      try {
        const file = input.files?.[0];
        if (!file) return resolve(null);
        if (file.size > 512 * 1024) throw new Error('Files are limited to 512 KiB.');
        resolve(await file.text());
      } catch (error) {
        reject(error);
      }
    }, { once: true });
    input.click();
  });
}
