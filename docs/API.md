# Harness HTTP API (v1)

Same origin for the web UI and the iPhone app. JSON in and out. Errors are `{"error": {"code", "message"}}` with a 4xx/5xx status. In production every request also passes Cloudflare Access (a browser already has the Access cookie; the app sends `CF-Access-Client-Id` / `CF-Access-Client-Secret`).

**Auth**: `Authorization: Bearer hs_…` (device token from login/register). 401 = token gone, so sign out locally.

## Accounts

| Method | Path | Body | Returns |
|---|---|---|---|
| POST | `/v1/auth/login` | `{email, password, device_name?}` | `{token, session_id, user}`; 401 bad login, 403 pending approval, 429 throttled |
| POST | `/v1/auth/register` | `{invite, email, name, password, device_name?}` | 201 `{token, session_id, user}` |
| POST | `/v1/auth/logout` | | 204 |
| GET | `/v1/me` | | `{user, session_id}` |
| DELETE | `/v1/me` | `{password}` | 204; deletes the account and everything it owns |
| POST | `/v1/me/password` | `{current, new}` | 204; signs out other devices |
| GET | `/v1/auth/sessions` | | `{data: [{id,label,created_at,last_seen_at,expires_at}], current}` |
| DELETE | `/v1/auth/sessions/{id}` | | 204 |
| GET | `/v1/admin/users` | | `{data: [user]}` (admin) |
| PATCH | `/v1/admin/users/{id}` | `{role?, disabled?, name?}` | user (admin) |
| GET/POST | `/v1/admin/invites` | POST `{role?: "user"\|"admin", email?, days?}` | POST 201 `{code, invite}` (admin) |

`user` = `{id, email, name, role: "admin"|"user"|"pending", disabled, created_at, last_login_at}`. Passwords: at least 10 characters.

## Chat

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/models` | | OpenAI-style `{data: [{id}]}`: `deepseek-instant`, `deepseek-low` (default), `deepseek-deep`, `deepseek-max` |
| GET | `/v1/conversations` | `?q=&limit=&before=&archived=` | `{data: [conversation], next_before}`, newest first |
| POST | `/v1/conversations` | `{title?, model?, system_prompt?}` | 201 conversation |
| GET | `/v1/conversations/{id}` | | `{conversation, messages, active_run_id}`; `messages` is the active branch, root first |
| PATCH | `/v1/conversations/{id}` | `{title?, pinned?, archived?, model?, system_prompt?, select_message?}` | conversation (with `select_message`, the branch through that message becomes active) |
| DELETE | `/v1/conversations/{id}` | | 204 |
| POST | `/v1/conversations/{id}/messages` | `{content, parent_id?, model?, stream?: true}` | SSE stream of the reply (or 202 `{run_id,…}` with `stream:false`) |
| POST | `/v1/messages/{id}/regenerate` | `{model?}` (id = the assistant message) | SSE, a new sibling reply |
| POST | `/v1/messages/{id}/edit` | `{content, model?}` (id = a user message) | SSE, a new sibling user message + reply |
| GET | `/v1/runs/{id}/events` | `Last-Event-ID` header or `?after=N` | SSE: replays from that event, then live |
| POST | `/v1/runs/{id}/cancel` | | 204 |

Send an `Idempotency-Key: <uuid>` header on messages/regenerate/edit; a retry with the same key returns the same run.

`conversation` = `{id, title|null, model, system_prompt|null, pinned, archived, active_leaf, created_at, updated_at}`.
`message` = `{id, conversation_id, parent_id, role: "user"|"assistant", content, thinking|null, model, tool_calls|null, sources|null, usage|null, status: "streaming"|"done"|"failed"|"cancelled", created_at, sibling_ids: [id]}`. Branch switcher: `sibling_ids` (oldest first) and PATCH `select_message`.

## Stream events (SSE)

Each event has `id:` (sequence number, use it to resume), `event:` and JSON `data:`. A fetch-based reader is needed (POST + Bearer header), not `EventSource`.

| event | data |
|---|---|
| `message.created` | `{run_id, conversation_id, assistant_message_id, model, user_message?, regenerated_from?, edited_from?}` — first event |
| `run.queued` | `{}` (waiting for a free engine slot) |
| `run.started` | `{run_id, conversation_id, assistant_message_id, model}` |
| `thinking.delta` | `{text}` — reasoning, show collapsed |
| `message.delta` | `{text}` — append to the answer |
| `tool.started` | `{id, name, arguments}` (`web_search`, `fetch_url`, `run_shell`, `read_file`, `write_file`, `list_files`) |
| `tool.completed` | `{id, name, ok, preview}` |
| `usage` | token counts |
| `message.completed` | `{assistant_message_id, finish_reason, thinking_seconds, sources: [{title,url}]}` |
| `title.updated` | `{conversation_id, title}` — may come after completed |
| `run.failed` | `{code, message}` |
| `run.cancelled` | `{}` |
| `message.snapshot` | `{message, error}` — when resuming a run that is no longer in memory |
| `run.ended` | `{status}` — always last |

Comment lines (`: keep-alive`) arrive every few seconds; ignore them.
