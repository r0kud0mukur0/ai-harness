# Official coding CLIs in a workspace terminal

`harness-provider` is a terminal launcher for the unmodified official Claude Code and Codex CLIs. It does not turn their subscription credentials into Burrow API credentials or merge their conversations into Burrow chats.

Install tmux and the official CLIs as the runtime user. The per-user binaries are in `~/.local/harness-clis/node_modules/.bin`. Copy `harness-provider` to `/usr/local/bin` with executable permissions. If your runtime requires an outbound proxy, set its exports in `/etc/harness-provider.env`; never put credentials in that file.

From a project's Burrow Terminal panel, choose Claude Code or Codex. Each uses a separate persistent tmux session per project directory. Closing the panel detaches the terminal; re-opening the same provider resumes its session. CLI transcripts remain in that provider's own storage. If the CLI exits, the next launch starts it again; use the provider's resume command to select older conversations.

Choose Sign in to open the official authentication flow. Codex runs `codex login --device-auth`; enable device-code authentication in your ChatGPT security settings if prompted. Claude runs `claude auth login`. Complete the displayed browser flow yourself, then return to the terminal. No existing account tokens are copied.

Manual commands:

```sh
/usr/local/bin/harness-provider claude login
/usr/local/bin/harness-provider codex login
/usr/local/bin/harness-provider claude open
/usr/local/bin/harness-provider codex open
/usr/local/bin/harness-provider codex status
```

Credentials remain in the runtime user's home. Do not grant other accounts shell access to that private runtime; sharing chat history must not grant execution access to the account owner's home.

Automatic idle shutdown leaves the runtime running while a provider tmux session exists. Exit the provider to release that session. Explicit emergency stops and VM restarts still end running processes; saved sign-ins and provider conversation history remain on disk.

## Cross-provider delegation

Project terminals launched with `harness-provider` expose the `delegate_agent` MCP tool to both official CLIs. Burrow project chats expose the same tool to the local model. Choose `provider: claude`, `codex` or `deepseek`, and supply a self-contained `prompt` containing the task and relevant code and context. This supports all six directions between the three providers. The provider id `deepseek` stands for the server's local model (whatever model your engine runs); the name is historical.

Instead of a provider, the local model can name a `role` (`consultant`, `planner`, `coder`, `reviewer` or `qa`). The server's `HARNESS_DELEGATE_ROLES` setting maps each role to an ordered list of `provider:model` entries, for example `{"reviewer":["claude:claude-opus-5-5","codex:gpt-5.6-sol"],"coder":["codex:gpt-5.6-sol"]}`. Every chain ends with the local model, so a role still answers when the cloud CLIs fail. See the [configuration reference](../docs/SELF_HOSTING.md#configuration-reference).

Choose `mode: consult` for advice or `mode: work` to edit the current project and run tests. Work mode requires a directory under `/workspace/projects` and uses the account's existing private runtime authority. Shared project members do not receive that authority. Claude workers use read/edit/shell tools; Codex workers use a workspace-write sandbox. Both disable recursive delegation and use their own official sign-in. Local-model workers can execute up to eight shell commands and return the command log, exit codes and bounded output. The whole worker is limited to ten minutes, and individual local shell commands to one minute. Partial edits remain visible if a request fails or is cancelled.

Consultation workers have no shell access and use an empty directory. All workers get only the explicit task and context, not the parent's chat history. One delegated worker runs at a time per runtime. Official CLI account limits still apply; a missing sign-in is reported as an error. A normal terminal session is independent of these short-lived delegated workers.

## Provider bridge

Set `HARNESS_PROVIDER_BRIDGE_URL` to the HTTPS Burrow endpoint ending in `/v1/provider-bridge/completions`. For a tunnel-gated server, also set `HARNESS_PROVIDER_BRIDGE_UPSTREAM` to the API container's own LAN TLS listener (for example `127.0.0.1:8443`) and include `127.0.0.1/32` in `HARNESS_LAN_NETS`. Allow `harness-provider.internal` in the account's egress policy. The runtime then uses one fixed HTTP proxy route, which forwards only completion requests over certificate-verified TLS to that pinned listener. It rejects CONNECT, other methods and paths, transfer encoding, extra requests and ordinary session tokens. It does not relax general private-network or Cloudflare Access rules.

Opening an owner project terminal installs the bridge and issues a seven-day capability tied to that device session. Revoking the session or disabling the user invalidates it. The capability can only ask the local model a tool-free question; it cannot read chats, files or account data, or invoke server tools. Runtime coding workers execute their own commands separately. The capability is stored with mode 0600 in the owner's private runtime. Reopen a terminal to renew it. Restart an already-open Claude or Codex session to load the MCP tool.

Manual example inside a project terminal:

```sh
harness-delegate deepseek 'Review this proposed function: ...'
harness-delegate codex 'Suggest a patch for this code: ...'
harness-delegate claude 'Review this plan: ...'
harness-delegate deepseek --mode work 'Implement the requested change and run its tests.'
```
