# AI Harness

AI Harness is a self-hosted, multi-user AI chat and agent platform written in Rust. One axum server uses Postgres row-level security to keep each user's data separate and connects to any OpenAI-compatible inference engine, including Ollama, llama.cpp server, vLLM, LM Studio, and hosted APIs. It includes a built-in web UI, a terminal client, and an iOS app available separately; the iOS source is not in this repository.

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
- An interactive terminal workspace: launch `harness-cli` to browse shared chats, projects, models, approvals and active runs. Explicit commands and JSON output remain available for scripts.
- Private projects or connected repositories, with shared chats and an editable feature/file map that records evidence and known impact.
- Per-chat Files, Changes, Terminal, Browser and Background tasks panels, plus up to four independent web chat panes.
- Automatic direct connection when the same server address is reachable without Cloudflare Access. Harness account authentication remains required.
- An iOS app distributed separately.

<!-- ![AI Harness screenshot](docs/screenshot.png) -->

## Quick start

1. Clone the repository and enter its deployment directory:

   ```sh
   git clone https://github.com/your-org/ai-harness.git
   cd ai-harness/deploy
   ```

2. Copy `.env.example` to `.env`, then fill in the database passwords and engine settings:

   ```sh
   cp .env.example .env
   ```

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

- [Self-hosting and configuration](docs/SELF_HOSTING.md)
- [Connecting the web, CLI, and iOS clients](docs/CONNECTING.md)
- [HTTP API](docs/API.md)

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

The binaries are `target/release/harness` and `target/release/harness-cli`.

## Status

The features above are implemented in this repository. Optional deployment pieces such as Proxmox sandboxes, APNs push, and Google Meet pairing need their own environment setup. The iOS source is distributed separately.

## License

MIT. See [LICENSE](LICENSE).
