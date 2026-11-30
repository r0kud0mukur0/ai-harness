# Connecting clients

## Web

Open the server URL in a browser, such as `http://localhost:3100` or `https://ai.example.com`, and sign in with your email and password.

If Cloudflare Access protects the server, complete its browser sign-in first. The AI Harness sign-in is separate. A server admin can create your account directly; invite codes are also supported for self-registration in the web UI.

The server serves the web UI itself. There is no separate web build or development server to run.

### Using Tailscale

Install Tailscale on the device, sign in to the same tailnet as the server, and open the server's `https://ai-harness.<tailnet>.ts.net` address. No Cloudflare Access service token is needed.

## CLI

### Download or build

Download `harness-cli` for your operating system from the repository's Releases page, or build it with Rust stable:

```sh
cargo build --release -p harness-cli
```

The built executable is `target/release/harness-cli` on Linux and macOS, or `target\release\harness-cli.exe` on Windows. Put it on your `PATH` or invoke it by its full path.

### Sign in

Run:

```sh
harness-cli login
```

The first login asks for:

1. **Server URL**, such as `https://ai.example.com`.
2. **Connection**: `[d]irect`, `[c]loudflare Access`, or `[t]ailscale`. The default is Tailscale for a `.ts.net` host and Direct otherwise. Cloudflare Access asks for the service token **Client ID** and **Client Secret**; Direct and Tailscale ask for no token. The secret prompt is hidden.
3. **Email** and **Password** for your AI Harness account. The password prompt is hidden.

You can provide the server and email as flags:

```sh
harness-cli login --server https://ai.example.com --email you@example.com
```

Use `harness-cli login --service-token` to replace the Access service token. Use `harness-cli login --no-service-token` to remove it.

### Using Tailscale

Install Tailscale on the computer, sign in to the same tailnet as the server, and use the server's `https://ai-harness.<tailnet>.ts.net` URL. Choose Tailscale at the connection prompt; no service token is needed. `harness-cli check` suggests `tailscale status` when the connection fails.

### Settings and secrets

Non-secret settings live in `config.json` under `harness/` in the operating system's configuration directory. Common locations are:

- Linux: `~/.config/harness/config.json`, or `$XDG_CONFIG_HOME/harness/config.json` when set.
- macOS: `~/Library/Application Support/harness/config.json`.
- Windows: `%APPDATA%\harness\config.json`.

The file contains the server URL, connection type, email address, service-token Client ID, selected model, and last conversation ID. It does not contain the password, session token, or service-token Client Secret.

The session token and Client Secret go to the operating system credential store where available: Windows Credential Manager, macOS Keychain, or a Linux secret service. On a system without a usable credential store, the CLI falls back to `secrets.json` beside `config.json`. On Unix-like systems, it creates that file with mode `600`.

### Commands

| Command | Purpose |
|---|---|
| `harness-cli login` | Ask for server, optional Access token, email, and password, then sign in. |
| `harness-cli chat MESSAGE` | Start a conversation and stream one reply. |
| `harness-cli chat -c MESSAGE` | Continue the last conversation. The long form is `--continue`. |
| `harness-cli chat --conv ID MESSAGE` | Continue a conversation by full ID, unique prefix, or the short suffix shown by `ls`. |
| `harness-cli chat -m MODEL MESSAGE` | Use a model for this chat. The long form is `--model`. |
| `harness-cli chat -t MESSAGE` | Print the model's thinking to stderr. The long form is `--thinking`. |
| `harness-cli chat` | Start the interactive REPL when no message or piped input is supplied. |
| `harness-cli ls` | List the 20 most recent conversations. |
| `harness-cli ls -q QUERY -n 50` | Search titles and messages, returning up to 50 conversations. The long forms are `--query` and `--limit`. |
| `harness-cli show ID` | Print the active branch of a conversation. |
| `harness-cli rm ID` | Delete a conversation. |
| `harness-cli models` | List engine models and mark the selected default. |
| `harness-cli use-model MODEL` | Save the CLI's default model. |
| `harness-cli whoami` | Show the signed-in account and server. |
| `harness-cli logout` | Sign out this device and remove its saved session token. |
| `harness-cli register --invite CODE` | Create an account with an invite. Add `--server URL` for a new server. |
| `harness-cli invite --role user --email you@example.com --days 7` | Admin: create a one-time invite. `--role` also accepts `admin`; email is optional and days defaults to 7. |

Examples:

