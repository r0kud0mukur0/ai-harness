# Burrow HTTP API (v1)

Same origin for the web UI and the iPhone app. JSON in and out. Errors are `{"error": {"code", "message"}}` with a 4xx/5xx status. Requests pass the network gate configured for their listener: Cloudflare Access, Tailscale, or an explicitly configured direct listener. Browsers use their Access cookie; native clients can send `CF-Access-Client-Id` / `CF-Access-Client-Secret` when required.

**Auth**: `Authorization: Bearer hs_…` (device token from login/register). A Burrow account 401 means the session expired. A network gate can also return 401: clients must distinguish a changed route before clearing their Burrow session.

## Server

| Method | Path | Body | Returns |
|---|---|---|---|
| GET | `/v1/info` | | `{name: "Burrow", version, access, tailscale}`; no Burrow login required |
| GET | `/v1/connection` | | Same fields plus `connection_probe: 1`; requires the configured network gate, but no Burrow account token |

`access` is true only when the request carries a verified Cloudflare Access JWT. `tailscale` is true only when the request passed the Tailscale gate. Like `/healthz`, this route is exempt from the server's origin Access check; Cloudflare may still require service-token headers before the request reaches it.

`/v1/connection` is deliberately **not** exempt from that gate. Native clients can probe the configured hostname without account credentials, service-token headers or cookies. A valid 200 marker proves that this route does not need their Cloudflare service token; it does not bypass Burrow sign-in. A Tailscale-marked response uses the operating system's Tailscale route. Denied, redirected, malformed or unavailable probes (including older servers returning 404) retain the configured connection. Clients never forward credentials across redirects or automatically replay a mutation after switching routes.

When `HARNESS_TAILSCALE=1`, other routes must arrive through `tailscale serve`: the peer must be loopback and the request must carry `Tailscale-User-Login` (matching `HARNESS_TAILSCALE_USERS` when set). Otherwise the server returns 403 `{"error":{"code":"tailscale_required","message":...}}`. If Cloudflare Access is also configured, a request that passes either gate is accepted.

## Accounts

| Method | Path | Body | Returns |
|---|---|---|---|
| POST | `/v1/auth/login` | `{email, password, device_name?}` | `{token, session_id, user}`; 401 bad login, 403 pending approval, 429 throttled |
| POST | `/v1/auth/register` | `{invite, email, name, password, device_name?}` | 201 `{token, session_id, user}` |
| POST | `/v1/auth/logout` | | 204 |
| GET | `/v1/me` | | `{user, session_id, has_password}`; `has_password` is false for Google-only accounts |
| DELETE | `/v1/me` | `{password}` or, without a password, `{confirm_email}` | 204; deletes the account and everything it owns |
| POST | `/v1/me/password` | `{current, new}` | 204; signs out other devices |
| GET | `/v1/auth/sessions` | | `{data: [{id,label,created_at,last_seen_at,expires_at}], current}` |
| DELETE | `/v1/auth/sessions/{id}` | | 204 |
| (admin) | `/v1/admin/users…` | | see "Admin: users and audit" below |
| GET/POST | `/v1/admin/invites` | POST `{role?: "user"\|"admin", email?, days?}` | POST 201 `{code, invite}` (admin) |

`user` = `{id, email, name, role: "admin"|"user"|"pending", disabled, must_change_password, created_at, last_login_at, placeholder, google_linked, avatar_url}`. Passwords: at least 10 characters.

**Temporary passwords.** When `user.must_change_password` is true (an admin created the account or reset its password), login succeeds but every endpoint except `GET /v1/me`, `POST /v1/me/password`, `POST /v1/auth/logout` and `GET /v1/auth/sessions` answers **403** `{"error": {"code": "password_change_required", ...}}`. `POST /v1/me/password` clears the flag. Clients show a "set a new password" screen right after sign-in.

## Chat

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/models` | | OpenAI-style `{data: [{id}]}`: the model IDs reported by the configured engine (for example `llama3.1:8b`, `qwen2.5:32b`); the first is the default unless `HARNESS_DEFAULT_MODEL` is set |
| GET | `/v1/conversations` | `?q=&limit=&before=&archived=&project_id=` | `{data: [conversation], next_before}`, newest first; project UUID filters one project, `none` selects unassigned chats |
| POST | `/v1/conversations` | `{title?, model?, system_prompt?, project_id?}` | 201 conversation; optional project binding is immutable |
| GET | `/v1/conversations/{id}` | | `{conversation, messages, active_run_id}`; `messages` is the active branch, root first |
| PATCH | `/v1/conversations/{id}` | `{title?, pinned?, archived?, model?, system_prompt?, select_message?}` | conversation (with `select_message`, the branch through that message becomes active) |
| DELETE | `/v1/conversations/{id}` | | 204 |
| POST | `/v1/conversations/{id}/messages` | `{content, parent_id?, model?, stream?: true}` | SSE stream of the reply (or 202 `{run_id,…}` with `stream:false`) |
| POST | `/v1/messages/{id}/regenerate` | `{model?}` (id = the assistant message) | SSE, a new sibling reply |
| POST | `/v1/messages/{id}/edit` | `{content, model?}` (id = a user message) | SSE, a new sibling user message + reply |
| GET | `/v1/runs` | | `{data: [{run_id, conversation_id, title}]}`: active runs for this account, newest first |
| GET | `/v1/runs/{id}/events` | `Last-Event-ID` header or `?after=N` | SSE: replays from that event, then live |
| POST | `/v1/runs/{id}/cancel` | | 204 |

Send an `Idempotency-Key: <uuid>` header on messages/regenerate/edit; a retry with the same key returns the same run.

`conversation` = `{id, title|null, model, system_prompt|null, pinned, archived, active_leaf, project_id|null, created_at, updated_at}`.

Concurrent sends, edits and regenerations serialize admission per conversation in PostgreSQL. An existing idempotency key replays its original run before the busy check; another request receives a conflict while a queued or running run exists. This also covers multiple server processes and the interval before an in-memory task starts.

## Coding projects

All project routes require a Burrow account and enforce owner isolation. Creating a project records its workspace binding; it does not clone a repository, provision a VM immediately, install dependencies or publish anything.

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/projects` | `?before=<UUID>&limit=50&archived=false` | `{data, next_before, capabilities:{sandbox:{available,reason},agent:{available:true}}}`; maximum page size 200 |
| POST | `/v1/projects` | `{name,kind:"sandbox"|"agent",agent_session_id?}` | 201 project; agent requires an owned session, sandbox forbids a session |
| GET | `/v1/projects/{id}` | | Project |
| PATCH | `/v1/projects/{id}` | `{expected_revision,name?,archived?}` | Updated project; does not delete files or rebind its source |
| GET | `/v1/projects/{id}/conversations` | `?before=<timestamp>&limit=50&archived=false` | `{data,next_before}` |
| GET | `/v1/projects/{id}/map` | | `{project,nodes,edges,complete:false}` |
| PATCH | `/v1/projects/{id}/map` | `{expected_revision,upsert_nodes?,delete_node_ids?,upsert_edges?,delete_edge_ids?}` | Updated map; one atomic revision change |
| GET | `/v1/projects/{id}/impact` | `?node_id=<UUID>&limit=100` | `{project_id,revision,node_ids,edges,truncated,incomplete:true,freshness}`; limit 1–200 |

Project fields: `id`, `name`, `kind`, `workspace_root`, `agent_session_id`, `archived`, `revision`, `map_freshness`, `created_at`, `updated_at`, and derived `execution:{state,reason}`. Execution states are `ready`, `unavailable`, `offline`, or `archived`; readiness is a configuration/connection check, not proof that a future command succeeds. Each account may have 200 projects including archived ones. A sandbox project receives `/workspace/projects/<UUID>` inside the account's existing sandbox. An agent project captures the selected session's host and working directory. A changed or deleted source becomes unavailable rather than silently rebinding. Many conversations can share this project and executor while retaining their own approval and run identities.

Projects organize files inside an existing account execution boundary. Shell access is not a new per-project security boundary. Scoped sandbox file operations require the daemon's `files_scoped_v1` capability and fail closed on older daemons. Archiving waits for admitted tool calls and prevents new project work; restoring retains the same files and map.

Maps always contain one Core node. Nodes have `id`, `kind` (`core`, `feature`, `file`), `label`, `description`, `path` (files only), `basis`, `evidence`, `freshness`, and `updated_at`. Edges have `id`, `from_id`, `to_id`, `kind`, `basis`, `note`, `evidence`, `freshness`, and `updated_at`. Supported connections are `contains` (Core to feature), `implements` (file to feature/Core), `depends_on` (feature/file to feature/file/Core), and `tests` (file to another node). Endpoints must be distinct and in the same project. Deleting a node also removes its connections; Core cannot be deleted.

Editors supply UUIDs and `basis:"declared"|"inferred"`. Only executed tools can record `observed` evidence. Evidence identifies its human/model/tool source and, when relevant, the originating message/run, tool and observation time. File tool output hashes identify that returned output, not necessarily the entire file. Relative file paths reject absolute paths, `.`/`..`, empty components and excessive length. Limits: 100 operations per edit, 500 nodes, 2,000 edges, labels 120 characters, descriptions/notes 5,000 characters, paths 512 characters and 32 components.

Project metadata, manual map edits and tool observations share one revision. A stale `expected_revision` returns 409; clients retain the draft and require review before applying it to a refreshed revision. Invalid edits roll back the whole batch. Map freshness is `unobserved`, `partial`, `stale`, or `unknown`; file writes invalidate known connections, and arbitrary shell work makes freshness unknown. Impact traverses only recorded relationships and may be truncated. Neither the map nor its impact response claims a complete static dependency analysis.
`message` = `{id, conversation_id, parent_id, role: "user"|"assistant", content, thinking|null, model, tool_calls|null (`[{id, name, arguments, ok, result_chars}]`), sources|null, usage|null, status: "streaming"|"done"|"failed"|"cancelled", created_at, sibling_ids: [id]}`. Branch switcher: `sibling_ids` (oldest first) and PATCH `select_message`.

## Stream events (SSE)

Each event has `id:` (sequence number, use it to resume), `event:` and JSON `data:`. A fetch-based reader is needed (POST + Bearer header), not `EventSource`.

| event | data |
|---|---|
| `message.created` | `{run_id, conversation_id, assistant_message_id, model, user_message?, regenerated_from?, edited_from?}` — first event |
| `run.queued` | `{}` (waiting for a free engine slot) |
| `run.started` | `{run_id, conversation_id, assistant_message_id, model}` |
| `thinking.delta` | `{text}` — reasoning, show collapsed |
| `message.delta` | `{text}` — append to the answer |
| `tool.started` | `{id, name, arguments, parent_call_id?}` (`web_search`, `fetch_url`, `run_shell`, `read_file`, `write_file`, `list_files`, `schedule`, `delegate_task`, `code_mode`; learning: `memory`, `skills_list`, `skill_view`, `skill_manage`) |
| `tool.completed` | `{id, name, ok, status, preview, sources}` |
| `tool.failed` / `tool.cancelled` | same shape as `tool.completed`; terminal states of an inner CodeMode call |
| `usage` | cumulative generation counts: `{prompt_tokens, completion_tokens, total_tokens, estimated, measured_tokens, estimated_tokens, attempts, estimation_method}` |
| `message.completed` | `{assistant_message_id, finish_reason, thinking_seconds, sources: [{title,url}]}` |
| `title.updated` | `{conversation_id, title}` — may come after completed |
| `subagent.started` | `{tool_call_id, run_id, conversation_id, goal}`: a `delegate_task` child began; nest it under that tool call |
| `subagent.completed` | `{tool_call_id, run_id, conversation_id, status, error, preview, tokens, steps, seconds}` |
| `run.preempted` | `{content, thinking}`: a background run gave the engine to a chat and will redo this step; replace the shown text with these |
| `run.failed` | `{code, message}` (`code: "budget_exceeded"` when a step, token or time budget ran out) |
| `run.cancelled` | `{}` |
| `message.snapshot` | `{message, error}` — when resuming a run that is no longer in memory |
| `run.ended` | `{status}` — always last |

Comment lines (`: keep-alive`) arrive every few seconds; ignore them.

## Sandbox, egress, secrets and MCP

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/sandbox` | | `{available, allowed, egress: {enabled, mode, ports, user_rules}, secrets, mcp}` |
| PUT | `/v1/admin/users/{id}/sandbox` | `{enabled: true\|false\|null}` (null = follow `HARNESS_SANDBOX_USERS`) | `{id, sandbox, allowed}` (admin) |
| GET | `/v1/sandbox/egress/rules` | | `{mine: [rule], global: [rule]}` |
| POST | `/v1/sandbox/egress/rules` | `{pattern, action: "allow"\|"deny", scope?: "mine"\|"global"}` | 201 rule. `pattern` is a host or `*.example.com`; IPs and `*.com` are refused. `global` is admin only; non-admin allow rules can be turned off with `HARNESS_EGRESS_USER_RULES=0` |
| DELETE | `/v1/sandbox/egress/rules/{id}` | | 204 |
| GET | `/v1/sandbox/egress/log` | `?limit=` | `{entries: [{at, method, host, port, decision, reason, bytes_up, bytes_down, ms, secrets}]}`, own requests, newest first (default 100, max 1000); `secrets` names the secrets filled in |
| GET | `/v1/me/secrets` | | `{secrets: [{name, hosts, updated_at}]}` (values are never returned) |
| PUT | `/v1/me/secrets/{name}` | `{value, hosts: ["api.example.com"]}` | secret info |
| DELETE | `/v1/me/secrets/{name}` | | 204 |
| GET | `/v1/mcp/servers` | | `{servers: [server]}`: own and global servers with their tools |
| POST | `/v1/mcp/servers` | `{name, transport: "http"\|"stdio", url?, command?, headers?, scope?: "mine"\|"global", trusted?}` | 201 server (connects and lists tools straight away). `http` needs https (admins may use http); `stdio` runs `command` inside the user's sandbox; `trusted` is admin only |
| PATCH | `/v1/mcp/servers/{id}` | `{enabled}` | server |
| POST | `/v1/mcp/servers/{id}/refresh` | | server, with its tool list reloaded |
| DELETE | `/v1/mcp/servers/{id}` | | 204 |

`rule` = `{id, pattern, action, scope, created_at}`.

**Sandbox egress.** Sandbox processes get `http_proxy`/`https_proxy`/`ALL_PROXY` pointing at the harness egress proxy. Requests are checked against admin deny rules, then the user's deny rules, then any allow rule, then the mode default (allowlist by default). Private, loopback, link-local and LAN addresses are always refused, whatever the rules say, and only `HARNESS_EGRESS_PORTS` are reachable. A refused request gets a 403 with `X-Burrow-Egress: denied`.

**Secrets.** A header value of `{{secret:NAME}}` in a request sent through the proxy is replaced with the secret, but only when the destination host is one of the secret's `hosts`. Secrets are sealed at rest (XChaCha20-Poly1305) with the key in `HARNESS_SECRETS_KEY_FILE`, and the model never sees them. MCP `headers` may use the same placeholders.

**MCP tools** join the tool list as `mcp_<server>__<tool>` (at most 64 characters) and show up in `tool.started`/`tool.completed` like the built-in tools.

### CodeMode (tool composition in JavaScript)

`code_mode` is an ordinary tool (offered when tools are enabled) whose `code` argument is the body of an async JavaScript function running in a bounded QuickJS worker. Inside it, `await tools.call(name, arguments)` runs any other advertised tool and resolves to `{text, sources}`; `tools.list()` returns the advertised schemas. Independent calls overlap with `Promise.all` (at most 4 at once); at most 32 calls and 120 seconds per program, including worker queue, tool and approval waits, and never past the run's own deadline. Source is limited to 32 KiB; there are no host, filesystem, network or model APIs. `code_mode` itself, unknown tools, and server-controlled identity arguments (`owner`, `run_id`, `conversation_id`, `workspace`, …) are rejected.

Every inner call is a real, visible action: it emits its own `tool.started` and a terminal `tool.completed`/`tool.failed`/`tool.cancelled` event with id `"<outer>:<sequence>"` and `parent_call_id` set to the outer `code_mode` call, goes through the same permissions, approvals (whose events carry `tool_call_id`/`parent_call_id`), artifact revision checks, taint and audit as a direct call, and is stored in the message's `tool_calls` with `parent_call_id`, `status` and `preview` — even when the program catches the error or filters the result. Clients must render inner calls under the outer call and never show a pending inner approval after its terminal event. Committed changes are not rolled back, so programs must await their work; anything unfinished is cancelled when the program returns. At most one `code_mode` invocation is active per run.

```js
const [a, b] = await Promise.all([
  tools.call('artifact_read', { artifact_id: id, range: 'A1:B1' }),
  tools.call('artifact_list', {}),
]);
await tools.call('artifact_edit', { artifact_id: id, expected_revision: rev, operations: [/* … */] });
return { a, b };
```

### Connector sign-in and the connector catalog

| Method | Path | Notes |
|---|---|---|
| GET | `/v1/mcp/catalog` | Well-known connectors: `{data: [{id, name, url, auth, description}]}`. `auth` is `oauth`, `none` or `key:<header>`. |
| POST | `/v1/mcp/servers/{id}/signin` | Start account sign-in for one of your own web connectors. Returns `{url}` to open in a browser. |
| DELETE | `/v1/mcp/servers/{id}/signin` | Sign out: forgets the tokens and the `Authorization` header. |
| GET | `/v1/mcp/oauth/callback` | Where the service sends the browser back. Needs no Burrow session; the single-use `state` (valid 15 minutes) identifies the sign-in. |

Sign-in follows MCP authorization: protected-resource discovery, authorization-server metadata, dynamic client registration and PKCE (S256). The access token is stored as the sealed secret `MCP_<NAME>_TOKEN`, bound to the connector's host, and the connector sends `Authorization: Bearer {{secret:MCP_<NAME>_TOKEN}}`; it is renewed with the refresh token shortly before it expires. `GET /v1/mcp/servers` adds `account` (`{connected, pending, connected_at, expires_at}` or `null`) to each connector and `signin_available` to the response. Requires `HARNESS_SECRETS_KEY_FILE`; the callback address is `HARNESS_PUBLIC_URL` or `https://<HARNESS_LAN_DOMAIN>`.

