# Official coding CLIs in a workspace terminal

`harness-provider` is a terminal launcher for the unmodified official Claude Code and Codex CLIs. It does not turn their subscription credentials into Harness API credentials or merge their conversations into Harness chats.

Install tmux and the official CLIs as the runtime user. The owner runtime was validated with Claude Code 2.1.333, Codex 0.172.0 and tmux 3.5a. The per-user binaries are in `~/.local/harness-clis/node_modules/.bin`. Copy `harness-provider` to `/usr/local/bin` with executable permissions. If your runtime requires an outbound proxy, set its exports in `/etc/harness-provider.env`; never put credentials in that file.

From a project's Harness Terminal panel, choose Claude Code or Codex. Each uses a separate persistent tmux session per project directory. Closing the panel detaches the terminal; re-opening the same provider resumes its session. CLI transcripts remain in that provider's own storage. If the CLI exits, the next launch starts it again; use the provider's resume command to select older conversations.

Choose Sign in to open the official authentication flow. Codex runs `codex login --device-auth`; enable device-code authentication in your ChatGPT security settings if prompted. Claude runs `claude auth login`. Complete the displayed browser flow yourself, then return to the terminal. No existing account tokens are copied.

Manual commands:

```sh
/usr/local/bin/harness-provider claude login
/usr/local/bin/harness-provider codex login
/usr/local/bin/harness-provider claude open
/usr/local/bin/harness-provider codex open
/usr/local/bin/harness-provider codex status
```

Credentials remain in the runtime user's home. Do not grant other accounts shell access to that private runtime; sharing chat history must not grant execution access to the owner's home.

Automatic idle shutdown leaves the runtime running while a provider tmux session exists. Exit the provider to release that session. Explicit emergency stops and VM restarts still end running processes; saved sign-ins and provider conversation history remain on disk.
