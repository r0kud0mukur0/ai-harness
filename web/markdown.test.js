import { renderMarkdown, escapeHtml, inline } from './markdown.js';

const results = [];
let failures = 0;

function test(name, fn) {
  try {
    fn();
    results.push({ name, ok: true });
  } catch (error) {
    failures++;
    results.push({ name, ok: false, error });
  }
}

function assert(condition, message) {
  if (!condition) throw new Error(message || 'assertion failed');
}

function contains(haystack, needle, message) {
  assert(haystack.includes(needle), message || `expected ${JSON.stringify(needle)} in ${JSON.stringify(haystack)}`);
}

function notContains(haystack, needle, message) {
  assert(!haystack.includes(needle), message || `did not expect ${JSON.stringify(needle)} in ${JSON.stringify(haystack)}`);
}

test('escapes HTML before formatting', () => {
  const html = renderMarkdown('<script>alert(1)</script>');
  contains(html, '&lt;script&gt;alert(1)&lt;/script&gt;');
  notContains(html, '<script>');
});

test('escapes quotes and ampersands', () => {
  assert(escapeHtml('a & b "c" \'d\'') === 'a &amp; b &quot;c&quot; &#39;d&#39;');
});

test('renders headings', () => {
  contains(renderMarkdown('# Hello'), '<h1>Hello</h1>');
  contains(renderMarkdown('### Small'), '<h3>Small</h3>');
});

test('renders bold, italic and inline code', () => {
  const html = renderMarkdown('**bold** *it* `x<y`');
  contains(html, '<strong>bold</strong>');
  contains(html, '<em>it</em>');
  contains(html, '<code>x&lt;y</code>');
});

test('renders fenced code with language and copy button', () => {
  const html = renderMarkdown('```js\nconst x = 1 < 2;\n```');
  contains(html, 'class="code-lang">js</span>');
  contains(html, 'data-action="copy-code"');
  contains(html, 'const x = 1 &lt; 2;');
  notContains(html, 'onclick=');
});

test('renders unclosed fenced code to the end', () => {
  const html = renderMarkdown('```sh\necho hi');
  contains(html, 'code-lang">sh');
  contains(html, 'echo hi');
});

test('renders bullet lists', () => {
  const html = renderMarkdown('- a\n- b');
  contains(html, '<ul><li>a</li><li>b</li></ul>');
});

test('renders numbered lists', () => {
  const html = renderMarkdown('1. a\n2. b');
  contains(html, '<ol><li>a</li><li>b</li></ol>');
});

test('renders nested lists', () => {
  const html = renderMarkdown('- a\n  - b\n- c');
  contains(html, '<ul><li>a<ul><li>b</li></ul></li><li>c</li></ul>');
});

test('renders blockquotes', () => {
  contains(renderMarkdown('> hi'), '<blockquote><p>hi</p></blockquote>');
});

test('renders http links with safe rel/target', () => {
  const html = renderMarkdown('[Harness](https://example.com/a?b=1)');
  contains(html, '<a href="https://example.com/a?b=1" rel="noopener noreferrer" target="_blank">Harness</a>');
});

test('rejects javascript links', () => {
  const html = renderMarkdown('[x](javascript:alert(1))');
  notContains(html, '<a ');
  contains(html, '[x](javascript:alert(1))');
});

test('escapes link labels', () => {
  const html = renderMarkdown('[<b>](https://example.com)');
  contains(html, '&lt;b&gt;</a>');
  notContains(html, '<b>');
});

test('renders simple tables', () => {
  const html = renderMarkdown('| A | B |\n| --- | --- |\n| 1 | 2 |');
  contains(html, '<table>');
  contains(html, '<th>A</th>');
  contains(html, '<td>1</td>');
});

test('renders line breaks inside paragraphs', () => {
  contains(renderMarkdown('a\nb'), '<p>a<br>b</p>');
});

test('separates paragraphs on blank lines', () => {
  const html = renderMarkdown('a\n\nb');
  contains(html, '<p>a</p>');
  contains(html, '<p>b</p>');
});

test('renders horizontal rules', () => {
  contains(renderMarkdown('---'), '<hr>');
});

test('inline escapes raw HTML', () => {
  const html = inline('<img src=x onerror=alert(1)>');
  notContains(html, '<img');
  contains(html, '&lt;img');
});

test('does not execute raw HTML in a table cell', () => {
  const html = renderMarkdown('| <script> |\n| --- |\n| x |');
  notContains(html, '<script>');
  contains(html, '&lt;script&gt;');
});

const summary = document.getElementById('summary');
const list = document.getElementById('results');
for (const result of results) {
  const li = document.createElement('li');
  li.className = result.ok ? 'pass' : 'fail';
  li.textContent = `${result.ok ? 'PASS' : 'FAIL'} — ${result.name}`;
  if (!result.ok) {
    const pre = document.createElement('pre');
    pre.textContent = String(result.error && result.error.stack || result.error);
    li.append(pre);
  }
  list.append(li);
}
summary.textContent = `${results.length - failures} passed, ${failures} failed`;
summary.className = failures ? 'fail' : 'pass';
document.title = `${failures ? 'FAIL' : 'PASS'} · Markdown tests`;
