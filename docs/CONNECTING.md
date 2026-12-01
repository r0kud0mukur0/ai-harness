# Connecting clients

## Web

Open the server URL in a browser, such as `http://localhost:3100` or `https://ai.example.com`, and sign in with your email and password.

If Cloudflare Access protects the server, complete its browser sign-in first. The Burrow sign-in is separate. A server admin can create your account directly; invite codes are also supported for self-registration in the web UI.

The server serves the web UI itself. There is no separate web build or development server to run.

### Using Tailscale

Install Tailscale on the device, sign in to the same tailnet as the server, and open the server's `https://ai-harness.<tailnet>.ts.net` address (`ai-harness` is the default machine name; it is whatever `TS_HOSTNAME` is set to on the server). No Cloudflare Access service token is needed.

## CLI

### Download or build

Build `burrow` from source with Rust stable. The only release on the Releases page (0.1.0, titled "AI Harness", with `harness-cli` binaries) predates the current CLI and server; use it only once a newer release is published.

```sh
cargo build --release -p harness-cli
```

The built executable is `target/release/burrow` on Linux and macOS, or `target\release\burrow.exe` on Windows. Put it on your `PATH` or invoke it by its full path. Building needs only the Rust toolchain; you don't need Docker or Postgres for the CLI.

### Sign in

Run:

```sh
burrow login
```

The first login asks for:

1. **Server URL**, such as `https://ai.example.com`.
2. **Connection**: `[d]irect`, `[c]loudflare Access`, or `[t]ailscale`. The default is Tailscale for a `.ts.net` host and Direct otherwise. Cloudflare Access asks for the service token **Client ID** and **Client Secret**; Direct and Tailscale ask for no token. The secret prompt is hidden.
3. **Email** and **Password** for your Burrow account. The password prompt is hidden.

You can provide the server and email as flags:

```sh
burrow login --server https://ai.example.com --email you@example.com
```

Use `burrow login --service-token` to replace the Access service token. Use `burrow login --no-service-token` to remove it.

### Using Tailscale

Install Tailscale on the computer, sign in to the same tailnet as the server, and use the server's `https://<machine>.<tailnet>.ts.net` URL. Choose Tailscale at the connection prompt; no service token is needed. `burrow check` suggests `tailscale status` when the connection fails.

### Settings and secrets

