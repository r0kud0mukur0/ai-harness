(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  if (root) root.HarnessMeetCaptions = api;
}(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';

  const MAX_BLOCKS = 100;
  const MAX_TEXT_BYTES = 8000;

  function bytes(text) {
    if (typeof TextEncoder !== 'undefined') return new TextEncoder().encode(text).length;
    return unescape(encodeURIComponent(text)).length;
  }

  function clean(text) {
    return String(text || '').replace(/\s+/g, ' ').trim();
  }

  class CaptionReducer {
    constructor(sessionId) {
      this.sessionId = sessionId;
      this.sequence = 0;
      this.active = [];
    }

    update(blocks) {
      const inputs = [];
      let dropped = 0;
      for (const block of Array.isArray(blocks) ? blocks : []) {
        const text = clean(block && block.text);
        if (!text) continue;
        if (inputs.length >= MAX_BLOCKS || bytes(text) > MAX_TEXT_BYTES) {
          dropped++;
          continue;
        }
        const speaker = block && block.speaker != null && clean(block.speaker) ? clean(block.speaker) : null;
        inputs.push({ key: block && block.key != null ? String(block.key) : null, text, speaker });
      }

      const previous = this.active;
      const used = new Set();
      const next = new Array(inputs.length);
      const changed = [];
      const take = (index, record) => {
        used.add(index);
        next[inputs.indexOf(record.input)] = record;
      };

      for (let i = 0; i < inputs.length; i++) {
        const input = inputs[i];
        if (!input.key) continue;
        const index = previous.findIndex((record, p) => !used.has(p) && record.key === input.key
          && record.speaker === input.speaker
          && (record.text.startsWith(input.text) || input.text.startsWith(record.text)));
        if (index >= 0) take(index, { ...previous[index], input });
      }
      const match = (predicate) => {
        for (let i = 0; i < inputs.length; i++) {
          if (next[i]) continue;
          const input = inputs[i];
          let best = -1;
          let distance = Infinity;
          for (let p = 0; p < previous.length; p++) {
            if (used.has(p) || !predicate(previous[p], input)) continue;
            const d = Math.abs(p - i);
            if (d < distance) { best = p; distance = d; }
          }
          if (best >= 0) take(best, { ...previous[best], input });
        }
      };
      match((record, input) => record.text === input.text && record.speaker === input.speaker);
      match((record, input) => record.speaker === input.speaker
        && (record.text.startsWith(input.text) || input.text.startsWith(record.text)));

      for (let i = 0; i < inputs.length; i++) {
        const input = inputs[i];
        let record = next[i];
        let created = false;
        if (!record) {
          this.sequence++;
          record = { ...input, id: `${this.sessionId}:${this.sequence}`, revision: 0 };
          created = true;
        }
        record.key = input.key;
        const edited = record.text !== input.text || record.speaker !== input.speaker;
        if (created || edited) {
          record.text = input.text;
          record.speaker = input.speaker;
          record.revision++;
          changed.push({ client_id: record.id, revision: record.revision, text: record.text, speaker: record.speaker });
        }
        next[i] = record;
      }
      this.active = next;
      return { changed, dropped };
    }
  }

  return { CaptionReducer, clean, bytes, MAX_BLOCKS, MAX_TEXT_BYTES };
}));
