-- One Proxmox LXC sandbox per user (see crates/harness-provisioner).
-- Server-internal bookkeeping: users never query this table directly.
CREATE TABLE user_sandboxes (
    user_id      UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    vmid         INTEGER NOT NULL UNIQUE,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
