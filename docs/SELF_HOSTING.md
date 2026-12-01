# Self-hosting Burrow

## Requirements

- A Linux host with Docker Engine and the Docker Compose plugin.
- At least 2 GB RAM for the Burrow server and Postgres. The inference engine, its models, and optional services need additional memory.
- An OpenAI-compatible inference engine reachable from the server. It must provide `/v1/models` and streaming `/v1/chat/completions`, and the model must support tool calls and a context window of at least 32k tokens (each request carries roughly 20,000 characters of instructions and tool descriptions).
- Git to fetch and update the repository.

Ollama, llama.cpp server, vLLM, LM Studio, and hosted OpenAI-compatible APIs can provide the engine. The engine can run on the same host, another machine on the LAN, or a hosted service.

## Install with Docker Compose

Run these commands from the repository's `deploy/` directory.

1. Clone the repository and enter `deploy/`:

   ```sh
   git clone https://github.com/r0kud0mukur0/burrow.git
   cd burrow/deploy
   ```

2. Create the environment file and restrict its permissions:

   ```sh
   cp .env.example .env
   chmod 600 .env
   ```

3. Edit `.env`. Replace both `change-me` database passwords. Set `ENGINE_BASE_URL`, set `ENGINE_API_KEY` if your engine needs a key (leave it empty otherwise), and choose the model settings described below. Set `HARNESS_PUBLIC_URL` once you know the address people will use. Keep the Cloudflare Access values empty for a loopback-only installation.

4. Build and start Postgres and Burrow:

   ```sh
   docker compose up -d
   ```

5. Check the services and server logs:

   ```sh
   docker compose ps
   docker compose logs --tail=100 harness
   ```

The Postgres initialization scripts create a non-superuser `harness` role and a `harness` database with the `vector` and `citext` extensions. They run only when the Postgres data volume is empty. The server runs database migrations each time it starts.

## Choosing an engine

Set `ENGINE_BASE_URL` to the engine's OpenAI-compatible base URL, including `/v1`. Do not use `127.0.0.1` or `localhost` for an engine outside the Burrow container; those names refer to the container itself. The supplied Compose file maps `host.docker.internal` to the Docker host.

| Engine | Example `ENGINE_BASE_URL` | Authentication |
|---|---|---|
| Ollama on the Docker host | `http://host.docker.internal:11434/v1` | Usually empty |
| Ollama on another LAN host | `http://10.0.0.30:11434/v1` | Usually empty |
| llama.cpp server | `http://10.0.0.30:8080/v1` | Depends on server settings |
| vLLM | `http://10.0.0.30:8000/v1` | Set `ENGINE_API_KEY` if started with an API key |
| LM Studio on the Docker host | `http://host.docker.internal:1234/v1` | Usually empty |
| Hosted API | `https://api.example.com/v1` | Set `ENGINE_API_KEY` |

Make sure the engine listens on an interface reachable from Docker. Do not expose an unauthenticated engine to an untrusted network.

List the available model IDs with the engine:

```sh
curl http://10.0.0.30:11434/v1/models
```

For an engine that requires a bearer key:

```sh
curl -H "Authorization: Bearer $ENGINE_API_KEY" https://api.example.com/v1/models
```

Set `HARNESS_DEFAULT_MODEL` to an `id` returned in that response. A configured model ID must match exactly. If the variable is empty, the server uses the first model returned by the engine. `HARNESS_TITLE_MODEL` can select a different model for generated titles; an empty value uses the default model.

Apply environment changes by recreating the server:

```sh
docker compose up -d harness
```

## First admin and invites

Create the first admin from `deploy/`:

```sh
docker compose exec harness harness create-admin --email you@example.com
```

Enter a password of at least 10 characters when prompted. The optional `--name` flag sets the display name. Without it, the server uses the part of the email address before `@`.

For non-interactive setup, provide `HARNESS_ADMIN_PASSWORD` instead of using stdin:

```sh
HARNESS_ADMIN_PASSWORD=change-me docker compose exec -e HARNESS_ADMIN_PASSWORD harness harness create-admin --email you@example.com
```

