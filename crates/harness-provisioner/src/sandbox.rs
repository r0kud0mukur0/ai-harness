//! Sandbox lifecycle on Proxmox: create (clone + config + workspace volume +
//! firewall), start, stop, snapshot, rollback, destroy, status, list.
//!
//! Every operation refuses VMIDs outside the address plan's range, and every
//! operation except `create` also refuses guests that are not members of the
//! sandbox pool, so the provisioner can never act on another guest even if
//! its token were broader than intended.

use std::time::Duration;

use harness_sandbox_proto::{self as proto, AddressPlan};
use serde::{Deserialize, Serialize};

use crate::pve::{CloneParams, Form, LxcStatus, PveClient, PveError, Snapshot};

#[derive(Debug, thiserror::Error)]
pub enum SandboxOpError {
    #[error(transparent)]
    Pve(#[from] PveError),
    #[error("{0}")]
    Refused(String),
}

pub type Result<T> = std::result::Result<T, SandboxOpError>;

fn refused<T>(msg: impl Into<String>) -> Result<T> {
    Err(SandboxOpError::Refused(msg.into()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxSettings {
    /// Template CT (kept outside the pool; the token only has VM.Clone on it).
    pub template_vmid: u32,
    #[serde(default = "d_pool")]
    pub pool: String,
    #[serde(default = "d_storage")]
    pub storage: String,
    #[serde(default = "d_bridge")]
    pub bridge: String,
    /// Cluster security group referenced by every sandbox's firewall.
    #[serde(default = "d_group")]
    pub firewall_group: String,
    #[serde(default = "d_snapshots")]
    pub max_snapshots: usize,
    #[serde(default)]
    pub plan: AddressPlan,
    /// pve-firewall compiles guest rules on a ~10 s cycle. A CT started
    /// before that runs unfiltered, so `create` waits this long after writing
    /// the guest firewall (verified on PVE 9.2: 0 rules at +1.5 s, all at +15 s).
    #[serde(default = "d_settle")]
    pub firewall_settle_s: u64,
}

fn d_pool() -> String {
    "agents".into()
}
fn d_storage() -> String {
    "local-lvm".into()
}
fn d_bridge() -> String {
    "agentnet".into()
}
fn d_group() -> String {
    "sandbox".into()
}
fn d_snapshots() -> usize {
    3
}
fn d_settle() -> u64 {
    12
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxSpec {
    pub vmid: u32,
    #[serde(default = "d_cores")]
    pub cores: u32,
    /// CPU-time cap in cores (0 = unlimited).
    #[serde(default = "d_cpulimit")]
    pub cpulimit: f64,
    /// Scheduler weight (PVE default 100; lower yields to other guests).
    #[serde(default = "d_cpuunits")]
    pub cpuunits: u32,
    #[serde(default = "d_memory")]
    pub memory_mb: u32,
    #[serde(default = "d_swap")]
    pub swap_mb: u32,
    /// Size of the persistent `/workspace` volume (0 = none).
    #[serde(default = "d_workspace")]
    pub workspace_gb: u32,
    /// Full clone instead of a linked clone.
    #[serde(default)]
    pub full_clone: bool,
    /// Free text stored in the CT description (e.g. owning user id).
    #[serde(default)]
    pub owner: Option<String>,
}

fn d_cores() -> u32 {
    2
}
fn d_cpulimit() -> f64 {
    1.5
}
fn d_cpuunits() -> u32 {
    50
}
fn d_memory() -> u32 {
    1024
}
fn d_swap() -> u32 {
    256
}
fn d_workspace() -> u32 {
    8
}

impl SandboxSpec {
    pub fn new(vmid: u32) -> Self {
        SandboxSpec {
            vmid,
            cores: d_cores(),
            cpulimit: d_cpulimit(),
            cpuunits: d_cpuunits(),
            memory_mb: d_memory(),
            swap_mb: d_swap(),
            workspace_gb: d_workspace(),
            full_clone: false,
            owner: None,
        }
    }

    fn validate(&self) -> Result<()> {
        if !(1..=8).contains(&self.cores) {
            return refused("cores must be 1..=8");
        }
        if !(0.0..=8.0).contains(&self.cpulimit) {
            return refused("cpulimit must be 0..=8");
        }
        if !(256..=8192).contains(&self.memory_mb) {
            return refused("memory_mb must be 256..=8192");
        }
        if self.swap_mb > 2048 {
            return refused("swap_mb must be <= 2048");
        }
        if self.workspace_gb > 256 {
            return refused("workspace_gb must be <= 256");
        }
        if let Some(o) = &self.owner {
            if o.len() > 200 || o.contains('\n') {
                return refused("owner must be one short line");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SandboxInfo {
    pub vmid: u32,
    pub hostname: String,
    pub ip: String,
    pub status: String,
    pub uptime_s: Option<u64>,
    pub mem_bytes: Option<u64>,
    pub maxmem_bytes: Option<u64>,
}

pub struct Provisioner {
    pub pve: PveClient,
    pub settings: SandboxSettings,
}

pub fn valid_snapshot_name(name: &str) -> bool {
    let b = name.as_bytes();
    (2..=40).contains(&b.len())
        && b[0].is_ascii_alphabetic()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

impl Provisioner {
    pub fn new(pve: PveClient, settings: SandboxSettings) -> Self {
        Provisioner { pve, settings }
    }

    fn check_range(&self, vmid: u32) -> Result<()> {
        if vmid == self.settings.template_vmid || !self.settings.plan.contains_vmid(vmid) {
            return refused(format!(
                "VMID {vmid} is outside the sandbox range {}..={}",
                self.settings.plan.base_vmid + 1,
                self.settings.plan.base_vmid + self.settings.plan.capacity
            ));
        }
        Ok(())
    }

    /// Range check plus pool membership.
    async fn check_owned(&self, vmid: u32) -> Result<()> {
        self.check_range(vmid)?;
        let members = self.pve.pool_members(&self.settings.pool).await?;
        if members.iter().any(|m| m.kind == "lxc" && m.vmid == Some(vmid)) {
            Ok(())
        } else {
            refused(format!("CT {vmid} is not a member of pool {}", self.settings.pool))
        }
    }

    pub fn net0(&self, vmid: u32) -> Option<String> {
        let cidr = self.settings.plan.cidr_for_vmid(vmid)?;
        Some(format!("name=eth0,bridge={},ip={cidr},firewall=1", self.settings.bridge))
    }

    /// Clone the template into the pool and configure resources, network,
    /// workspace volume and firewall. Leaves the sandbox stopped.
    pub async fn create(&self, spec: &SandboxSpec) -> Result<SandboxInfo> {
        spec.validate()?;
        let vmid = spec.vmid;
        self.check_range(vmid)?;
        let _g = self.pve.lock(vmid).await;
        if !self.pve.vmid_is_free(vmid).await? {
            return refused(format!("VMID {vmid} is already in use"));
        }
        let hostname = proto::sandbox_hostname(vmid);
        let description = format!(
            "Burrow sandbox (managed by harness-provisioner){}",
            spec.owner.as_deref().map(|o| format!("; owner={o}")).unwrap_or_default()
        );
        self.pve
            .clone_lxc(
                self.settings.template_vmid,
                &CloneParams {
                    newid: vmid,
                    hostname: hostname.clone(),
                    pool: Some(self.settings.pool.clone()),
                    full: spec.full_clone,
                    storage: spec.full_clone.then(|| self.settings.storage.clone()),
                    description: Some(description),
                },
            )
            .await?;

        // From here on, failures leave a half-made CT in the pool; clean up.
        if let Err(e) = self.configure(spec).await {
            tracing::warn!(vmid, "configuring new sandbox failed, destroying it: {e}");
            let _ = self.pve.destroy(vmid).await;
            return Err(e);
        }
        // Hold the per-VMID lock through the settle time so no start can
        // slip in before the guest firewall is live.
        tokio::time::sleep(Duration::from_secs(self.settings.firewall_settle_s)).await;
        drop(_g);
        self.info(vmid).await
    }

    async fn configure(&self, spec: &SandboxSpec) -> Result<()> {
        let vmid = spec.vmid;
        let net0 = self.net0(vmid).ok_or_else(|| SandboxOpError::Refused("no address for VMID".into()))?;
        let mut form: Form = vec![
            ("cores", spec.cores.to_string()),
            ("cpulimit", format!("{}", spec.cpulimit)),
            ("cpuunits", spec.cpuunits.to_string()),
            ("memory", spec.memory_mb.to_string()),
            ("swap", spec.swap_mb.to_string()),
            ("net0", net0),
            // No `onboot`/`features`/`description` here: those need
            // VM.Config.Options, which the token deliberately lacks (with it,
            // a token can switch on `nesting`). Clones inherit `onboot: 0`
            // from the template.
        ];
        if spec.workspace_gb > 0 {
            form.push((
                "mp0",
                format!("{}:{},mp={},backup=1", self.settings.storage, spec.workspace_gb, proto::WORKSPACE_ROOT),
            ));
        }
        self.pve.update_config(vmid, &form).await?;
        self.strip_features(vmid).await?;
        self.apply_firewall(vmid).await?;
        Ok(())
    }

    /// Sandboxes never run with LXC feature flags. On PVE 9.2 a token with
    /// `VM.Allocate` can switch `nesting` on for an unprivileged CT (other
    /// features are root-only), so remove any `features` before every start.
    pub async fn strip_features(&self, vmid: u32) -> Result<bool> {
        let cfg = self.pve.lxc_config(vmid).await?;
        if !cfg.contains_key("features") {
            return Ok(false);
        }
        tracing::warn!(vmid, features = %cfg["features"], "removing LXC features from sandbox");
        self.pve.update_config(vmid, &vec![("delete", "features".to_string())]).await?;
        Ok(true)
    }

    /// Enforce the guest firewall: on, ipfilter/macfilter, default DROP both
    /// ways, plus the cluster security group that allows only the Burrow VM.
    pub async fn apply_firewall(&self, vmid: u32) -> Result<()> {
        let opts: Form = vec![
            ("enable", "1".into()),
            ("ipfilter", "1".into()),
            ("macfilter", "1".into()),
            ("dhcp", "0".into()),
            ("ndp", "0".into()),
            ("radv", "0".into()),
            ("policy_in", "DROP".into()),
            ("policy_out", "DROP".into()),
        ];
        self.pve.set_firewall_options(vmid, &opts).await?;
        let rules = self.pve.firewall_rules(vmid).await?;
        let has_group = rules.iter().any(|r| {
            r.kind == "group" && r.action == self.settings.firewall_group && r.enable.unwrap_or(1) == 1
        });
        if !has_group {
            let rule: Form = vec![
                ("type", "group".into()),
                ("action", self.settings.firewall_group.clone()),
                ("enable", "1".into()),
            ];
            self.pve.add_firewall_rule(vmid, &rule).await?;
        }
        Ok(())
    }

    pub async fn start(&self, vmid: u32) -> Result<()> {
        self.check_owned(vmid).await?;
        let _g = self.pve.lock(vmid).await;
        if self.pve.lxc_status(vmid).await?.status == "running" {
            return Ok(());
        }
        self.strip_features(vmid).await?;
        Ok(self.pve.start(vmid).await?)
    }

    /// Clean shutdown (forced after `timeout_s`).
    pub async fn stop(&self, vmid: u32, timeout_s: u32) -> Result<()> {
        self.check_owned(vmid).await?;
        let _g = self.pve.lock(vmid).await;
        if self.pve.lxc_status(vmid).await?.status == "stopped" {
            return Ok(());
        }
        Ok(self.pve.shutdown(vmid, timeout_s).await?)
    }

    pub async fn status(&self, vmid: u32) -> Result<SandboxInfo> {
        self.check_owned(vmid).await?;
        self.info(vmid).await
    }

    async fn info(&self, vmid: u32) -> Result<SandboxInfo> {
        let s: LxcStatus = self.pve.lxc_status(vmid).await?;
        Ok(SandboxInfo {
            vmid,
            hostname: s.name.unwrap_or_else(|| proto::sandbox_hostname(vmid)),
            ip: self.settings.plan.ip_for_vmid(vmid).map(|i| i.to_string()).unwrap_or_default(),
            status: s.status,
            uptime_s: s.uptime,
            mem_bytes: s.mem,
            maxmem_bytes: s.maxmem,
        })
    }

    pub async fn list(&self) -> Result<Vec<SandboxInfo>> {
        let members = self.pve.pool_members(&self.settings.pool).await?;
        let mut out = Vec::new();
        for m in members {
            if m.kind != "lxc" {
                continue;
            }
            let Some(vmid) = m.vmid else { continue };
            if !self.settings.plan.contains_vmid(vmid) {
                continue;
            }
            out.push(SandboxInfo {
                vmid,
                hostname: m.name.unwrap_or_else(|| proto::sandbox_hostname(vmid)),
                ip: self.settings.plan.ip_for_vmid(vmid).map(|i| i.to_string()).unwrap_or_default(),
                status: m.status.unwrap_or_default(),
                uptime_s: None,
                mem_bytes: None,
                maxmem_bytes: None,
            });
        }
        out.sort_by_key(|s| s.vmid);
        Ok(out)
    }

    pub async fn snapshots(&self, vmid: u32) -> Result<Vec<Snapshot>> {
        self.check_owned(vmid).await?;
        Ok(self.pve.snapshots(vmid).await?)
    }

    pub async fn snapshot(&self, vmid: u32, name: &str, description: Option<&str>) -> Result<()> {
        if !valid_snapshot_name(name) {
            return refused("snapshot names are 2-40 chars of [A-Za-z0-9_-], starting with a letter");
        }
        self.check_owned(vmid).await?;
        let _g = self.pve.lock(vmid).await;
        let existing = self.pve.snapshots(vmid).await?;
        if existing.len() >= self.settings.max_snapshots {
            return refused(format!(
                "CT {vmid} already has {} snapshots (limit {}); delete one first",
                existing.len(),
                self.settings.max_snapshots
            ));
        }
        Ok(self.pve.snapshot(vmid, name, description).await?)
    }

    pub async fn rollback(&self, vmid: u32, name: &str) -> Result<()> {
        self.check_owned(vmid).await?;
        let _g = self.pve.lock(vmid).await;
        Ok(self.pve.rollback(vmid, name).await?)
    }

    pub async fn delete_snapshot(&self, vmid: u32, name: &str) -> Result<()> {
        self.check_owned(vmid).await?;
        let _g = self.pve.lock(vmid).await;
        Ok(self.pve.delete_snapshot(vmid, name).await?)
    }

    /// Stop (hard) and destroy, including the workspace volume.
    pub async fn destroy(&self, vmid: u32) -> Result<()> {
        self.check_owned(vmid).await?;
        let _g = self.pve.lock(vmid).await;
        if self.pve.lxc_status(vmid).await?.status != "stopped" {
            self.pve.stop(vmid).await?;
        }
        Ok(self.pve.destroy(vmid).await?)
    }

    /// Move the persistent workspace (`mp0`) of `from` onto `to`, e.g. after
    /// re-cloning a user's sandbox from a newer template. Both must be
    /// stopped pool members; `to` must not have an `mp0` yet.
    pub async fn move_workspace(&self, from: u32, to: u32) -> Result<()> {
        self.check_owned(from).await?;
        self.check_owned(to).await?;
        let (a, b) = if from < to { (from, to) } else { (to, from) };
        let _ga = self.pve.lock(a).await;
        let _gb = self.pve.lock(b).await;
        for v in [from, to] {
            if self.pve.lxc_status(v).await?.status != "stopped" {
                return refused(format!("CT {v} must be stopped"));
            }
        }
        if self.pve.lxc_config(to).await?.contains_key("mp0") {
            return refused(format!("CT {to} already has an mp0"));
        }
        Ok(self.pve.move_volume_to(from, "mp0", to, "mp0").await?)
    }

    /// Wait until the guest reports `status` (used after start/stop).
    pub async fn wait_status(&self, vmid: u32, status: &str, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.pve.lxc_status(vmid).await?.status == status {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return refused(format!("CT {vmid} did not reach {status}"));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_names() {
        assert!(valid_snapshot_name("pre-run_1"));
        assert!(!valid_snapshot_name("1abc"));
        assert!(!valid_snapshot_name("a"));
        assert!(!valid_snapshot_name("a b"));
        assert!(!valid_snapshot_name(&"a".repeat(41)));
        assert!(!valid_snapshot_name("current;rm"));
    }

    #[test]
    fn spec_validation() {
        assert!(SandboxSpec::new(2001).validate().is_ok());
        let mut s = SandboxSpec::new(2001);
        s.memory_mb = 100_000;
        assert!(s.validate().is_err());
        let mut s = SandboxSpec::new(2001);
        s.owner = Some("a\nb".into());
        assert!(s.validate().is_err());
    }

    #[test]
    fn settings_defaults() {
        let s: SandboxSettings = toml::from_str("template_vmid = 9000").unwrap();
        assert_eq!(s.pool, "agents");
        assert_eq!(s.bridge, "agentnet");
        assert_eq!(s.max_snapshots, 3);
        assert_eq!(s.firewall_settle_s, 12);
        assert_eq!(s.plan, AddressPlan::default());
    }
}
