# Chat workspace

Open the **inspector** at the top right of a conversation to choose Artifacts,
Knowledge, Files, Changes, Terminal or Browser; Background tasks is under
**Chat tools**. On narrow web windows every panel is listed under Chat tools.
Selecting the active panel again, or pressing the panel's close button,
returns the space to the conversation.

The panel sits on the right on wide screens. Narrow web panes show it over
the conversation; iOS uses the native trailing inspector, which becomes a
sheet on iPhone. Files and changes refer to the project's current working
tree, including edits made by other conversations. File previews are read-only
UTF-8 text, limited to 512 KiB.

On web, drag a chat from the sidebar into the workspace drop zones, or choose
**Open in split view** from its menu. Two chats share halves; three or four use
a two-by-two grid. Drag a pane's Chat handle to move it. Drafts and active
replies remain separate. Closing a pane discards its unsent draft after
confirmation; it does not cancel a server run. Small mobile windows stack
the conversations vertically. Layout is local to the current browser window.

## VM requirements

Files, changes, terminals and the agent browser require an active **VM project**,
VM tools enabled for the account, and a configured Burrow sandbox provisioner.
They never fall back to executing on the API server. Connected-agent projects
currently report that interactive panels are unavailable; existing agent chat
tools continue to work.

The terminal is a real PTY. Closing the panel keeps the shell running; opening
it again reconnects to an active terminal for that conversation. **End terminal**
stops it. Terminals expire after 30 minutes without input. Each account can have
four terminals. Output retains the most recent 512 KiB of encoded chunks;
reconnecting after older output expires shows a notice. Server restarts end
these in-memory terminal sessions.

Background tasks currently shows active replies for the chat; web also shows
the subagent activity already received by that chat. It is not a global job list.

## Browser runtime setup

Website previews do not require a VM. Embedded previews may be refused by the
destination site's security policy; use **Open in browser** in that case.

The agent-controlled browser requires Node.js and Playwright/Chromium installed
in the account VM template. With Node.js and npm already installed, an operator
can run the following **inside the VM template**, before making it available
to accounts:

```sh
sudo mkdir -p /opt/harness-browser
sudo npm install --prefix /opt/harness-browser --save-exact playwright@1.61.0
sudo /opt/harness-browser/node_modules/.bin/playwright install-deps chromium
# Run this as the same Linux user that runs sandboxd:
/opt/harness-browser/node_modules/.bin/playwright install chromium
```

Chromium downloads belong to the sandboxd user's home. Installing the browser
only in root's home will not make it available to that user. Follow the
[Playwright browser installation instructions](https://playwright.dev/docs/browsers)
when updating the pinned runtime. Burrow does not download runtime packages
when a user clicks the Browser panel.

Each project shares one browser between the agent and its panel, with its own
profile outside the repository, under the agent user’s
`~/.local/share/harness-browser/` directory. Profiles may contain browser login
state and are not project source files. The browser follows the
VM's configured HTTP/HTTPS proxy and network restrictions. Loopback addresses
bypass the proxy only inside the account VM, for previewing its own development
servers; other private network destinations remain blocked. It shuts down after
30 minutes without browser actions. Closing the panel stops refreshing it;
**Close VM browser** ends the shared browser process. Agent snapshots return
page text and controls; user panels additionally receive screenshots.
