# Burrow

Burrow is a self-hosted, multi-user AI chat and agent platform written in Rust. One axum server uses Postgres row-level security to keep each user's data separate and connects to any OpenAI-compatible inference engine, including Ollama, llama.cpp server, vLLM, LM Studio, and hosted APIs. It includes a built-in web UI, a terminal client, and an iOS app available separately; the iOS source is not in this repository.

## Features

- Email and password accounts, admin user management, optional invite codes, groups and resource grants, and per-device sessions.
- Streaming chat with thinking, generated titles, search, regeneration, edit-as-branch, and reply resume after a disconnect.
- Web search through SearXNG, URL fetching, and document retrieval with citations.
- Learning memory and skills, scheduled jobs with an inbox and emergency stop, subagents, and remote sessions.
- Artifacts: editable whiteboards, sheets and dashboards, with installable web-app (PWA) support.
- Meetings through a browser companion in the user's own Google Meet session, with notes and reviewed artifact proposals.
- MCP connectors, tasks, skills, elicitation and bounded file transfer; bounded JavaScript CodeMode.
- Opt-in advisor reviews, `/ship` PR preparation and monitoring, and owner-scoped activity with a monthly recap.
- Optional per-user Proxmox LXC sandboxes for shell and file tools. [Chat workspace setup](docs/CHAT-WORKSPACE.md) covers terminals and the shared VM browser.
- A built-in web UI served by the Rust server. It uses a strict Content Security Policy and needs no build step.
- An interactive terminal workspace: launch `burrow` to browse shared chats, projects, models, approvals and active runs. Explicit commands and JSON output remain available for scripts.
- Private projects or connected repositories, with shared chats and an editable feature/file map that records evidence and known impact.
- Per-chat Files, Changes, Terminal, Browser and Background tasks panels, plus up to four independent web chat panes.
- Automatic direct connection when the same server address is reachable without Cloudflare Access. Burrow account authentication remains required.
- An iOS app distributed separately.

<!-- ![Burrow screenshot](docs/screenshot.png) -->

## Quick start

**You need a model server first.** Burrow does not run models itself. Point it at any OpenAI-compatible engine with streaming `/v1/chat/completions`, whose model supports **tool calls** and a context window of **at least 32k tokens**: for example [Ollama](https://ollama.com) (`ollama pull <model>`, then raise `OLLAMA_CONTEXT_LENGTH` to 32768), llama.cpp server (`--jinja -c 32768`) or vLLM on your own hardware, or a hosted API such as OpenRouter. [Choosing an engine](docs/SELF_HOSTING.md#choosing-an-engine) has the details.

1. Clone the repository and enter its deployment directory:

   ```sh
   git clone https://github.com/r0kud0mukur0/burrow.git
   cd burrow/deploy
   ```

2. Copy `.env.example` to `.env`:

   ```sh
   cp .env.example .env
   chmod 600 .env
   ```

   Then edit it: replace both `change-me` database passwords, set `ENGINE_BASE_URL` to your engine (the default is Ollama on the Docker host), and set `ENGINE_API_KEY` if the engine needs a key (leave it empty for a local engine without one). Optionally set `HARNESS_DEFAULT_MODEL` to one of the engine's model IDs.

3. Build and start the services:

   ```sh
   docker compose up -d
   ```

4. Create the first admin. The command reads the password from stdin. You can instead set `HARNESS_ADMIN_PASSWORD` for the command's environment.

   ```sh
   docker compose exec harness harness create-admin --email you@example.com
   ```

5. Open <http://localhost:3100> and sign in.

## Documentation

- [User guide](docs/USER_GUIDE.md): using Burrow day to day on the web, iPhone and CLI.
- [Self-hosting and configuration](docs/SELF_HOSTING.md): Docker Compose install, engines, configuration reference, backups.
- [Deploying on Proxmox VE](docs/DEPLOY_PROXMOX.md): a step-by-step home-server install in a VM, with optional sandboxes.
- [Deploying on DigitalOcean](docs/DEPLOY_DIGITALOCEAN.md): a cloud Droplet for a personal server or a public demo.
- [Reaching Burrow from outside your network](docs/REMOTE_ACCESS.md): Cloudflare Tunnel and Access, Tailscale, public HTTPS.
- [Connecting the web, CLI and iOS clients](docs/CONNECTING.md)
- [Official coding CLIs and cross-provider delegation](deploy/PROVIDER-CLIS.md): Claude Code and Codex in a project terminal.
- [Projects, goals and provider terminals](docs/PROJECTS.md)
- [Project sharing](docs/PROJECT_SHARING.md)
- [Chat workspace: files, changes, terminal and browser](docs/CHAT-WORKSPACE.md)
- [HTTP API](docs/API.md)
- [iOS app privacy policy](docs/PRIVACY.md)

## Repository layout

- `crates/harness-server/` — Rust server, API, web host, and database migrations.
- `crates/harness-cli/` — terminal client.
- `crates/harness-provisioner/` — optional Proxmox sandbox provisioning.
- `crates/sandboxd/` — agent that runs inside a sandbox.
- `crates/harness-sandbox-proto/` — shared sandbox protocol types.
- `web/` — dependency-free web UI.
- `deploy/` — Docker Compose and Postgres initialization files.
- `docs/` — deployment, client, API, and privacy documentation.

## Building from source

Use Rust stable. The server needs Postgres 15 or newer with the `pgvector` and `citext` extensions.

```sh
cargo build --release -p harness-server -p harness-cli
```

The binaries are `target/release/harness` (the server) and `target/release/burrow` (the CLI; `burrow.exe` on Windows).

The only GitHub release so far (0.1.0, published under the earlier name "AI Harness" with `harness-cli` binaries) predates the current server and CLI. Until a new release is published, build the CLI from source with `cargo build --release -p harness-cli`.

"Harness" is the project's earlier name. It survives in the crate names, the server binary, the Compose project and image (`ai-harness`), the `HARNESS_*` settings (each also accepts a `BURROW_*` spelling) and the CLI's config folder; these are kept so existing installs keep working.

## Status

The features above are implemented in this repository. Optional deployment pieces such as Proxmox sandboxes, APNs push, and Google Meet pairing need their own environment setup. The iOS source is distributed separately.

## License

MIT. See [LICENSE](LICENSE).
