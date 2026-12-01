# Deploying Burrow on Proxmox VE

This guide takes you from a fresh Proxmox VE host to a working Burrow server in a virtual machine, with backups and upgrades. Allow about an hour, most of it waiting for the first build.

**What you end up with**

- A Debian VM running Postgres and Burrow in Docker, with the web app on `127.0.0.1:3100` inside the VM.
- An AI model from a machine on your network or from a hosted provider.
- Your admin account, and a way to add the people who use it.
- Nightly database dumps plus Proxmox VM backups.
- Optionally, per-user sandboxes so Burrow can run commands and edit files in isolated containers.

To reach Burrow from your phone or from outside your home, follow [Reaching Burrow from outside your network](REMOTE_ACCESS.md) at the end.

Throughout this guide, `10.0.0.20` stands for the Burrow VM's address, `10.0.0.30` for a machine that runs your model, and `burrow.example.com` for your hostname. Replace them with your own.

## 1. Before you start

You need:

- A Proxmox VE 8 or 9 host with internet access and a bridge for VMs (the default is `vmbr0`).
- An SSH key pair on your computer (`ssh-keygen -t ed25519` creates one).
- An OpenAI-compatible model endpoint. See [step 6](#6-choose-an-engine) for the choices.

### Sizing the VM

The VM runs Burrow and Postgres only. The model runs elsewhere, or on its own VM, and needs its own resources.

| | Minimum | Recommended |
|---|---|---|
| vCPU | 2 | 4 |
| Memory | 4 GB | 8 GB |
| Disk | 32 GB | 64 GB |

Memory matters most during the first build: compiling the server needs about 4 GB, and less than that makes the compiler fail. Running, Burrow and Postgres use under 1 GB, plus about 500 MB when the built-in embedding model for file search is loaded. The disk holds the Docker build cache (several GB), the database, uploaded files and the embedding model (about 470 MB).

## 2. Create the VM

Choose **one** of the two ways below.

### Option A: Debian cloud image with cloud-init (fastest)

Run these on the Proxmox host (**Datacenter → your node → Shell**, or SSH as root). Pick an unused VM ID; this guide uses `120`. Replace `local-lvm` if your VM storage has another name.

1. Download the Debian 13 cloud image:

   ```sh
   cd /var/lib/vz/template
   wget https://cloud.debian.org/images/cloud/trixie/latest/debian-13-genericcloud-amd64.qcow2
   ```

2. Create the VM and import the image as its disk:

   ```sh
   qm create 120 --name burrow --ostype l26 --machine q35 \
     --cores 4 --cpu host --memory 8192 --balloon 0 \
     --net0 virtio,bridge=vmbr0 --scsihw virtio-scsi-single \
     --agent enabled=1 --serial0 socket --vga serial0
   qm set 120 --scsi0 local-lvm:0,import-from=/var/lib/vz/template/debian-13-genericcloud-amd64.qcow2,discard=on,iothread=1
   qm set 120 --boot order=scsi0 --ide2 local-lvm:cloudinit
   qm disk resize 120 scsi0 64G
   ```

3. Configure cloud-init. Put your public key on the host first (for example with `scp ~/.ssh/id_ed25519.pub root@<proxmox-host>:/root/burrow.pub`):

   ```sh
   qm set 120 --ciuser burrow --sshkeys /root/burrow.pub --ipconfig0 ip=dhcp
   ```

   For a fixed address, use `--ipconfig0 ip=10.0.0.20/24,gw=10.0.0.1` and add `--nameserver 10.0.0.1`.

4. Start the VM and find its address:

   ```sh
   qm start 120
   ```

   The address appears after a minute in the VM's **Summary** page once the guest agent runs (step 3), or in your router's DHCP list.

### Option B: install from an ISO in the web UI

1. Download the Debian 13 netinst ISO (or Ubuntu Server 24.04 LTS) and upload it under **your node → local → ISO Images → Upload**.
2. Click **Create VM** and fill in:
   - **General:** Name `burrow`.
   - **OS:** the ISO you uploaded, type Linux.
   - **System:** Machine `q35`, tick **Qemu Agent**.
   - **Disks:** Bus `SCSI`, 64 GB, tick **Discard** and **IO thread**.
   - **CPU:** 4 cores, Type `host`.
   - **Memory:** 8192 MB.
   - **Network:** Bridge `vmbr0`, Model `VirtIO`.
3. Start the VM, open **Console** and install the OS. Choose only **SSH server** and **standard system utilities** in the software selection, and create a user named `burrow`.
4. After the install, copy your key from your computer: `ssh-copy-id burrow@10.0.0.20`.

## 3. Prepare the operating system

SSH in from your computer:

```sh
ssh burrow@10.0.0.20
```

Install updates and the tools you need:

```sh
sudo apt-get update && sudo apt-get -y full-upgrade
sudo apt-get install -y qemu-guest-agent git ca-certificates curl unattended-upgrades
sudo systemctl enable --now qemu-guest-agent
sudo dpkg-reconfigure -f noninteractive unattended-upgrades
```

The guest agent lets Proxmox show the VM's address and freeze the file system cleanly during backups. Reboot if the upgrade installed a new kernel: `sudo reboot`.

## 4. Install Docker from Docker's repository

Use Docker's own apt repository so you get current Docker Engine and the Compose plugin. These commands are for Debian; on Ubuntu, replace `linux/debian` with `linux/ubuntu` in both URLs.

```sh
sudo install -m 0755 -d /etc/apt/keyrings
sudo curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc
sudo chmod a+r /etc/apt/keyrings/docker.asc
echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian $(. /etc/os-release && echo "$VERSION_CODENAME") stable" \
  | sudo tee /etc/apt/sources.list.d/docker.list > /dev/null
sudo apt-get update
sudo apt-get install -y docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin
```

Let your user run Docker without `sudo`, then log out and back in:

```sh
sudo usermod -aG docker "$USER"
exit
```

Membership of the `docker` group is equivalent to root on this VM; give it only to people who administer the server.

Check that it works:

```sh
docker version
docker compose version
```

## 5. Get the source and create the settings file

1. Clone the repository into `/opt/burrow`:

   ```sh
   sudo install -d -o "$USER" -g "$USER" /opt/burrow
   git clone https://github.com/r0kud0mukur0/burrow.git /opt/burrow
   cd /opt/burrow/deploy
   ```

2. Create `.env` from the example and make it private:

   ```sh
   cp .env.example .env
   chmod 600 .env
   ```

3. Generate two database passwords:

   ```sh
   openssl rand -hex 24
   openssl rand -hex 24
   ```

4. Edit `.env` (`nano .env`) and set:
   - `POSTGRES_PASSWORD` to the first value.
   - `HARNESS_DB_PASSWORD` to the second value. Keep it to letters and digits; it is inserted into a URL.
   - The engine values, described in the next step.

   Leave `CF_ACCESS_TEAM_DOMAIN` and `CF_ACCESS_AUD` empty for now and keep `HARNESS_ALLOW_NO_ACCESS=1`. The published port stays on `127.0.0.1`, so nothing outside the VM can reach Burrow yet.

5. Create `deploy/compose.override.yml` so uploaded files, the embedding model and the secrets key survive container upgrades, and so integrations can store API keys and sign-ins:

   ```yaml
   services:
     harness:
       environment:
         HARNESS_PUBLIC_URL: ${HARNESS_PUBLIC_URL:-}
         HARNESS_SECRETS_KEY_FILE: /data/secrets.key
       volumes:
         - harness-data:/data

   volumes:
     harness-data:
   ```

   Then add the address people will use to `.env`. You'll set this up in the remote-access guide; you can change it later:

   ```dotenv
   HARNESS_PUBLIC_URL=https://burrow.example.com
   ```

   `docker compose` loads `compose.override.yml` automatically. When a later guide tells you to pass files with `-f`, add `-f compose.override.yml` too.

## 6. Choose an engine

Burrow talks to any server with an OpenAI-compatible `/v1/models` and streaming `/v1/chat/completions`. Pick a model that supports tool calls: Burrow offers tools with every message. Each request also carries instructions and tool descriptions of roughly 20,000 characters, so the model needs a context window of at least 32k tokens.

Set three values in `.env`:

| Variable | Meaning |
|---|---|
| `ENGINE_BASE_URL` | The engine's base URL, ending in `/v1`. |
| `ENGINE_API_KEY` | Its API key, or empty when it needs none. |
| `HARNESS_DEFAULT_MODEL` | A model ID exactly as the engine lists it. Empty uses the first model listed. |

### A local engine on another machine

Running the model on a separate machine with a GPU (or a Mac with lots of memory) keeps the Burrow VM small.

**Ollama.** Make it listen on the network and raise its context window. On the model machine:

```sh
sudo systemctl edit ollama
```

Add these lines, save, then restart with `sudo systemctl restart ollama`:

```ini
[Service]
Environment="OLLAMA_HOST=0.0.0.0:11434"
Environment="OLLAMA_CONTEXT_LENGTH=32768"
```

Then in Burrow's `.env`:

```dotenv
ENGINE_BASE_URL=http://10.0.0.30:11434/v1
ENGINE_API_KEY=
HARNESS_DEFAULT_MODEL=your-model:tag
```

**llama.cpp server.** Start it with tool-call templates enabled, for example `llama-server -m model.gguf --host 0.0.0.0 --port 8080 --jinja -c 32768`, and use `ENGINE_BASE_URL=http://10.0.0.30:8080/v1`. Add `--api-key` on the server and the same value in `ENGINE_API_KEY` if other machines share the network.

**vLLM** and **LM Studio** work the same way; see the engine table in [Self-hosting](SELF_HOSTING.md#choosing-an-engine).

Don't use `localhost` or `127.0.0.1` in `ENGINE_BASE_URL`: inside the container those mean the container itself. If the engine runs on the Burrow VM itself, use `http://host.docker.internal:PORT/v1`.

Check the engine from the Burrow VM and copy a model ID:

```sh
curl -s http://10.0.0.30:11434/v1/models
```

### A hosted provider

Any OpenAI-compatible provider works. For OpenRouter:

1. Create an API key at openrouter.ai.
2. In `.env`:

   ```dotenv
   ENGINE_BASE_URL=https://openrouter.ai/api/v1
   ENGINE_API_KEY=your-openrouter-key
   HARNESS_DEFAULT_MODEL=provider/model-name
   ```

3. List the models with your key and pick one that supports tools:

   ```sh
   curl -s -H "Authorization: Bearer $KEY" https://openrouter.ai/api/v1/models | head -c 2000
   ```

With a hosted provider, your messages, files and memories are sent to that provider. Tell the people who use your server.

## 7. Build and start

From `/opt/burrow/deploy`:

```sh
docker compose up -d --build
```

The first build compiles the server and takes 10 to 20 minutes on 4 vCPUs. Later starts take seconds.

Check that both containers are running and healthy:

```sh
docker compose ps
docker compose logs --tail=50 harness
```

The log should end with a `harness listening` line, and before your first account exists it warns `no accounts yet`. Then test from the VM:

```sh
curl -i http://127.0.0.1:3100/healthz
curl -s http://127.0.0.1:3100/readyz
```

Expect `200 OK` with `ok`, then `{"db":true,"engine":true}`. If `engine` is `false`, see [Troubleshooting](#troubleshooting).

## 8. Create your admin account

```sh
read -rsp 'Admin password (10+ characters): ' HARNESS_ADMIN_PASSWORD; echo
HARNESS_ADMIN_PASSWORD="$HARNESS_ADMIN_PASSWORD" docker compose exec -e HARNESS_ADMIN_PASSWORD \
  harness harness create-admin --email you@example.com --name "Your Name"
unset HARNESS_ADMIN_PASSWORD
```

This keeps the password out of your shell history and off the screen. It prints `created admin you@example.com (...)`.

Open the web app before setting up remote access, through an SSH tunnel from your computer:

```sh
ssh -L 3100:127.0.0.1:3100 burrow@10.0.0.20
```

Then browse to <http://localhost:3100> and sign in.

## 9. Add people

Pick one way per person:

- **Create the account yourself (recommended).** In the web app, go to **Settings → Users → Add user**. Enter their name and email, choose **Generate** or **Type one** for the password, and leave **Must change password at next sign-in** ticked. Give them the password privately. From the CLI: `burrow admin user add ann@example.com --name Ann`.
- **Send an invite code.** Go to **Settings → Invite someone**, or run on the VM:

  ```sh
  docker compose exec harness harness invite --role user --email ann@example.com --days 7
  ```

  They choose **Have an invite code?** on the web sign-in page, or run `burrow register --invite CODE --server https://burrow.example.com`.

Each person's chats, memories, files and automations are kept apart by Postgres row-level security; a chat is visible to others only when its owner shares it.

## 10. Reach it from your devices

Follow [Reaching Burrow from outside your network](REMOTE_ACCESS.md). For a home server, Tailscale is the simplest; Cloudflare Tunnel with Access works without installing anything on each phone except the Burrow app. Then connect the clients as described in [Connecting clients](CONNECTING.md), and see the [User guide](USER_GUIDE.md).

Optional extras:

- **Web search:** add SearXNG as described in [Self-hosting: Web search](SELF_HOSTING.md#web-search).
- **Official coding CLIs in a project terminal:** see `deploy/PROVIDER-CLIS.md` (needs sandboxes, below).

## 11. Optional: per-user sandboxes and VM tools

Without sandboxes, Burrow chats, searches, reads files you upload and runs automations, but it can't run shell commands. With sandboxes, each person gets their own unprivileged Proxmox container where Burrow runs `run_shell`, `read_file`, `write_file` and `list_files`, plus the chat inspector's **Files**, **Changes**, **Terminal** and **Browser** panels in projects. A container is created on first use, stopped after 30 idle minutes, and keeps its `/workspace`. By default only admins get one (`HARNESS_SANDBOX_USERS=admins`; also `all` or `none`).

This is an advanced setup that changes your Proxmox host's networking, firewall and permissions. Read it all before starting, and keep console access to the host in case a firewall change locks you out.

### What `deploy/proxmox` provides

| File | Where it goes | What it does |
|---|---|---|
| `provisioner.toml.example` | On the Burrow VM; mounted into the container | Proxmox API URL, node name, API token file and pinned TLS fingerprint; the template ID, pool, storage, bridge and firewall group for sandboxes; the control-channel listen address and certificates. |
| `60-agentnet.yaml.example` | `/etc/netplan/60-agentnet.yaml` on the Burrow VM (if it uses netplan) | Gives the VM's second network card the address `10.88.0.1/24` on the isolated sandbox network, with no gateway. |
| `cluster.fw.fragment` | Merged into `/etc/pve/firewall/cluster.fw` | Turns the Proxmox firewall on with permissive defaults and defines the `sandbox` security group: sandboxes may only reach `10.88.0.1` (control port 7443, plus 3128 and 53 for the egress proxy and DNS). |
| `host.fw.fragment` | `/etc/pve/nodes/<node>/host.fw` | Keeps existing guests' traffic working once bridge filtering is on. |
| `template.fw` | `/etc/pve/firewall/<template-id>.fw` | Drops all traffic for the template and every clone except what the `sandbox` group allows. |
| `sandboxd.toml` | `/etc/sandboxd/config.toml` in the template | Tells the in-container daemon where the control channel is and which user runs commands. |
| `sandboxd.service` | `/etc/systemd/system/sandboxd.service` in the template | Runs `sandboxd`, which dials out to Burrow and runs each command as the unprivileged `agent` user. |

Two binaries come from this repository: `harness-provisioner` (creates certificates and checks the Proxmox API) and `sandboxd` (baked into the template).

### How it fits together

- A Proxmox SDN VNet (`agentnet`) with **no uplink**: sandboxes have no route to your LAN or the internet.
- The Burrow VM gets a second network card on `agentnet` with `10.88.0.1`. The Burrow container listens there on port 7443 for sandboxes to dial in over mutually authenticated TLS.
- An API token for a dedicated Proxmox user that can only clone the template into a pool and manage containers in it.
- Sandbox `2000+n` gets the address `10.88.0.(10+n)`, so container IDs 2001 to 2200 must be free.

### Steps

Run host commands in the Proxmox host shell, VM commands on the Burrow VM. Replace `<node>` with your node name and `120` with your VM ID.

1. **User, role and pool** (host):

   ```sh
   pveum pool add agents --comment "Burrow sandboxes"
   pveum role add AgentSandbox --privs "VM.Allocate,VM.Audit,VM.Clone,VM.Config.CPU,VM.Config.Memory,VM.Config.Disk,VM.Config.Network,VM.PowerMgmt,VM.Snapshot,VM.Snapshot.Rollback,Pool.Audit"
   pveum user add burrow@pve --comment "Burrow provisioner, API token only"
   pveum user token add burrow@pve provisioner --privsep 1
   ```

   Copy the token secret it prints into a file on the Burrow VM, for example `/opt/burrow/sandbox/secrets/proxmox-token`, with mode 600. Don't paste it into chat or tickets.

2. **Permissions** (host). With a privilege-separated token, give the rights to both the user and the token:

   ```sh
   for who in "--users burrow@pve" "--tokens burrow@pve!provisioner"; do
     pveum acl modify /pool/agents $who --roles AgentSandbox
     pveum acl modify /storage/local-lvm $who --roles PVEDatastoreUser
   done
   ```

3. **Isolated network** (host):

   ```sh
   pvesh create /cluster/sdn/zones --zone agents --type simple
   pvesh create /cluster/sdn/vnets --vnet agentnet --zone agents --alias "Burrow sandboxes, no uplink"
   pvesh set /cluster/sdn
   for who in "--users burrow@pve" "--tokens burrow@pve!provisioner"; do
     pveum acl modify /sdn/zones/agents/agentnet $who --roles PVESDNUser
   done
   ```

4. **Firewall** (host). Schedule an automatic switch-off first, so a mistake can't lock you out, then install the fragments and cancel the switch-off once everything still works:

   ```sh
   systemd-run --on-active=240 --unit=burrow-fw-deadman /usr/bin/pvesh set /cluster/firewall/options --enable 0
   # Copy host.fw.fragment to /etc/pve/nodes/<node>/host.fw
   # Merge cluster.fw.fragment into /etc/pve/firewall/cluster.fw
   pve-firewall compile >/dev/null && pve-firewall status
   # Check the web UI, SSH and your other guests still work, then:
   systemctl stop burrow-fw-deadman.timer
   ```

5. **Second network card on the Burrow VM** (host, then VM):

   ```sh
   qm set 120 --net1 virtio,bridge=agentnet,firewall=0
   ```

   On the VM, give the new card `10.88.0.1/24` with no gateway. With netplan, adapt `60-agentnet.yaml.example` (match the new card's MAC address); on Debian with ifupdown, add an `iface ... inet static` stanza with `address 10.88.0.1/24` to `/etc/network/interfaces`.

6. **Build the tools and certificates** (VM), in a throwaway Rust container so nothing is installed on the VM:

   ```sh
   cd /opt/burrow
   docker run --rm -v "$PWD":/src -w /src rust:1-bookworm \
     cargo build --release -p harness-provisioner -p sandboxd
   mkdir -p sandbox/pki sandbox/secrets
   target/release/harness-provisioner -c sandbox/provisioner.toml pki-init \
     --public-dir sandbox/pki --secret-dir sandbox/secrets
   ```

   Copy `deploy/proxmox/provisioner.toml.example` to `sandbox/provisioner.toml` first and edit it: your Proxmox address, node name, `token_id = "burrow@pve!provisioner"`, the host certificate fingerprint (`openssl x509 -noout -fingerprint -sha256 -in /etc/pve/local/pve-ssl.pem` on the host), and the file paths under `/opt/burrow/sandbox/` (`secrets/proxmox-token`, `pki/…`, `secrets/…`). Keep `[control] listen = "10.88.0.1:7443"`; Burrow overrides it inside the container. Then check the API: `target/release/harness-provisioner -c sandbox/provisioner.toml ping`.

7. **Template container** (host). Create an unprivileged Debian container (ID 9000 in the example config) on `agentnet` with a temporary second card on `vmbr0` for package installs. Inside it: install the tools you want sandboxes to have, create the `agent` user (UID 1000) and `/workspace` owned by it, copy in `sandboxd`, `sandbox/pki/sandbox-ca.pem` as `/etc/sandboxd/ca.pem`, `sandboxd.toml` as `/etc/sandboxd/config.toml` and `sandboxd.service`, and enable the service. Then clear `/etc/machine-id` and SSH host keys, stop it, remove the temporary card, copy `template.fw` to `/etc/pve/firewall/9000.fw`, run `pct template 9000`, and grant the token read and clone access:

   ```sh
   for who in "--users burrow@pve" "--tokens burrow@pve!provisioner"; do
     pveum acl modify /vms/9000 $who --roles PVETemplateUser
   done
   ```

8. **Connect Burrow** (VM). Replace `deploy/compose.override.yml` with this version, which keeps step 5's settings and adds the sandbox ones. The `sandbox` folder is mounted at the same path inside the container, so the paths in `provisioner.toml` work both on the VM and in the container:

   ```yaml
   services:
     harness:
       environment:
         HARNESS_PUBLIC_URL: ${HARNESS_PUBLIC_URL:-}
         HARNESS_SECRETS_KEY_FILE: /data/secrets.key
         HARNESS_PROVISIONER_CONFIG: /opt/burrow/sandbox/provisioner.toml
         HARNESS_CONTROL_LISTEN: 0.0.0.0:7443
         HARNESS_SANDBOX_USERS: admins
       volumes:
         - harness-data:/data
         - /opt/burrow/sandbox:/opt/burrow/sandbox:ro
       ports:
         - "10.88.0.1:7443:7443"

   volumes:
     harness-data:
   ```

   The container runs as UID 10001, so let it read the files: `sudo chown -R 10001 /opt/burrow/sandbox`. Recreate with `docker compose up -d harness` and check the log for `sandboxes disabled` errors.

Ask Burrow in a chat to run `uname -a`. The first request clones your sandbox and takes up to a minute. If the log says `sandboxes disabled`, chat keeps working; fix the reported problem and recreate the container.

For the browser panel, see [Chat workspace](CHAT-WORKSPACE.md). Sandboxes have no internet access unless you also set up the egress proxy.

## 12. Backups

Use both layers: Proxmox backups restore the whole VM quickly, and database dumps let you restore Burrow's data anywhere.

### Proxmox VM backups

1. Go to **Datacenter → Backup → Add**.
2. Select the Burrow VM, a storage for backups (ideally on another disk or a Proxmox Backup Server), a schedule such as daily at 02:00, **Mode: Snapshot**, and **Compression: ZSTD**.
3. Under **Retention**, keep for example 7 daily and 4 weekly.

To run one now from the host shell:

```sh
vzdump 120 --mode snapshot --compress zstd --storage local
```

With the guest agent installed, Proxmox freezes the file system during the snapshot, so Postgres's files are consistent.

### Nightly database dump

On the VM, create `/usr/local/bin/burrow-backup`:

```sh
#!/bin/sh
set -eu
dir=/var/backups/burrow
mkdir -p "$dir"
cd /opt/burrow/deploy
docker compose exec -T postgres pg_dump -U postgres -d harness -Fc > "$dir/harness-$(date +%F).dump"
docker compose cp harness:/data/secrets.key "$dir/secrets.key"
chmod 600 "$dir"/*
find "$dir" -name 'harness-*.dump' -mtime +14 -delete
```

Make it executable and run it every night at 03:00:

```sh
sudo chmod 755 /usr/local/bin/burrow-backup
echo '0 3 * * * root /usr/local/bin/burrow-backup' | sudo tee /etc/cron.d/burrow-backup
sudo /usr/local/bin/burrow-backup && ls -l /var/backups/burrow
```

Copy `/var/backups/burrow` off the VM regularly. Keep `secrets.key` with the dumps: without it, saved API keys and integration sign-ins can't be decrypted. Uploaded files live in the `harness-data` volume, which VM backups include.

To restore a dump, follow [Self-hosting: Backups](SELF_HOSTING.md#backups).

## 13. Upgrades

Back up first, then from `/opt/burrow/deploy`:

```sh
cd /opt/burrow && git pull
cd deploy
docker compose build harness
docker compose up -d
docker compose logs --tail=100 harness
```

Database migrations run when the server starts. Unattended upgrades install Debian security updates; reboot the VM occasionally for kernel updates. Update Docker's own images with `docker compose pull postgres` followed by `docker compose up -d`. Remove old build layers when the disk fills: `docker builder prune`.

## Troubleshooting

Start with:

```sh
docker compose ps
docker compose logs --tail=200 harness
curl -s http://127.0.0.1:3100/readyz
```

- **The build stops with a killed compiler or "signal: 9":** the VM ran out of memory. Give it at least 4 GB (with `--balloon 0`) and build again.
- **`set POSTGRES_PASSWORD in .env` or `set ENGINE_BASE_URL in .env`:** you ran Compose outside `deploy/`, or `.env` is missing that value.
- **`engine: false` in `/readyz`:** from the VM, run `curl -s $ENGINE_BASE_URL/models` with the same URL. If that fails, the engine isn't listening on the network or a firewall blocks it. If it works from the VM but not from Burrow, check that you didn't use `localhost`.
- **Replies fail with a model error:** `HARNESS_DEFAULT_MODEL` must match an ID from `/v1/models` exactly, and the model must support streaming and tools.
- **Replies are cut off or the model ignores its tools:** raise the engine's context window to 32k tokens or more.
- **Integrations say "secrets are not enabled" or ask you to set `HARNESS_PUBLIC_URL`:** add `compose.override.yml` from step 5 and set `HARNESS_PUBLIC_URL`, then `docker compose up -d harness`.
- **Uploaded files disappeared after an upgrade:** `/data` wasn't a volume. Add the override from step 5 before uploading again.
- **A changed database password isn't accepted:** the passwords in `.env` are applied only when the Postgres volume is first created. See [Self-hosting: Troubleshooting](SELF_HOSTING.md#troubleshooting).
- **No VM address in the Proxmox summary:** the guest agent isn't running. `sudo systemctl status qemu-guest-agent` on the VM, and check that **Qemu Agent** is enabled in the VM's **Options**.

For remote-access problems, see the troubleshooting parts of [Reaching Burrow from outside your network](REMOTE_ACCESS.md).
