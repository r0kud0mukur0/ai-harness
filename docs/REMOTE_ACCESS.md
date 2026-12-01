# Reaching Burrow from outside your network

Out of the box, Burrow listens on `127.0.0.1:3100` on the Docker host only. This guide shows three ways to reach it from your phone and laptop, and how to check each one works.

Every option keeps Burrow's own sign-in. The network layer decides who can *reach* the server; each person still signs in with their Burrow email and password.

## Which should I pick?

| | Cloudflare Tunnel + Access | Tailscale | Public HTTPS (Caddy) |
|---|---|---|---|
| Reachable from | Anywhere, through a hostname you own | Only devices signed in to your tailnet | Anywhere |
| Open ports on your router | None | None | 80 and 443 |
| Identity check before Burrow | Yes (Cloudflare Access) | Yes (tailnet login) | No, only Burrow's sign-in |
| What phones and laptops need | A service token in the app and CLI | The Tailscale app | Nothing extra |
| You need | A domain on Cloudflare, a free Zero Trust account | A free Tailscale account | A domain and a public IP address |
| Good for | Family or team access from anywhere | Personal or small-group use | Public demo servers |

If you're unsure, pick **Tailscale** for a personal server and **Cloudflare Tunnel + Access** when people outside your tailnet need access. Use plain public HTTPS only for servers that are meant to be public, such as an App Review demo.

You can combine options. When `HARNESS_TAILSCALE=1` and Cloudflare Access are both configured, a request that didn't come through Tailscale is checked against Access instead of being refused.

All commands below run in the repository's `deploy/` directory on the Burrow host unless stated otherwise. If you created a `compose.override.yml` (for example for sandboxes in the [Proxmox guide](DEPLOY_PROXMOX.md)), add `-f compose.override.yml` to every command that lists `-f` files, because Compose only loads the override automatically when you pass no `-f` at all.

---

## Option A: Cloudflare Tunnel and Cloudflare Access

`cloudflared` makes an outbound connection to Cloudflare, so nothing is opened on your router. Cloudflare Access checks who you are before a request reaches Burrow, and Burrow verifies Access's signed token (JWT) on every request.

**You need:** a domain whose DNS is on Cloudflare (`example.com` below) and a Cloudflare Zero Trust account (the free plan is enough). The examples use `burrow.example.com`.

### A1. Create the Access application first

Protect the hostname before it goes live.

1. Open the Cloudflare dashboard and go to **Zero Trust**.
2. Go to **Access → Applications → Add an application → Self-hosted**.
3. Name it `Burrow`. Under the application domain, enter `burrow` as the subdomain and pick `example.com`. Leave the path empty so the whole hostname is covered.
4. Add a policy named `People`, action **Allow**, with an **Include** rule of **Emails** listing the people who may use Burrow in a browser.
5. Save the application.
6. Open the application again and copy its **Application Audience (AUD) Tag**. You need it in step A5.
7. Note your team domain. Zero Trust shows it under **Settings**, and it's also the address of the Access login page. It looks like `https://your-team.cloudflareaccess.com`.

### A2. Create a service token for the iPhone app and the CLI

The iOS app and the `burrow` CLI can't complete a browser login, so they use a service token.

1. In Zero Trust, go to **Access → Service credentials → Service Tokens → Create Service Token**.
2. Name it, for example `burrow-clients`, and choose a duration.
3. Copy the **Client ID** and **Client Secret**. The secret is shown only once. Store it in a password manager.
4. Go back to **Access → Applications → Burrow → Policies → Add a policy**.
5. Name it `Clients`, action **Service Auth**, with an **Include** rule of **Service Token** set to `burrow-clients`. Save.

You can create one token per person or device so you can revoke them separately.

### A3. Create the tunnel