Replace `change-me` with a strong password. Avoid leaving passwords in shell history on shared systems.

Admins add users directly in the web app under **Settings → Users → Add user**, or with `burrow admin user add`; that is the primary path. Invite codes remain available for self-registration. An admin can print a one-time invite code:

```sh
docker compose exec harness harness invite --role user --email you@example.com --days 7
```

- `--role` accepts `user` or `admin` and defaults to `user`.
- `--email` is optional. Use it to restrict the invite to one email address.
- `--days` defaults to 7 and is limited to 1 through 30 days.

New users can register with the invite code in the web UI or with the CLI:

```sh
burrow register --invite CODE --server https://ai.example.com
```

See [Connecting clients](CONNECTING.md) for client setup.

## Configuration reference

The Docker image sets `HARNESS_BIND=0.0.0.0:3100`, `ENGINE_KEY_FILE=/run/secrets/engine_key`, and `HARNESS_WEB_DIR=/app/web`. Every `HARNESS_*` variable can also be written as `BURROW_*` (for example `BURROW_DEFAULT_MODEL`); when both are set, the `HARNESS_*` value wins. The table also gives the defaults used by the server binary outside that image. Add variables that are not already in `deploy/compose.yml` under `services.harness.environment`.

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_BIND` | `127.0.0.1:3100`; `0.0.0.0:3100` in the image | Main HTTP listener address and port. |
| `DATABASE_URL` | Required | Postgres connection URL. Compose builds this from `HARNESS_DB_PASSWORD`. The role must not be a superuser or have `BYPASSRLS`. |
| `ENGINE_BASE_URL` | `http://127.0.0.1:11434/v1` | OpenAI-compatible base URL. A trailing slash is removed. |
| `ENGINE_KEY_FILE` | Unset; `/run/secrets/engine_key` in the image | File containing the engine bearer key. An existing file takes precedence over `ENGINE_API_KEY`. If it does not exist, the server uses `ENGINE_API_KEY`. |
| `ENGINE_API_KEY` | Unset | Engine bearer key. Empty or unset sends no authorization key. |
| `HARNESS_DEFAULT_MODEL` | Unset | Model ID for new replies. When unset, the first model returned by the engine is used. |
| `HARNESS_TITLE_MODEL` | Unset | Model ID for chat titles. When unset, the default model is used. |
| `HARNESS_MAX_CONCURRENT_RUNS` | `2` | Maximum number of replies sent to the engine concurrently. `0` is treated as 1. |
| `HARNESS_SESSION_DAYS` | `90` | Number of days before a device session expires. |
| `SEARXNG_URL` | Unset | SearXNG base URL used by the web search tool. |
| `HARNESS_TOOLS` | `1` | Set to `0` to stop offering the `web_search` and `fetch_url` tools to models. |
| `HARNESS_PROVISIONER_CONFIG` | Unset | Path to `provisioner.toml` for optional per-user Proxmox sandboxes. Unset disables sandbox tools. |
| `HARNESS_CONTROL_LISTEN` | Unset | Overrides the sandbox control endpoint listen address from `provisioner.toml`, for example `0.0.0.0:7443`. |
| `HARNESS_SANDBOX_USERS` | `admins` | Which users receive sandboxes: `admins`, `all`, or `none`. |
| `HARNESS_WEB_DIR` | Unset; `/app/web` in the image | Directory containing the static web UI. Unset serves the API only. |
| `HARNESS_PUBLIC_URL` | Unset | The server's public address, such as `https://burrow.example.com`. Integration (connector) sign-in returns to this address; without it, the server falls back to `https://` plus `HARNESS_LAN_DOMAIN`. |
| `HARNESS_SECRETS_KEY_FILE` | Unset | File holding the 32-byte key that encrypts saved secrets (API keys and integration sign-ins). Created with mode 600 on first start if missing. Unset turns secrets off, so integrations that need a sign-in or API key can't be added. Back this file up. |
| `HARNESS_DATA_DIR` | `data` (relative to the working directory, `/data/data` in the image) | Uploaded files and the downloaded embedding model (about 470 MB). |
| `HARNESS_MAX_UPLOAD_MB` | `25` | Largest file a user can upload, in MB. |
| `HARNESS_RAG` | On | Set to `0` to turn off files, knowledge bases and retrieval. |
| `CF_ACCESS_TEAM_DOMAIN` | Unset | Cloudflare Access team URL, such as `https://your-team.cloudflareaccess.com`. Set together with `CF_ACCESS_AUD`. |
| `CF_ACCESS_AUD` | Unset | Application Audience tag for the Burrow Access application. Set together with `CF_ACCESS_TEAM_DOMAIN`. |
| `HARNESS_TAILSCALE` | Unset | Set to `1` to require requests to arrive through `tailscale serve` on loopback with a `Tailscale-User-Login` header. `/healthz` and `/v1/info` stay exempt. |
| `HARNESS_TAILSCALE_USERS` | Unset | Comma-separated tailnet logins allowed by the Tailscale gate. Empty accepts any tailnet user. |
| `HARNESS_ALLOW_NO_ACCESS` | Unset | Must be `1` to bind the main listener to a non-loopback address without Cloudflare Access verification. Tailscale alone requires a loopback bind. This option does not disable either configured gate. |
| `HARNESS_LAN_BIND` | Unset | Enables the separate HTTPS listener when set to an address such as `0.0.0.0:8443`. |
| `HARNESS_LAN_DOMAIN` | Required with `HARNESS_LAN_BIND` | DNS name placed in the Let's Encrypt certificate, such as `ai.example.com`. |
| `HARNESS_LAN_NETS` | `10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,fc00::/7,fe80::/10` | Comma-separated client networks allowed to use the LAN listener. |
| `HARNESS_TLS_DIR` | `/data/tls` | Directory for `cert.pem`, `key.pem`, and the ACME account file. Persist this directory. |
| `CLOUDFLARE_DNS_TOKEN_FILE` | Unset | File containing the Cloudflare API token used for DNS-01 certificate issuance and renewal. |
| `HARNESS_ACME_AGREE_TOS` | Unset | Set to `1` to accept the Let's Encrypt Subscriber Agreement and allow certificate issuance. |
| `HARNESS_ACME_STAGING` | Unset | Set to `1` to use Let's Encrypt's staging environment while testing. Unset uses production. |
| `HARNESS_ALLOW_RLS_BYPASS` | Unset | Set to `1` only to let the server start with a database role that is a superuser or has `BYPASSRLS`. That turns off per-user isolation; don't use it in production. |