Non-secret settings live in `config.json` under `harness/` (the project's earlier name, kept so existing sign-ins keep working) in the operating system's configuration directory. Common locations are:

- Linux: `~/.config/harness/config.json`, or `$XDG_CONFIG_HOME/harness/config.json` when set.
- macOS: `~/Library/Application Support/harness/config.json`.
- Windows: `%APPDATA%\harness\config.json`.

The file contains the server URL, connection type, email address, service-token Client ID, selected model, and last conversation ID. It does not contain the password, session token, or service-token Client Secret.

The session token and Client Secret go to the operating system credential store where available: Windows Credential Manager, macOS Keychain, or a Linux secret service. On a system without a usable credential store, the CLI falls back to `secrets.json` beside `config.json`. On Unix-like systems, it creates that file with mode `600`.

### Commands

`burrow --help` lists every command, grouped as Start, Chat, Projects, Library, Automations, Memory, Integrations, Account and Admin. `burrow <command> --help` shows the options and an example for each. The most common ones:

| Command | Purpose |
|---|---|
| `burrow login` | Ask for the server, connection type, optional Access token, email and password, then sign in. |
| `burrow check` | Test the connection to the server and the Cloudflare Access token. |
| `burrow whoami` | Show the signed-in account and server. |
| `burrow logout` | Sign out this computer and remove its saved session token. |
| `burrow register --invite CODE` | Create an account with an invite code. Add `--server URL` for a new server. |
| `burrow` or `burrow ui` | Open the interactive workspace (needs a terminal). |
| `burrow chat MESSAGE` | Start a chat and stream one reply. |
| `burrow chat -c MESSAGE` | Continue the last chat (`--continue`). |
| `burrow chat --conv CHAT MESSAGE` | Continue a chat by ID, unique prefix or title (`--chat` also works). |
| `burrow chat -m MODEL MESSAGE` | Use a model for this message (`--model`). |
| `burrow chat -t MESSAGE` | Print the model's thinking to stderr (`--thinking`). |
| `burrow chat --mode plan MESSAGE` | Start in Plan mode (plans without running tools); `build` runs tools. |
| `burrow chat --project NAME MESSAGE` | Start the new chat inside a project. |
| `burrow chat --attach FILE MESSAGE` | Upload a file and attach it (repeat for more). `--kb NAME` attaches a knowledge base. |
| `burrow chat list` | List the 20 most recent chats. `-s TEXT` searches titles and messages, `-n 50` shows more, `--pinned` and `--archived` filter. |
| `burrow chat get CHAT` | Print a chat's messages, or export it as Markdown or JSON. |
| `burrow chat rename CHAT TITLE` | Rename a chat. |
| `burrow chat pin CHAT` / `unpin` | Pin a chat to the top of the list, or unpin it. |
| `burrow chat archive CHAT` / `restore` | Archive a chat, or bring it back. |
| `burrow chat delete CHAT` | Delete a chat permanently (asks first; `--yes` skips the question). |
| `burrow chat share CHAT --yes` | Create a read-only link to a snapshot of the chat. `burrow chat unshare CHAT` revokes it. |
| `burrow chat stop` | Stop the running reply. If several are running, pass a run ID, prefix or chat title; `burrow chat runs` lists them. |
| `burrow model list` | List models; `*` marks your default. |
| `burrow model use MODEL` | Save the default model for new chats on this computer. |
| `burrow admin invite create --role user --email you@example.com --days 7` | Admin: create a one-time invite code. |

Every command accepts `--json` for compact JSON output (errors too), `--quiet` to hide confirmations, and `--color auto|always|never`. Data goes to stdout; prompts and progress go to stderr. Exit codes: `0` ok, `1` failed, `2` usage, `3` not signed in, `4` not found, `5` permission, `6` network or server.

The [user guide](USER_GUIDE.md#cli-cheat-sheet) has a longer cheat sheet covering projects, automations, memory, integrations and admin tasks.

Older command names (`burrow ls`, `show`, `rm`, `models`, `use-model`, `invite`, `job`, `mcp` and others) still work for existing scripts but are hidden from help. Use the names above in new scripts.

Examples:

```sh
burrow chat "Explain this repository"
burrow chat -c -m MODEL_ID -t "Continue with the next step"
burrow chat --conv CONVERSATION_ID "Reply in this conversation"
burrow --json chat list -n 100
```

Piped stdin is appended to the message after a blank line:

```sh
git diff | burrow chat "Review this change"
cat notes.txt | burrow chat "Summarize these notes"
```

If the message starts with a word that is also a subcommand, put `--` first: `burrow chat -- list the steps`.

`burrow chat` with no message and no piped input starts a simple line-by-line chat:

- `/new` to start a new conversation.
- `/model NAME` to switch models.
- `/exit` or `/quit` to leave. Ctrl-D also leaves.

Press Ctrl-C while a reply is streaming to stop that reply. The CLI asks the server to cancel the run. A lost network connection is retried by resuming the event stream rather than creating another reply.

### Environment overrides for scripts

These variables override saved settings:

| Variable | Meaning |
|---|---|
| `HARNESS_URL` | Server base URL. |
| `HARNESS_TOKEN` | Burrow device session token used as the bearer token. |
| `CF_ACCESS_CLIENT_ID` | Cloudflare Access service token Client ID. |
| `CF_ACCESS_CLIENT_SECRET` | Cloudflare Access service token Client Secret. |

Example for a shell script:

```sh
export HARNESS_URL=https://ai.example.com
export HARNESS_TOKEN=change-me
export CF_ACCESS_CLIENT_ID=change-me
export CF_ACCESS_CLIENT_SECRET=change-me
burrow chat "Summarize the current status"
```

Set both Access variables when the server needs a service token. Leave them unset for a direct connection without Access. Environment variables can be visible to child processes and may be recorded by job systems; protect them as secrets.

## iOS

The Burrow iOS app is available separately. Its source is not in this repository.

1. Enter the **Server URL**, **email**, and **password** for your Burrow account.
2. Choose the **Connection type**: **Direct**, **Cloudflare Access**, or **Tailscale**. Cloudflare Access shows the service token **Client ID** and **Client Secret** fields; Direct and Tailscale need no token.
3. Sign in. The app stores its secrets in the device Keychain.

To change the server address, connection type or service token later, open **Settings → Server connection**. Changing the server signs you out on that device.

### Using Tailscale

Install Tailscale on the iPhone, sign in to the same tailnet as the server, and use the server's `https://<machine>.<tailnet>.ts.net` URL with the Tailscale connection type. No service token is needed. The app can open the Tailscale app if the server is unreachable.

A server admin can create your account directly, or issue an invite code for self-registration. Complete registration with that invite in the web UI or with `burrow register --invite CODE`. Cloudflare Access service-token sign-in does not replace the Burrow account.

## Creating a Cloudflare Access service token

1. In Cloudflare Zero Trust, go to **Access → Service credentials → Service Tokens → Create**.
2. Name the token and choose its duration. Copy the **Client ID** and **Client Secret**. The secret is shown only once.
3. Open the Burrow application under **Access → Applications**.
4. Add a policy with action **Service Auth**. Include the service token you created.
5. Save the policy and application.

The token lets a client pass Cloudflare Access without an interactive browser login. Each user still signs in to Burrow with an email address and password. Keep the Client Secret private and revoke the token in Zero Trust if it is exposed.

The server must also have the correct `CF_ACCESS_TEAM_DOMAIN` and `CF_ACCESS_AUD` values so it verifies the Access JWT at the origin. See [Reaching Burrow from outside your network](REMOTE_ACCESS.md#option-a-cloudflare-tunnel-and-cloudflare-access).

## Interactive terminal workspace

Run `burrow` without a subcommand in a terminal. Type `/` to browse commands with descriptions; type to filter, use arrow keys to select, Tab to complete, Enter to run, and Escape to dismiss. Ctrl+P opens the command palette while preserving your message draft. Use `/chats` to find a conversation, `/sessions` to follow running work, `/projects` for projects, `/models` to choose a model, and `/help` for shortcuts. Exiting detaches; `/cancel` stops the current run. All clients use the same server conversations.

Create a private project with `/project-new Project name`, or connect an owned agent with `/project-connect AGENT_ID Project name`. In the project chat list, press `n` for a new chat or `m` for its map. Detailed map editing, impact, archive and restore commands are under `burrow project --help`. Coding availability depends on the server sandbox or connected workspace. Maps show known relationships and may be incomplete.

When using Cloudflare Access, clients probe the same server address anonymously. If the Burrow connection endpoint is reachable directly, they omit Cloudflare credentials while retaining your Burrow login. Otherwise they use your configured Access connection. Tailscale networking must already be available on the device. Mutations are never automatically replayed when a route changes.