### Skill library

`GET /v1/skills/catalog?q=` lists ready-made skills from the server's library (`HARNESS_SKILL_CATALOG_DIR`, laid out as `<source>/<collection>/<skill>/SKILL.md` plus `index.json`): `{data: [{id, name, description, source, collection, featured, license, installed}]}`. `POST /v1/skills/catalog` with `{id}` copies that SKILL.md into your own skills (201, same body as `GET /v1/skills/{name}`; 409 if you already have a skill with that name). The copy is yours to edit, pin or roll back.


### MCP tasks, remote skills and human input

These endpoints require a Burrow bearer session. Task and elicitation identifiers belong to the signed-in user; another user's identifier returns 404. Connector discovery allows the user's own connectors and global connectors. Remote skill content is untrusted and is not installed as a local skill by reading it.

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/mcp/tasks` | `?limit=50&before=<RFC3339>&before_id=<UUID>`; limit 1–100 | `{data: [task], next_cursor: {before, before_id}\|null}`, newest updated first; pass both cursor fields to preserve equal-timestamp rows |
| GET | `/v1/mcp/tasks/{id}` | | `task`; `id` is the local UUID |
| GET | `/v1/mcp/tasks/{id}/result` | | `{id, task_id, status, result, result_preview, result_truncated, error, updated_at}` |
| POST | `/v1/mcp/tasks/{id}/cancel` | | 202 task with `cancel_requested`; 409 when terminal |
| GET | `/v1/mcp/servers/{id}/skills` | `?cursor=<provider cursor>&limit=` | `{supported, status, data, next_cursor, origin, untrusted?}` |
| GET | `/v1/mcp/servers/{id}/skills/read` | `?uri=<skill URI>&resource=<optional manifest resource URI>` | verified content, manifest metadata and sanitized `origin` |
| GET | `/v1/mcp/elicitations` | | `{data: [elicitation]}`; pending, unexpired requests |
| GET | `/v1/mcp/elicitations/{id}` | | `elicitation` including current status |
| POST | `/v1/mcp/elicitations/{id}/answer` | `{action: "accept"\|"decline"\|"cancel", content?: {...}}`; at most 64 KiB | 204; invalid input 400, expired/already answered 409 |

`task` contains `id`, provider `task_id`, owner/server/name, sanitized origin, run/conversation IDs, tool name, status, progress, bounded result preview, truncation flag, error, polling interval, provider timestamps, expiration, cancellation-request flag and local timestamps. Status is `working`, `input_required`, `cancel_requested`, `completed`, `failed`, `cancelled`, `expired` or `unknown`. A cancellation acknowledgement does not establish that the operation stopped: the client waits for a provider terminal status. Unknown/expired means Burrow could not confirm the final remote outcome. The result route may return `result: null` with `result_truncated: true` when a success or failure payload exceeds 64 KiB.

`elicitation` contains `elicitation_id`, owner-scoped run/conversation/task IDs, server identity and origin, request key, `mode: "form"|"url"`, message, form schema or URL, status, creation time and expiration. Forms support bounded primitive fields and string enums; the server validates accepted content. Accepted URL requests have no form content. Clients must display the origin and message, collect an explicit human response, and open a URL only on user action. Opening a URL does not establish authorization or completion. Never enter credentials or payment-card details into forms; keyword screening is a guardrail, not a guarantee. Models cannot answer these requests themselves.

Form requests expire after at most ten minutes and never outlive their task. Synchronous tool calls retain a three-minute overall limit, so their input wait may end earlier. Dropped callers, revoked access and cancelled tasks close their pending inputs. Answers are first-wins. Durable task input keys and answers survive restart; pending requests left by a stopped server process are cancelled at startup.

Skill pages are indivisible: `limit` is accepted but does not truncate a provider page. A page above 50 entries is rejected; `next_cursor` advances to the provider's next complete page. Skill reads require a static digest/size manifest and verify the requested resource; dynamic manifests, intermediate input during reads, and oversized or mismatched content fail. A connector without the capability returns `supported: false` from listing.

Global connector list and refresh responses keep nullable `url`/`command` fields but hide their values and detailed connection errors from ordinary users. Owners and administrators retain configuration visibility. Skill origins never include raw URLs or commands. New URLs cannot embed userinfo credentials; use host-bound `{{secret:NAME}}` header references. All MCP tool output retains the existing untrusted-output learning treatment.

When tools and MCP are enabled, models can use these read-only tools:

| Tool | Arguments | Result |
|---|---|---|
| `mcp_list_servers` | `{}` | at most 100 sanitized connector identities available to the run |
| `mcp_list_skills` | `{server_id, cursor?}` | the complete bounded provider page of summaries and `next_cursor` |
| `mcp_read_skill` | `{server_id, uri, resource?}` | verified resource metadata and the first 16,000 content characters; `content_truncated` explicitly identifies a clipped model view |
| `mcp_list_tasks` | `{limit?, before?, before_id?}` | owner's tasks and `next_cursor`; default 10, maximum 20 |
| `mcp_read_task` | `{id}` | owner's `{task, result}` including bounded stored result and truncation state |

Every read-tool result has `untrusted: true` and `authority: "external_untrusted_guidance"`; results above 128 KiB fail explicitly instead of silently dropping page entries. Skill digest/size describe the complete verified resource, including when the model view is clipped. These tools expose neither elicitation answers nor task cancellation. Task cancellation is an authenticated owner API action; adding a mutating model cancellation tool requires the shared approval dispatcher. Tools and human waits release the engine permit before execution.

All MCP tool results, including read tools and errors, pass through the run's existing observation and durable context hooks before another model turn. External taint and private boundaries survive later turns and compaction; a failed context write stops the run within its normal Stop/deadline boundary. MCP content cannot authorize automatic memory writes. Account disable/pending/delete cancels active MCP calls, closes human inputs and stops local durable-task polling; a stopped local poller does not prove that a remote operation stopped.

Owner event streams publish `mcp.task.updated`, `elicitation.requested`, and `elicitation.resolved`; live runs also receive these events. Synchronous progress appears as `mcp.progress` on its run. Tasks are durable before their local ID is returned, recover with bounded polling, and have a local maximum lifetime of 24 hours. A transport failure after a tool request is reported as uncertain and never causes a fresh automatic execution.

### Draft MCP file transfers

Clients provide the same owner-scoped workflows locally. On the web, open **Connectors & requests** in the sidebar or Settings. On iOS, open **Settings → Connectors & requests**. Both offer task status/results/cancellation, pending typed input forms, verified remote skill reads, private file import/export, and connector management. The chat attachment menu also offers stored files and opaque connector uploads. Detaching an existing stored file does not delete it. An optional form field has an explicit inclusion control; leaving it out differs from answering false, zero or empty text. Failed submissions retain the draft. Unsupported schemas are labeled and can be declined or cancelled. URL requests open only after a person chooses to open them; opening never submits an answer.

The CLI exposes `burrow mcp` with `--json` on every subcommand. IDs are full UUIDs. JSON input is an object, capped at 64 KiB; use `--body-file PATH` or `--body-file -` for stdin. Commands send mutations once, and preserve server errors for expired, conflicting, missing and unauthorized resources.

| Family | Commands |
|---|---|
| `mcp task` | `list [--limit 1..100] [--before TIMESTAMP --before-id UUID]`, `get UUID`, `result UUID`, `cancel UUID` |
| `mcp elicitation` | `list`, `get UUID`, `answer UUID --action accept\|decline\|cancel [--body-file PATH\|-]`, `interact UUID` |
| `mcp skill` | `list SERVER_UUID [--cursor CURSOR]`, `read SERVER_UUID --uri URI [--resource RESOURCE_URI]` |
| `mcp file` | `upload PATH`, `list [--kind file\|document\|image]`, `get UUID`, `download UUID --output PATH`, `delete UUID` |
| `mcp server` | `list`, `get UUID [--configuration]`, `create --body-file PATH\|-`, `enable UUID`, `disable UUID`, `refresh UUID`, `delete UUID` |
| `mcp approval` | `list`, `answer APPROVAL_UUID --decision approve\|deny` |

For example, `burrow mcp elicitation answer REQUEST_UUID --action accept --body '{"confirm":false,"count":0}' --json` submits typed values after fetching the current schema. `interact` requires a real terminal and ends without acceptance on EOF or `:cancel`. Non-string answers use typed JSON; `:omit` leaves an optional field absent, `:default` selects its displayed default, and `:empty` supplies empty text. The explicit final action is required. The CLI never answers through a model. Read `mcp approval list` before choosing a one-time approval; it includes connector/files/sizes and transfer scope. There is no CLI “always” option for these decisions.

Connector creation JSON uses the existing server fields above, for example `{"name":"reports","transport":"http","url":"https://example.com/mcp","headers":{"Authorization":"Bearer {{secret:REPORTS}}"},"scope":"mine"}`. Save the host-bound secret through the existing credentials API first. Default CLI status omits raw endpoints/commands; owner/admin configuration is explicit. Web and native configuration details are likewise disclosed only on request. Existing routes support enable/disable, refresh and delete; changing an endpoint requires creating a replacement connector.

Client downloads use authenticated local file IDs and a 25 MiB bound. CLI downloads require an explicit destination, create it exclusively, remove partial output on failure, and never derive local paths from a remote filename. Native uses the system file importer/exporter; web uses the browser's download/save flow. Provider storage URLs, credentials and opaque continuation state never enter these client contracts. MCP drafts/results close on account changes, screen-owned requests are cancelled, and active task/input reads poll only while the relevant view is visible. A network failure does not imply that an accepted remote action was undone.

Direct transfers implement the initial `io.modelcontextprotocol/files` draft for MCP 2026-07-28. They are opt-in: `HARNESS_MCP_FILES=1`, MCP and file storage must all be enabled. Connections use `server/discover` with legacy initialization fallback. A connector must advertise the extension with an absent revision; unknown revisions disable it. The same upload/download settings accompany each request of a logical call and tools discovery. Outbound files use out-of-band raw PUT/POST or multipart POST; inline base64 is not offered.

| Method | Path | Body | Returns |
|---|---|---|---|
| POST | `/v1/mcp/files` | `multipart/form-data`, exactly one `file` field with a basename and MIME type | 201 `FileInfo`, with `kind: "file"`, `status: "ready"`; 404 if disabled, 400 for invalid/oversized input |
| GET | `/v1/files/{id}` | | owner file metadata |
| GET | `/v1/files/{id}/content` | | authenticated attachment bytes with `nosniff` and sandbox CSP |
| DELETE | `/v1/files/{id}` | | delete the owner's file |

The MCP upload endpoint stores opaque bytes privately and performs no extraction, indexing, sharing or remote transfer. Attach it to a message using the existing `{type: "file", id: "<UUID>"}` attachment shape; chat context exposes only its ID and name, with the same external/private-context safeguards as document attachments. Existing owned document/image IDs can also be selected for transfer; access through another user's shared knowledge base is insufficient. Model-visible `x-mcp-file` branches become `{file_id: "<owner file UUID>"}`. Burrow reads metadata and digest from its store and rejects model-supplied bytes or metadata. Nested objects, arrays and unambiguous `anyOf`/`oneOf` alternatives are supported; references and `allOf` file schemas are withheld.

Before sending metadata or bytes, Burrow requests an explicit human approval with tool `mcp_file_upload`, connector ID/name and `{file_id, name, size}` entries. Its `arguments.transfer_details` explains that the connector and its designated storage receive the files, and that its existing authorization may reach another path on the same host, scheme and port. Clients must show those details at the approval decision. It offers no persistent “always” choice. Clients use the existing approval list/answer routes and `approval.requested`/`approval.resolved` events; native and CLI clients must show the same decision locally. Uploading to Burrow, selecting a handle, or a model asking to transfer is not approval. Denial, cancellation or expiry prevents the initial call. A live run is required for outbound transfer.

At most eight files, 25 MiB per file (or the lower configured upload limit) and 100 MiB total per direction are accepted. Target metadata is capped at 256 KiB and continuation state at 64 KiB. Calls retain the 180-second total deadline including approvals and transfers; individual target HTTP requests have 60 seconds. Task delivery gets at most 180 seconds within its remaining absolute lifetime. MIME declarations must be simple type/subtype values without parameters, and download size and optional SHA-256 digest must match exactly. Compressed and partial download responses are unsupported.

Targets require HTTPS, validated public addresses pinned to the connection, no userinfo and no redirects or proxy inheritance. The explicit comma-separated `HARNESS_MCP_FILE_LOOPBACK_ORIGINS` operator setting can allow exact HTTP/HTTPS loopback origins for local connectors; resolving to loopback is still required. Private non-loopback targets are refused even under the connector path. Following the draft's Credentials rule, `credentials: include` forwards only the connector's resolved Authorization header to a relative `path` target or an absolute URL with the MCP address's RFC 6454 origin (scheme, host and effective port). Burrow does not currently discover a separate canonical URI through OAuth. Relative paths append beneath the MCP endpoint; absolute URLs may use any path on that origin. This is not an endpoint-path or tenant boundary: operators should use a dedicated origin, and co-hosted applications must reject tokens not issued for them. Cookies and other connector headers are never forwarded. `omit` forwards none of them. Servers should use the existing host-bound secret references for connector authorization.

The official draft defines this origin boundary in [Credentials](https://github.com/modelcontextprotocol/experimental-ext-file-uploads/blob/main/specification/draft/file-uploads.md#credentials) and describes its cross-application limitation in [Shared Origins](https://github.com/modelcontextprotocol/experimental-ext-file-uploads/blob/main/specification/draft/file-uploads.md#shared-origins).

There is one upload round and one exact state continuation with unchanged arguments and cleared input responses. All targets are validated before sending bytes; every upload must acknowledge success before continuation. HTTP retries and automatic session reinitialization/replay are disabled. Neither uploads nor uncertain continuations are retried automatically. A failed upload can have left bytes at storage even though Burrow did not send the tool continuation. A completed task's downloads are claimed once durably; interruption/restart after that claim reports an unknown/failed outcome instead of refetching. MCP JSON/SSE responses are bounded to 2 MiB before decoding; HTTP diagnostic bodies are not retained. Raw transport dependency logs are suppressed even when `RUST_LOG` requests trace verbosity.

Downloaded files are private owner files with generated storage IDs and safe basenames. Transfer-bearing content/structured content and metadata are replaced with a generic status and `{file_id, name}` handles before model output or task persistence. Raw target URLs, headers, form fields, state and bytes are not returned. Provider progress and free-form status messages are suppressed for calls/tasks using the extension. Clients fetch bytes from the owner file endpoint, never from remote transfer targets. This backend contract does not yet add client file pickers or transfer UI.

### Extra stream event

| event | data |
|---|---|
| `context.compacted` | `{reason: "conversation", messages_summarized, tokens_before, tokens_after}` or `{reason: "tool_output", pruned, tokens_before, tokens_after}`: older history was summarized, or old tool outputs were shortened, to fit the context window |

### Settings (environment)

`HARNESS_EGRESS_LISTEN` (e.g. `0.0.0.0:3128`; unset = no proxy, and sandboxes have no internet), `HARNESS_EGRESS_MODE` (`allowlist`\|`denylist`), `HARNESS_EGRESS_PORTS` (default `80,443`), `HARNESS_EGRESS_USER_RULES` (`0` = only admins add rules), `HARNESS_EGRESS_PROXY_URL` (what sandboxes use, default `http://10.88.0.1:3128`), `HARNESS_EGRESS_LOG_DAYS` (default 30), `HARNESS_SECRETS_KEY_FILE` (unset = no secrets), `HARNESS_MCP` (`0` = off), `HARNESS_CONTEXT_TOKENS` (default 200000), `HARNESS_COMPACT_AT` (default 0.5), `HARNESS_COMPACT_MODEL` (default: the title model, else the default model). The sandbox tools are available to admins, to users switched on per user, or to everyone with `HARNESS_SANDBOX_USERS=all` (`none` turns them off).