### Sign in with Google or Apple

Both are optional; email and password accounts always work. Admins choose who may sign in with Google under **Settings → Sign-in options**.

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_GOOGLE_CLIENT_FILE` | Unset (Google sign-in off) | JSON file with `{"client_id", "client_secret"}`, or the OAuth client file Google Cloud Console downloads. Create a **Web application** client whose authorized redirect URI is `<HARNESS_PUBLIC_URL>/oauth/google/login/callback`. Requires `HARNESS_PUBLIC_URL`. Mount the file into the container; never commit it. |
| `HARNESS_OIDC_ISSUER` | `https://accounts.google.com` | OpenID Connect issuer for that client. Leave it unset for Google. |
| `HARNESS_APPLE_AUDIENCES` | Unset (Sign in with Apple off) | Comma-separated bundle IDs of your iOS build. Turns on Sign in with Apple for the app. |
| `HARNESS_APPLE_TEAM_ID`, `HARNESS_APPLE_KEY_ID`, `HARNESS_APPLE_KEY_FILE` | Unset | Your Apple Developer team ID, the Sign in with Apple key's ID and its `.p8` file. Set all three or none. With them, the server keeps Apple's refresh token so deleting an account also revokes the Apple link. |

### Automations, subagents and delegation

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_DEFAULT_TZ` | `UTC` | Time zone for automations that don't name one. Use your IANA time zone, for example `Europe/Berlin`. |
| `HARNESS_SCHEDULER` | `1` | `0` turns off the scheduler loop; **Run now** still works. |
| `HARNESS_SCHEDULER_TICK_SECS` | `15` | How often the scheduler checks for due jobs (1 to 300). |
| `HARNESS_AUTONOMY_TOOLS` | `1` | `0` hides the `schedule` and `delegate_task` tools from models. |
| `HARNESS_JOB_MODEL` | Unset (the default model) | Model for jobs that don't name one. |
| `HARNESS_JOB_MAX_STEPS` / `_TOKENS` / `_SECONDS` | `12` / `150000` / `1800` | Budget of one scheduled job run. Steps are limited to 1 to 50. |
| `HARNESS_SUBAGENT_MAX_STEPS` / `_TOKENS` / `_SECONDS` | `8` / `60000` / `900` | Budget of one subagent. Steps are limited to 1 to 50. |
| `HARNESS_SUBAGENT_MAX_PARALLEL` | `3` | Subagents one task may run at the same time (1 to 10). |
| `HARNESS_USER_DAILY_TOKENS` / `HARNESS_USER_DAILY_RUNS` / `HARNESS_USER_MAX_SCHEDULES` | `1500000` / `60` / `25` | Per-user defaults for background work; admins can override them per user. |
| `HARNESS_DELEGATE_ROLES` | Unset | JSON map from a delegation role (`consultant`, `planner`, `coder`, `reviewer`, `qa`) to an ordered list of `"provider:model"` entries, where the provider is `claude` or `codex`. For example `{"reviewer":["claude:claude-opus-5-5","codex:gpt-5.6-sol"],"coder":["codex:gpt-5.6-sol"]}`. Every chain ends with the local model (provider id `deepseek`: the server's own engine, whatever model it runs), so a role still answers if the cloud CLIs fail. Unset means every role uses the local model. See [provider CLIs](../deploy/PROVIDER-CLIS.md). |

`HARNESS_MAX_CONCURRENT_RUNS` (above) limits how many replies reach the engine at once. Background work (jobs, subagents and learning reviews) uses the engine only while no chat is generating.

### Files and embeddings

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_EMBED_MODEL_DIR` | Unset | Folder that already holds the `intfloat/multilingual-e5-small` model files. Unset downloads them (about 470 MB) into `<HARNESS_DATA_DIR>/models/` on first use. |
| `HARNESS_EMBEDDER` | Unset | `hashing` swaps the embedding model for a simple test embedding. For tests only; retrieval quality is poor. |