```sh
harness-cli chat "Explain this repository"
harness-cli chat -c -m MODEL_ID -t "Continue with the next step"
harness-cli chat --conv CONVERSATION_ID "Reply in this conversation"
```

Piped stdin is appended to the message after a blank line:

```sh
git diff | harness-cli chat "Review this change"
cat notes.txt | harness-cli chat "Summarize these notes"
```

With no message, the interactive REPL accepts:

- `/new` to start a new conversation.
- `/model NAME` to switch models.
- `/exit` or `/quit` to leave. Ctrl-D also leaves.

Press Ctrl-C while a reply is streaming to stop that reply. The CLI asks the server to cancel the run. A lost network connection is retried by resuming the event stream rather than creating another reply.

### Environment overrides for scripts

These variables override saved settings:

| Variable | Meaning |
|---|---|
| `HARNESS_URL` | Server base URL. |
| `HARNESS_TOKEN` | AI Harness device session token used as the bearer token. |
| `CF_ACCESS_CLIENT_ID` | Cloudflare Access service token Client ID. |
| `CF_ACCESS_CLIENT_SECRET` | Cloudflare Access service token Client Secret. |

Example for a shell script:

```sh
export HARNESS_URL=https://ai.example.com
export HARNESS_TOKEN=change-me
export CF_ACCESS_CLIENT_ID=change-me
export CF_ACCESS_CLIENT_SECRET=change-me
harness-cli chat "Summarize the current status"
```

Set both Access variables when the server needs a service token. Leave them unset for a direct connection without Access. Environment variables can be visible to child processes and may be recorded by job systems; protect them as secrets.

## iOS

The AI Harness iOS app is available separately. Its source is not in this repository.

1. Enter the **Server URL**, **email**, and **password** for your AI Harness account.
2. Choose the **Connection type**: **Direct**, **Cloudflare Access**, or **Tailscale**. Cloudflare Access shows the service token **Client ID** and **Client Secret** fields; Direct and Tailscale need no token.
3. Sign in. The app stores its secrets in the device Keychain.

### Using Tailscale

Install Tailscale on the iPhone, sign in to the same tailnet as the server, and use the server's `https://ai-harness.<tailnet>.ts.net` URL with the Tailscale connection type. No service token is needed. The app can open the Tailscale app if the server is unreachable.

A server admin can create your account directly, or issue an invite code for self-registration. Complete registration with that invite in the web UI or with `harness-cli register --invite CODE`. Cloudflare Access service-token sign-in does not replace the AI Harness account.

## Creating a Cloudflare Access service token

1. In Cloudflare Zero Trust, go to **Access → Service credentials → Service Tokens → Create**.
2. Name the token and choose its duration. Copy the **Client ID** and **Client Secret**. The secret is shown only once.
3. Open the Harness application under **Access → Applications**.
4. Add a policy with action **Service Auth**. Include the service token you created.
5. Save the policy and application.

The token lets a client pass Cloudflare Access without an interactive browser login. Each user still signs in to AI Harness with an email address and password. Keep the Client Secret private and revoke the token in Zero Trust if it is exposed.

The server must also have the correct `CF_ACCESS_TEAM_DOMAIN` and `CF_ACCESS_AUD` values so it verifies the Access JWT at the origin. See [Exposing it safely](SELF_HOSTING.md#exposing-it-safely).

## Interactive terminal workspace

Run `harness-cli` without a subcommand in a terminal. Type `/` to browse commands with descriptions; type to filter, use arrow keys to select, Tab to complete, Enter to run, and Escape to dismiss. Ctrl+P opens the command palette while preserving your message draft. Use `/chats` to find a conversation, `/sessions` to follow running work, `/projects` for projects, `/models` to choose a model, and `/help` for shortcuts. Exiting detaches; `/cancel` stops the current run. All clients use the same server conversations.

Create a private project with `/project-new Project name`, or connect an owned agent with `/project-connect AGENT_ID Project name`. In the project chat list, press `n` for a new chat or `m` for its map. Detailed map editing, impact, archive and restore commands are under `harness-cli projects --help`. Coding availability depends on the server sandbox or connected workspace. Maps show known relationships and may be incomplete.

When using Cloudflare Access, clients probe the same server address anonymously. If the Harness connection endpoint is reachable directly, they omit Cloudflare credentials while retaining your Harness login. Otherwise they use your configured Access connection. Tailscale networking must already be available on the device. Mutations are never automatically replayed when a route changes.