1. In Zero Trust, go to **Networks → Tunnels → Create a tunnel**.
2. Choose **Cloudflared**, name it `burrow`, and save.
3. On the install page choose **Docker**. Copy only the token: the long string after `--token` in the command shown. Don't run the command; you add `cloudflared` to Compose in the next step.
4. Continue to the hostname step (called **Public Hostname** or **Published application routes**, depending on the dashboard version) and add:
   - **Subdomain:** `burrow`, **Domain:** `example.com`, path empty.
   - **Service type:** `HTTP`, **URL:** `harness:3100`.

   `harness` is the name of the Burrow service in `deploy/compose.yml`. It resolves inside the Compose network, which `cloudflared` will join. If you run `cloudflared` directly on the host instead of in Compose, use `127.0.0.1:3100`.
5. Save the tunnel.

### A4. Run cloudflared next to Burrow

1. Put the tunnel token in `deploy/.env`:

   ```dotenv
   CLOUDFLARE_TUNNEL_TOKEN=paste-the-tunnel-token-here
   ```

2. Create `deploy/compose.cloudflared.yml` with this content:

   ```yaml
   services:
     cloudflared:
       image: cloudflare/cloudflared:latest
       restart: unless-stopped
       command: tunnel --no-autoupdate run
       environment:
         TUNNEL_TOKEN: ${CLOUDFLARE_TUNNEL_TOKEN:?set CLOUDFLARE_TUNNEL_TOKEN in .env}
       depends_on:
         - harness
   ```

   This file is not part of the repository; keep it next to `compose.yml`. Pin a specific `cloudflared` version instead of `latest` if you prefer controlled upgrades.

### A5. Turn on Access verification in Burrow

1. Set the two Access values in `deploy/.env`, using your team domain and the AUD tag from step A1:

   ```dotenv
   CF_ACCESS_TEAM_DOMAIN=https://your-team.cloudflareaccess.com
   CF_ACCESS_AUD=paste-the-aud-tag-here
   ```

   Set both or neither. With only one set, the server refuses to start.

2. Start everything:

   ```sh
   docker compose -f compose.yml -f compose.cloudflared.yml up -d
   ```

3. Check the server log for `access=true`:

   ```sh
   docker compose -f compose.yml -f compose.cloudflared.yml logs --tail=50 harness | grep listening
   ```

From now on, every request except `/healthz` and `/v1/info` must carry a valid Access token, or Burrow answers `401`. The Burrow web page, the API and the clients all go through Access.

### A6. Connect your devices

- **Browser:** open `https://burrow.example.com`. Complete the Cloudflare login, then sign in to Burrow.
- **iPhone:** on the Burrow sign-in screen enter `https://burrow.example.com`, your email and password, set **Connection type** to **Cloudflare Access**, and fill in **Client ID** and **Client Secret** from step A2. To change them later, go to **Settings → Server connection**.
- **CLI:** run `burrow login`, enter the server URL, answer `c` at the `Connection: [d]irect, [c]loudflare Access, [t]ailscale` prompt, then paste the Client ID and Client Secret. Replace the token later with `burrow login --service-token`. For scripts, set `CF_ACCESS_CLIENT_ID` and `CF_ACCESS_CLIENT_SECRET` instead. See [Connecting clients](CONNECTING.md).

