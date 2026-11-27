// Small, safe Markdown renderer. Escape HTML first, then add the small subset
// of Markdown the chat needs. Model output is untrusted; never trust a URL.

const ESC = { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' };

export function escapeHtml(value) {
  return String(value ?? '').replace(/[&<>"']/g, (c) => ESC[c]);
}

function inlineEscaped(text) {
  const slots = [];
  const stash = (html) => {
    const key = `\u0000${slots.length}\u0000`;
    slots.push(html);
    return key;
  };

  // Code spans first, so Markdown inside them is left alone.
  text = text.replace(/`([^`\n]+)`/g, (_, code) => stash(`<code>${code}</code>`));

  // Links: only http(s). The label is already escaped.
  text = text.replace(/\[([^\]\n]+)\]\(([^)\s]+)\)/g, (match, label, url) => {
    if (!/^https?:\/\//i.test(url)) return match;
    return stash(`<a href="${url}" rel="noopener noreferrer" target="_blank">${inlineEscaped(label)}</a>`);
  });

  text = text.replace(/\*\*([^*\n]+)\*\*/g, '<strong>$1</strong>');
  text = text.replace(/__([^_\n]+)__/g, '<strong>$1</strong>');
  text = text.replace(/(^|[^*])\*([^*\n]+)\*/g, '$1<em>$2</em>');
  text = text.replace(/(^|[^_])_([^_\n]+)_/g, '$1<em>$2</em>');
  text = text.replace(/~~([^~\n]+)~~/g, '<del>$1</del>');

  return text.replace(/\u0000(\d+)\u0000/g, (_, index) => slots[Number(index)]);
}

export function inline(raw) {
  return inlineEscaped(escapeHtml(raw));
}

function codeBlock(code, lang) {
  const label = escapeHtml(lang || 'text');
  return `<div class="code-block"><div class="code-head"><span class="code-lang">${label}</span>` +
    `<button class="code-copy" type="button" data-action="copy-code">Copy</button></div>` +
    `<pre><code>${escapeHtml(code)}</code></pre></div>`;
}

function splitRow(line) {
  let s = line.trim();
  if (s.startsWith('|')) s = s.slice(1);
  if (s.endsWith('|')) s = s.slice(0, -1);
  return s.split('|').map((cell) => cell.trim());
}

function isTableSep(line) {
  if (!line.includes('|')) return false;
  const cells = splitRow(line);
  return cells.length > 0 && cells.every((cell) => /^:?-{3,}:?$/.test(cell.trim()));
}

function parseTable(lines, start) {
  const header = splitRow(lines[start]);
  const align = splitRow(lines[start + 1]).map((cell) => {
    const t = cell.trim();
    const left = t.startsWith(':');
    const right = t.endsWith(':');
    return left && right ? 'center' : right ? 'right' : left ? 'left' : '';
  });
  const rows = [];
  let j = start + 2;
  while (j < lines.length && lines[j].includes('|') && !/^\s*$/.test(lines[j])) {
    rows.push(splitRow(lines[j]));
    j++;
  }
  if (header.length === 0) return null;
  const attr = (k) => (align[k] ? ` style="text-align:${align[k]}"` : '');
  const head = header.map((cell, k) => `<th${attr(k)}>${inline(cell)}</th>`).join('');
  const body = rows.map((row) => {
    const cells = [];
    for (let k = 0; k < header.length; k++) {
      cells.push(`<td${attr(k)}>${inline(row[k] ?? '')}</td>`);
    }
    return `<tr>${cells.join('')}</tr>`;
  }).join('');
  return {
    html: `<div class="table-wrap"><table><thead><tr>${head}</tr></thead><tbody>${body}</tbody></table></div>`,
    next: j,
  };
}

function parseList(lines, start) {
  const items = [];
  let j = start;
  while (j < lines.length) {
    const m = lines[j].match(/^(\s*)([-*+]|\d+[.)])\s+(.*)$/);
    if (!m) break;
    items.push({
      indent: m[1].replace(/\t/g, '    ').length,
      ordered: /^\d/.test(m[2]),
      text: m[3],
    });
    j++;
  }

  let html = '';
  const stack = [];
  const closeTop = () => {
    const top = stack.pop();
    html += `</li></${top.tag}>`;
  };

  for (const item of items) {
    const tag = item.ordered ? 'ol' : 'ul';
    while (stack.length && stack[stack.length - 1].indent > item.indent) closeTop();
    if (!stack.length) {
      html += `<${tag}>`;
      stack.push({ indent: item.indent, tag });
      html += `<li>${inline(item.text)}`;
    } else if (stack[stack.length - 1].indent === item.indent) {
      if (stack[stack.length - 1].tag === tag) {
        html += `</li><li>${inline(item.text)}`;
      } else {
        closeTop();
        html += `<${tag}>`;
        stack.push({ indent: item.indent, tag });
        html += `<li>${inline(item.text)}`;
      }
    } else {
      html += `<${tag}>`;
      stack.push({ indent: item.indent, tag });
      html += `<li>${inline(item.text)}`;
    }
  }
  while (stack.length) closeTop();
  return { html, next: j };
}

function startsBlock(lines, i) {
  const line = lines[i];
  if (/^\s*$/.test(line)) return true;
  if (/^\s*(```+|~~~+)/.test(line)) return true;
  if (/^#{1,6}\s+/.test(line)) return true;
  if (/^\s*>/.test(line)) return true;
  if (/^\s*(?:[-*+]|\d+[.)])\s+/.test(line)) return true;
  if (/^\s*(?:---+|\*\*\*+|___+)\s*$/.test(line)) return true;
  if (line.includes('|') && i + 1 < lines.length && isTableSep(lines[i + 1])) return true;
  return false;
}

