# Self-hosting AI Harness

## Requirements

- A Linux host with Docker Engine and the Docker Compose plugin.
- At least 2 GB RAM for the AI Harness server and Postgres. The inference engine, its models, and optional services need additional memory.
- An OpenAI-compatible inference engine reachable from the server. It must provide `/v1/models` and streaming `/v1/chat/completions`.
- Git to fetch and update the repository.

Ollama, llama.cpp server, vLLM, LM Studio, and hosted OpenAI-compatible APIs can provide the engine. The engine can run on the same host, another machine on the LAN, or a hosted service.

## Install with Docker Compose

Run these commands from the repository's `deploy/` directory.

1. Clone the repository and enter `deploy/`:

   ```sh
   git clone https://github.com/your-org/ai-harness.git
   cd ai-harness/deploy
   ```

2. Create the environment file and restrict its permissions:

   ```sh
   cp .env.example .env
   chmod 600 .env
   ```

3. Edit `.env`. Replace both `change-me` database passwords. Set `ENGINE_BASE_URL`, set or clear `ENGINE_API_KEY`, and choose the model settings described below. Keep the Cloudflare Access values empty for a loopback-only installation.

4. Build and start Postgres and AI Harness:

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

Set `ENGINE_BASE_URL` to the engine's OpenAI-compatible base URL, including `/v1`. Do not use `127.0.0.1` or `localhost` for an engine outside the Harness container; those names refer to the container itself. The supplied Compose file maps `host.docker.internal` to the Docker host.

| Engine | Example `ENGINE_BASE_URL` | Authentication |
|---|---|---|
| Ollama on the Docker host | `http://host.docker.internal:11434/v1` | Usually empty |
| Ollama on another LAN host | `http://192.168.1.50:11434/v1` | Usually empty |
| llama.cpp server | `http://192.168.1.50:8080/v1` | Depends on server settings |
| vLLM | `http://192.168.1.50:8000/v1` | Set `ENGINE_API_KEY` if started with an API key |
| LM Studio on the Docker host | `http://host.docker.internal:1234/v1` | Usually empty |
| Hosted API | `https://api.example.com/v1` | Set `ENGINE_API_KEY` |

Make sure the engine listens on an interface reachable from Docker. Do not expose an unauthenticated engine to an untrusted network.

List the available model IDs with the engine:

```sh
curl http://192.168.1.50:11434/v1/models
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

Admins add users directly in the web admin UI; that is the primary path. Invite codes remain available for self-registration. An admin can print a one-time invite code:

```sh
docker compose exec harness harness invite --role user --email you@example.com --days 7
```

- `--role` accepts `user` or `admin` and defaults to `user`.
- `--email` is optional. Use it to restrict the invite to one email address.
- `--days` defaults to 7 and is limited to 1 through 30 days.

New users can register with the invite code in the web UI or with the CLI:

```sh
harness-cli register --invite CODE --server https://ai.example.com
```

See [Connecting clients](CONNECTING.md) for client setup.

## Configuration reference

The Docker image sets `HARNESS_BIND=0.0.0.0:3100`, `ENGINE_KEY_FILE=/run/secrets/engine_key`, and `HARNESS_WEB_DIR=/app/web`. The table also gives the defaults used by the server binary outside that image. Add variables that are not already in `deploy/compose.yml` under `services.harness.environment`.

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
| `CF_ACCESS_TEAM_DOMAIN` | Unset | Cloudflare Access team URL, such as `https://your-team.cloudflareaccess.com`. Set together with `CF_ACCESS_AUD`. |
| `CF_ACCESS_AUD` | Unset | Application Audience tag for the Harness Access application. Set together with `CF_ACCESS_TEAM_DOMAIN`. |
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

## Exposing it safely

The default port mapping is `127.0.0.1:3100:3100`. It accepts connections from the Docker host only. Keep this mapping for a tunnel or reverse proxy running on that host. Do not publish the plain HTTP port directly to the internet.

### Option A: Cloudflare Tunnel and Cloudflare Access

This option puts an identity-aware gate in front of AI Harness and verifies its JWT at the origin.