The apps also check whether the same address is reachable without Access (for example, at home with split DNS and the [built-in LAN listener](#lan-only-https-with-the-built-in-listener)) and then skip the service token automatically.

### A7. Verify

On the Burrow host:

```sh
curl -i http://127.0.0.1:3100/healthz
```

Expect `200 OK` and `ok`.

From another computer, without credentials:

```sh
curl -sI https://burrow.example.com/ | head -n 1
```

Expect a redirect (`302`) to your Cloudflare Access login, which proves the hostname is protected.

With the service token:

```sh
curl -s -H "CF-Access-Client-Id: $CF_ACCESS_CLIENT_ID" \
        -H "CF-Access-Client-Secret: $CF_ACCESS_CLIENT_SECRET" \
        https://burrow.example.com/v1/info
```

Expect JSON with `"name":"Burrow"` and `"access":true`. Finally run `burrow check` on a signed-in computer.

### Troubleshooting Cloudflare

- **`502` or "Bad gateway" from Cloudflare:** the tunnel can't reach Burrow. Check that the hostname's service is `http://harness:3100` and that `cloudflared` runs in the same Compose project: `docker compose -f compose.yml -f compose.cloudflared.yml ps`.
- **`401` from Burrow after logging in to Access:** `CF_ACCESS_AUD` doesn't match the application, or `CF_ACCESS_TEAM_DOMAIN` is wrong. Copy the AUD tag again and recreate the server with `docker compose -f compose.yml -f compose.cloudflared.yml up -d harness`.
- **The app or CLI gets a login page or `302`:** the service token is wrong, expired, or the application has no **Service Auth** policy for it.
- **Startup says "set both CF_ACCESS_TEAM_DOMAIN and CF_ACCESS_AUD, or neither":** one of the two is empty.

---

## Option B: Tailscale

Tailscale puts your devices on a private network (a tailnet). Nothing is exposed to the internet. `tailscale serve` provides HTTPS with a real certificate on the machine's MagicDNS name and passes the signed-in tailnet user to Burrow, which refuses requests that didn't come through it.

**You need:** a Tailscale account. The steps use the Compose sidecar in `deploy/compose.tailscale.yml`, which is the supported way to use Tailscale with the Docker deployment.

### B1. Prepare the tailnet

1. Sign in to the Tailscale admin console.
2. On the **DNS** page, enable **MagicDNS**, then enable **HTTPS Certificates**.
3. Go to **Settings → Keys → Generate auth key**. A reusable key isn't needed. Copy the key (it starts with `tskey-auth-`).

### B2. Configure Burrow

Add these lines to `deploy/.env` (they are already there, commented out, in `.env.example`):

```dotenv
TS_AUTHKEY=tskey-auth-paste-your-key
# Machine name in the tailnet. The default in compose.tailscale.yml is ai-harness.
TS_HOSTNAME=burrow
# Optional: only these tailnet logins may use Burrow (comma-separated).
HARNESS_TAILSCALE_USERS=you@example.com
```

`TS_HOSTNAME` decides your address: `https://<TS_HOSTNAME>.<your-tailnet>.ts.net`. If you leave it unset, the machine is called `ai-harness` and the address is `https://ai-harness.<your-tailnet>.ts.net`. The examples below use `burrow`.

You don't need to set `HARNESS_TAILSCALE=1` yourself: `compose.tailscale.yml` sets it, binds Burrow to `127.0.0.1:3100` inside the sidecar's network, and turns `HARNESS_ALLOW_NO_ACCESS` off.

### B3. Start it

```sh
docker compose -f compose.yml -f compose.tailscale.yml up -d
docker compose -f compose.yml -f compose.tailscale.yml ps
```

What this does:

- Starts a `tailscale` container that joins your tailnet with `TS_AUTHKEY`, using userspace networking (no TUN device or extra capabilities).
- Runs Burrow inside that container's network namespace and removes the base file's published port, so Burrow is no longer reachable on the host's `127.0.0.1:3100`.
- Loads `deploy/tailscale-serve.json`, which serves HTTPS on port 443 of the machine's `.ts.net` name and forwards `/` to `http://127.0.0.1:3100`.

The machine appears in the admin console under the name from `TS_HOSTNAME`. The first HTTPS request can take a few seconds while Tailscale gets the certificate.

If you edit `tailscale-serve.json`, recreate both containers; the file is mounted read-only and isn't reloaded automatically:

```sh
docker compose -f compose.yml -f compose.tailscale.yml up -d --force-recreate tailscale harness
```

After the first start, the node key is stored in the `tailscale-state` volume. Disable key expiry for this machine in the admin console (machine menu → **Disable key expiry**) so it doesn't drop off the tailnet in a few months.

### B4. Connect your devices

1. Install Tailscale on each device (App Store for iPhone; the Tailscale download page for macOS, Windows and Linux) and sign in to the same tailnet with a personal login.
2. **Browser:** open `https://burrow.<your-tailnet>.ts.net` and sign in to Burrow.
3. **iPhone:** on the sign-in screen enter that address, set **Connection type** to **Tailscale**, and sign in. If the server can't be reached, the app offers **Open Tailscale** so you can turn the VPN on.
4. **CLI:** `burrow login --server https://burrow.<your-tailnet>.ts.net`. The connection prompt defaults to Tailscale for `.ts.net` addresses; no token is needed. `burrow check` suggests `tailscale status` when it can't connect.

Use personal (user-owned) devices. `tailscale serve` doesn't send a user identity for tagged devices, so Burrow refuses them with `403 tailscale_required`.

### B5. Limit who can reach it (ACL tip)

By default every device in your tailnet can reach every other. To allow only certain people to reach Burrow, tag the machine and add a rule in **Access controls**. For example:

```json
{
  "tagOwners": { "tag:burrow": ["autogroup:admin"] },
  "grants": [
    { "src": ["you@example.com", "partner@example.com"], "dst": ["tag:burrow"], "ip": ["443"] }
  ]
}
```

Then apply the tag to the Burrow machine (machine menu → **Edit ACL tags**). Tagging the *server* is fine; it's tagged *client* devices that Burrow refuses. `HARNESS_TAILSCALE_USERS` adds a second check inside Burrow.

### B6. Verify

From a device on the tailnet:

```sh
curl -s https://burrow.<your-tailnet>.ts.net/v1/info
```

Expect `"tailscale":true`. From the Burrow host:

```sh
docker compose -f compose.yml -f compose.tailscale.yml exec tailscale tailscale status
docker compose -f compose.yml -f compose.tailscale.yml exec tailscale tailscale serve status
```

The second command should list `https://burrow.<your-tailnet>.ts.net` proxying to `http://127.0.0.1:3100`.

### Tailscale without Docker

If you run the `harness` binary directly on a host that has Tailscale installed, keep the server on its default loopback bind, set `HARNESS_TAILSCALE=1` in its environment, and run:

```sh
sudo tailscale serve --bg http://127.0.0.1:3100
```

Don't combine host-installed Tailscale with the Docker deployment and `HARNESS_TAILSCALE=1`: Docker forwards the published port from a bridge address, not loopback, so Burrow refuses every request. Use the sidecar above instead.

### Troubleshooting Tailscale

- **`403` with `tailscale_required`:** the request didn't come through `tailscale serve`, the device is tagged, or the login isn't in `HARNESS_TAILSCALE_USERS`. Open the `.ts.net` address with Tailscale on, from a personal device.
- **The `.ts.net` name doesn't resolve:** MagicDNS is off, or the device isn't connected. Run `tailscale status` on the device.
- **Certificate errors:** HTTPS Certificates is off for the tailnet. Turn it on, then recreate the `tailscale` container.
- **The sidecar exits at start:** `TS_AUTHKEY` is missing or expired. Generate a new key, update `.env`, and run the `up -d` command again.

---

## Option C: Public HTTPS

### Public HTTPS with Caddy

`deploy/digitalocean/compose.demo.yml` adds a Caddy container that gets a Let's Encrypt certificate and forwards to Burrow. Despite its folder name, it works on any host with a public IP address, including a Proxmox VM behind port forwarding.

This option has **no identity gate** in front of Burrow: anyone on the internet can load the sign-in page. Use strong passwords, create accounts yourself (Settings → Users) instead of handing out invite codes widely, and keep the server updated.

1. Point a DNS **A record** for `burrow.example.com` at your public IP address (for example `203.0.113.10`). If the domain is on Cloudflare, set the record to **DNS only** so Caddy can complete its HTTP challenge.
2. Forward TCP 80, TCP 443 and UDP 443 from your router to the Burrow host, and allow them in the host firewall.
3. Add to `deploy/.env`:

   ```dotenv
   DEMO_DOMAIN=burrow.example.com
   ACME_EMAIL=you@example.com
   ```

4. Start it:

   ```sh
   docker compose -f compose.yml -f digitalocean/compose.demo.yml up -d
   ```

   The overlay also sets `HARNESS_PUBLIC_URL=https://burrow.example.com`, which integration sign-in needs.

5. Verify from outside your network:

   ```sh
   curl -i https://burrow.example.com/healthz
   ```

   Expect `200 OK` with a valid certificate. Then sign in from a browser; the iOS app and CLI use **Direct**.

To use your own Caddy installed on the host instead, proxy to the loopback port and disable buffering so replies stream:

```caddyfile
burrow.example.com {
    reverse_proxy 127.0.0.1:3100 {
        flush_interval -1
    }
}
```

### LAN-only HTTPS with the built-in listener

Burrow has an optional second HTTPS listener for your home network. It gets a Let's Encrypt certificate through a Cloudflare DNS-01 challenge, so it needs no open ports, but it only accepts clients whose address is in `HARNESS_LAN_NETS`. It is not a public option. A common setup combines it with Option A: at home, local DNS points `burrow.example.com` at the Burrow host and the apps connect directly; away from home, the same name goes through Cloudflare.

1. Put `example.com` in a Cloudflare DNS zone. On your router or local DNS server, make `burrow.example.com` resolve to the Burrow host's LAN address, for example `10.0.0.20`.
2. In Cloudflare, create an API token limited to **Zone → DNS → Edit** for that zone only. Save it as the only content of `deploy/cloudflare_dns_token` and protect it:

   ```sh
   chmod 600 cloudflare_dns_token
   ```

   The server runs as UID 10001 inside the container; if it can't read the secret, run `sudo chown 10001 cloudflare_dns_token`.
3. In `deploy/compose.yml`, uncomment the six `HARNESS_LAN_*`/`HARNESS_TLS_DIR`/`HARNESS_ACME_AGREE_TOS`/`CLOUDFLARE_DNS_TOKEN_FILE` environment lines, the `secrets:` entry under the `harness` service, the top-level `secrets:` block, and the LAN port line. Change the port line to the host's LAN address:

   ```yaml
   - "10.0.0.20:443:8443"
   ```

4. Set the values in `deploy/.env`:

   ```dotenv
   HARNESS_LAN_BIND=0.0.0.0:8443
   HARNESS_LAN_DOMAIN=burrow.example.com
   HARNESS_LAN_NETS=10.0.0.0/24
   HARNESS_TLS_DIR=/data/tls
   HARNESS_ACME_AGREE_TOS=1
   CLOUDFLARE_DNS_TOKEN_FILE=/run/secrets/cloudflare_dns_token
   ```

   `HARNESS_ACME_AGREE_TOS=1` accepts the Let's Encrypt Subscriber Agreement. While testing, you can add `HARNESS_ACME_STAGING: "1"` to the `harness` environment to avoid production rate limits; remove it to get a trusted certificate.
5. Recreate the server and open `https://burrow.example.com` from a computer on the LAN:

   ```sh
   docker compose up -d harness
   ```

The certificate and ACME account are kept in `HARNESS_TLS_DIR` (the `harness-tls` volume). The server checks every 12 hours and renews when fewer than 30 days remain. Requests from addresses outside `HARNESS_LAN_NETS` get `403`. This listener doesn't check Cloudflare Access, so narrow `HARNESS_LAN_NETS` to your real LAN ranges. It also sets the address used for integration sign-in when `HARNESS_PUBLIC_URL` is empty.

---

## Final checks for any option

| Check | Command | Expected |
|---|---|---|
| Server is up (on the host) | `curl -i http://127.0.0.1:3100/healthz` | `200 OK`, body `ok` |
| Database and engine work (on the host) | `curl -s http://127.0.0.1:3100/readyz` | `{"db":true,"engine":true}` |
| Network gate is active | `curl -s https://<your address>/v1/info` (with token or tailnet) | `"access":true` or `"tailscale":true` |
| CLI end to end | `burrow check` | No errors |

With the Tailscale sidecar, Burrow isn't published on the host, so run the first two checks through the `.ts.net` address instead (`/healthz` and `/v1/info` work through any gate; `/readyz` needs the gate to pass).
