//! Per-user Proxmox sandboxes for the Harness platform.
//!
//! * [`pve`]: thin Proxmox REST client (API token, pinned certificate,
//!   UPID polling, per-guest locks).
//! * [`sandbox`]: lifecycle (create/start/stop/snapshot/rollback/destroy)
//!   confined to one pool and one VMID range.
//! * [`control`]: the mTLS endpoint `sandboxd` dials into, and
//!   [`control::SandboxHandle`] with `exec`, `pty` and `files` for the
//!   platform server.
//! * [`pki`]: the small CA behind the control channel.

pub mod config;
pub mod control;
pub mod pki;
pub mod pve;
pub mod sandbox;
pub mod secret;

pub use control::{ControlHub, ExecOutput, SandboxError, SandboxHandle};
pub use harness_sandbox_proto as proto;
pub use sandbox::{Provisioner, SandboxSpec};
