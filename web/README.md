# Harness web UI

A small, dependency-free chat client for Harness. It is plain HTML, CSS and
ES modules, served as static files by the Harness Rust server on the same origin
as the API. There is no build step, no npm install and no CDN.

## Files

- `index.html` — page shell: sign-in card, sidebar, chat pane, composer,
  settings modal root and toast stack.
- `app.css` — all styling, including the light/dark palette from
  `prefers-color-scheme`, the responsive drawer below 800px, markdown/code
  styles, modals and toasts.
- `app.js` — entry point. Boots the session, wires sign-in/register, the
  sidebar, chat, settings, drawer and keyboard shortcuts.
- `api.js` — fetch wrapper with the `hs_` bearer token, 401 handling, JSON
  errors and an incremental SSE reader.
- `markdown.js` — safe Markdown renderer. Escapes HTML first, then supports
  paragraphs, line breaks, headings, bold, italic, inline code, fenced code
  blocks with a Copy button, lists, blockquotes, http(s) links and tables.
- `chat.js` — conversation loading, streaming events, resume, stop/retry,
  regenerate/edit, sibling switching, message actions and auto-scroll.
- `sidebar.js` — search, pagination (`next_before`), pinned ordering and the
  per-chat rename/pin/archive/delete menu.
- `settings.js` — account, devices, password change, admin invites/users,
  sign-out and account deletion.
- `meetings.js` — explicit Meet pairing/revocation, incremental captions,
  editable notes, user-triggered generation, and Markdown/text/JSON export.
- `ui.js` — DOM helpers, toasts, modal/confirm dialogs, copy, browser name.
- `icon.svg` — indigo rounded square with a white H, used as favicon and brand
  mark.
- `markdown.test.html` / `markdown.test.js` — renderer unit tests. Open the
  HTML page; it prints PASS/FAIL and a summary.
- `artifacts.js`, `whiteboard.js`, `sheet.js` / `dashboard.js` — the artifact
  library, revision-aware collaboration, and the three dependency-free editors.
- `../tests/web/artifacts.test.mjs` — Node tests for formulas, cycles, CSV,
  transforms, dashboard source refresh and literal text handling. Run
  `npm test --prefix web`; the manifest only enables ES modules and requires no
  install or build step.

## Try it locally

```sh
HARNESS_WEB_DIR=web cargo run -p harness-server
```

Then open <http://127.0.0.1:3100>.

The page expects the API on the same origin. If the server is behind Cloudflare
Access, use the browser that already carries the Access cookie.

## Markdown tests

Open <http://127.0.0.1:3100/markdown.test.html> after starting the server, or
serve the `web/` folder with any static file server. The page runs the asserts
in `markdown.test.js` and prints PASS/FAIL for each case.

## Notes

- The `hs_` token is stored in `localStorage` under `harness.token`.
- Any 401 clears it and returns to the sign-in screen.
- Model output is always rendered through `markdown.js`; titles, tool labels
  and sources are inserted with `textContent`.
- The CSP allows only same-origin scripts. There are no inline scripts or
  `onclick` attributes; all handlers use `addEventListener`.
