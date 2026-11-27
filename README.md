# AI Harness

AI Harness is a self-hosted, multi-user AI chat and agent platform written in Rust. One axum server uses Postgres row-level security to keep each user's data separate and connects to any OpenAI-compatible inference engine, including Ollama, llama.cpp server, vLLM, LM Studio, and hosted APIs. It includes a built-in web UI, a terminal client, and an iOS app available separately; the iOS source is not in this repository.

## Features

- Email and password accounts, admin invites, and per-device sessions.
- Streaming chat with thinking, generated titles, search, regeneration, edit-as-branch, and reply resume after a disconnect.
- Web search through SearXNG and URL fetching.
- Optional per-user Proxmox LXC sandboxes for shell and file tools. This is an advanced setup; sandbox documentation will follow.
- A built-in web UI served by the Rust server. It uses a strict Content Security Policy and needs no build step.
- `harness-cli` for terminals and an iOS app distributed separately.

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

## Roadmap

Files and retrieval-augmented generation, memory, scheduled jobs, and remote control are in progress. The roadmap does not imply release dates or commitments.

## License

MIT. See [LICENSE](LICENSE).