### iPhone push notifications (APNs)

Only needed if you build and publish your own iOS app.

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_APNS_KEY_FILE` | Unset (push off) | Path to the APNs `AuthKey_XXXXXXXXXX.p8` key. |
| `HARNESS_APNS_KEY_ID` | Required with the key file | The key's 10-character ID. |
| `HARNESS_APNS_TEAM_ID` | Built-in placeholder | Your Apple Developer team ID. |
| `HARNESS_APNS_TOPIC` | Built-in placeholder | Your iOS build's bundle ID. |

### Sandbox egress proxy and context

Sandboxes (see [Deploying on Proxmox VE](DEPLOY_PROXMOX.md), section 11) have no internet access unless the egress proxy runs. It listens on the sandbox network and lets each user's sandbox reach only what their rules allow, never private, loopback or link-local addresses.

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_EGRESS_LISTEN` | Unset (no proxy) | Proxy listen address inside the container, for example `0.0.0.0:3128`. Publish it on the sandbox network the same way as the control port, for example `"10.88.0.1:3128:3128"` under `ports`. |
| `HARNESS_EGRESS_MODE` | `allowlist` | `allowlist` (only listed hosts) or `denylist` (everything except listed hosts). |
| `HARNESS_EGRESS_PORTS` | `80,443` | Destination ports the proxy allows. |
| `HARNESS_EGRESS_USER_RULES` | On | `0` lets only admins add rules. |
| `HARNESS_EGRESS_PROXY_URL` | `http://10.88.0.1:3128` | The proxy address sandboxes are told to use. |
| `HARNESS_EGRESS_LOG_DAYS` | `30` | Days to keep the per-user egress log. |
| `HARNESS_MCP` | On | `0` turns off MCP connectors. |
| `HARNESS_CONTEXT_TOKENS` | `200000` | Context size Burrow plans for when it compacts long conversations. |
| `HARNESS_COMPACT_AT` | `0.5` | Fraction of the context (0.1 to 0.95) at which older history is summarized. |
| `HARNESS_COMPACT_MODEL` | Unset (title model, else default model) | Model that writes those summaries. |

