# Projects, goals and provider terminals

Projects keep related chats and files together. Project goals live in the project detail page. The chat's Plan mode proposes work with execution tools disabled; switch to Build to implement it. Quick notes are available inside chat panels, and Publish is opened from Changes.

Owners can share a project with an existing Harness account, choosing all current/future chats or selected chats for each member. Members can reply to shared chats. All-chat members can also start project chats. Sharing does not grant access to the owner's terminal, private files, personal memory, or connector credentials. See [sharing permissions](PROJECT_SHARING.md).

Each private skill or MCP connector can be assigned to all projects or selected projects. Unscoped personal chats use only all-project integrations. Assignments govern Harness tool use; the official provider CLIs maintain their own skill and connector settings.

The Terminal panel can launch official Claude Code and Codex installations in persistent per-project tmux sessions. Choose **Sign in** and complete the provider's browser flow. These are the unmodified provider CLIs: their conversations and subscription credentials remain separate from Harness's model API and chat transcript. See [provider runtime setup](../deploy/PROVIDER-CLIS.md).

CLI examples:

```sh
harness-cli projects members PROJECT_ID
harness-cli projects share PROJECT_ID colleague@example.com --all
harness-cli projects share PROJECT_ID colleague@example.com --chat CONVERSATION_ID
harness-cli plan list --project PROJECT_ID
harness-cli plan create --title "Ship the next feature" --project PROJECT_ID
harness-cli chat-mode CONVERSATION_ID --mode plan
harness-cli integration-scope skill SKILL_ID --project PROJECT_ID
harness-cli integration-scope mcp CONNECTOR_ID --all
```

Importing connector configuration does not transfer provider authentication. Enable a connector after supplying its required credentials or companion service. Imported skills flagged by the scanner remain pending until reviewed.