1. Create a Cloudflare Tunnel on the Docker host. Add the public hostname `ai.example.com` and use `http://127.0.0.1:3100` as its service. Do not publish the hostname before the Access application protects it.
2. In Zero Trust, go to **Access → Applications → Add an application → Self-hosted**. Create the Harness application for `ai.example.com`.
3. Add an **Allow** policy that includes the email addresses allowed to use a browser. Copy the application's **Application Audience (AUD) Tag**.
4. Create a service token for the CLI and iOS as described in [Connecting clients](CONNECTING.md#creating-a-cloudflare-access-service-token). Add a **Service Auth** policy for that token to the same application.
5. Set these values in `deploy/.env`, replacing the example team domain and AUD value:

   ```dotenv
   CF_ACCESS_TEAM_DOMAIN=https://your-team.cloudflareaccess.com
   CF_ACCESS_AUD=change-me
   HARNESS_ALLOW_NO_ACCESS=0
   ```

6. Recreate the server:

   ```sh
   docker compose up -d harness
   ```

Cloudflare checks browser identity or the service token and forwards an Access JWT. AI Harness verifies that JWT's signature, issuer, and audience on every request except `/healthz`. The browser still needs an AI Harness account, and CLI/iOS clients still need their own email and password sign-in.

### Option B: a TLS reverse proxy on a trusted network

Caddy can terminate TLS on the same Docker host. Put this in its Caddyfile, replacing the hostname:

```caddyfile
ai.example.com {
    reverse_proxy 127.0.0.1:3100
}
```

Reload Caddy after saving the file:

```sh
caddy reload
```

Point the DNS name at the host and allow Caddy's required HTTP/HTTPS traffic through the firewall. Use this option on a trusted network. TLS protects traffic in transit, but this setup does not add Cloudflare Access or another identity-aware gate. AI Harness account sign-in still applies.

### Option C: split DNS and the built-in LAN HTTPS listener

The optional listener serves HTTPS directly to private-network clients. It obtains and renews a Let's Encrypt certificate with a Cloudflare DNS-01 challenge. It does not sit behind Cloudflare Access.

1. Put `ai.example.com` in a Cloudflare DNS zone. Configure the router or local DNS server to resolve that name to the Docker host's LAN address, such as `192.168.1.50`. External clients can continue to reach the same name through a tunnel.
2. Create a Cloudflare API token limited to **Zone:DNS:Edit** for only the relevant zone. Save the token as the sole contents of `deploy/cloudflare_dns_token`, then protect the file:

   ```sh
   chmod 600 cloudflare_dns_token
   ```

3. In `deploy/compose.yml`, uncomment all six optional LAN environment lines, the `cloudflare_dns_token` secret entries, and the LAN port mapping. The `harness-tls` volume is already defined. Use the Docker host's actual address in that mapping:

   ```yaml
   - "192.168.1.50:443:8443"
   ```

4. Set the LAN values in `deploy/.env`:

   ```dotenv
   HARNESS_LAN_BIND=0.0.0.0:8443
   HARNESS_LAN_DOMAIN=ai.example.com
   HARNESS_LAN_NETS=192.168.1.0/24
   HARNESS_TLS_DIR=/data/tls
   HARNESS_ACME_AGREE_TOS=1
   CLOUDFLARE_DNS_TOKEN_FILE=/run/secrets/cloudflare_dns_token
   ```

   Setting `HARNESS_ACME_AGREE_TOS=1` accepts the Let's Encrypt Subscriber Agreement. For initial testing, you can add `HARNESS_ACME_STAGING: "1"` to the Harness environment to avoid production rate limits. Remove it to obtain a publicly trusted certificate.

5. Recreate the server and open `https://ai.example.com` from the LAN:

   ```sh
   docker compose up -d harness
   ```

`HARNESS_LAN_NETS` restricts this listener by the client's source address. The default allows private IPv4, unique-local IPv6, and link-local IPv6 ranges. Narrow it to your actual LAN networks. It is not a replacement for account sign-in. Keep the main tunnel-facing listener protected by Access.

The certificate and ACME account live in `HARNESS_TLS_DIR`. The server checks for renewal every 12 hours, renews when fewer than 30 days remain, and reloads the certificate without replacing the listener.

### Option D: Tailscale

This option keeps the server off the public internet. `tailscale serve` terminates HTTPS on the machine's MagicDNS name and proxies to the harness on loopback. The server accepts those requests only when they carry the identity header that `tailscale serve` adds.

1. In the Tailscale admin console, enable **MagicDNS** and **HTTPS Certificates** for the tailnet (**DNS** page). Create an auth key under **Settings → Keys**.
2. Put the key and optional settings in `deploy/.env`:

   ```dotenv
   TS_AUTHKEY=tskey-auth-change-me
   TS_HOSTNAME=ai-harness
   HARNESS_TAILSCALE=1
   # Optional: comma-separated tailnet logins allowed to use the server.
   HARNESS_TAILSCALE_USERS=you@example.com
   ```

3. Start the base stack and the Tailscale override:

   ```sh
   docker compose -f compose.yml -f compose.tailscale.yml up -d
   ```

   The override runs a `tailscale` sidecar and binds Harness to `127.0.0.1:3100` in the same network namespace. It removes the base stack's published port and serves HTTPS 443 using `deploy/tailscale-serve.json`. The sidecar uses userspace networking and needs no TUN device or extra Linux capabilities.

   After editing `tailscale-serve.json`, recreate the sidecar and Harness with `docker compose -f compose.yml -f compose.tailscale.yml up -d --force-recreate tailscale harness`; the single-file mount does not support automatic config reload.

4. Open `https://ai-harness.<tailnet>.ts.net` from a device signed in to the same tailnet. No Cloudflare Access service token is needed.

Use a tailnet ACL to limit which devices can reach the `ai-harness` machine. The optional `HARNESS_TAILSCALE_USERS` allowlist limits which tailnet logins the server accepts. Connect from user-authenticated devices: Tailscale Serve does not add user identity headers for tagged clients, so this gate refuses them. AI Harness account sign-in still applies.

Without Docker, on a host running the server on `127.0.0.1:3100`, run `tailscale serve --bg http://127.0.0.1:3100` and set `HARNESS_TAILSCALE=1` in the server environment. Keep the server bound to loopback (the default); local processes are part of this proxy's trust boundary.

## Web search

AI Harness can offer `web_search` and `fetch_url` tools to models that support OpenAI-compatible tool calls. Web search needs a SearXNG instance with JSON output enabled.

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

`HARNESS_TOOLS=1` is the default. Set `HARNESS_TOOLS=0` in the Harness environment to disable the web search and URL fetching tools.

## Backups

Back up the database while Postgres is running. These commands create a custom-format dump and copy it to `deploy/harness.pgdump`:

```sh
docker compose exec -T postgres pg_dump -U postgres -d harness --format=custom --file=/tmp/harness.pgdump
docker compose cp postgres:/tmp/harness.pgdump ./harness.pgdump
docker compose exec -T postgres rm /tmp/harness.pgdump
```

The dump contains accounts, sessions, conversations, messages, and invites. Protect it like other user data. Back up any separately configured TLS or sandbox state as well.

To restore into the existing initialized database, first stop AI Harness. This replaces the current database contents:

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

- **Engine unreachable:** Check `ENGINE_BASE_URL` and firewall rules from the Harness container's network. `localhost` inside the container is not the Docker host. Use `host.docker.internal` with the supplied Compose mapping, a LAN address, or a reachable hosted URL. Also check that the engine is listening and accepting the configured API key.
- **Model not found:** Query the engine's `/v1/models` endpoint. Set `HARNESS_DEFAULT_MODEL` and `HARNESS_TITLE_MODEL` to exact IDs from its response. Check that the selected model is loaded or available and supports streaming chat.
- **Cloudflare Access returns 302:** The request reached Access without a usable browser login or service token. Sign in through the browser's Access page. For CLI/iOS, check both service token values and the application's **Service Auth** policy. Run `harness-cli login --service-token` to replace saved CLI token values. A request that reaches AI Harness without a valid Access JWT receives `401`, not the Access login redirect.
- **Startup says to set both Access variables:** Set both `CF_ACCESS_TEAM_DOMAIN` and `CF_ACCESS_AUD`, or leave both empty.
- **Startup refuses a non-loopback bind without Access:** Configure Cloudflare Access, bind the server itself to loopback for Tailscale, or explicitly set `HARNESS_ALLOW_NO_ACCESS=1` only on a trusted network. A loopback-only Docker port mapping does not change the listener inside the container.
- **Tailscale returns 403 `tailscale_required`:** The request did not come through `tailscale serve` (it was not from loopback, lacked `Tailscale-User-Login`, or the login is not in `HARNESS_TAILSCALE_USERS`). Open the server's `.ts.net` address with Tailscale connected.
- **Database role can bypass row-level security:** Connect with the non-superuser `harness` role created by `postgres-init.sql`, not the `postgres` superuser or a role with `BYPASSRLS`.
- **A changed database password is not accepted:** The initialization scripts run only on a new Postgres data volume. Changing `.env` does not change an existing role's password. Update the existing role and `DATABASE_URL` together rather than deleting the data volume.