The rule for port 3128 is already in `deploy/proxmox/cluster.fw.fragment`.

### Provider bridge

Lets the official Claude Code and Codex CLIs in a project terminal ask the local model through `delegate_agent`. See [provider CLIs](../deploy/PROVIDER-CLIS.md) for the full setup.

| Variable | Default | Meaning |
|---|---|---|
| `HARNESS_PROVIDER_BRIDGE_URL` | Unset (bridge off) | HTTPS Burrow endpoint ending in `/v1/provider-bridge/completions`, without credentials. |
| `HARNESS_PROVIDER_BRIDGE_UPSTREAM` | Unset | For a tunnel-gated server: the API container's own LAN TLS listener, for example `127.0.0.1:8443`. The egress proxy then routes `harness-provider.internal` to it. |

## Exposing it safely

The default port mapping is `127.0.0.1:3100:3100`. It accepts connections from the Docker host only. Do not publish the plain HTTP port directly to the internet.

[Reaching Burrow from outside your network](REMOTE_ACCESS.md) has step-by-step instructions and verification checks for each way to expose the server:

- **Cloudflare Tunnel and Cloudflare Access:** no open ports; Cloudflare checks identity and Burrow verifies the Access JWT (`CF_ACCESS_TEAM_DOMAIN`, `CF_ACCESS_AUD`). The iOS app and CLI use a service token.
- **Tailscale:** the `compose.tailscale.yml` sidecar serves HTTPS on the machine's `.ts.net` name; Burrow accepts only requests that come through `tailscale serve` (`HARNESS_TAILSCALE=1`).
- **Public HTTPS with Caddy:** for servers that are meant to be public, such as a demo.
- **LAN-only HTTPS listener:** the built-in listener (`HARNESS_LAN_BIND`) with a Let's Encrypt certificate for clients on your home network.

## Persistent data and secrets

The supplied `compose.yml` keeps three volumes:

- `pgdata`: the database.
- `harness-data`, mounted at `/data`: uploaded files, the downloaded embedding model and the secrets key. Compose sets `HARNESS_SECRETS_KEY_FILE=/data/secrets.key`, so saved API keys and integration sign-ins work out of the box; the key is created on first start.
- `harness-tls`, mounted at `/data/tls`: the optional LAN listener's certificate and ACME account.

Set `HARNESS_PUBLIC_URL` in `.env` to the address people use, such as `https://burrow.example.com`. Sign-in callbacks and integration sign-in return there.

Installs made with an older `compose.yml` had no `harness-data` volume and needed a `compose.override.yml` for it. After `git pull` the base file provides the same volume and key path, so such an override still works but is no longer needed for this. For other settings, add a `deploy/compose.override.yml`: Docker Compose loads it automatically when you run `docker compose` without `-f`. When you name files with `-f` (Tailscale, Caddy, Cloudflare), add `-f compose.override.yml` as well.

The Compose project is called `ai-harness`, the image `ai-harness:latest`, the server binary `harness` and the default Tailscale machine name `ai-harness`. These are the project's earlier names, kept so existing installs keep their volumes and addresses.

## Web search

Burrow can offer `web_search` and `fetch_url` tools to models that support OpenAI-compatible tool calls. Web search needs a SearXNG instance with JSON output enabled.

1. Uncomment the `searxng` service in `deploy/compose.yml`.
2. Create `deploy/searxng/settings.yml` with a unique secret key:

   ```yaml
   use_default_settings: true
   server:
     secret_key: "change-me"
   search:
     formats:
       - html
       - json
   ```

3. Set this value in `deploy/.env`:

   ```dotenv
   SEARXNG_URL=http://searxng:8080
   ```

4. Start or recreate the services:

   ```sh
   docker compose up -d
   ```

