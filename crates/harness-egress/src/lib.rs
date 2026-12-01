//! Egress proxy for Burrow sandboxes.
//!
//! Sandboxes sit on an isolated L2 network (`agentnet`) whose only reachable
//! host is the Burrow VM at 10.88.0.1; the VM does not forward packets. This proxy,
//! listening there on port 3128, is therefore the sandboxes' only way to the
//! internet. It enforces a per-user allow or deny list, never connects to a
//! private, loopback or link-local address (so the LAN, the VM itself and the
//! Proxmox host stay unreachable whatever the rules say), fills in user
//! secrets for bound hosts, and reports every request to an audit sink.
//!
//! The library is embedded by `harness-server` (policies and logs in
//! Postgres); the `harness-egress` binary runs it from a TOML file.

pub mod net;
pub mod policy;
pub mod proxy;

pub use policy::{Action, ClientPolicy, Decision, LogEntry, Mode, PolicySource, Rule, SecretBinding};
pub use proxy::{Proxy, ProxyConfig};

/// Environment for sandbox processes so common tools use the proxy.
pub fn proxy_env(proxy_url: &str) -> Vec<(String, String)> {
    let mut v = Vec::new();
    for k in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "all_proxy"] {
        v.push((k.to_string(), proxy_url.to_string()));
    }
    v.push(("no_proxy".into(), "localhost,127.0.0.1,::1".into()));
    v.push(("NO_PROXY".into(), "localhost,127.0.0.1,::1".into()));
    v
}
