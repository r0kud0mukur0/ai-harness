# Deploying Burrow on DigitalOcean

This guide sets up Burrow on one DigitalOcean Droplet with HTTPS. It covers two uses:

- **A personal or family server** in the cloud: follow steps 1 to 6, then [Running it as your own private server](#running-it-as-your-own-private-server).
- **A public demo server**, for example the one App Review uses: follow every step, including the demo account and App Store Connect notes.

Every step is recorded here so anyone can repeat it.

**What you end up with**

- One Ubuntu Droplet running Postgres, Burrow and Caddy in Docker.
- HTTPS at your own hostname, with a Let's Encrypt certificate that Caddy renews.
- A firewall that only opens SSH, HTTP and HTTPS.
- An admin account for you, and either the people you invite or a demo account for reviewers.

**Cost.** The smallest size that builds the server comfortably is the Basic Droplet with 2 GB RAM (about US$12 a month at the time of writing). Check DigitalOcean's pricing page before you create it. The 1 GB Droplet (about US$6 a month) runs the server fine but is too small to compile it: build the image on another machine and copy it over, as in [Smaller Droplet: build elsewhere](#smaller-droplet-build-elsewhere). The AI model is billed separately by whichever provider you choose in step 4.

## 1. Before you start

You need:

- A DigitalOcean account and an SSH key added to it (Settings › Security).
- A domain where you can add a DNS record, for example `demo.example.com`.
- An OpenAI-compatible model endpoint and its API key. A hosted API works best for a public demo; don't expose a model that runs on your home network.

## 2. Create the Droplet

In the DigitalOcean control panel: **Create › Droplets**.

1. Region: the one closest to your reviewers or users.
2. Image: **Ubuntu 24.04 (LTS) x64**.
3. Size: **Basic, Regular, 2 GB / 1 CPU**.
4. Authentication: **SSH key** (not a password).
5. Advanced options › **Add initialization scripts (free)**: paste the contents of [`deploy/digitalocean/cloud-init.yaml`](../deploy/digitalocean/cloud-init.yaml). It clones `https://github.com/r0kud0mukur0/burrow.git`; change that URL if you use a fork. Keep the target folder `/opt/burrow`; the rest of this guide uses it. (Droplets created from an earlier version of this guide use `/opt/ai-harness`; use that path in the commands below.)
6. Hostname: for example `burrow`. Create it.

With the `doctl` command line tool instead, save a copy of `cloud-init.yaml` with the corrected clone URL, then run:

```sh
doctl compute droplet create burrow \
  --region fra1 --image ubuntu-24-04-x64 --size s-1vcpu-2gb \
  --ssh-keys <your-key-fingerprint> \
  --user-data-file cloud-init.yaml --wait
```

First boot takes a few minutes. When it's done, `/opt/burrow` exists on the Droplet.

## 3. Point your hostname at it

Add an **A record** for your hostname (for example `demo`) with the Droplet's public IPv4 address. If the domain is on Cloudflare, set the record to **DNS only** (grey cloud) so Caddy can get its certificate.

Check it from your computer:

```sh
dig +short demo.example.com
```

## 4. Configure

SSH in and create the settings file:

```sh
ssh root@<droplet-ip>
cd /opt/burrow/deploy
cp .env.example .env
chmod 600 .env
```

Edit `.env`:

- Replace both `change-me` database passwords with long random values (`openssl rand -hex 24`).
- `ENGINE_BASE_URL` and `ENGINE_API_KEY`: your model provider's OpenAI-compatible address (ending in `/v1`) and key.
- `HARNESS_DEFAULT_MODEL`: the model to use, as listed by the provider.

  **Free option.** OpenRouter's free models cost nothing and are enough for an App Review demo. Create a key at openrouter.ai, then set `ENGINE_BASE_URL=https://openrouter.ai/api/v1`, `ENGINE_API_KEY` to the key, and `HARNESS_DEFAULT_MODEL` to a free model that supports tools, for example `nvidia/nemotron-3-ultra-550b-a55b:free`. Free models allow about 50 requests a day (more once the account has bought credit), share capacity with other users and can be slow or busy. Keyless services don't work: every message carries the assistant's instructions and tool list, about 20,000 characters, which is more than they accept.
- Add these lines:

  ```sh
  DEMO_DOMAIN=demo.example.com
  ACME_EMAIL=you@example.com
  # Optional: Sign in with Apple for the iOS app.
  HARNESS_APPLE_AUDIENCES=com.example.harness
  ```

  `DEMO_DOMAIN` is the hostname Caddy serves; despite the name, use it for a personal server too.

Leave the Cloudflare Access values empty. Caddy provides HTTPS and every request still needs a Burrow account.

## 5. Start it

```sh
cd /opt/burrow/deploy
docker compose -f compose.yml -f digitalocean/compose.demo.yml up -d --build
docker compose -f compose.yml -f digitalocean/compose.demo.yml ps
```

The first build compiles the server and takes 10–20 minutes on a 2 GB Droplet. Then open `https://demo.example.com` and check that the sign-in page loads with a valid certificate.

### Smaller Droplet: build elsewhere

On the 1 GB Droplet (`s-1vcpu-1gb`) the compiler runs out of memory. Build the image on any Linux machine with Docker and at least 4 GB of RAM, from a checkout of this repository:

```sh
docker build -f crates/harness-server/Dockerfile -t ai-harness:latest .
docker save ai-harness:latest | gzip | ssh root@<droplet-ip> 'gunzip | docker load'
```

Then start it on the Droplet without building:

```sh
docker compose -f compose.yml -f digitalocean/compose.demo.yml up -d --no-build
```

Running, the server and database use about 450 MB of the 1 GB, and cloud-init adds 2 GB of swap. To update later, repeat the build and copy, then run the same `up -d --no-build`.

To save typing, set the compose files once per shell:

```sh
export COMPOSE_FILE=compose.yml:digitalocean/compose.demo.yml
```

## 6. Accounts

Create your admin account:

```sh
docker compose exec harness harness create-admin --email you@example.com
```

For a personal server, add the people who use it as described in [Running it as your own private server](#running-it-as-your-own-private-server) and skip to step 8.

For a demo server, create the reviewer's account. Sign in to the web app as admin, open **Settings › Users › Add user**, and create `demo@example.com`. Choose **Type one** for the password and untick **Must change password at next sign-in**: reviewers can't complete that step.

Or from the command line, with an invite code:

```sh
docker compose exec harness harness invite --role user --email demo@example.com --days 30
curl -s -H 'content-type: application/json' \
  -d '{"invite":"<code>","email":"demo@example.com","name":"App Review","password":"<long random password>"}' \
  http://127.0.0.1:3100/v1/auth/register
```

Then sign in as the demo user and add sample content so every screen has something in it:

- two or three chats,
- one automation (for example a daily summary),
- a few memories,
- one integration that needs no personal account.

## 7. App Store Connect (demo servers only)

In App Store Connect › your app › **App Review Information**:

- **Sign-in required:** yes. Username `demo@example.com` and its password.
- **Notes:** "Burrow is a client for a self-hosted server. On the sign-in screen, enter the server address https://demo.example.com, keep Connection type on Direct, then sign in with the demo account. Shared chat links are read-only snapshots on the same server; there is no public feed."

Keep the Droplet running until the review is finished.

## 8. Keeping it healthy

- **Updates:** Ubuntu installs security updates on its own. To update Burrow:

  ```sh
  cd /opt/burrow && git pull
  cd deploy && docker compose -f compose.yml -f digitalocean/compose.demo.yml up -d --build
  ```

- **Backups:** turn on DigitalOcean's weekly Droplet backups, or dump the database:

  ```sh
  docker compose exec -T postgres pg_dump -U postgres -d harness -Fc > harness-$(date +%F).dump
  ```

- **Logs:** `docker compose -f compose.yml -f digitalocean/compose.demo.yml logs --tail=200 harness caddy`.

## Running it as your own private server

The steps above give you a working HTTPS server. For a server you and other people use every day, also do the following.

### Keep files and secrets across upgrades

The supplied `compose.yml` keeps the database in the `pgdata` volume and uploaded files, the embedding model and the key that encrypts saved API keys and integration sign-ins in the `harness-data` volume (`HARNESS_SECRETS_KEY_FILE=/data/secrets.key`). Nothing extra is needed. If your Droplet was set up from an older `compose.yml` without `harness-data`, run `git pull` and `docker compose -f compose.yml -f digitalocean/compose.demo.yml up -d`.

To avoid typing the `-f` files, add one line to `.env`, which Compose reads automatically:

```dotenv
COMPOSE_FILE=compose.yml:digitalocean/compose.demo.yml
```

With `COMPOSE_FILE` set, plain `docker compose ps`, `logs` and `exec` use both files.

### Add the people who use it

Sign in as admin and use **Settings › Users › Add user** for each person, or **Settings › Invite someone** to create an invite code they enter under **Have an invite code?** on the sign-in page. From your own computer, `burrow admin user add ann@example.com --name Ann` does the same. Keep **Must change password at next sign-in** ticked for real accounts.

### Decide how private it should be

With Caddy, anyone on the internet can reach the sign-in page; only Burrow accounts protect it. For a private server, consider one of these instead, described in [Reaching Burrow from outside your network](REMOTE_ACCESS.md):

- **Tailscale:** only your devices can reach the server. Use `compose.tailscale.yml` instead of `digitalocean/compose.demo.yml`, then close the web ports: `ufw delete allow 80/tcp`, `ufw delete allow 443/tcp` and `ufw delete allow 443/udp`.
- **Cloudflare Tunnel and Access:** people sign in with Cloudflare before they reach Burrow. Close the web ports the same way; the tunnel connects outwards.

If you switch away from Caddy, set `HARNESS_PUBLIC_URL=https://your-new-address` in `.env` (Caddy's overlay set it for you), and update `COMPOSE_FILE`.

### Choose the model deliberately

Free hosted models are rate-limited and shared. For daily use, put credit on your provider account and pick a model with tool support and a context window of at least 32k tokens, or point `ENGINE_BASE_URL` at your own engine over a private network such as Tailscale. Don't expose an unauthenticated engine to the internet.

### Back up the secrets key with the database

```sh
cd /opt/burrow/deploy
docker compose exec -T postgres pg_dump -U postgres -d harness -Fc > harness-$(date +%F).dump
docker compose cp harness:/data/secrets.key ./secrets.key.backup
chmod 600 harness-*.dump secrets.key.backup
```

Copy both off the Droplet. DigitalOcean's Droplet backups also include the Docker volumes.

## 9. Removing it

Destroy the Droplet in the control panel (or `doctl compute droplet delete burrow`) and delete the DNS record. Billing stops when the Droplet is destroyed.