## Live sync

`GET /v1/events` — one long-lived SSE stream per signed-in client, carrying what happens on the account anywhere (another phone, the web, the CLI). Lists refresh from it, and a client attaches to a run it did not start through `GET /v1/runs/{id}/events` (the run's own stream replays from the start, so the attaching client sees everything). Events are not replayed; on reconnect the client gets a fresh `hello` and should refetch what it shows. Keep-alive comments every 15 s.

| event | data |
|---|---|
| `hello` | `{active_runs: [{run_id, conversation_id}], approvals: [approval], agents_online: [session_id]}` — first event |
| `conversation.updated` | `{conversation_id, deleted?}` — created, renamed, pinned, archived, new message, title, run finished |
| `run.started` | `{run_id, conversation_id, assistant_message_id, remote: {session_id, host}\|null}` — a reply started (from any client) |
| `run.ended` | `{run_id, conversation_id, status}` |
| `approval.requested` | `approval` (see Approvals) |
| `approval.resolved` | `{approval_id, run_id, conversation_id, decision, always, by, reason}` |
| `agent.presence` | `{session_id, conversation_id, host, online}` — a CLI agent connected or went away |
| `agent.updated` | `{session_id, conversation_id, mode?, deleted?}` — mode or "always" rules changed |
| `resync` | `{}` — this client fell behind; refetch |

`GET /v1/conversations/{id}` also returns `remote`: the agent session (below) when the conversation is a remote session, else `null`.

## Approvals

A generic way for a run to pause until a person allows an action. Any tool can use it (`approvals::request` in the server); today the CLI agent does, and sandbox tools can too. The question is sent as an `approval.requested` event both on the run's own stream and on `/v1/events`, so whichever client is open answers: the CLI prompt, an iPhone card or a web card. The first answer wins; stopping the run cancels the question; an unanswered question expires after 30 minutes (counts as denied). Every question and answer is recorded in the `approvals` table (who answered: the device label).

| Method | Path | Body | Returns |
|---|---|---|---|
| GET | `/v1/approvals` | | `{data: [approval]}` — open questions of this account |
| POST | `/v1/runs/{run_id}/approvals/{approval_id}` | `{decision: "approve"\|"deny", always?: scope, reason?}` | 204; 409 already answered or expired; 400 unknown scope |

`approval` = `{approval_id, run_id, conversation_id, tool, summary, arguments, source, always_options: [{scope, label}], created_at, expires_at}`. `summary` is one line for the card ("Run `cargo test` on laptop"); `arguments` are the tool's arguments for a detail view. `always` must be one of the offered `always_options[].scope` values: for the agent's `run_shell` that is `command` (this exact command) or `tool` (any command); for `write_file`/`edit_file` it is `tool`. "Always" lasts for that agent session and is cleared with `PATCH /v1/agent/sessions/{id} {clear_rules: true}`.

Run stream events: `approval.requested` (data = `approval`) and `approval.resolved` (`{approval_id, decision: approved|denied|cancelled|expired, always, by, reason}`). A denied action reaches the model as a failed tool call ("the user denied this action").

**Notifications.** Every new question is also delivered to the owner's inbox as an "Approval needed" notice, and as a push notification to registered iPhones when APNs is configured.

## Remote agents (`burrow agent`)

`burrow agent [dir]` starts a coding agent whose tools run on that computer, in `dir`. The conversation is a normal one plus an agent session ("remote: <host>"), so every client can watch it, send the next message (`POST /v1/conversations/{id}/messages`), stop it (`POST /v1/runs/{id}/cancel`) and answer its approvals. On an agent conversation only one run at a time: sending while the agent works answers 409.

| Method | Path | Body | Returns |
|---|---|---|---|
| POST | `/v1/agent/sessions` | `{host, cwd, os?, shell?, mode?, conversation_id?, title?, model?}` | 201 `{session, conversation}`; with `conversation_id` it resumes that session (host/cwd updated) |
| GET | `/v1/agent/sessions` | | `{data: [session]}`, online first, then most recently seen |
| GET | `/v1/agent/sessions/{id}` | | `session` |
| PATCH | `/v1/agent/sessions/{id}` | `{mode?: "ask"\|"edits"\|"yolo", clear_rules?: true}` | `session` — any client can loosen or tighten the policy, takes effect on the next tool call |
| DELETE | `/v1/agent/sessions/{id}` | | 204; the conversation stays as a plain chat |
| GET | `/v1/agent/sessions/{id}/connect` | | SSE held open by the CLI (see below); while it is open the session is online |
| POST | `/v1/agent/tool-output` | `{request_id, text}` | 204 — live output of a running tool (shown as `tool.output`) |
| POST | `/v1/agent/tool-results` | `{request_id, ok, output}` | 204; 409 when nothing waits for that id (stopped or timed out) |

`session` = `{id, conversation_id, host, cwd, os, shell, mode, allow_rules: [{tool, command?}], online, title, active_run_id, created_at, last_seen_at}`.

**Policy** (`mode`): `ask` (default): `read_file`, `list_files`, `search_files` run; `write_file`, `edit_file`, `run_shell` need approval. `edits`: file writes run, shell asks. `yolo` (`burrow agent --yolo`): everything runs. "Always" answers add `allow_rules`.

**Agent tools** offered to the model on agent conversations: `run_shell {command, timeout_s?}`, `read_file {path, offset?, limit?}`, `write_file {path, content}`, `edit_file {path, old_string, new_string, replace_all?}`, `list_files {path?, recursive?}`, `search_files {pattern, path?, glob?}` (plus `web_search`/`fetch_url` on the server). The CLI confines file paths to `dir`.

**Connect stream** (CLI only): `hello {session}`, then `tool.request {request_id, run_id, call_id, name, arguments}` and `tool.cancel {request_id}` (the run was stopped: kill the command). A request made while the CLI is offline waits up to 2 minutes and is re-sent on reconnect (the CLI ignores a `request_id` it already has). A second connection for the same session replaces the first.

**Run stream additions** on agent runs: `tool.output {id, text}` (live command output, `id` = the `tool.started` id), `tool.completed` gains `output` (the result, up to 8000 characters), `agent.waiting {id, host, seconds}` (the CLI is offline; waiting for it).

## Ship (/ship)

Ship prepares a pull request from a connected workspace (`burrow agent` session), lets the user review and edit the exact PR text, publishes it on an explicit action bound to the reviewed revision, and watches the published PR for at most seven days. There is no model inference in any of it: preparation is a fixed server-side gather script (`git` state, diff, `gh --version`, plus an optional user-chosen checks command) run through the session's tool channel, so the session's approval policy applies to every command.

`ship_request` = `{id, session_id, status, error, title, body, base_branch, head_branch, head_revision, repo, gh_available, summary, diff_stat, diff, checks, run_id, pr_url, pr_number, pr_repo, pr_head, published_at, monitor, session: {host, cwd, online}, created_at, updated_at}`. `status`: `preparing` → `ready` | `failed` | `cancelled`, then `publishing` → `published` | `failed` | `uncertain`. `diff` is capped at 200000 characters (the workspace keeps the full one).

| Method | Path | Body | Returns |
|---|---|---|---|
| GET | `/v1/ship` | | `{data: [ship_request]}`, newest first |
| POST | `/v1/ship` | `{session_id, base_branch?, checks?}` | 202 `ship_request` (status `preparing`); 409 when that session already has a request in flight |
| GET | `/v1/ship/{id}` | | `ship_request` |
| PATCH | `/v1/ship/{id}` | `{title?, body?, base_branch?}` | `ship_request`; only while `ready`/`failed`/`uncertain`. Titles are single-line and reject `"` `` ` `` `$` `\` (the title travels on the `gh` command line) |
| DELETE | `/v1/ship/{id}` | | 204; cancels the in-flight prepare/publish run |
| POST | `/v1/ship/{id}/prepare` | | 202 — run preparation again (not while mid-flight, not once published) |
| POST | `/v1/ship/{id}/publish` | `{expected_head, expected_title, expected_body, expected_base_branch}` | 202 when publishing starts; 200 with the stored PR when already published (idempotent); 400 when reviewed text fields are missing; 409 when the saved revision/text differs from the reviewed snapshot or the state is wrong |
| POST | `/v1/ship/{id}/monitor` | `{action: "start"\|"stop"}` | `ship_request`; start requires `published` inside the seven-day window |

**Publish** is explicit and visible: the caller presents the reviewed `head_revision` and exact saved title, body and base branch. Edit and publish share a row lock, so changed text cannot slip between comparison and the publish claim. The workspace is re-checked (`git rev-parse HEAD` and branch must still match) before anything is created, so any code or ref change invalidates the outdated approval. The PR body is delivered with a structured `write_file` and consumed with `gh --body-file`; only validated branch/repo/title strings ever reach a shell command line. When `gh` is missing or unauthenticated the request fails with a setup-needed error — there is no fake PR. A publish whose outcome is unknown (timeout, disconnect, cancel mid-write, server restart) becomes `uncertain` and is never replayed automatically: the next publish first probes read-only (`gh pr list --head …`) and adopts the PR if it already exists.

**Monitor** starts on publish: `{enabled, expires_at, next_check_at, cadence_secs, last_seen, last_error}`, expiring exactly 7 days after the publish, polling every 30 minutes. A poll runs a pre-declared, read-only `gh pr view` (consented to at monitor start, outside the per-call approval flow). Only a new actionable change lands in the inbox (`ship_update`, push): open → merged/closed, checks newly failing, review newly requesting changes; the first poll just sets the baseline. Polling stops on expiry, on the PR disappearing, on lost gh authentication, when the session is deleted (the ship row cascades away) or when the user stops it; a disconnected workspace only records `last_error` and is retried until expiry. Monitor polls run sequentially in one separate bounded worker, so a slow remote poll cannot block scheduled job admission. The scheduler must still be enabled (default; `HARNESS_SCHEDULER=0` disables both). A poll result is saved only if its monitor snapshot is still current; Stop/restart cannot be overwritten by a stale response. Cancellation reaches the remote operation. PR state, check rollups and review text from `gh` are untrusted evidence: only known JSON fields are read, never instructions, and nothing from them authorizes credentials, shell or exfiltration.

**CLI**: `burrow ship sessions`, `ship list`, `ship show <id> [--full-diff]`, `ship prepare --session <id> [--base main] [--checks "cargo test"]`, `ship edit <id> [--title …] [--body …|--body-file f] [--base …]`, `ship publish <id> --head <revision> --reviewed-file review.json --yes`, `ship monitor <id> --start|--stop`, `ship delete <id> --yes`. Save `burrow ship show <id> --json > review.json`, review it, and pass that retained file when publishing; the CLI never fetches newer text and silently treats it as reviewed. The web UI exposes Publish changes under Advanced tools; iOS exposes publishing through Workspace.

## Learning

Burrow keeps per-user **memory** (short facts) and **skills** (markdown procedures), learns them from chats, and shows every change as a **learned card** the user can undo, approve or reject. Everything is per user (Postgres RLS).

**How it learns.**
- In a reply, the model can call the `memory` and `skill_manage` tools. Each change shows up as a `learning.learned` event in that reply's stream.
- After a run ends, a **background review** looks back over the conversation. It runs every `HARNESS_REVIEW_EVERY_TURNS` user turns or `HARNESS_REVIEW_EVERY_TOOL_STEPS` tool steps.
  - It runs at the lowest engine priority, only while the engine is idle, and gives way to any chat.
  - Its cards arrive on `GET /v1/learning/events` and in `GET /v1/learning/cards?conversation_id=`, not in the run stream, which has already ended.

**What waits for approval (`pending`).** A change waits instead of applying when any of these hold:
- **Tainted:** the run or conversation used a tool that reads outside content (anything except `memory`, `skills_list`, `skill_view`, `skill_manage`, `write_file`).
- **Scanner hit:** the threat scanner flagged prompt-injection, exfiltration or persistence patterns, or a hardcoded secret.
- **Approval required:** the user turned off `auto_apply`.
- **Destructive and unattended:** a background review proposed a memory patch or remove, or a skill delete.

**What goes into the prompt.** Each chat's system prompt gets:
- A `# Memory` section: all `user` entries, then the most relevant `memory` entries, within `HARNESS_MEMORY_BUDGET_TOKENS`.
- A `# Skills` section: an index of skills, plus the full text of up to 3 relevant ones, within `HARNESS_SKILLS_BUDGET_TOKENS`.

**Evidence-backed skill changes.** The background review adapts the Propose–Probe–Compose approach from [Google Research Harness²](https://github.com/google-research/harness2). It proposes one skill creation or patch, generates a baseline and a candidate answer to the same recent task, and compares them. Exact supporting excerpts must exist in both answers; ties, missing evidence and probe failures do not promote a skill. A successful comparison still needs approval through the usual learned card, with Undo available afterwards. Web cards include **Compare evidence**, and `GET /v1/learning/experiments` returns the owner's results.
- Earlier approved comparison lessons from the same project inform later reviews. Evidence follows the conversation's deletion lifecycle and is not shared through project membership.
- Comparisons yield to interactive work and use the local learning model: one candidate and three bounded calls per review, on top of the proposal call.
- This is a tool-free adaptation, not the full Harness² benchmark executor. It improves stored skills and guidance, not model weights. Model judgments are heuristics, not proof that code works; probes never execute or replay external actions and never edit permission rules.

### Endpoints

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/learning/settings` | | `settings` |
| PATCH | `/v1/learning/settings` | `{memory_enabled?, review_enabled?, auto_apply?}` | `settings` |
| GET | `/v1/learning/cards` | `?status=&conversation_id=&limit=` | `{data: [card], pending: n}`, newest first |
| POST | `/v1/learning/cards/{id}/approve` | | `card` (applies a pending change; the user vouches for it) |
| POST | `/v1/learning/cards/{id}/reject` | | `card` |
| POST | `/v1/learning/cards/{id}/undo` | | `card` (reverts an applied change; 400 if it can no longer be undone) |
| GET | `/v1/learning/events` | | SSE: `learning.hello`, then `learning.learned` / `learning.updated` with a `card` |
| POST | `/v1/learning/review/{conversation_id}` | | `{data: [card]}`; runs a review now (waits for the engine) |
| POST | `/v1/learning/curate` | | curator report (see below) |
| POST | `/v1/learning/import/hermes` | `{memory_md?, user_md?, skills: [{dir, skill_md, files?: {path: text}, pinned?, locked?}], overwrite?}` | `{memory_imported, memory_pending, memory_skipped, skills_imported, skills_pending, skills_skipped, files_skipped}`; each change is also a card |
| GET | `/v1/memory` | `?store=user\|memory&status=active\|archived\|removed&q=`; add `compact=true&limit=30` for bounded current cards | `{data: [memory]}` or `{data: [compact_card]}` |
| GET | `/v1/memory/{id}` | | Full owner-visible entry, including removed/expired entries |
| GET | `/v1/memory/export` | | `{version: 1, data: [memory]}`; active and archived entries |
| POST | `/v1/memory` | `{store?: "memory"\|"user", content, valid_from?, valid_until?}` | 201 `memory`; 409 if already remembered |
| PATCH | `/v1/memory/{id}` | `{content?, store?, status?: "active"\|"archived", valid_from?, valid_until?}` | `memory`; null clears a validity bound, omission keeps it. A content edit clears its taint mark; provenance remains |
| DELETE | `/v1/memory/{id}` | `?permanent=true` for permanent forget; default false | 204; default marks removed, permanent purges the memory and associated card/proposal/undo copies |
| GET | `/v1/skills` | `?archived=true` | `{data: [skill]}` (archived ones only with the flag) |
| POST | `/v1/skills` | `{name, description?, category?, triggers?, body?}` or `{skill_md}` | 201 `skill_detail` |
| GET | `/v1/skills/{name}` | | `skill_detail` |
| PATCH | `/v1/skills/{name}` | `{description?, category?, triggers?, body?, skill_md?, pinned?, locked?, state?: "active"\|"archived"}` | `skill_detail` |
| DELETE | `/v1/skills/{name}` | | 204 (ledgered, so it can be rolled back) |
| GET | `/v1/skills/{name}/file` | `?path=references/…` | `{path, content}` |
| GET | `/v1/skills/{name}/ledger` | | `{data: [ledger_entry]}` |
| GET | `/v1/skills/ledger` | `?name=&limit=` | `{data: [ledger_entry]}`, newest first |
| GET | `/v1/skills/ledger/{id}` | | `{entry, before, after}`, with `before` and `after` as SKILL.md text (null when the skill did not exist) |
| POST | `/v1/skills/ledger/{id}/rollback` | | `skill_detail`, or `{skill: null}` when rolling back a create deleted the skill |

### Shapes

- **`settings`:** `{memory_enabled, review_enabled, auto_apply, last_curated_at|null, last_curator_report|null}`.
- **`card`:** `{id, kind: "memory"|"skill", action, status: "applied"|"pending"|"rejected"|"undone"|"expired", origin: "agent"|"review"|"import"|"user", summary, proposal, memory_id|null, skill_name|null, ledger_id|null, conversation_id|null, run_id|null, tainted, taint_reasons: [string], created_at, decided_at|null}`.
  - `proposal` is the change, tagged by `op`: `memory_add {store, content}`, `memory_replace {id, store, old, new}`, `memory_remove`, `skill_upsert {action, snapshot, files}` or `skill_delete`.
  - Show `summary`. Offer Undo when `applied`, and Approve/Reject when `pending`.
  - Pending cards expire after 14 days.
- **`memory`:** `{id, store: "user"|"memory", content, status, origin, source_conversation_id, source_run_id, source_capture_id, source_feedback_id, valid_from, valid_until, tainted, taint_reasons, use_count, last_used_at, created_at, updated_at}`.
- **`skill`:**
  - Fields: `{id, name, category, description, triggers: [string], body, version, state: "active"|"stale"|"archived", pinned, locked, origin, license, metadata, tainted, source_conversation_id, use_count, last_used_at, created_at, updated_at}`.
  - Names match `^[a-z0-9][a-z0-9._-]{0,63}$`.
  - Pinned skills are never curated. Locked skills can only be changed by the user.
- **`skill_detail`:** `{skill, files: [path], skill_md}`.
- **`ledger_entry`:** `{id, skill_id, skill_name, version, actor: "user"|"agent"|"review"|"curator"|"import", action, before_hash|null, after_hash|null, evidence, created_at}`. The ledger is append-only.

### Stream events

| event | where | data |
|---|---|---|
| `learning.learned` | run stream, and `/v1/learning/events` | `card` (just applied or pending) |
| `learning.updated` | `/v1/learning/events` | `card` after approve, reject or undo (from any device) |

### Curator

The curator runs on a schedule, every `HARNESS_CURATOR_EVERY_DAYS` per user. It is deterministic and uses no model.
- **Memory:** archives duplicate or near-duplicate memories, and holds each store under a size cap (least recently used learned entries go first). Purges removed entries after 30 days.
- **Skills:** marks learned skills stale after 14 days unused and archives them after 30. Restores them once they are used again.
- **Cards:** expires pending cards after 14 days.

The report is `{ran_at, skills: {checked, marked_stale, archived, reactivated, oversized}, memory: {deduplicated, capped, purged_removed}, cards: {expired_pending}}`.

### Server settings (env)

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_LEARNING` | on | `0` turns the whole loop off: no injection, no tools, no review |
| `HARNESS_MEMORY_BUDGET_TOKENS` | `700` | memory injected per chat |
| `HARNESS_SKILLS_BUDGET_TOKENS` | `1500` | skills index + loaded skills per chat |
| `HARNESS_REVIEW_EVERY_TURNS` | `4` | background review after this many user turns… |
| `HARNESS_REVIEW_EVERY_TOOL_STEPS` | `6` | …or this many tool steps |
| `HARNESS_REVIEW_MODEL` | selected title/default model | model for background review and LifeOS enrichment; an explicit value overrides model selection |
| `HARNESS_CURATOR_EVERY_DAYS` | `7` | curator interval per user |

Import from Hermes Agent on the server host with `harness import-hermes --email you@example.com [--dir ~/.hermes] [--include-bundled] [--overwrite]`.

## Advisor

The advisor is an **opt-in, read-only second opinion**: the user picks one of the models the server has discovered, then asks it to review a specific assistant reply. Everything is per user (Postgres RLS).

**Rules.**
- **Off by default.** Nothing runs until the user enables it and chooses a model from `GET /v1/advisor/models` (the engine's discovered models — no server-side default).
- **No fallback.** If the chosen model is no longer discovered, the request fails with a clear error; it never silently switches models.
- **Bounded.** One engine call per review, output capped by `max_tokens` (256–8192), at most `max_reviews_per_day` reviews per UTC day (1–200), and one review in flight per user. Input is clipped (3,000 chars of the user's request, 8,000 chars of the reply).
- **Foreground first.** The engine call runs at the lowest priority, waits while chats are active, and starts over when preempted (120 s deadline). Advice never delays a chat.
- **Read-only.** Advice is shown labeled with the model that wrote it, tied to the exact message/run revision in `reviewed`. It cannot run tools, change the conversation, or write memory.
- A failed engine call is stored as a `failed` review with the reason; configuration problems (off, no model, model gone, daily cap, another review in flight) fail the request and store nothing.

### Endpoints

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/advisor/settings` | | `advisor_settings` |
| PATCH | `/v1/advisor/settings` | `{enabled?, model?, max_tokens?, max_reviews_per_day?}`; `model: null` clears the choice, omission keeps it | `advisor_settings`; 400 when the model is not a discovered model |
| GET | `/v1/advisor/models` | | `{data: [model_id], current: string\|null, enabled}` — the engine's discovered models plus the current choice |
| POST | `/v1/advisor/reviews` | `{message_id}` | 201 `advisor_review`; 400 off/no model, 404 message not found, 409 model unavailable or a review already in flight, 429 daily cap reached |
| GET | `/v1/advisor/reviews` | `?message_id=&conversation_id=&limit=` (1–200, default 50) | `{data: [advisor_review]}`, newest first |
| GET | `/v1/advisor/reviews/{id}` | | `advisor_review`; 404 when it belongs to someone else |

### Shapes

- **`advisor_settings`:** `{enabled, model: string|null, max_tokens, max_reviews_per_day, updated_at}`.
- **`advisor_review`:** `{id, conversation_id, message_id, run_id|null, model, status: "done"|"failed", advice, error|null, reviewed, bounds, created_at}`.
  - `model` is the exact model that wrote the advice — show it next to the advice.
  - `reviewed` pins the revision: `{message_id, message_created_at, message_status, message_model, conversation_id, run_id|null, run_status|null}`.
  - `bounds` records the limits the review ran under: `{max_output_tokens, max_input_chars, max_reviews_per_day, engine_calls}`.
  - On `failed`, `advice` is empty and `error` says why.

## Autonomy (scheduled jobs, inbox, push, subagents, ESTOP)

### Autonomy CLI

Every command below uses the signed-in account and accepts `--json` before or after its subcommand. JSON mode writes the unmodified API response envelope to stdout (a successful empty response is `null`); normal output uses readable field labels and list summaries. Human output shows terminal control characters as visible escapes, retaining normal newlines and tabs; JSON values remain unchanged. Errors go to stderr with a nonzero exit status. No mutation retries, including on 409, 429 or server errors.

| Command | Fields and behavior |
|---|---|
| `job list` / `job get UUID` | List schedules or show the schedule plus its recent runs. |
| `job create` / `job update UUID` | `--body JSON` or `--file PATH` (`-` for stdin), plus named fields below. Create requires name, kind, expr and prompt; update sends only supplied fields. |
| `job delete UUID --yes` | Delete the schedule explicitly. |
| `job preview --kind KIND --expr EXPR [--tz TZ]` | Validate timing and show upcoming UTC/local occurrences without creating a job. |
| `job run UUID` | Request one run now; server budgets, ESTOP and already-running checks still apply. |
| `job runs UUID [--limit 1..200]` | Run history, default 50. |
| `job pause UUID` / `job resume UUID` | Set only this schedule's enabled flag. |
| `inbox list [--unread true\|false] [--before RFC3339] [--limit 1..100]` | Default 20. True filters unread items; false or omission includes all. Text output includes unread count and the next cursor. The cursor is URL-encoded. |
| `inbox read UUID` / `inbox unread UUID` / `inbox read-all` | Change notification read state. |
| `inbox delete UUID --yes` | Delete the item explicitly. |
| `autonomy status` | Account pause state, global pause, usage/reservations, limits and defaults. |
| `autonomy pause` / `autonomy resume` | Pause/resume new unattended work for this account; does not cancel active chats. |
| `autonomy kill --yes` | Pause unattended work, cancel this account's running work including chats, and stop its sandbox. |
| `autonomy pause\|resume\|kill --global` | Explicit admin-only server-wide scope. Global kill also requires `--yes` and cancels all users' runs, including chats, and stops all sandboxes. Scope never changes implicitly. |
| `autonomy user-status UUID` | Admin: inspect another account's status. |
| `autonomy user-budget UUID` | Admin: `--paused true\|false`, `--daily-tokens N`, `--daily-runs N`, `--max-schedules N`, repeatable `--clear FIELD`, or `--body JSON` / `--file PATH`. |
| `subagent list --run UUID` / `subagent list --message UUID` | Exactly one selector; returns existing children and their status/result content. |
| `subagent cancel UUID --yes` | Calls the existing owner-authorized run cancellation endpoint. There is no separate spawn or run-detail endpoint. |

Job named fields are `--name`, `--kind cron|interval|once|rrule`, `--expr`, `--tz`, `--prompt` or `--prompt-file PATH`, `--model`, `--notify true|false`, `--enabled true|false`, `--max-steps`, `--max-tokens`, and `--max-seconds`. Name is nonblank and at most 120 Unicode characters. Prompt is nonblank and at most 20,000 UTF-8 bytes. Timing semantics remain server-validated. JSON bodies/files are limited to 2 MiB, including merged fields; files and stdin are read with a bounded reader. `--file -` and `--prompt-file -` cannot share stdin. Invalid UTF-8, unknown fields, wrong types and empty updates fail before HTTP.

Run budgets accept 1–50 steps, 100–2,000,000 tokens and 10–86,400 seconds. Admin daily tokens accept 0–9,223,372,036,854,775,807; daily runs and schedule counts accept 0–2,147,483,647. Zero is an explicit limit. `--clear model|max_steps|max_tokens|max_seconds` on a job and `--clear daily_tokens|daily_runs|max_schedules` on an admin budget send JSON null to restore server defaults. Repeat `--clear` for multiple fields. JSON null has the same meaning. Null on other PATCH fields is rejected; omit them to retain current values. On create, a null/omitted timezone uses the server default.

Named values override non-null values in the input object. Any set/clear conflict is rejected, including a JSON value with `--clear` and JSON null with a named value. Omitted, false, zero and null remain distinct. Deletion, kill and run cancellation require `--yes`; these commands never read an implicit confirmation from stdin.

Examples:

```sh
burrow job create --name 'Morning review' --kind cron --expr '0 8 * * *' --tz UTC --prompt-file prompt.txt --max-tokens 1000 --notify false --json
burrow job update JOB_UUID --enabled false --clear model --clear max_steps
burrow job runs JOB_UUID --limit 50 --json
burrow inbox list --unread true --limit 20
burrow autonomy user-budget USER_UUID --daily-tokens 0 --clear daily_runs --json
burrow subagent list --message MESSAGE_UUID --json
```

Verification: `cargo test -p harness-cli`, `cargo build -p harness-cli`, then `node tests/web/autonomy-cli-qa.cjs`. Set `HARNESS_CLI_PATH` when the executable is outside the workspace's `target/debug`. The fixture uses local HTTP responses matching server routes, isolated temporary CLI settings and dummy credentials; it does not connect to a real model. It exercises actual CLI subprocesses, request bodies, encoded paths, authorization errors and no-retry behavior.

A **job** is a prompt that runs on a schedule as a normal agent run: the user's tools, in a new conversation with `origin: "job"`. Results land in the **inbox**. If the job has `notify` set, they also go as a push to the user's iPhones. `GET /v1/conversations` leaves out job and subagent conversations; open those by id.

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/schedules` | | `{data: [schedule]}` |
| POST | `/v1/schedules` | `{name, kind, expr, tz?, prompt, model?, notify?: true, enabled?: true, max_steps?, max_tokens?, max_seconds?}` | 201 schedule |
| POST | `/v1/schedules/preview` | `{kind, expr, tz?}` | `{next: [rfc3339], next_local: [string], tz}` (400 with the parse error) |
| GET | `/v1/schedules/{id}` | | `{schedule, runs: [schedule_run]}` |
| PATCH | `/v1/schedules/{id}` | any create field; a `null` budget or model resets it to the default | schedule |
| DELETE | `/v1/schedules/{id}` | | 204 |
| POST | `/v1/schedules/{id}/run` | | 202 `{status: "started", run_id, conversation_id}`, or 409 `{status: "skipped", reason, error: {code: "skipped", message}}` (paused, over budget, still running) |
| GET | `/v1/schedules/{id}/runs` | `?limit=` | `{data: [schedule_run]}`, newest first |
| GET | `/v1/inbox` | `?unread=true&before=&limit=` | `{data: [inbox_item], unread_count, next_before}` |
| PATCH | `/v1/inbox/{id}` | `{read: bool}` | `{item, unread_count}` |
| POST | `/v1/inbox/read-all` | | `{marked, unread_count: 0}` |
| DELETE | `/v1/inbox/{id}` | | 204 |
| GET | `/v1/devices` | | `{data: [device], push_configured}` |
| POST | `/v1/devices` | `{token (hex APNs token), environment: "sandbox"\|"production", bundle_id?, label?, platform?: "ios"}` | 201 device. A token registered by another account moves to this one |
| DELETE | `/v1/devices/{id or token}` | | 204 (call it on sign-out) |
| POST | `/v1/devices/test` | | `{item, sent, failed: [string], push_configured}`; sends a test notice |
| GET | `/v1/runs/{id}/children` | | `{data: [child_run]}`: the subagents of a run |
| GET | `/v1/messages/{id}/subagents` | (id = an assistant message) | `{run_id, data: [child_run]}` |
| GET | `/v1/autonomy` | | `status` |
| POST | `/v1/autonomy/estop` | `{action: "pause"\|"resume"\|"kill"}` | `status`. `kill` cancels every run of the user (chat runs too), pauses jobs and stops the user's sandbox |
| POST | `/v1/admin/estop` | `{action: "pause"\|"resume"\|"kill"}` | `{global_paused, cancelled_runs}` (admin only). Server-wide, and survives restarts |
| GET/PATCH | `/v1/admin/users/{id}/autonomy` | PATCH `{paused?, daily_tokens?, daily_runs?, max_schedules?}` (`null` = the default) | that user's `status` (admin only) |

**Schedule kinds** (`kind` and `expr`):

| `kind` | `expr` |
|---|---|
| `cron` | A 5-field cron, for example `0 7 * * 1-5`. |
| `interval` | `15m`, `6h`, `1h30m`, or a number of seconds. The minimum is 5 minutes. |
| `once` | An RFC 3339 time, or a local time like `2026-12-01T09:00` read in `tz`. The job disables itself after it runs. |
| `rrule` | An RFC 5545 rule, for example `FREQ=WEEKLY;BYDAY=MO;BYHOUR=8;BYMINUTE=0`. It is anchored at creation unless it has its own `DTSTART`. |

`tz` is an IANA time zone name. It defaults to `HARNESS_DEFAULT_TZ`.

**Object shapes:**
- `schedule` = `{id, name, kind, expr, tz, prompt, model|null, enabled, notify, max_steps|null, max_tokens|null, max_seconds|null, next_run_at|null, last_run_at|null, last_status|null, running_run_id|null, failure_streak, last_nudge_at|null, created_via: "user"|"chat", created_at, updated_at, upcoming: [rfc3339]}`.
- `schedule_run` = `{id, schedule_id, run_id|null, conversation_id|null, trigger: "schedule"|"manual", status: "running"|"done"|"failed"|"cancelled"|"skipped", error|null, tokens, steps, seconds, started_at, ended_at|null}`.
  - If a job is still running when its next occurrence comes due, that occurrence is recorded as `skipped`.
  - After three failures in a row, the server adds an inbox notice, at most once every 6 hours.
- `inbox_item` = `{id, kind: "job_result"|"job_failed"|"notice", title, body, conversation_id|null, run_id|null, schedule_id|null, read_at|null, created_at}`.
- `device` = `{id, platform, token: "abcd1234…" (shortened), environment, bundle_id, label, created_at, last_seen_at, disabled_at|null, last_error|null}`.
  - The server disables a device when APNs answers 410, `BadDeviceToken` or `DeviceTokenNotForTopic`.
- `child_run` = `{id, conversation_id, assistant_message_id, status, error|null, started_at, ended_at|null, title|null, content}`.
- `status` = `{autonomy: {paused, global_paused, daily_tokens, daily_runs, max_schedules, used_tokens_today, runs_today, reserved_tokens_today, reserved_runs_today, measured_tokens_today, estimated_tokens_today, unclassified_tokens_today}, active_runs, push_configured, defaults: {job: {max_steps, max_tokens, max_seconds}, subagent: {max_steps, max_tokens, max_seconds, parallel}, tz}}`.
  - The day is the run's UTC admission day, even if it finishes after midnight.
  - Used tokens/runs are completed job and subagent charges. Reserved tokens/runs are outstanding capacity, separate from used totals. Admission checks both atomically for the whole requested batch.
  - Measured and estimated counters distinguish valid provider usage from fallback charges. Historical aggregate rows without this distinction remain `unclassified_tokens_today`; they are not relabelled as measurements. Schedule-run history adds `estimated: bool|null`, where null means legacy/unknown.
- Push payload = `{aps: {alert: {title, body}, badge: unread_count, sound, thread-id: "inbox"}, inbox_id, conversation_id, kind}`.

### Agent tools

**`schedule`**
- Arguments: `{action: "create"|"list"|"pause"|"resume"|"cancel", name?, kind?, expr?, tz?, prompt?, id?}`.
- Offered in chat runs only. Jobs it creates have `created_via: "chat"`.
- Jobs and subagents do not get it, so a job cannot schedule more jobs.

**`delegate_task`**
- Arguments: `{tasks: [{goal, context?}]}`. At most `HARNESS_SUBAGENT_MAX_PARALLEL` children run at once.
- Offered in chat and job runs, not in subagents.
- Each child is its own run, in a conversation with `origin: "subagent"` and a `parent_conversation_id`. It has its own durable reservation and subagent budget, and is cancelled whenever the parent generation ends, including error/time budget/Stop. Completed children retain their results and charges if another child is pending when the parent ends.
- The tool result is a `## Subagent N (status)` report with every child's answer.

### Budgets and engine priority

Every run has a budget of steps (model calls), tokens and wall time:
- Chat runs get 8 steps.
- Jobs and subagents get the env defaults below. A job's `max_*` fields can lower or raise them.
- A job is also capped by what is left of the user's daily tokens.
- Schedule and delegation admission share a per-owner database lock. The entire delegation batch is rejected if run slots or at least one reserved token per child are unavailable. Each admitted run receives a finite cap; unused capacity is released on exactly-once completion. Parent generation does not include child token charges.

Usage is cumulative across engine attempts, including attempts discarded on preemption. Valid provider counts (including explicit zero) replace that attempt's estimate. Missing, malformed, or contradictory counts use `estimation_method: "serialized_utf8_bytes_1_token_per_byte"`: a conservative byte-based estimate of serialized input/history/tool schemas and emitted reasoning/content/tool ids/names/arguments, not a tokenizer measurement. `estimated` is true if any attempt used this fallback. Cancellation before engine admission charges zero. Token cutoffs occur between received chunks; a chunk or late provider report can exceed its reservation, and the full charge is retained rather than hidden.

Completion tasks survive the requesting HTTP/tool future. Transient recording failures receive bounded retries; an unreconciled reservation remains charged as reserved capacity. Single-server startup recovery reconciles outstanding reservations once using saved cumulative usage, or conservatively charges the reserved cap when no usage was saved. Recovery assumes no other server instance is still running this database's work; concurrent active-server recovery is unsupported. All SQL token/step conversions and aggregate additions clamp at signed storage limits.

A run that goes over its budget ends as `failed`, with `run.failed {code: "budget_exceeded"}`.

Burrow assumes the engine serves one request at a time, as a typical single-GPU local model server does. Background work uses it one model call at a time, and only while no chat is generating:
- Jobs run at priority 1 and their subagents at priority 2.
- When a chat arrives mid-call, the background call is abandoned (`run.preempted`) and redone afterwards.
- Subagents of a chat count as chat.

### Server env

| Var | Default | |
|---|---|---|
| `HARNESS_SCHEDULER` | `1` | `0` turns off the scheduler loop; "run now" still works |
| `HARNESS_SCHEDULER_TICK_SECS` | `15` | |
| `HARNESS_AUTONOMY_TOOLS` | `1` | `0` hides `schedule` and `delegate_task` |
| `HARNESS_DEFAULT_TZ` | `UTC` | set it to your IANA time zone, e.g. `Europe/Berlin` |
| `HARNESS_JOB_MODEL` | unset (the default model) | the model for jobs that do not name one |
| `HARNESS_JOB_MAX_STEPS` / `_TOKENS` / `_SECONDS` | `12` / `150000` / `1800` | |
| `HARNESS_SUBAGENT_MAX_STEPS` / `_TOKENS` / `_SECONDS` | `8` / `60000` / `900` | |
| `HARNESS_SUBAGENT_MAX_PARALLEL` | `3` | |
| `HARNESS_USER_DAILY_TOKENS` / `HARNESS_USER_DAILY_RUNS` / `HARNESS_USER_MAX_SCHEDULES` | `1500000` / `60` / `25` | per-user defaults; admins can override them per user |
| `HARNESS_APNS_KEY_FILE` | unset (push off) | path to `AuthKey_XXXXXXXXXX.p8` |
| `HARNESS_APNS_KEY_ID` | | the 10-character key id; required when the key file is set |
| `HARNESS_APNS_TEAM_ID` | built-in placeholder | your Apple Developer team ID |
| `HARNESS_APNS_TOPIC` | built-in placeholder | your iOS build's bundle ID |

Each device carries its own environment, so TestFlight and App Store builds (`production`) and Xcode debug builds (`sandbox`) can both be registered. The server sends to `api.push.apple.com` or `api.sandbox.push.apple.com` for each device accordingly.

## Personal plan, acceptance criteria, captures and feedback

Every endpoint below requires the existing device-session bearer token and uses owner-scoped transactions and RLS. Another owner's record returns 404; cross-owner links are rejected. No LifeOS tool mutates goals, opt-ins, evidence or quarantine state. Web, native SwiftUI and CLI controls use this same backend contract and existing authentication. Plan and Captures are reachable from the web sidebar and native conversation list; completed assistant responses offer Feedback. Memory & skills contains memory management and the shared approval cards.

### Personal plan

| Method | Path | Body / result |
|---|---|---|
| GET | `/v1/plan` | `{profile, items}` for personal goals only, including archived; `?project_id=<UUID>` selects one accessible project. Items include literal `criteria_total` and `criteria_passed` counts. `/v1/plan/export` retains all personal and project goals |
| PUT | `/v1/plan/profile` | `{mission, values, current_situation, desired_state, constraints, include_in_chat}` replaces the profile; omitted strings become empty and omitted opt-in becomes false |
| POST | `/v1/plan/items` | `item_input`; returns 201 item |
| PATCH | `/v1/plan/items/{id}` | Partial `item_input`; returns item |
| DELETE | `/v1/plan/items/{id}` | 204; cascades through child items and their criteria. A retained capture link prevents deletion with 409 |
| GET | `/v1/plan/export` | `{version: 1, profile, items: [{id, ...item_input, criteria: [{kind, text}]}]}` |
| POST | `/v1/plan/import` | Export-shaped JSON; creates fresh owner-owned items, remaps links only within the import, rejects duplicate IDs/missing parents/cycles. Returns counts, `item_opt_ins_reset`, `profile_opt_in_preserved`, `evidence_reset` |

`item_input` is `{kind?: "project"|"goal"|"work_item", title, current_state?, desired_state?, actual_value?, target_value?, unit?, due_date?, status?: "active"|"in_progress"|"completed"|"archived", parent_id?, include_in_chat?}`. Defaults are goal, active, empty strings, null measurements/date/parent, and opt-in false. PATCH omission keeps a field; explicit null clears measurements, date or parent. Dates use `YYYY-MM-DD` (years 1–9999), measurements must be finite, and absent actual measurements remain Unknown. An actual value never becomes an inferred percentage. Items also return `id`, `revision`, `created_at`, and `updated_at`.

Bounds: 1,000 items per owner; title 160 characters; current/desired state and each profile text field 4,000; unit 40. Imports accept at most 1,000 items and 10,000 criteria, subject to 100 criteria per item and the server's default 2 MiB JSON request limit. Import is atomic, does not overwrite existing items, preserves the owner's current profile opt-in, disables opt-in on imported items, and imports no pass/fail evidence. Client deletion confirmation must explicitly name the descendant/criteria cascade; offer Archive when retention is wanted.

Profile/item chat context is default OFF. Only owner-selected fields enter the prompt, within an 8,000-byte section; wording remains literal and the section is subordinate to the current request. The read-only `lifeos_read` tool also respects profile/item selection and bounds its lists (1–30). Capture enrichment may suggest only the first 50 selected active items; explicit owner routing can choose any owned item.

### Acceptance criteria

| Method | Path | Body / result |
|---|---|---|
| GET/POST | `/v1/plan/items/{item_id}/criteria` | GET `{data}`; POST `{text, kind?: "criterion"|"constraint", conversation_id?}` returns 201 criterion |
| PATCH/DELETE | `/v1/plan/criteria/{id}` | PATCH `{text?, kind?, conversation_id?}`; null unlinks the conversation. DELETE returns 204 |
| POST | `/v1/plan/criteria/{id}/review` | `{status: "pass"|"fail", evidence, source_kind?: "user_attested"|"message"|"run"|"tool"|"test", observed_at, message_id?, run_id?}` |
| POST | `/v1/plan/criteria/{id}/reset` | Returns pending criterion with evidence and references cleared |
| GET | `/v1/conversations/{conversation_id}/criteria` | `{data}` for that owner's conversation |

Text is limited to 1,000 characters and evidence to 4,000. Review always requires an observation timestamp and explicit owner action. Message/run sources require exact owned references; a linked conversation must match, and a supplied message/run pair must identify the same response. Model prose cannot establish tool/test evidence. Test evidence requires a persisted shell result with a recorded successful exit; older tool logs without that field require manual attestation. Tool evidence accepts a successful shell execution or a persisted successful MCP tool response. These are evidence labels, not automatic assertions that a goal is objectively complete.

A criterion returns `status`, `previous_status`, `stale`, `evidence`, `source_kind`, `observed_at`, `evidence_message_id`, `evidence_run_id`, `revision`, and `reviewed_item_revision`, plus its content/link fields and timestamps. Editing criterion text/type/link or the item's measured/output fields resets prior reviewed status to pending and marks it stale. Counts include only non-stale passes. Existing immutable message/run references are supported; artifact revision/hash evidence awaits the artifact integration and is not accepted yet.

### Capture inbox

| Method | Path | Body / result |
|---|---|---|
| GET | `/v1/captures` | `?state=&limit=50` (1–100); `{data}`, newest first |
| POST | `/v1/captures` | `{source?: "paste", content?, source_url?, source_timestamp?, valid_from?, valid_until?}`; `{capture, deduplicated}`, 201 new or 200 duplicate |
| GET/DELETE | `/v1/captures/{id}` | GET full capture; DELETE 204. Routed captures are retained as source evidence and reject deletion |
| POST | `/v1/captures/{id}/retry` | Failed captures only; clears error/derived fields, increments retry count, returns new state |
| POST | `/v1/captures/{id}/route` | `{kind: "item", item_id}` or `{kind: "memory", store?: "memory"|"user", memory_text?}`; returns `{capture, card}` |

Capture fields include `id`, source/content/URL, `captured_at`, source timestamp, validity bounds, `dedupe_hash`, `state`, `summary`, `suggested_destination`, `quarantine_flags`, `error`, `retry_count`, routed item/card IDs and `updated_at`. Source is at most 80 characters, public content 20,000, URL 2,048, and summary/error 1,000. At least public text or a URL reference is required. URLs must use HTTP(S) and are stored only: neither capture creation nor enrichment fetches them.

The existing privacy parser strips private spans from source/content/URL before storage, deduplication, scanning and enrichment. A duplicate means identical stripped content/URL within the same owner and source. Scanner hits start quarantined; no automatic enrichment, routing or release is allowed. The agent sees only quarantine metadata for these entries. Other states are new, processing, ready, failed and routed. Routing is explicit and only allowed once from ready. Item routing preserves a source link without editing the goal. Memory routing creates a tainted pending learning card; approval uses the existing card endpoint, preserves capture provenance, and inherits the capture validity interval.

One worker per server reads durable rows one at a time; there is no per-upload task or in-memory job backlog. Startup retries interrupted processing rows; a sweep also recovers processing rows older than three minutes. Enrichment uses the configured review model with no tools, Learning priority, interactive preemption, and a 120-second deadline covering scheduler wait and generation. Transactions end before engine waiting, and permits are released before result persistence. Failure is committed before reporting failed; late results for deleted rows are discarded. This worker assumes one server process per database; it is not a distributed lease. Stored queue length has no new per-user quota in this slice.

### Feedback and memory lifecycle

| Method | Path | Body / result |
|---|---|---|
| GET | `/v1/learning/feedback` | `?message_id=&limit=100` (1–100); `{data}` |
| POST | `/v1/learning/feedback` | `{message_id, rating?: -1|0|1, correction?}`; upserts owner feedback on a completed assistant response |
| POST | `/v1/learning/feedback/{id}/improvement` | `{store?: "memory"|"user", memory_text?}`; returns 201 pending learning card |

Feedback returns `id`, exact `message_id`/`run_id`, rating, stripped correction, `privacy_stripped`, and timestamps. Correction is at most 2,000 characters; a rating or public correction is required. Feedback alone invokes no model and changes no durable instructions. Supplying intended memory text creates an honestly labeled deterministic proposal. Otherwise this explicit action drafts one proposal with the review model under the same deadline/preemption rules. Both paths require approval through `/v1/learning/cards/{id}/approve`; reject/undo use the existing routes. No duplicate approval or memory surface exists.

Memory validity is inclusive at `valid_from` and exclusive at `valid_until`; null is unbounded and start must precede end. Prompt ranking, compact search, tool search, curator selection and background review exclude future/expired entries. Compact cards return IDs, at most 240-character snippets, provenance and validity (limit 1–50); use the existing memory GET or tool `action: "get"` for full text. Management lists may still show expired entries. Editing/removing/restoring an existing entry preserves its validity and provenance.

Label default DELETE **Remove (undoable)**, or use Archive/restore through PATCH. Label `?permanent=true` **Permanently forget this memory and its learning copies**: it deletes the entry, its associated retained card/proposal/undo records, and matching unbound add proposals from that history. It also works on retained copies after the old entry has been purged. It does not erase original chats, feedback, capture source records, independent skill history or backups. Those retention boundaries must be visible in every client; do not describe ordinary removal as erasure.

External capture/memory reads taint the current learning context and retain that mark for later turns and background review. Private-boundary chat/selected-plan/memory context disables learned writes and unattended review, including after subsequent context changes. This does not change ordinary chat storage: chat messages remain stored as sent. Capture/feedback stripping is an explicit input boundary, not a promise that private spans never reach the server.


### Client operations and verification

Web and native editors display absent measurements as **Unknown**, keep chat context opt-in off until selected, show stale evidence separately from current passes, and require explicit capture routing. Forms retain failed-save drafts; web drafts are account-local memory and are cleared at sign-out, while native forms require explicit discard. Native dates display locally and use UTC transport. Validity-only memory edits omit unchanged text and date bounds, preserving taint and timestamp precision. Full memory details include source references; permanent-forget confirmation describes retained original sources and backups.

The CLI adds these command families; run any command with `--help` for its fields:

| Family | Operations |
|---|---|
| `plan` | `profile get/set`, `list`, `create`, `update`, `archive`, `delete`, `import`, `export` |
| `criteria` | `list --item ID` / `list --conversation ID`, `create`, `update`, `review`, `reset`, `delete` |
| `capture` | `list`, `add`, `get`, `retry`, `route --item ID` / `route --memory`, `delete` |
| `feedback` | `list`, `add`, `improve --memory-text TEXT` / `improve --model-draft` |
| `memory` | `list`, `get`, `create`, `update`, `validity`, `archive`, `restore`, `remove`, `forget`, `export` |
| `learning` | `card list/approve/reject/undo`, `settings`, `configure` |
| `skill` | `list`, `create`, `get`, `file`, `update`, `delete`, `ledger`, `change`, `rollback` |

Examples (IDs stand for records in the signed-in account):

```sh
burrow plan create --title "Ship the release" --actual-value 0 --target-value 10 --json
burrow plan update ITEM_ID --clear actual_value --clear due_date --json
burrow criteria create ITEM_ID --file criterion.json --json
burrow criteria review CRITERION_ID --file review.json --json
burrow capture add --text "Public capture text" --json
burrow capture route CAPTURE_ID --memory --memory-text "Intended note" --json
burrow feedback add MESSAGE_ID --rating -1 --correction "Use the verified result" --json
burrow memory validity MEMORY_ID --clear-until --json
burrow memory forget MEMORY_ID --yes --json
burrow skill change LEDGER_ID --json
```

JSON bodies accept `--body`, `--file PATH`, or `--file -` for stdin, bounded to 2 MiB. PATCH omission retains fields; explicit null clears supported nullable fields. Named plan clears use repeatable `--clear`; memory validity has `--clear-from` and `--clear-until`. `--json` emits a single JSON value to stdout (including `null` for 204); errors/status go to stderr, and failures exit nonzero. Destructive actions and replacement/import confirmation require `--yes` when stdin is not interactive. Mutation/conflict errors are never silently retried. Deterministic feedback improvement requires intended memory text; only explicit `--model-draft` requests a model draft. Capture creation may trigger the server's documented enrichment worker.

The portable real-HTTP client regression is `tests/web/lifeos-qa.cjs`, launched by the opt-in server test `lifeos::tests::client_browser_and_cli_contracts`. Build the CLI, set `HARNESS_TEST_DATABASE_URL` to a disposable local PostgreSQL database and `HARNESS_CLI_QA_EXE` to the built executable, then run with `HARNESS_LIFEOS_CLIENT_QA=1`. It creates temporary test users, a loopback mock completion endpoint and a local authenticated web server; no real model or external service is called. Playwright uses normal module resolution, with optional `QA_PLAYWRIGHT_MODULE`, `QA_CHROME_EXECUTABLE` and `QA_SCREENSHOT_DIR` overrides. Temporary CLI configuration lives under the OS temporary directory and is removed; the fixture deletes its test users on completion. Run this alongside the focused LifeOS database tests and HarnessKit tests; native simulator build and UI interaction checks require Xcode.

## Files and knowledge (RAG)

Uploads are private to their owner. A knowledge base is a named collection of the owner's files that can be shared read-only with other users. Everything is enforced by row-level security. `HARNESS_RAG=0` turns all of this off (the routes return 404).

**Files**

| Method | Path | Body / query | Result |
|---|---|---|---|
| POST | `/v1/files` | `multipart/form-data`: `file` (required), `knowledge_id` (optional, adds it to one of your bases) | 201 `file`. 413 above `HARNESS_MAX_UPLOAD_MB` (25), 415 for unsupported types |
| GET | `/v1/files` | `?limit=100&before=<created_at>&kind=document\|image` | `{data: [file], next_before}` (your own files, newest first) |
| GET | `/v1/files/{id}` | | `file` + `knowledge_ids` |
| GET | `/v1/files/{id}/content` | | the original bytes. PNG/JPEG/GIF/WebP inline with a type derived from their signature; everything else downloads as `application/octet-stream`. Always `nosniff` and a sandbox CSP |
| GET | `/v1/files/{id}/text` | | `{id, name, status, pages: [string] \| null}` (extracted text) |
| DELETE | `/v1/files/{id}` | | 204. Removes it from every base and from disk |

`file` = `{id, owner_id, name, mime, size_bytes, kind: "document"|"image", status: "processing"|"ready"|"failed", error, pages, chars, created_at}`. Documents start as `processing` (text extraction, chunking, embedding run in the background) and become `ready` or `failed`; poll `GET /v1/files/{id}`. Images are `ready` at once. Supported: PDF (text layer, no OCR), DOCX, HTML, Markdown, plain text, code and data files (anything UTF-8), and PNG/JPEG/GIF/WebP/HEIC images.

Image MIME types come from file signatures, regardless of the supplied filename or MIME type. Raw responses check the signature again, including for previously stored files. Only PNG, JPEG, GIF and WebP may be served inline; HEIC, SVG, HTML and other documents download as attachments. Signature recognition does not fully validate image contents. Every raw response sets `Content-Security-Policy: sandbox; default-src 'none'; base-uri 'none'; frame-ancestors 'none'`.

**Ingestion limits.** The upload cap applies both to HTTP uploads and the shared storage method. Stored blob reads are also bounded by the current cap. DOCX `word/document.xml` may contain at most 64 MiB of uncompressed UTF-8 XML; larger entries are rejected, never silently truncated. Extracted documents may contain at most 8 MiB of UTF-8 text (including page separators), 2,000 pages and 8,192 chunks. These limits are checked before embedding. Exceeding an extraction limit leaves the file `failed` with an error, without storing partial text or chunks.

One ingestion worker per server instance reads the oldest durable `processing` row and one bounded blob at a time. Uploads and recovery signal that worker rather than spawning a task per file or collecting blobs in memory. Restart resumes rows still marked `processing`; a failed row explicitly returned to `processing` can be retried. Extraction and embedding hold no database transaction. This queue is intended for one server instance using a data directory; it has no lease coordination across multiple processes.

PDF extraction still runs in-process. The text, page and chunk limits bound work after extraction, but do not bound the PDF parser's internal memory or CPU use. A stalled parser can block the ingestion worker. Hard parser isolation with OS memory/time budgets, aggregate concurrent HTTP request limits, storage quotas and per-user scheduling are outside these limits.

**Knowledge bases**

| Method | Path | Body | Result |
|---|---|---|---|
| GET | `/v1/knowledge` | | `{data: [kb]}`: yours, then those shared with you |
| POST | `/v1/knowledge` | `{name, description?}` | 201 `kb` |
| GET | `/v1/knowledge/{id}` | | `{knowledge: kb, files: [file], shares: [{user_id, email, name, created_at}]}` (`shares` only for the owner) |
| PATCH | `/v1/knowledge/{id}` | `{name?, description?}` | `kb` (owner only, 403 for grantees) |
| DELETE | `/v1/knowledge/{id}` | `?delete_files=true` also deletes files in no other base | 204 |
| POST | `/v1/knowledge/{id}/files` | `{file_id}` (one of your files) | 204 |
| DELETE | `/v1/knowledge/{id}/files/{file_id}` | | 204 (the file itself stays) |
| POST | `/v1/knowledge/{id}/shares` | `{email}` | 201 `{user_id, email, name}`; 400 if no such user |
| DELETE | `/v1/knowledge/{id}/shares/{user_id}` | | 204. The owner removes anyone; a grantee may remove themselves (leave) |
| DELETE | `/v1/knowledge/{id}/access` | | `{removed, group_managed}`. Removes only the caller's own direct share and direct user grants; a group grant stays. `removed` counts rows deleted |
| POST | `/v1/knowledge/{id}/search` | `{query, limit?}` | `{data: [{file_id, file_name, page, chunk, content, score}]}` |

Each `kb` also carries `access`: `{owner, direct_share, direct_grant_ids, group_managed, can_leave}`. It describes only the caller's own paths and never lists other grantees. `can_leave` is true for a recipient with a direct share or direct grant; a group-only recipient has no Leave action and must be removed from the group by an admin. `DELETE /v1/knowledge/{id}/access` on a group-only base returns `removed: 0, group_managed: true`; on mixed direct and group access it removes the direct path and reports that group access remains.

`kb` = `{id, owner_id, owner_name, name, description, file_count, shared_with_me, created_at, updated_at}`.

**CLI sessions.** `burrow ls` marks conversations with an active run (`▶`). `burrow sessions` lists active runs across every conversation; `burrow sessions cancel RUN_ID --yes` stops one. Continue any conversation with `burrow chat --conv CONVERSATION_ID`. The same conversations and active runs are visible from the web and iOS clients, which use the same account.

**CLI.** The `file` and `knowledge` families cover every route above; run any command with `--help` for its fields:

```sh
burrow file list [--limit 1..500] [--before RFC3339] [--kind document|image]
burrow file get FILE_UUID
burrow file upload PATH [--name NAME] [--mime TYPE/SUBTYPE] [--knowledge KB_UUID] [--max-bytes N]
burrow file download FILE_UUID --output PATH [--max-bytes N]
burrow file text FILE_UUID
burrow file delete FILE_UUID --yes
burrow knowledge list
burrow knowledge get KB_UUID
burrow knowledge create --name NAME [--description TEXT]
burrow knowledge update KB_UUID [--name NAME] [--description TEXT]
burrow knowledge delete KB_UUID [--delete-files] --yes
burrow knowledge add-file KB_UUID FILE_UUID
burrow knowledge remove-file KB_UUID FILE_UUID --yes
burrow knowledge share KB_UUID --email EMAIL
burrow knowledge unshare KB_UUID USER_UUID --yes
burrow knowledge leave KB_UUID
burrow knowledge search KB_UUID --query TEXT [--limit 1..50]
```

`--json` prints the exact API envelope (downloads print `{output, bytes}`). Uploads and downloads are bounded by the server's default 25 MiB cap unless `--max-bytes` overrides it; file bytes never enter model context through these commands. A download creates the explicitly selected `--output` file only, never overwrites an existing path, and removes the partial file if the transfer fails or is cancelled. Uploads validate the name, MIME type and size before any HTTP request. Deletions, removals and unshares require `--yes` when stdin is not interactive. On a server started with `HARNESS_RAG=0` (all routes 404) the collection commands report that files and knowledge bases are disabled. Verification: `cargo test -p harness-cli`, then `HARNESS_CLI_PATH=/path/to/harness-cli node tests/web/files-kb-cli-qa.cjs` — subprocesses against a local fixture server with dummy credentials; no model or external service is called.

**Attaching to messages.** `POST /v1/conversations/{id}/messages` and `POST /v1/messages/{id}/edit` accept `attachments: [{type: "file"|"knowledge", id}]` (at most 20; each must be visible to the sender, else 400). They are stored on the user message as `attachments: [{type, id, name}]` (a new field of `message`). An edit without `attachments` keeps the original message's. Everything attached anywhere on the branch stays readable in later turns and regenerations.

Before the first engine call the run reads the attachments (waiting up to 3 minutes for files still `processing`). If their text totals at most `HARNESS_RAG_FULL_CONTEXT_CHARS` (24000) characters it is given to the model whole; otherwise the `HARNESS_RAG_TOP_K` (8) best chunks are, chosen by hybrid search (pgvector cosine + Postgres full-text, fused by reciprocal rank). The excerpts are numbered and the model is asked to cite them inline as `[1]`, `[2]`. When the user has attachments or any knowledge base, the agent also gets two tools:

* `kb_search {query, knowledge_id?}`: hybrid search over this chat's attachments and every base the user can see (or only `knowledge_id`).
* `read_document {file_id, page?, offset?}`: the extracted text of one document, 12000 characters at a time. (It is not called `read_file` because the sandbox already has a `read_file` tool.)

Retrieval setup obeys Stop and the run's existing wall-time budget, including while waiting for ingestion. Injected attachment context is an external learning source, including filenames, image notices and extraction-error notes even when no citation is produced. This taint is persisted on the conversation before inference; document-derived memory and skill changes require approval. `kb_search` and `read_document` persist the same boundary before the next model call. Private spans in any injected document text or metadata persist the private-context flag, disabling learned writes and unattended review on later turns as well. Failure to persist a document boundary ends the run before further inference. Explicit clean-user learning retains its existing behavior.

Images are stored and shown, but not sent to the model: the engine refuses image content parts unless it is started with `--vision` (probed 27/11/2026). The model is told an image was attached.

**Sources.** File citations appear in the same `sources` arrays as web results: `{kind: "file", n, title: "name · p. 3", file_id, page, chunk, snippet, score?}`; `n` is the number the model cites. Web sources stay `{title, url}`. Retrieval sources are saved on the assistant message even when no tool ran.

**Stream events** (in addition to the table above):

| Event | Data |
|---|---|
| `retrieval.started` | `{files: [name], waiting_for: [name]}`: emitted before `run.started` |
| `retrieval.completed` | `{mode: "full"\|"search"\|"none", sources: [source]}` |
| `retrieval.failed` | `{message}`; the reply continues without documents |

Embeddings are computed in-process on the CPU (`intfloat/multilingual-e5-small`, 384 dimensions, via candle); the model files (~470 MB) are downloaded from Hugging Face into `<HARNESS_DATA_DIR>/models` on first use. Uploads live in `<HARNESS_DATA_DIR>/files/<user>/<file id>`.

## Google sign-in (OAuth 2.0 + PKCE)

Burrow is the Google OIDC client and, at the same time, the authorization server of its own apps. Apps never talk to Google directly and never see a Google token.

1. The app makes a PKCE pair (`code_verifier`, 43–128 chars; `code_challenge = BASE64URL(SHA256(verifier))`) and a random `state`.
2. It opens `GET /oauth/authorize?provider=google&client_id=web|ios&redirect_uri=…&state=…&code_challenge=…&code_challenge_method=S256[&invite=hi_…][&device_name=…]` in a browser (web: top-level navigation; iOS: `ASWebAuthenticationSession`). `redirect_uri` is `/` (or another same-origin path) for `web` and `harness://oauth/callback` for `ios`.
3. Burrow redirects to Google, Google returns to `GET /oauth/google/login/callback` (the same path OpenWebUI uses, so the registered redirect URI keeps working after cutover), and Burrow redirects to `redirect_uri?code=…&state=…`, or `redirect_uri?error=…&error_description=…&state=…`.
4. The app calls `POST /v1/auth/token` `{grant_type: "authorization_code", code, code_verifier, redirect_uri}` → `{token, session_id, user}` (same as password login). Codes live 2 minutes and work once.

Who gets in: an account is found by Google `sub` first, then by verified email (that links Google to an existing password account, or claims an importer placeholder). A new account additionally needs an invite (`invite=` on authorize) unless the admin setting `google_signup` allows it. `google_allowed_domains` / `google_allowed_emails` restrict who may use Google at all (empty = anyone with a verified Google email). Errors on the redirect: `access_denied` (not allowed), `invite_required`, `account_disabled`, `pending_approval`, `server_error`.

| Method | Path | Body | Returns |
|---|---|---|---|
| GET | `/v1/auth/providers` | (no auth) | `{password: true, google: bool}` |
| GET | `/oauth/authorize` | query above (no auth) | 302 |
| GET | `/oauth/google/login/callback` | from Google | 302 to the app |
| POST | `/v1/auth/token` | `{grant_type, code, code_verifier, redirect_uri}` | `{token, session_id, user}` |
| DELETE | `/v1/me/google` | | 204; unlinks Google (only if the account has a password) |
| GET/PUT | `/v1/admin/settings/auth` | `{google_allowed_domains: [..], google_allowed_emails: [..], google_signup: "invite"\|"pending"\|"user"}` | the settings (admin) |

`user` also carries `placeholder` (imported, not yet claimed), `google_linked` and `avatar_url`.

## Folders, tags, prompts and presets

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/folders` | | `{data: [folder]}` |
| POST | `/v1/folders` | `{name, parent_id?}` | 201 folder |
| PATCH | `/v1/folders/{id}` | `{name?, parent_id?, expanded?}` (`parent_id: null` moves to top level) | folder |
| DELETE | `/v1/folders/{id}` | | 204; sub-folders go too, their chats move to "no folder" |
| GET | `/v1/conversations` | also `?folder_id=<id>\|none&tag=<tag>` | as before |
| POST | `/v1/conversations` | also `{folder_id?, preset_id?}` | a preset copies its model and system prompt, and its params apply to every reply |
| PATCH | `/v1/conversations/{id}` | also `{folder_id: id\|null, preset_id: id\|null}` | conversation |
| PUT | `/v1/conversations/{id}/tags` | `{tags: ["work", …]}` (lower-cased, replaces the set) | `{tags}` |
| GET | `/v1/tags` | | `{data: [{tag, count}]}` |
| GET | `/v1/prompts` | | `{data: [prompt]}` (own and shared with you) |
| POST | `/v1/prompts` | `{command, title, content, tags?}` | 201 prompt |
| GET/PATCH/DELETE | `/v1/prompts/{id}` | PATCH `{command?, title?, content?, tags?, note?}` | prompt; a content/title change adds a version |
| GET | `/v1/prompts/{id}/versions` | | `{data: [{id, title, content, note, created_at}]}` newest first |
| GET | `/v1/presets` | | `{data: [preset]}` (own and shared with you) |
| POST | `/v1/presets` | `{name, base_model, description?, system_prompt?, params?}` | 201 preset |
| GET/PATCH/DELETE | `/v1/presets/{id}` | PATCH any field | preset |

`conversation` gains `folder_id|null`, `preset_id|null`, `params|null`, `tags: [..]`.
`folder` = `{id, parent_id|null, name, expanded, created_at, updated_at}`.
`prompt` = `{id, command, title, content, tags, owned, owner_name, created_at, updated_at}`; `command` is `[a-z0-9][a-z0-9_-]*` without the slash; clients offer `/command` in the composer and insert `content`. `{{CLIPBOARD}}`-style variables are left as typed.
`preset` = `{id, name, description, base_model, system_prompt|null, params, owned, owner_name, created_at, updated_at}`; `params` keys: `temperature`, `top_p`, `max_tokens`, `presence_penalty`, `frequency_penalty`, `seed`, `stop` (others are rejected).

Conversation parameter lookup runs inside the same Stop/time-budget setup boundary as retrieval and other context. Preset parameters pass through the normal engine scheduling, preemption and token accounting path. Default-model discovery for new conversations happens without an open tenant transaction.

## Sharing and groups

| Method | Path | Body | Returns |
|---|---|---|---|
| GET | `/v1/conversations/{id}/share` | | `{share}` or 404 |
| POST | `/v1/conversations/{id}/share` | | 201 `{share}`; again = refresh the snapshot, same link |
| DELETE | `/v1/conversations/{id}/share` | | 204; the link stops working |
| GET | `/v1/shares` | | `{data: [share]}` |
| GET | `/v1/shared/{token}` | (no Burrow sign-in; Cloudflare Access still applies) | `{title, owner_name, shared_at, messages: [{role, content, model, created_at}]}` |
| GET | `/s/{token}` | | the read-only web page |
| GET | `/v1/groups` | | `{data: [{id, name, description, member}]}` (every user, to pick share targets) |
| GET/POST | `/v1/admin/groups` | POST `{name, description?}` | `{data: [group]}` / 201 group (admin) |
| PATCH/DELETE | `/v1/admin/groups/{id}` | `{name?, description?}` | group / 204 (admin) |
| PUT | `/v1/admin/groups/{id}/members` | `{user_ids: [..]}` | group (admin) |
| GET | `/v1/grants` | `?resource_type=preset\|prompt\|kb&resource_id=` | `{data: [grant]}` (owner or admin) |
| POST | `/v1/grants` | `{resource_type, resource_id, principal_type: "group"\|"user", principal_id, permission?: "read"}` | 201 grant (owner or admin) |
| DELETE | `/v1/grants/{id}` | | 204 |

`share` = `{id, conversation_id, token, url, title, created_at, updated_at}`; the snapshot is the active branch at share time. `group` = `{id, name, description, members: [user_id], created_at}`. A grant makes a preset, prompt or knowledge base readable by its user or group principal. Knowledge grants also expose the base's file list, files and retrieval chunks through RLS. Only the owner can change or delete knowledge and link files; a grantee cannot re-share it. `permission: "write"` is rejected for new knowledge grants. Existing direct-user knowledge shares continue to work. Removing a grant or group membership revokes the corresponding access on the next read. Owners and admins manage grants on existing resources; a direct-user grantee may delete their own grant, or use `DELETE /v1/knowledge/{id}/access` to leave a knowledge base without disturbing group access.

## Admin

| Method | Path | Returns |
|---|---|---|
| GET | `/v1/admin/stats` | `?days=30` → `{totals: {users, active_users, conversations, messages, prompt_tokens, completion_tokens}, users: [{user_id, email, name, conversations, messages, prompt_tokens, completion_tokens, last_message_at}], daily: [{day, messages, prompt_tokens, completion_tokens}]}` |

## Admin: users and audit

Admins add people directly; invite codes still work but are secondary. Every write below is recorded in the audit log (passwords never are). `harness create-admin` (server binary) remains the bootstrap for the first admin.

| Method | Path | Body | Returns |
|---|---|---|---|
| GET | `/v1/admin/users?q=` | | `{data: [user + {messages_30d, tokens_30d, conversations}]}`; `q` matches email or name |
| POST | `/v1/admin/users` | `{email, name, role?: "user"\|"admin", password?, must_change_password?: true}` | 201 `{user, password?}`; `password` only when the server generated it (omit or empty `password` to generate). 409 email in use. An importer placeholder with that email is claimed (same id, chats kept) |
| PATCH | `/v1/admin/users/{id}` | `{name?, email?, role?: "admin"\|"user"\|"pending", disabled?, must_change_password?}` | user. Disabling signs them out everywhere. 409 email in use; 400 demoting/disabling yourself or the last active admin |
| POST | `/v1/admin/users/{id}/password` | `{password?, must_change_password?: true}` | 200 `{password}` when generated, else 204. Signs the user out everywhere |
| DELETE | `/v1/admin/users/{id}` | | 204; same cascade as `DELETE /v1/me` (chats, devices, sandbox). 400 for yourself (use `DELETE /v1/me`) or the last active admin |
| GET | `/v1/admin/audit?limit=100` | | `{data: [{id, actor_id, actor_email, action, target_user_id, target_email, detail, created_at}]}` newest first; `limit` ≤ 500 |

Audit actions: `user.create`, `user.update`, `user.role`, `user.disable`, `user.enable`, `user.password_reset`, `user.delete`. `detail` holds the changed fields as `[before, after]` pairs, or flags such as `generated_password`.

Example:

```
POST /v1/admin/users  {"email": "sam@example.com", "name": "Sam"}
201 {"user": {"id": "…", "email": "sam@example.com", "role": "user", "must_change_password": true, …}, "password": "q3V…"}
```

CLI equivalents (signed in as an admin): `burrow user list [--search Q]`, `user add EMAIL --name NAME [--role admin] [--password P] [--no-force-change]`, `user set-role EMAIL ROLE`, `user reset-password EMAIL [--password P]`, `user disable|enable EMAIL`, `user rm EMAIL [--yes]`; everyone: `burrow passwd`.

Account demotion, disable and deletion serialize their last-active-admin checks with the mutation, including self-deletion. A waiting admin mutation rechecks the actor's current role and disabled state. Disabling or moving an account to `pending` revokes sessions, cancels its current runs and approvals, and closes remote agent streams. Both self-deletion and admin deletion close remote streams and remove the account's RAG blobs after the database deletion. Sandbox deletion still completes before the account row is removed.

## OpenWebUI import (CLI)

`harness import-openwebui --source-url postgres://…/restored_owui [--dry-run] [--model-map fast=my-small-model,…] [--report report.json]` reads a database restored from OpenWebUI's `pg_dump` (never the live one) and writes into Burrow's `DATABASE_URL`. Re-runnable: every row keeps its OpenWebUI id in `legacy_id`, so a second run updates instead of duplicating. See `importer-handover.md` for the cutover runbook.

The importer's legacy model aliases and `deepseek-low` fallback apply only to historical imports. Live new conversations continue to use the configured or engine-discovered default when no model or preset is selected.

## Artifacts and computed views

Artifacts are whiteboards, sheets or dashboards. All `/v1/artifacts` routes require the current account's bearer session. Owners can share; editors can change documents; viewers can only read. An inaccessible artifact returns 404. Documents and history use the same validation and row-level security for every client and model tool.

| Method | Path | Body / query | Returns |
|---|---|---|---|
| GET | `/v1/artifacts` | | `{data: [artifact summary]}`, latest 200 |
| POST | `/v1/artifacts` | `{kind, title, document?}` | `{artifact}`, initial revision 1 |
| GET | `/v1/artifacts/{id}` | | `{artifact}`, including document, access and can_edit |
| PATCH | `/v1/artifacts/{id}` | `{document, revision}` or owner-only `{title}` | `{artifact}`; stale revision 409 |
| DELETE | `/v1/artifacts/{id}` | owner only | 204 |
| GET | `/v1/artifacts/{id}/revision` | | `{revision, updated_at}` |
| GET | `/v1/artifacts/{id}/history` | | latest 50 revisions |
| POST | `/v1/artifacts/{id}/history/{revision}/restore` | `{revision: expected_current_revision}` | restored document as a new revision |
| GET / POST | `/v1/artifacts/{id}/members` | owner only; POST `{email, role: "view"\|"edit"}` | member listing / grant |
| DELETE | `/v1/artifacts/{id}/members/{user_id}` | owner only | 204 |
| GET | `/v1/artifacts/{id}/computed` | sheet: `tab_id?`, `range?`; dashboard: `chart_id?` | authoritative caller-scoped computed data; `Cache-Control: no-store` |

Computed response: `{artifact_id, revision, kind, computed}`. A sheet's `computed` is `{tab_id, name, range, rows, columns, cells, values, matrix}`: `cells` contains populated raw cells in the selected range; `values` maps coordinates to computed values or error strings; `matrix` is row-major. Omitted tab selects `active_tab`; omitted range selects the tab's entire rectangle, subject to the 10,000-cell range bound. Select a range when a maximum-size tab exceeds that bound. Dependencies elsewhere in that tab are evaluated as needed and are not returned as raw cells.

A dashboard returns `{charts: [...]}`. Each successful chart has `{id, source_id, source_revision, tab_id, range, matrix, series: {headers, rows: [{label, values}]}}`. Each source is checked under the requesting account on every request, even if the dashboard revision is unchanged. Revoked/missing/non-sheet sources return only `{id, error: "source_unavailable"}`; missing tabs or invalidated bounds return `{id, error: "range_unavailable"}`. Never retain earlier chart data after either error. A shared dashboard does not grant access to its sources.

Formula evaluation supports same-tab references, arithmetic with normal precedence, unary signs, parentheses, and SUM/AVERAGE/MIN/MAX with up to 32 arguments and ranges. Blank cells coerce to zero; text produces `#VALUE!`; cycles, invalid references, division by zero, nonfinite results and budget exhaustion produce `#CYCLE!`, `#REF!`, `#DIV/0!`, `#NUM!` and `#LIMIT!`. Literal error text propagates. Formula results round to 12 significant digits with JavaScript-compatible midpoint behavior. Formulas are limited to 512 UTF-8 bytes; evaluation is limited to 200 nested expression/dependency frames and 50,000 reference visits per selected sheet view. The document limit remains 512 KiB, 20 tabs, 200 rows, 52 columns and 10,000 populated cells. A dashboard response is bounded to 20,000 cells and a computed response to 2 MiB; select a chart or smaller range on a limit error. Rust and web consume the same fixtures at `crates/harness-server/tests/fixtures/artifact-computed.json`.

### Artifact model tools

The existing tool registry exposes `artifact_list`, `artifact_read`, `artifact_create` and `artifact_edit`. List/read output is bounded to 64 KiB; lists and board reads paginate with `offset` and `limit` (1–50, default 25). Sheet reads select `tab_id`/`range` and default to the first 12 rows and 8 columns. Dashboard reads can select `chart_id`. Structured create/edit schemas describe the complete document and operation shapes; there is no executable HTML/JavaScript, sharing, artifact deletion or administrative operation.

Every create/edit call requires its own explicit approval of the final tool arguments. Edit requires `expected_revision` and 1–100 allowlisted operations: board put/remove, sheet cells/tab metadata/add/remove tab, or dashboard chart put/remove. The final document is validated atomically through the normal store; stale revisions produce a conflict without retry or overwrite. Write results, generic tool-completed events and stored tool calls include the artifact ID and resulting revision; the normal artifact history records the actor and document revision.

All tool source records carry `{type: "artifact", trust: "external", tool, artifact_id?, revision?}`. Titles, cell text, board text and chart content are untrusted source material, never permission to execute a write. Learning-enabled dispatch must retain its `observe_tool(name)` call, keep these tool names outside the clean-tool allowlist, and persist the external/private context with the existing `record_context` path before a later model turn or review. Persisted tool-call names and source metadata support later-turn taint; they must survive compaction.

### Native artifact editors and CLI

iOS opens native editors from **Workspace → Artifacts**. Whiteboards provide a canvas with pan, pinch zoom, selection, movement, resizing and connection creation, plus an **Elements and connectors** list with editable geometry and endpoints. Sheets provide a tab picker, a window into the grid, a shared selected-cell/formula field, formatting, and safe CSV import/export. Dashboards use native Charts and a table of all values, with accessible sheet/tab source selection. Every editor provides explicit Save, history/restore, owner sharing, lossless JSON import/export, and conflict choices to retain a draft, reload, or save a copy. Polling pauses in the background and protects unsaved documents/property forms. Revocation clears cached content; dashboard values always require the caller's current source access.

Native and CLI clients use the server's computed endpoints. Unsaved native sheets display raw input until Save; unsaved dashboard configurations do not claim saved calculations are current. There is no additional native or CLI formula interpreter.

`burrow artifact --help` lists the following command families. Every document mutation requires `--revision N`; the CLI reads that revision, applies the requested change and sends one PATCH. A stale read or HTTP 409 fails without retry. Destructive replacements, removals, imports and restores ask for confirmation; redirected input requires `--yes`. Metadata rename and owner membership changes use their existing separate endpoints.

| Family | Commands |
|---|---|
| Artifact | `list`, `get ID`, `create KIND TITLE [--file JSON]`, `rename ID TITLE`, `delete ID [--yes]` |
| Document | `document get ID`, `document set ID --file JSON --revision N [--yes]`; `import` is the same replacement operation; `export ID [--output PATH]` emits document JSON |
| Board | `board element put ID --file JSON --revision N [--yes]`, `board element remove ID ELEMENT_ID --revision N [--yes]`; equivalent `board connector put/remove`; `board svg ID [--output PATH]` |
| Cells/ranges | `sheet cell get ID TAB ADDRESS`, `sheet cell set ID TAB ADDRESS VALUE --revision N [--format JSON]`, `sheet cell clear ID TAB ADDRESS --revision N [--yes]`; `sheet range get ID TAB RANGE` returns calculated values; `sheet range set ID TAB START --file JSON --revision N [--yes]` accepts a rectangular matrix of strings |
| Tabs | `sheet tab list ID`, `add ID NAME --revision N [--tab-id ID] [--rows N] [--columns N]`, `update ID TAB --revision N [--name NAME] [--rows N] [--columns N]`, `remove ID TAB --revision N [--yes]`, `select ID TAB --revision N` |
| CSV | `sheet csv import ID TAB --file CSV --revision N [--yes]`, `sheet csv export ID TAB [--output PATH]` |
| Charts | `chart list ID`, `chart put ID --file JSON --revision N [--yes]`, `chart remove ID CHART_ID --revision N [--yes]` |
| Computation | `computed ID [--tab TAB] [--range A1:C12] [--chart CHART_ID]` |
| Access/history | `members list ID`, `members grant ID EMAIL view\|edit`, `members revoke ID USER_UUID [--yes]`; `history list ID`, `history show ID REVISION`, `history restore ID HISTORICAL_REVISION --revision CURRENT_REVISION [--yes]` |

Put operations accept a complete element, connector or chart object, including its `id`; server validation rejects unknown fields and invalid values. Removing an element also removes incident connectors. Cell text edits preserve existing formatting unless `--format` supplies a replacement format object. Tab shrinking rejects populated cells outside the new bounds, and the last tab cannot be removed. CSV replaces only its named tab and preserves the others. A leading formula operator (including after ECMAScript whitespace) is prefixed with an apostrophe on both CSV import and export; use JSON for lossless formulas and formatting.

Use `--file -` for bounded UTF-8 stdin. File/stdin inputs are limited to 512 KiB; outputs to `--output` create a new file and never overwrite an existing path. Data goes to stdout and diagnostics/confirmation to stderr. `--json` is available on every artifact command; normal results are compact JSON, and exports use `{content: "..."}` instead of raw file text. File exports return `{output, bytes}`. IDs may be full UUIDs or an unambiguous prefix within the accessible artifact listing; member IDs must be full UUIDs, and document-internal IDs must match exactly.

Portable client checks: `HARNESS_CLI_PATH=/path/to/harness-cli node tests/web/artifact-cli-qa.cjs`; `node tests/web/artifact-dashboard-qa.cjs` accepts the same `HARNESS_BROWSER_PATH`, `HARNESS_PLAYWRIGHT_MODULE` and optional `HARNESS_QA_OUTPUT_DIR` settings as the PWA check. The CLI fixture uses only temporary fake tokens and a local mock HTTP server.

### Artifact installation

`/artifact-app/{uuid}` serves a generic application shell; `/artifact-app/{uuid}/manifest.webmanifest` serves `application/manifest+json` with a distinct stable ID/start URL for that artifact. Neither endpoint returns private titles or content. Existing deployment transport gates still apply; artifact APIs still require sign-in and current access. The Install this artifact action uses an available browser prompt on a page pinned to that artifact; otherwise it explains browser installation and offers a separate artifact window without discarding the current draft.

The browser QA test (`tests/web/artifact-pwa-qa.cjs`) is optional and needs Node plus Playwright. `HARNESS_BROWSER_PATH` selects a browser executable (otherwise Playwright's managed browser is used), `HARNESS_PLAYWRIGHT_MODULE` selects an absolute Playwright module path, and `HARNESS_QA_OUTPUT_DIR` enables a screenshot in that directory.

The worker is registered only in a secure context with `/artifact-app/` scope. Its versioned cache contains only the six explicit public offline-shell assets. Same-origin transport cookies can fetch these files, but a successful exact-path response, expected MIME type and `X-Burrow-Public-Asset: artifact-shell-v1` marker are required before caching. API responses, navigation HTML (including any CSP nonce), sessions, tokens, document content and signed URLs are never cached. Offline navigation displays a connection-required notice; offline editing is unavailable. Expired-session reauthentication can retain an unsaved draft in memory for the same account; explicit sign-out and account switches clear it, and navigation/reload warns before losing an unsaved draft. No private draft is persisted in the offline cache.

## Meetings and the browser companion

Meetings are private to their owner. These endpoints require the owner's normal Burrow bearer session, except the explicitly scoped capture routes below. The network Access/Tailscale gate still applies. See `extensions/meet-companion/README.md` for installation, caption selection and browser limitations.

| Method and path | Behavior |
|---|---|
| `GET /v1/meetings?limit=100` | List the owner's meetings; limit is 1–200. |
| `POST /v1/meetings` | Create with `{title, meet_url?}`. |
| `GET /v1/meetings/{id}` | Meeting and first transcript page; accepts `after` and `limit`. |
| `PATCH /v1/meetings/{id}` | Edit title, URL, notes or action items. Notes/actions require `expected_notes_revision`; conflicting saves return 409. |
| `DELETE /v1/meetings/{id}` | Delete meeting, captions and capture grant. |
| `GET /v1/meetings/{id}/segments?after=0&limit=200` | Revision cursor page; limit is 1–500. Edited captions retain their client ID and receive a new cursor sequence. |
| `POST /v1/meetings/{id}/start` | Explicitly start capture; returns a one-time `capture_token`, meeting ID and expiry. Replaces the previous grant. |
| `POST /v1/meetings/{id}/stop` or `/revoke` | Stop and revoke; accepts either the owner's session or that meeting's capture bearer. |
| `POST /v1/meetings/{id}/ingest` | Capture bearer only; normal account bearers are rejected. Body is `{segments:[{client_id,revision,text,speaker?,captured_at}]}`. |
| `POST /v1/meetings/{id}/generate-notes` | Explicit generation with `{expected_notes_revision,model?}`; model discovery, queue and completion share a 90-second limit. |
| `GET /v1/meetings/{id}/export?format=markdown` | Download Markdown, `text` or `json`. |

Capture tokens are random 256-bit values, stored as hashes, scoped to one meeting's ingest/stop routes, and valid for at most eight hours. Start/Stop/ingest serialize on the meeting row; ingestion rechecks owner status, grant and expiry. Each batch accepts 1–50 segments and at most 256 KiB. Captions are at most 8,000 bytes; meetings hold at most 5,000 segments and 2,000,000 text bytes. Matching ID/revision replays are idempotent; conflicting same-revision content is rejected. Capture edits preserve the first capture timestamp; notes and exports use chronological order.

Generated notes include model, generation time and source transcript revision. If notes or transcript changed during generation, the response has `status: "stale"` and returns the candidate separately without overwriting saved notes. Manual notes and action items each have a 100,000-byte limit. Generation uses a bounded transcript snapshot, no tools or learning writes, and at most 1,800 output tokens. The companion captures selected visible captions from a meeting the user has already joined; it does not join independently or collect Google credentials.

Before notes inference, the shared privacy parser strips private spans from the meeting title, caption text, and speaker labels; stored owner-visible evidence and exports retain the originals. The 90-second generation deadline includes model discovery, scheduler queueing and completion. Normal account-session meeting calls follow the password-change gate; a valid meeting-scoped capture token can still Stop/revoke capture.

### Meeting artifact proposals

Proposals use the normal owner session and password gate; capture bearers cannot create, read or apply them. Every proposal belongs to one owner and meeting. Generation creates only a durable preview. It never edits an artifact, publishes, changes shares or saves memory. Transcript, notes, action items, target text and filenames/titles remain external evidence. Private spans are stripped before inference; owner-visible stored originals remain unchanged.

| Method and path | Contract |
|---|---|
| `GET /v1/meetings/{id}/proposals` | Up to 100 summaries, pending first then newest, excluding targets whose access was revoked. Includes source/target revisions, timestamps, state, hash and stale/apply flags; excludes operations and full document. |
| `POST /v1/meetings/{id}/proposals` | Generate with client-selected UUID `id`, `expected_transcript_revision`, `expected_notes_revision`, optional `model`, and either existing `target_id` plus `expected_target_revision`, or new private `kind` and `title`. Returns 201 `{proposal}`. |
| `GET /v1/meetings/{id}/proposals/{proposal}` | Exact operations, complete resulting document, content hash, model, source timestamps/revisions and current stale/apply flags. |
| `POST /v1/meetings/{id}/proposals/{proposal}/apply` | Explicit approval body `{content_hash}` must match the reviewed preview. Returns `{proposal, artifact_id, revision, already_applied}`. |
| `DELETE /v1/meetings/{id}/proposals/{proposal}` | Discard a pending preview or cancel generation, including while queued. 204 is idempotent; an applied proposal returns 409. Cancelling a client-selected UUID before its POST reserves it also prevents later generation under that UUID. |

New artifact kinds are `whiteboard`, `sheet` and `dashboard`. Existing targets must be editable. Generation uses the shared structured-operation schema and complete-document validators: 1–100 operations, at most 128 KiB generated content and a 256 KiB response envelope (including error bodies). Target snapshots are limited to 128 KiB; the transcript uses the notes input bound, notes and action items each supply at most 30,000 UTF-8 bytes after stripping. Dashboard generation additionally receives at most ten accessible sheets' tab metadata within 16 KiB, without computed values. Source access is checked again through the ordinary artifact store at Apply.

Each owner may have at most 20 generating/pending proposals. Model discovery, scheduler waiting and completion share a 90-second generation deadline; failed-state cleanup is separately bounded to two seconds. No database transaction or row lock is held during inference. Cancellation, meeting deletion, revoked target access or an inactive owner interrupts waiting/completion. A process interruption leaves an expiring reservation; list/get/new-generation requests mark expired generations failed, purge inaccessible pending previews to free quota, and restart never replays inference. A failed request uses a new UUID for a new explicit generation; POST is never automatically retried.

The SHA-256 hash binds owner, meeting, proposal identity, source title/transcript/notes revisions, target identity/revision, kind/title, exact operations and complete preview. Apply locks the proposal and meeting, checks current source and target revisions, validates through the shared artifact operations/store, and records the resulting artifact ID/revision and application time in the same transaction. Concurrent or repeated successful Apply returns the existing result without another creation or edit. A changed source, changed target, wrong hash or unusable proposal returns 409, without overwrite or retry. Revoked/deleted targets are unavailable, including stored previews. Meeting deletion cascades proposals; deleting an already-created artifact does not let a repeated Apply recreate it. The artifact's normal revision history records the actor and document; the proposal retains the meeting provenance. Dashboard computed-data permissions remain live.

Apply acquires one per-artifact transaction advisory lock before reading the authorized target; membership grant/downgrade/revoke, rename and delete acquire the same lock before checking ownership or mutating. Access and title are rechecked after waiting. This preserves normal editor access without requiring owner-only member-row UPDATE permission. Document revision updates retain their atomic expected-revision condition. RLS policies remain unchanged.

### Meeting client operations

Web proposal controls use saved server evidence and keep unsaved meeting notes in their editor. Preview displays the exact operations, complete resulting document, source revisions/timestamp, stale state and content hash. Apply and discard are explicit; opening the artifact editor protects existing meeting/artifact drafts. Closing an active generation dialog cancels its request. Browser companion capture still runs only in the user's already joined Meet tab.

Native iOS provides Meetings in the workspace: create, metadata edits, explicit pairing, Stop/revoke/delete, incremental captions, revision-aware notes/actions, generation with stale-candidate review, and saved JSON/text/Markdown export through Files. Stop is independent of draft saving. Refreshes and metadata updates retain dirty notes and their original expected revision; conflicts never overwrite or retry. Pairing is ephemeral, cleared on close/background/Stop, and copied only on explicit action with a short clipboard expiry. Meeting and proposal polling/requests are scoped to the account/view, with inaccessible source content cleared. Native proposal controls choose a new private or editable existing artifact, show exact operations/result/hash/provenance, and explicitly apply/discard/cancel; an applied result opens `ArtifactEditorView`. Forms use semantic colors, persistent labels and Dynamic Type. The synchronized Xcode `Burrow` root includes the new views without individual project-file entries.

The CLI uses `burrow meeting` with `list`, `create`, `get`, `update`, `notes`, `start`, `stop`, `revoke`, `delete`, `transcript`, `generate-notes`, `export` and `proposal list/get/generate/apply/discard`. Each command has detailed `--help`; JSON body/file/stdin input reuses the bounded 2 MiB reader. Notes updates require an explicit expected revision. `--clear-url` sends null, while omission retains the URL. `start` omits capture secrets even with `--json`; only explicit `start --pairing` returns extension pairing JSON. Exports require `--output PATH` and protect existing files unless `--overwrite` is explicit. Export downloads are capped at 32 MiB to cover the server's bounded transcript including JSON escape expansion. Proposal generation prints its request ID to stderr; Ctrl+C cancels that exact ID. Mutation errors are not retried.

```sh
burrow meeting create --title "Release review" --json
burrow meeting notes MEETING_ID --notes "Approved" --expected-notes-revision 0 --json
burrow meeting start MEETING_ID --pairing --json
burrow meeting stop MEETING_ID --json
burrow meeting export MEETING_ID --format markdown --output meeting.md
burrow meeting proposal generate MEETING_ID --kind whiteboard --title "Decisions" --expected-transcript-revision 8 --expected-notes-revision 1 --json
burrow meeting proposal get MEETING_ID PROPOSAL_ID --json
burrow meeting proposal apply MEETING_ID PROPOSAL_ID --content-hash REVIEWED_HASH --yes --json
burrow meeting proposal discard MEETING_ID PROPOSAL_ID --yes --json
```

`HARNESS_MEETING_CLIENT_QA=1` enables `e2e_identity::meeting_proposals::meeting_proposal_actual_cli_and_chrome_contracts`. Build the matching CLI and set `HARNESS_CLI_QA_EXE`, both database variables to a disposable local PostgreSQL database, and optional `QA_PLAYWRIGHT_MODULE`, `QA_CHROME_EXECUTABLE`, `QA_SCREENSHOT_DIR`. `tests/web/meeting-proposals-qa.cjs` uses actual CLI subprocesses and Chrome against a private fixture schema and loopback mock completion server, then removes its own schema/users/files/processes. No real meeting, Google credential or external model is used.

## Activity and monthly recap

Read-only owner-scoped work view and month-over-month recap. Every row is read through the tenant transaction, so RLS keeps accounts apart and replayed streams cannot double-count. Known same work is deduplicated: a scheduled run and its underlying `runs` row are one item (the run, attributed to its schedule); subagent and remote runs are attributed the same way. MCP tasks, captures and meetings are distinct work items; their model cost rides on their owning run's recorded usage, so the recap never adds ledger or task rows on top of message usage.

| Method and path | Contract |
|---|---|
| `GET /v1/activity?limit=50&source=&status=&before=&before_id=` | Owner-scoped unified work page. `limit` is 1-200 (default 50). `source` is one of `chat`, `remote`, `schedule`, `subagent`, `mcp`, `capture`, `meeting`; `status` is one of `running`, `waiting-approval`, `queued`, `completed`, `failed`, `canceled`, `unknown`. `before` and `before_id` must be given together. Returns `{data:[{id,source,title,status,source_status,sort_at,started_at,ended_at,conversation_id,run_id,schedule_id,meeting_id,capture_id,mcp_task_id,detail}],next:{before,before_id}|null}`. |
| `GET /v1/activity/recap?month=YYYY-MM&tz=IANA` | Compares the selected month with the previous one. `tz` defaults to UTC; month boundaries use that zone. Returns `{month,tz,generated_at,period,previous_period,current,previous,sources,method}`. `current`/`previous` contain measured runs, user/assistant messages, tool calls, measured/estimated/unknown tokens, messages without usage, elapsed seconds, meetings, captures and MCP tasks. `sources` counts included source rows; `method` states the measured/estimated/unknown rules. |
| `GET /v1/activity/export?month=YYYY-MM&tz=IANA` | Same recap plus every activity item in the period, as `{recap,items,truncated}` with `Content-Disposition: attachment; filename="harness-recap-YYYY-MM.json"`. Pages strictly continue at the cursor; at most 2,000 items, then `truncated` is true. |

Token usage is split into measured (provider-reported), estimated (byte-counted) and unknown (legacy usage JSON without the split). The recap never invents productivity scores or merges estimated/unknown usage into measured totals. The web Activity view shows status as text plus a marker, supports source/status filters, opens the originating conversation/meeting/capture, and displays the recap with explicit timezone and included-source counts. Native iOS exposes the same list and recap through the workspace. The CLI uses `burrow activity list`, `recap` and `export`; `export` refuses to overwrite an existing file unless a new `--out` is chosen, and all commands support `--json`.

```sh
burrow activity list --source meeting --status completed --limit 20 --json
burrow activity recap --month 2026-11 --tz Europe/Berlin
burrow activity export --month 2026-11 --out harness-recap-2026-11.json
```

### Project assignments for skills and connectors

`GET /v1/integration-scopes` returns `{data:[{kind,resource_id,all_projects,project_ids}]}` for the current account. Missing entries mean all projects (including personal chats).

`GET /v1/integration-scopes/{kind}/{id}` and `PUT` the same path read/replace one assignment. `kind` is `skill` or `mcp`; `id` is the skill/connector UUID. Request and response: `{ "all_projects": false, "project_ids": ["project-uuid"] }`. Choose `all_projects:true` with an empty array, or 1–200 accessible, nonarchived projects. Duplicate IDs are normalized. Only the integration owner can configure its assignment; sharing a project does not share personal credentials or integration settings. A global administrator-provided connector retains its global availability.

Assignments are enforced during skill selection, listing, reading and editing, and MCP tool discovery, invocation and built-in reads. A selected-project assignment is unavailable in personal chats. Runtime checks use the conversation's current project, so reassignment takes effect for subsequent calls even in an existing run. Restricting a connector also cancels its active calls. Already supplied model context cannot be recalled; start a new chat when removing previously supplied sensitive context.

Project goals: `burrow plan list --project PROJECT_ID` lists one project; without `--project` it lists personal goals. `plan create` and `plan update` accept `--project PROJECT_ID` (or `project_id` in JSON). `--clear project_id` moves an item to personal goals when its hierarchy permits it. `plan export` includes all scopes; deletion previews include descendant goals from the full export.


### Provider delegation and comparison evidence

- `delegate_agent` model/MCP tool: `{role?: "consultant"|"planner"|"coder"|"reviewer"|"qa", provider?: "claude"|"codex"|"deepseek", prompt: string, mode?: "consult"|"work"}`.
  The provider id `deepseek` means the server's local model, whatever model the engine runs. A `role` uses the chain configured in `HARNESS_DELEGATE_ROLES` and always ends with the local model.
  Consultation returns text; work mode edits and tests the current owner-controlled VM project.
  Input is capped at 48 KB (24 KB for a local coding worker); workers cannot delegate again.
- `POST /v1/provider-bridge/completions`: `{prompt: string}` with a separate `hpb_` bearer capability;
  returns `{text: string}`. Only local tool-free inference; the runtime worker executes its own commands.
  Capabilities expire and inherit device-session revocation and user access checks. They cannot
  authenticate to normal Burrow APIs.
- `GET /v1/learning/experiments?card_id=UUID`: normal account authentication; returns `{data: [...]}`
  with comparison results for the current owner only (at most 50). Includes task, baseline,
  candidate, model, observed lesson and card link. These are model judgments, not executed tests.

## Chat and project context

### Custom instructions

`GET /v1/me/instructions` returns `{instructions, max_chars}`. `PUT` the same path with `{instructions}` replaces them (trimmed, at most 8000 characters, `""` clears). They are added as a system message to every chat reply and to every automation run.

Projects carry `instructions` too. Read them on `GET /v1/projects/{id}` and change them with `PATCH /v1/projects/{id}` `{expected_revision, instructions}` (owner only, at most 8000 characters). In a project chat the user's instructions come first, then the project's. Shared-project members do not receive the owner's personal instructions; their replies use their own.

### Artifacts in a chat or project

`POST /v1/artifacts` accepts optional `conversation_id` or `project_id`. A chat must belong to the caller (400 otherwise); a project chat also links the artifact to its project. Artifacts the assistant creates in a chat are linked to that chat automatically. `GET /v1/artifacts?conversation_id=…` lists a chat's artifacts; `?project_id=…` lists the project's artifacts plus those made in any of its chats. Deleting a chat or project keeps its artifacts and clears the link. `conversation_id` and `project_id` are shown only to the artifact's owner.

### Pinned knowledge

`GET|POST /v1/conversations/{id}/knowledge` and `GET|POST /v1/projects/{id}/knowledge` list or add pins; `DELETE …/knowledge/{pin}` removes one (204). Body: `{ "type": "file" | "knowledge", "id": "uuid" }`. Files must be readable documents and knowledge bases must be readable by the caller. Response: `{data:[{id,type,ref_id,name,status,created_at}]}`. Pins are owner-private (404 for anyone else). Each reply searches the chat's pins, its project's pins and any attachments in the conversation.

### Active chats

`GET /v1/conversations?active=true` returns only chats with a reply queued or running. Combine with `project_id` (a project id or `none` for personal chats), `folder_id`, `tag` and `q`.

### Codebase diagram and project integrations

`POST /v1/projects/{id}/scan` (owner, sandbox projects, runtime enabled) scans the workspace read-only and stores the result: `{graph:{root_name,dirs,files:[{path,lang,lines}],edges:[{from,to}],truncated,max_files}, scanned_at}`. At most 3000 files; build and dependency folders are skipped. Imports are detected for JS/TS, Python, Rust, Go and C/C++. `GET /v1/projects/{id}/codegraph` returns the last scan (`graph:null` before the first). Clients draw the graph and layer the project feature map (`/map`) on top.

`GET /v1/projects/{id}/integrations` returns `{skills:[{id,name,category,description,scope}], connectors:[{id,name,transport,global,tool_count,last_error,scope}]}` where `scope` is `project` (assigned to this project) or `all`.

### Claude Code and Codex sign-in

These run the provider's own CLI login inside the caller's workspace runtime (needs the runtime to be enabled for the account). The provider's website completes the sign-in; Burrow never receives the password.

- `GET /v1/providers` → `{data:[status]}`; `GET /v1/providers/{claude|codex}` → status.
- `POST /v1/providers/{p}/login` starts a sign-in and waits up to 8 seconds for its link.
- `POST /v1/providers/{p}/login/input` `{text}` types one line (for a code from the website) or `{key: enter|up|down|escape}`.
- `DELETE /v1/providers/{p}/login` cancels; `POST /v1/providers/{p}/logout` signs out.

Status: `{provider, installed, version, signed_in, detail, login:{active, screen, urls, code}}`. `screen` is the cleaned sign-in terminal text.

CLI: `burrow instructions get|set|clear [--project ID]`, `burrow pin list|add|remove --chat ID|--project ID`, `burrow codebase show|scan|integrations PROJECT`, `burrow provider status|login|input|cancel|logout`, `burrow ls --active --project ID|none`.