export function renderMarkdown(source) {
  const lines = String(source ?? '').replace(/\r\n?/g, '\n').split('\n');
  const out = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    if (/^\s*$/.test(line)) { i++; continue; }

    const fence = line.match(/^\s*(```+|~~~+)\s*([^`\s]*)\s*$/);
    if (fence) {
      const marker = fence[1][0];
      const length = fence[1].length;
      const lang = fence[2] || '';
      const code = [];
      i++;
      while (i < lines.length) {
        const close = lines[i].match(/^\s*(`{3,}|~{3,})\s*$/);
        if (close && close[1][0] === marker && close[1].length >= length) { i++; break; }
        code.push(lines[i]);
        i++;
      }
      out.push(codeBlock(code.join('\n'), lang));
      continue;
    }

    const heading = line.match(/^(#{1,6})\s+(.*?)\s*#*\s*$/);
    if (heading) {
      const level = heading[1].length;
      out.push(`<h${level}>${inline(heading[2])}</h${level}>`);
      i++;
      continue;
    }

    if (/^\s*(?:---+|\*\*\*+|___+)\s*$/.test(line)) {
      out.push('<hr>');
      i++;
      continue;
    }

    if (/^\s*>/.test(line)) {
      const quote = [];
      while (i < lines.length && /^\s*>/.test(lines[i])) {
        quote.push(lines[i].replace(/^\s*>\s?/, ''));
        i++;
      }
      out.push(`<blockquote>${renderMarkdown(quote.join('\n'))}</blockquote>`);
      continue;
    }

    if (line.includes('|') && i + 1 < lines.length && isTableSep(lines[i + 1])) {
      const table = parseTable(lines, i);
      if (table) {
        out.push(table.html);
        i = table.next;
        continue;
      }
    }

    if (/^\s*(?:[-*+]|\d+[.)])\s+/.test(line)) {
      const list = parseList(lines, i);
      out.push(list.html);
      i = list.next;
      continue;
    }

    const paragraph = [];
    while (i < lines.length && !startsBlock(lines, i)) {
      paragraph.push(lines[i]);
      i++;
    }
    if (paragraph.length) {
      out.push(`<p>${paragraph.map((l) => inline(l)).join('<br>')}</p>`);
    }
  }

  return out.join('\n');
}
