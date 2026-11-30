//! Standalone egress proxy driven by a TOML file (the Harness server embeds the
//! same proxy with policies from Postgres; this binary is for testing and for
//! running the proxy on its own).
//!
//! ```toml
//! listen = "10.88.0.1:3128"
//! mode = "allowlist"            # or "denylist"
//! ports = [80, 443]
//! rules = [
//!   { pattern = "pypi.org", action = "allow" },
//!   { pattern = "*.pythonhosted.org", action = "allow" },
//! ]
//! [clients]                     # source address or network -> name in the log
//! "10.88.0.0/24" = "sandboxes"
//! ```
//! One JSON line per request goes to stdout.

use std::{net::IpAddr, path::PathBuf, sync::Arc};

use anyhow::{Context, bail};
use harness_egress::{ClientPolicy, LogEntry, Mode, PolicySource, Proxy, ProxyConfig, Rule, policy::normalize_pattern};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    listen: std::net::SocketAddr,
    #[serde(default)]
    mode: Mode,
    #[serde(default = "default_ports")]
    ports: Vec<u16>,
    #[serde(default)]
    rules: Vec<Rule>,
    clients: std::collections::BTreeMap<String, String>,
}

fn default_ports() -> Vec<u16> {
    vec![80, 443]
}

struct StaticPolicy {
    mode: Mode,
    ports: Vec<u16>,
    rules: Vec<Rule>,
    clients: Vec<(ipnet::IpNet, String)>,
}

impl PolicySource for StaticPolicy {
    async fn policy_for(&self, client: IpAddr) -> Option<ClientPolicy> {
        let (_, subject) = self.clients.iter().filter(|(n, _)| n.contains(&client)).max_by_key(|(n, _)| n.prefix_len())?;
        let mut p = ClientPolicy::new(subject.clone(), self.mode, self.rules.clone());
        p.ports = self.ports.clone();
        Some(p)
    }

    fn record(&self, entry: LogEntry) {
        if let Ok(line) = serde_json::to_string(&entry) {
            println!("{line}");
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "harness_egress=info".into()))
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = match args.as_slice() {
        [flag, p] if flag == "--config" => PathBuf::from(p),
        _ => bail!("usage: harness-egress --config egress.toml"),
    };
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let cfg: FileConfig = toml::from_str(&text).context("parsing the config")?;
    let mut rules = Vec::new();
    for mut r in cfg.rules {
        r.pattern = normalize_pattern(&r.pattern).map_err(anyhow::Error::msg)?;
        r.admin = true;
        rules.push(r);
    }
    let clients = cfg
        .clients
        .into_iter()
        .map(|(k, v)| {
            let net = k.parse::<ipnet::IpNet>().or_else(|_| k.parse::<IpAddr>().map(ipnet::IpNet::from)).with_context(|| format!("client {k:?}"))?;
            Ok((net, v))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let policy = Arc::new(StaticPolicy { mode: cfg.mode, ports: cfg.ports, rules, clients });
    let listener = tokio::net::TcpListener::bind(cfg.listen).await.with_context(|| format!("binding {}", cfg.listen))?;
    tracing::info!(listen = %cfg.listen, mode = cfg.mode.as_str(), "egress proxy listening");
    let proxy = Proxy::new(ProxyConfig::default(), policy);
    tokio::select! {
        _ = proxy.serve(listener) => {},
        _ = tokio::signal::ctrl_c() => {},
    }
    Ok(())
}
