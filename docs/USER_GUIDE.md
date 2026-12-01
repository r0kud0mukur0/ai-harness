# Burrow user guide

This guide shows how to use Burrow day to day in the web app, the iPhone app and the `burrow` command-line tool. All three talk to the same server, so a chat you start on one appears on the others.

If you run the server, start with [Self-hosting](SELF_HOSTING.md) or one of the deployment guides; [Admin tasks](#admin-tasks) at the end covers managing people.

**Contents:** [Signing in](#signing-in) · [Finding your way around](#finding-your-way-around) · [Chats](#chats) · [Projects](#projects) · [Artifacts and knowledge](#artifacts-and-knowledge) · [Automations](#automations) · [Memory](#memory) · [Integrations](#integrations) · [Settings](#settings) · [Admin tasks](#admin-tasks) · [CLI cheat sheet](#cli-cheat-sheet)

## Signing in

You need the server's address (for example `https://burrow.example.com`) and a Burrow account. Accounts are created by the server's admin, either directly or with an invite code.

### Web

1. Open the server address in your browser.
2. If the server uses Cloudflare Access, complete the Cloudflare login first.
3. Enter your email and password and choose **Sign in**.
4. If the admin set a temporary password, Burrow asks you to choose a new one (at least 10 characters).

Have an invite code instead? Choose **Have an invite code?** on the sign-in page, then enter the code, your name, email and a password.

### iPhone

1. Open Burrow. Under **Server**, enter the server address.
2. Under **Account**, enter your email and password.
3. Choose the **Connection type** your admin told you to use:
   - **Direct** for a normal HTTPS address.
   - **Cloudflare Access**, then fill in **Client ID** and **Client Secret** from your admin.
   - **Tailscale** for a `.ts.net` address. Turn Tailscale on first; **Open Tailscale** takes you there.
4. Choose **Sign in**.

To change the server or connection later, go to **Settings → Server connection**.

### CLI

```sh
burrow login
```

It asks for the server address, the connection type (`[d]irect`, `[c]loudflare Access` or `[t]ailscale`), any service token, then your email and password. Check the connection any time with `burrow check`. With an invite code, run `burrow register --invite CODE --server https://burrow.example.com`. Installing the CLI is covered in [Connecting clients](CONNECTING.md#cli).

## Finding your way around

Burrow has five main places. On the web they are in the rail on the left; on iPhone they are the tabs at the bottom.

| Place | What's there |
|---|---|
| **Chats** | Your conversations, projects, and the **Notifications** bell. |
| **Automations** | Prompts Burrow runs on a schedule, and their results. |
| **Memory** | What Burrow remembers about you, skills, things waiting for your review, and Quick notes. |
| **Integrations** | Connected apps and services, approvals, background tasks and shared files. |
| **Settings** | Your account, custom instructions, devices and, for admins, server administration. |

On the web, the top of the Chats list also has:

- **Notifications** (the bell), with a badge for unread items.
- **Library**, a menu that opens **Projects**, **Artifacts** and **Knowledge**.
- **New**, a menu with **New chat**, **New chat in project…**, **New chat from preset…** and **New project**.

## Chats

### Start a chat

1. **Web:** choose **New → New chat**. **iPhone:** tap the new-chat button in Chats. **CLI:** `burrow chat "your message"`.
2. Type your message. Type `/` in the web message box to insert a saved prompt or run a command.
3. Send. The reply streams in; on the web, **Stop** ends it early.

You can leave and come back: a reply keeps running on the server and continues on any device.

### Modes: Build and Plan

Each chat has a mode, shown as **Build** and **Plan** next to the message box.

- **Build** lets Burrow use its tools: search the web, read your files and, if your server has workspaces, run commands and edit files.
- **Plan** drafts an approach without running tools. Use it to agree on a plan before anything changes.

On the CLI: `burrow chat --mode plan "Plan the migration"`, or switch an existing chat with `burrow chat mode CHAT build`.

### Models and effort

On the web, the **Model** menu below the message box picks the model for the next message, and **Effort** picks how hard it should think when the model offers levels. Presets (**New → New chat from preset…**) start a chat with a saved model, instructions and settings. On the CLI, `burrow model list` shows the models and `burrow model use MODEL` sets your default; `-m MODEL` overrides it for one message.

### Attach files and knowledge

1. Choose **Attach files or knowledge** (the paperclip) next to the message box.
2. Pick **Upload files…**, **Stored files & connector uploads…**, or a knowledge base under **Knowledge**.
3. Write what you want done with them and send.

Small documents are given to the model whole; large ones are searched and the relevant parts are included with citations. The CLI equivalent is `burrow chat --attach report.pdf "Summarize the findings"`, or `--kb NAME` for a knowledge base. Piped text is added to the message: `git diff | burrow chat Review this diff`.

### Find, pin, rename, archive and delete

- **Search:** type in **Search chats** at the top of the list. CLI: `burrow chat list -s invoice`.
- **Chat actions (web):** open a chat's **⋯** menu in the list for **Open in split view**, **Rename**, **Pin**/**Unpin**, **Move to folder**, **Tags**, **Share link**, **Archive** and **Delete**. Clicking the title of an open chat also renames it.
- **Chat actions (iPhone):** touch and hold a chat for **Pin chat**, **Move to folder**, **Tags**, **Share link**, **Select** and **Delete**; swipe left to delete.
- **Several at once:** choose **Select chats** (web) or **Select** (iPhone), tick chats, then **Pin**, **Archive** or **Delete**.
- **Archived chats** leave the list but are kept. On the web, open the filter button next to **Recents** and set **Show** to **Archived chats**. CLI: `burrow chat list --archived` and `burrow chat restore CHAT`.
- **Edit and regenerate:** CLI `burrow chat edit` and `burrow chat regenerate` replace your last message or the last reply.

### Share a link to a chat

1. Choose **Share link** from the chat's menu.
2. Choose **Create link**, then **Copy**.

The link opens a read-only snapshot of the chat as it is now, on your server. Later messages aren't included until you choose **Update snapshot**. **Stop sharing** revokes the link. CLI: `burrow chat share CHAT --yes`, `burrow chat unshare CHAT`, and `burrow chat shares` to list all your links.

### The chat inspector

On the web, the buttons at the top right of a chat open the inspector beside the conversation: **Artifacts**, **Knowledge**, **Files**, **Changes**, **Terminal** and **Browser**. **Chat tools** (the **⋯** button) also has **Background tasks**, **Quick notes** and **Side chat**. Selecting the open panel again closes it.

**Files**, **Changes**, **Terminal** and **Browser** need a project with a workspace on a server that has sandboxes set up; see [Chat workspace](CHAT-WORKSPACE.md). On iPhone, the inspector opens as a sheet.

## Projects

A project keeps related chats, instructions, knowledge, artifacts and goals together. Chats in a project share its instructions, knowledge and files.

### Create a project

1. **Web:** choose **New → New project**, or **Library → Projects → New project**.
2. Enter a **Project name** and choose a **Location**: **New private project** (gets its own folder on the server) or an **Existing connected workspace**.
3. Choose **Create project**.

CLI: `burrow project create Website`. On iPhone, projects appear in Chats; tap one to see its chats, or touch and hold it to open the project page.

### The project page

The tabs are **Chats**, **Artifacts**, **Knowledge**, **Goals** and **Map**.

- **Chats:** the project's conversations. **New chat** starts one inside the project. CLI: `burrow project new-chat Website` or `burrow chat --project Website "message"`.
- **Artifacts:** documents, boards and sheets made in the project.
- **Knowledge:** files and knowledge bases pinned to the project, which every project chat can use. CLI: `burrow project knowledge add`.
- **Goals:** goals and plan items, each with acceptance criteria and evidence. CLI: `burrow plan` and `burrow criteria`.
- **Map:** a feature and file map with connections, where each entry records its evidence and how fresh it is. Select an entry to see its possible impact.

### Project settings

Choose **Project settings** on the project page. The sheet has:

- **Name**, with **Save name**.
- **Instructions** added to every chat in the project, for example "Run cargo test before saying a change is done." CLI: `burrow project instructions set Website "..."`.
- **Sharing:** enter a person's email, choose **All project chats, including future chats** or **Only selected chats**, and choose **Share**. They must already have an account on the server. Only the project owner can manage sharing. CLI: `burrow project share Website ann@example.com --all`. See [Project sharing](PROJECT_SHARING.md).
- **Workspace:** the project's folder and status.
- **Danger zone → Archive project:** stops new chats and map edits; nothing is deleted. **Restore project** brings it back. CLI: `burrow project archive` and `burrow project restore`.

## Artifacts and knowledge

### Artifacts

Artifacts are editable whiteboards, sheets and dashboards that you and Burrow work on together.

- Burrow creates them in a chat when you ask ("make a sheet of these expenses"). They show in the chat's **Artifacts** panel.
- To create one yourself, go to **Library → Artifacts**, choose the kind and **Create**. It stays private until you add members.
- Each artifact has a version history, so you can restore an earlier version.

CLI: `burrow artifact create whiteboard "Trip plan"`, `burrow artifact list`, `burrow artifact history`.

### Knowledge bases

A knowledge base is a set of documents Burrow can search and cite.

1. Go to **Library → Knowledge** and create a **New knowledge base**.
2. Choose **Upload documents**, or **Add existing file** for files you already uploaded.
3. Use it by attaching it to a message, or pin it to a chat (the chat's **Knowledge** panel) or a project (the project's **Knowledge** tab).

Knowledge bases can be shared read-only with other people. CLI: `burrow knowledge create --name notes`, `burrow file upload notes.md --knowledge notes`, `burrow knowledge share`.

## Automations

An automation is a prompt Burrow runs on a schedule, such as a morning summary.

### Create one

1. Open **Automations** and choose **Add automation**.
2. Fill in:
   - **Name**.
   - **Schedule:** **Daily**, **Weekly**, **Interval**, **Once**, or **Cron** under **Advanced schedule**. Burrow shows the next run times as you type.
   - **Time zone**.
   - **What should Burrow do?**: the prompt, for example "Check the weather and tell me if I need a jacket."
   - **Notify me:** results go to **Notifications** and, if your server supports it, your phone.
   - **Work limits** (optional): **Max steps**, **Max tokens** and **Max seconds** per run.
3. Choose **Add automation**.

CLI:

```sh
burrow automation create --name "Morning brief" --kind cron --expr "0 7 * * *" \
  --tz Europe/Berlin --prompt "Summarize my unread notifications"
```

### Run, review and stop

- **Run now** runs it immediately. CLI: `burrow automation run "Morning brief"`.
- **Recent runs** on an automation, and the **History** view, show each run's result, tokens and time. CLI: `burrow automation runs "Morning brief"`.
- The **On** switch turns one automation off without deleting it. CLI: `burrow automation disable` and `enable`.
- **Pause my automations** pauses all of your background work; **Resume my automations** restarts it. CLI: `burrow automation pause` and `resume`.
- **Stop everything** stops every running reply on your account, chats included, and your sandbox. CLI: `burrow automation stop-all`.
- **Delete automation** removes it.

### Notifications

The bell in Chats collects automation results, approvals that need you, and other notices. Open an item to jump to its chat. On iPhone, turn on phone notifications under **Settings → Notifications**, and use **Send a test notification** to check them. CLI: `burrow notification list --unread true` and `burrow notification read-all`.

## Memory

Burrow remembers facts about you and learns skills, so you don't have to repeat yourself. Memory is private to your account.

The **Memory** page has:

| Section | What it is |
|---|---|
| **To review** (when something waits) | Things Burrow wants to remember from outside content, such as a web page or connector. **Approve** or **Reject** each one. |
| **What Burrow remembers** | Facts about you, your work and preferences. Open one to **Archive** it, **Remove (undoable)** it, or **Permanently forget** it. |
| **Recently learned** | What was saved from your chats, with undo. |
| **My skills** | Step-by-step procedures you added or Burrow learned. Every change is versioned and can be rolled back. **New skill** adds one, or import a `SKILL.md`. |
| **Skill library** | Ready-made skills to add and customize. |
| **Quick notes** | Things you jotted down to deal with later; file them into a goal or into memory. |
| **Learning options** | **Use memory and skills**, **Learn in the background**, **Save without asking**, the weekly **Curator** that merges duplicates, and **Tidy up now**. |

You can also tell Burrow in a chat: "Remember that I prefer metric units" or "Forget my old address".

CLI: `burrow memory list --query coffee`, `burrow memory review list`, `burrow memory review approve ID`, `burrow memory options get`, `burrow skill list`, `burrow skill catalog pdf`, `burrow skill install NAME`, `burrow note add --text "Call the plumber on Monday"`. `burrow memory forget` deletes a memory permanently; `remove` can be undone with `restore`.

## Integrations

Integrations (connectors) let Burrow use other apps and services, such as Linear, Notion or Sentry.

### Add one

1. Open **Integrations → Add integration**.
2. Pick a service. If it uses an account, sign in on the page that opens and return to Burrow. If it uses an API key, paste the key when asked; it's stored encrypted and only sent to that service.
3. It appears under **Connected**, where you can turn it off, refresh it or remove it.

Admins can add an integration for everyone. CLI: `burrow connector catalog`, `burrow connector add --from-catalog linear`, then `burrow connector signin linear`. To use your own server: `burrow connector add --name docs --url https://mcp.example.com/mcp --header "Authorization=Bearer {{secret:DOCS_KEY}}"` after saving the key with `burrow secret set DOCS_KEY --host mcp.example.com`.

If adding an integration fails with "secrets are not enabled" or a message about `HARNESS_PUBLIC_URL`, ask your admin; the server needs both set.

### Approvals and questions

Burrow asks before a connector does anything sensitive. Waiting items show under **Integrations → Approvals** and in **Notifications**: approve or deny each one. **Questions from connectors** lists details a connector needs from you. CLI: `burrow approval list`, `burrow approval approve ID`, `burrow approval deny ID`, `burrow connector question`.

### Activity

- **Background tasks:** long-running work connectors are doing. CLI: `burrow connector task`.
- **Shared files:** files connectors gave you or you imported. You can attach them to a chat.
- **Skills from connectors:** instructions that come with a connector.

### Advanced

- **Network rules:** which websites your sandbox may reach (servers with sandboxes only). CLI: `burrow sandbox`.
- **Secrets:** API keys that connectors and your sandbox can use, each limited to the hosts you choose. Values are never shown again. CLI: `burrow secret list`, `burrow secret set NAME --host api.example.com`.

## Settings

| Setting | Web | iPhone | CLI |
|---|---|---|---|
| Custom instructions for every chat | **Settings → Custom instructions** | **Settings → Custom instructions** | `burrow account instructions set "Keep answers short."` |
| Advisor: a second opinion from another model | **Settings → Advisor** | **Settings → Advisor** | `burrow advisor` |
| Sign in to Claude Code or Codex for project terminals | **Settings → Claude Code and Codex** | **Settings → Claude Code and Codex** | `burrow provider status` |
| Saved prompts and presets | **Settings → Prompts**, **Presets** | – | `burrow prompt`, `burrow preset` |
| Name, email, role, Google sign-in | **Settings → Account** | – | `burrow account get` |
| Change password | **Settings → Account → Change password** | – | `burrow account password` |
| Signed-in devices | **Settings → Signed-in devices → Sign out** | **Settings → Signed-in devices** | `burrow device list`, `burrow device revoke DEVICE` |
| Phone notifications | – | **Settings → Notifications** | – |
| Server address and connection | – | **Settings → Server connection** | `burrow login` |
| Sign out | **Settings → Sign out** | **Settings → Sign out** | `burrow logout` |
| Delete your account | **Settings → Delete account** | **Settings → Delete account** | `burrow account delete` |

Changing your password signs out your other devices. Deleting your account permanently removes your chats, projects, memories, skills, automations, connected accounts, saved keys, sandbox and devices from the server right away, and can't be undone. You confirm it with your password.

## Admin tasks

Admins see an **Admin** group in **Settings**.

| Task | Web | CLI |
|---|---|---|
| Add a person | **Settings → Users → Add user**. Choose **Generate** or **Type one** for the password. Leave **Must change password at next sign-in** ticked unless the account is for a demo reviewer. | `burrow admin user add ann@example.com --name Ann` |
| Reset a password | **Settings → Users → Reset password** (signs them out) | `burrow admin user reset-password ann@example.com` |
| Make someone an admin | **Settings → Users → Edit** | `burrow admin user set-role ann@example.com admin` |
| Disable or enable an account | **Settings → Users → Disable** / **Enable** | `burrow admin user disable ann@example.com` |
| Delete an account, its chats and sandbox | **Settings → Users → Delete** | `burrow admin user delete ann@example.com` |
| Invite code | **Settings → Invite someone** | `burrow admin invite create --email ann@example.com --days 3` |
| Pause, resume or stop everyone's automations | **Settings → Automations for everyone** | `burrow admin automation pause` |
| Usage (people, chats, messages, tokens) | **Settings → Usage** | `burrow admin stats --days 7` |
| Groups for sharing | **Settings → Groups** | `burrow admin group list --all` |
| Google sign-in policy | **Settings → Sign-in options** | `burrow admin auth get` |
| Audit log of admin and sharing actions | **Settings → Audit log** | `burrow admin audit list` |

On iPhone, **Settings → Admin** has **Users**, **Invite someone**, **Automations for everyone** and **Audit log**.

Server setup, backups and upgrades are in [Self-hosting](SELF_HOSTING.md).

## CLI cheat sheet

Run `burrow --help` for the full list and `burrow <command> --help` for options and examples. Add `--json` to any command for machine-readable output. Where a command takes a chat, project or automation, you can give its ID, a unique ID prefix, or its name.

### Start

```sh
burrow login                                  # sign in (asks for server and connection)
burrow check                                  # test the connection
burrow whoami                                 # account and server
burrow                                        # interactive workspace; type / for commands
burrow logout
```

### Chats

```sh
burrow chat "Explain this error"              # new chat, stream the reply
burrow chat -c "And in Python?"               # continue the last chat
burrow chat --conv "Trip plan" "Add a day"    # continue a chat by title, ID or prefix
burrow chat --mode plan --project Website "Plan the redesign"
burrow chat --attach report.pdf "Summarize the findings"
git diff | burrow chat Review this diff
burrow chat list -s invoice                   # search
burrow chat get CHAT                          # print or export a chat
burrow chat pin CHAT
burrow chat archive CHAT
burrow chat share CHAT --yes
burrow chat stop                              # stop the running reply
burrow model list
burrow model use MODEL
```

### Projects and library

```sh
burrow project list
burrow project create Website
burrow project instructions set Website "Answer in British English."
burrow project share Website ann@example.com --all
burrow artifact create sheet "Budget"
burrow knowledge create --name notes
burrow file upload notes.md --knowledge notes
```

### Automations and notifications

```sh
burrow automation list
burrow automation create --name "Morning brief" --kind cron --expr "0 7 * * *" \
  --tz Europe/Berlin --prompt "Summarize my unread notifications"
burrow automation run "Morning brief"
burrow automation runs "Morning brief"
burrow automation pause                       # all your background work
burrow notification list --unread true
burrow activity recap                         # this month compared with the last
```

### Memory and skills

```sh
burrow memory list --query coffee
burrow memory review list
burrow memory review approve ID
burrow memory options get
burrow skill catalog pdf
burrow skill install NAME
burrow note add --text "Call the plumber on Monday"
```

### Integrations

```sh
burrow connector catalog
burrow connector add --from-catalog linear
burrow connector signin linear
burrow approval list
burrow approval approve ID
burrow secret set GITHUB_TOKEN --host api.github.com
```

### Account and admin

```sh
burrow account instructions set "Keep answers short."
burrow account password
burrow device list
burrow admin user list
burrow admin user add ann@example.com --name Ann
burrow admin invite create --email ann@example.com --days 3
burrow admin stats --days 7
```

### Coding agent on your computer

`burrow agent` runs a coding agent whose tools work in a folder on your computer, while you watch, steer and approve from the Burrow app:

```sh
burrow agent ~/code/site -p "Fix the failing test"
```

By default, edits and commands ask for approval; `--mode edits` lets edits run without asking.

Exit codes: `0` ok, `1` failed, `2` usage, `3` not signed in, `4` not found, `5` permission, `6` network or server.