`HARNESS_TOOLS=1` is the default. Set `HARNESS_TOOLS=0` in the Burrow environment to disable the web search and URL fetching tools.

## Backups

Back up the database while Postgres is running. These commands create a custom-format dump and copy it to `deploy/harness.pgdump`:

```sh
docker compose exec -T postgres pg_dump -U postgres -d harness --format=custom --file=/tmp/harness.pgdump
docker compose cp postgres:/tmp/harness.pgdump ./harness.pgdump
docker compose exec -T postgres rm /tmp/harness.pgdump
```

The dump contains accounts, sessions, conversations, messages, memories, automations and invites. Protect it like other user data. Also back up the secrets key (`/data/secrets.key`); saved API keys and integration sign-ins can't be decrypted without it. Uploaded files are in the same `/data` volume. Back up any separately configured TLS or sandbox state as well.

To copy the secrets key out of the container:

```sh
docker compose cp harness:/data/secrets.key ./secrets.key.backup
chmod 600 secrets.key.backup
```

To restore into the existing initialized database, first stop Burrow. This replaces the current database contents:

```sh
docker compose stop harness
docker compose cp ./harness.pgdump postgres:/tmp/harness.pgdump
docker compose exec -T postgres pg_restore -U postgres -d harness --clean --if-exists /tmp/harness.pgdump
docker compose exec -T postgres rm /tmp/harness.pgdump
docker compose start harness
```

The server applies any pending migrations when it starts after the restore.

## Upgrading

Back up the database first. Then fetch the source, rebuild the image, and recreate the services from `deploy/`:

```sh
git pull
docker compose build harness
docker compose up -d
```

Database migrations run automatically on server start. Review the logs before connecting clients:

```sh
docker compose logs --tail=100 harness
```

## Troubleshooting

Check container state, recent logs, and the unauthenticated health endpoint:

```sh
docker compose ps
docker compose logs --tail=200 harness
docker compose logs --tail=200 postgres
curl -i http://127.0.0.1:3100/healthz
```

A healthy server returns `200 OK` with `ok`. `/healthz` remains available when Cloudflare Access verification is enabled.

- **Engine unreachable:** Check `ENGINE_BASE_URL` and firewall rules from the Burrow container's network. `localhost` inside the container is not the Docker host. Use `host.docker.internal` with the supplied Compose mapping, a LAN address, or a reachable hosted URL. Also check that the engine is listening and accepting the configured API key.
- **Model not found:** Query the engine's `/v1/models` endpoint. Set `HARNESS_DEFAULT_MODEL` and `HARNESS_TITLE_MODEL` to exact IDs from its response. Check that the selected model is loaded or available and supports streaming chat.
- **Cloudflare Access returns 302:** The request reached Access without a usable browser login or service token. Sign in through the browser's Access page. For CLI/iOS, check both service token values and the application's **Service Auth** policy. Run `burrow login --service-token` to replace saved CLI token values. A request that reaches Burrow without a valid Access JWT receives `401`, not the Access login redirect.
- **Startup says to set both Access variables:** Set both `CF_ACCESS_TEAM_DOMAIN` and `CF_ACCESS_AUD`, or leave both empty.
- **Startup refuses a non-loopback bind without Access:** Configure Cloudflare Access, bind the server itself to loopback for Tailscale, or explicitly set `HARNESS_ALLOW_NO_ACCESS=1` only on a trusted network. A loopback-only Docker port mapping does not change the listener inside the container.
- **Tailscale returns 403 `tailscale_required`:** The request did not come through `tailscale serve` (it was not from loopback, lacked `Tailscale-User-Login`, or the login is not in `HARNESS_TAILSCALE_USERS`). Open the server's `.ts.net` address with Tailscale connected.
- **Database role can bypass row-level security:** Connect with the non-superuser `harness` role created by `postgres-init.sql`, not the `postgres` superuser or a role with `BYPASSRLS`.
- **A changed database password is not accepted:** The initialization scripts run only on a new Postgres data volume. Changing `.env` does not change an existing role's password. Update the existing role and `DATABASE_URL` together rather than deleting the data volume.
