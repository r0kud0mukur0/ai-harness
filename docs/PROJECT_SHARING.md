# Project chat collaboration

Project owners can grant an existing, active Harness account access by email.
Each member has one visibility choice:

- `all`: every current and future chat in the project; the member can also create chats there.
- `selected`: only the conversation IDs explicitly selected by the owner. New chats are private until added to this grant.

Members can read the selected conversations and send replies. The account that
sends a message owns that message and its model run. Everyone with chat access
sees the resulting transcript. Only the project owner manages membership, chat
settings, deletion, public share links, and workspace execution. The person who
started a run or the project owner can stop it.

Sharing a project does **not** grant an owner's credentials, connectors, memories,
files API, agent connection, terminal, browser, or sandbox. Member replies are
text-only and the project API reports `execution.state: "chat_only"`. Automatic
private memory and LifeOS context injection is disabled for shared conversations.
Existing project directories share their account's execution authority; they are
not isolated containers. Granting collaborators shell access would require a
separate project execution boundary first.

## API

`GET /v1/projects/{id}/members` returns:

```json
{
  "data": [{"user_id":"uuid","name":"Name","email":"person@example.com","visibility":"selected","conversation_ids":["uuid"]}],
  "access": {"role":"owner","visibility":"all","can_create_chat":true,"can_manage_members":true,"can_execute":true}
}
```

Members see only their own membership entry. The project list/detail also return
`access`. In a member response `role` is `member`, `can_manage_members` and
`can_execute` are false, and `can_create_chat` is true only for `all` visibility.

`POST /v1/projects/{id}/members` creates or replaces a grant:

```json
{"email":"person@example.com","visibility":"selected","conversation_ids":["uuid"]}
```

For `all`, omit `conversation_ids` or send an empty array. Selected chat IDs must
belong to this project. `DELETE /v1/projects/{id}/members/{user_id}` revokes access.
Changing a grant cancels the member's active project runs. Already-open reply
streams recheck access before delivering each event. Database row policies also
remove access to previously authored messages and runs after revocation.

Existing conversation and run endpoints work for accessible shared chats.
Shared chat changes synchronize within five seconds; open reply streams deliver
tokens as they arrive. Private resources retain their existing tenant policies.

## CLI

```text
harness-cli projects members PROJECT_ID
harness-cli projects share PROJECT_ID person@example.com --all
harness-cli projects share PROJECT_ID person@example.com --chat CHAT_ID --chat ANOTHER_CHAT_ID
harness-cli projects unshare PROJECT_ID MEMBER_USER_ID
```

The real PostgreSQL regression `project_sharing::tests` covers unrelated-account
isolation, selected/all visibility, future chat creation, member replies, protected
settings, no member workspace access, and revocation of authored message/run access.
