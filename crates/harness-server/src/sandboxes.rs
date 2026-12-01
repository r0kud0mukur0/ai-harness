//! One Proxmox LXC sandbox per user, created on first use.
//!
//! The control hub listens for `sandboxd` dialing in from each container over
//! mTLS (certificates bound to the container's VMID and address). Agent tools
//! get a [`SandboxHandle`] from [`Sandboxes::ensure`], which creates, starts
//! and waits for the user's container as needed. Idle containers are stopped
//! to free host memory; their `/workspace` volume persists.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, bail};
use harness_provisioner::{
    ControlHub, Provisioner, SandboxHandle, SandboxSpec, config::FileConfig, control, pve::PveClient,
};
use sqlx::PgPool;
use uuid::Uuid;

/// Stop a sandbox after this long without a tool call.
const IDLE_STOP: Duration = Duration::from_secs(30 * 60);

fn provider_probe() -> harness_provisioner::proto::ExecRequest {
    // sandboxd executes this fixed command as its unprivileged agent account.
    let mut request = harness_provisioner::proto::ExecRequest::shell(
        "if command -v tmux >/dev/null 2>&1; then exec tmux -L harness-providers has-session; else exit 44; fi"
    ).timeout_ms(3000);
    request.max_output_bytes = Some(1024);
    request
}
fn provider_sessions_present(output: &control::ExecOutput) -> anyhow::Result<bool> {
    let status = &output.status;
    if status.timed_out || status.cancelled || status.signal.is_some() {
        bail!("provider session probe did not finish");
    }
    match status.code {
        Some(0) => Ok(true),
        Some(44) => Ok(false), // tmux is not installed, so no provider session can exist.
        Some(1) => {
            let error = output.stderr_lossy();
            if error.starts_with("no server running on ")
                || (error.starts_with("error connecting to ") && error.contains("No such file or directory")) {
                Ok(false)
            } else { bail!("provider session state is uncertain"); }
        }
        _ => bail!("provider session probe failed"),
    }
}
async fn still_idle(db: &PgPool, user: Uuid, vmid: i32) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM user_sandboxes WHERE user_id=$1 AND vmid=$2 AND last_used_at < now() - make_interval(secs => $3))")
        .bind(user).bind(vmid).bind(IDLE_STOP.as_secs() as f64).fetch_one(db).await
}


pub struct Sandboxes {
    prov: Provisioner,
    hub: ControlHub,
    db: PgPool,
    /// One lifecycle operation at a time per user.
    locks: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
}

impl Sandboxes {
    /// Load `provisioner.toml`, start the control endpoint (optionally on another
    /// listen address, e.g. 0.0.0.0:7443 inside a container) and connect to Proxmox.
    pub async fn start(config: &Path, listen: Option<std::net::SocketAddr>, db: PgPool) -> anyhow::Result<Arc<Self>> {
        let cfg = FileConfig::load(config)?;
        let prov = Provisioner::new(PveClient::new(&cfg.pve()?)?, cfg.sandbox.clone());
        let mut ctl = cfg.control()?;
        if let Some(l) = listen {
            ctl.listen = l;
        }
        let (hub, addr, _task) = control::serve(ctl).await.context("starting the sandbox control endpoint")?;
        let n = prov.list().await.context("listing sandboxes through the Proxmox token")?.len();
        tracing::info!(%addr, sandboxes = n, "sandbox control endpoint up");
        Ok(Arc::new(Self { prov, hub, db, locks: Mutex::new(HashMap::new()) }))
    }

    /// VMID ↔ address mapping of the sandbox network.
    pub fn plan(&self) -> harness_provisioner::proto::AddressPlan {
        self.prov.settings.plan
    }

    fn lock(&self, user: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap().entry(user).or_default().clone()
    }

    /// The user's sandbox, connected and ready. Creates and starts it if needed.
    pub async fn ensure(&self, user: Uuid) -> anyhow::Result<SandboxHandle> {
        let lock = self.lock(user);
        let _g = lock.lock().await;

        let vmid = match self.vmid_of(user).await? {
            Some(v) => v,
            None => self.create_for(user).await?,
        };
        sqlx::query("UPDATE user_sandboxes SET last_used_at = now() WHERE user_id = $1")
            .bind(user)
            .execute(&self.db)
            .await?;

        if let Some(h) = self.hub.handle(vmid) {
            if h.ping().await.is_ok() {
                return Ok(h);
            }
            self.hub.disconnect(vmid);
        }
        let info = self.prov.status(vmid).await.with_context(|| format!("sandbox {vmid} status"))?;
        // A daemon may reconnect with its stored certificate; enrollment covers a fresh container.
        self.hub.allow_enrollment(vmid, Duration::from_secs(300));
        if info.status != "running" {
            tracing::info!(vmid, %user, "starting sandbox");
            self.prov.start(vmid).await.with_context(|| format!("starting sandbox {vmid}"))?;
        }
        let h = self
            .hub
            .wait_connected(vmid, Duration::from_secs(120))
            .await
            .with_context(|| format!("sandbox {vmid} did not connect"))?;
        Ok(h)
    }

    async fn vmid_of(&self, user: Uuid) -> sqlx::Result<Option<u32>> {
        let v: Option<i32> = sqlx::query_scalar("SELECT vmid FROM user_sandboxes WHERE user_id = $1")
            .bind(user)
            .fetch_optional(&self.db)
            .await?;
        Ok(v.map(|v| v as u32))
    }

    async fn create_for(&self, user: Uuid) -> anyhow::Result<u32> {
        let plan = self.prov.settings.plan;
        let taken_db: Vec<i32> = sqlx::query_scalar("SELECT vmid FROM user_sandboxes").fetch_all(&self.db).await?;
        let taken_pve: Vec<u32> = self.prov.list().await?.into_iter().map(|s| s.vmid).collect();
        let Some(vmid) = (plan.base_vmid + 1..=plan.base_vmid + plan.capacity)
            .find(|v| !taken_db.contains(&(*v as i32)) && !taken_pve.contains(v))
        else {
            bail!("no free sandbox slots ({} in use)", plan.capacity);
        };
        // Reserve the id first so two creators can never race for it.
        sqlx::query("INSERT INTO user_sandboxes (user_id, vmid) VALUES ($1, $2)")
            .bind(user)
            .bind(vmid as i32)
            .execute(&self.db)
            .await?;
        let mut spec = SandboxSpec::new(vmid);
        spec.owner = Some(format!("harness user {user}"));
        tracing::info!(vmid, %user, "creating sandbox");
        if let Err(e) = self.prov.create(&spec).await {
            sqlx::query("DELETE FROM user_sandboxes WHERE user_id = $1").bind(user).execute(&self.db).await?;
            return Err(anyhow::Error::new(e).context(format!("creating sandbox {vmid}")));
        }
        Ok(vmid)
    }

    /// Destroy the user's sandbox and its workspace (account deletion).
    pub async fn destroy_for(&self, user: Uuid) -> anyhow::Result<()> {
        let lock = self.lock(user);
        let _g = lock.lock().await;
        let Some(vmid) = self.vmid_of(user).await? else { return Ok(()) };
        self.hub.disconnect(vmid);
        self.prov.destroy(vmid).await.with_context(|| format!("destroying sandbox {vmid}"))?;
        sqlx::query("DELETE FROM user_sandboxes WHERE user_id = $1").bind(user).execute(&self.db).await?;
        tracing::info!(vmid, %user, "destroyed sandbox");
        Ok(())
    }

    /// Stop one user's sandbox now (ESTOP kill). The workspace is kept.
    pub async fn stop_for(&self, user: Uuid) -> anyhow::Result<()> {
        let lock = self.lock(user);
        let _g = lock.lock().await;
        let Some(vmid) = self.vmid_of(user).await? else { return Ok(()) };
        let vmid = vmid as u32;
        self.hub.disconnect(vmid);
        if self.prov.status(vmid).await.is_ok_and(|i| i.status == "running") {
            self.prov.stop(vmid, 10).await.with_context(|| format!("stopping sandbox {vmid}"))?;
            tracing::warn!(vmid, %user, "stopped sandbox (ESTOP)");
        }
        Ok(())
    }

    /// Stop every sandbox (global ESTOP kill).
    pub async fn stop_all(&self) {
        let users: Vec<Uuid> = sqlx::query_scalar("SELECT user_id FROM user_sandboxes").fetch_all(&self.db).await.unwrap_or_default();
        for u in users {
            if let Err(e) = self.stop_for(u).await {
                tracing::warn!(user = %u, error = format!("{e:#}"), "ESTOP: stopping sandbox failed");
            }
        }
    }

    /// Stop sandboxes that have not been used for a while.
    pub async fn stop_idle(&self) {
        let idle: Vec<(Uuid, i32)> = match sqlx::query_as(
            "SELECT user_id, vmid FROM user_sandboxes WHERE last_used_at < now() - make_interval(secs => $1)",
        )
        .bind(IDLE_STOP.as_secs() as f64)
        .fetch_all(&self.db)
        .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "listing idle sandboxes failed");
                return;
            }
        };
        for (user, vmid) in idle {
            let lock = self.lock(user);
            let Ok(_g) = lock.try_lock() else { continue };
            // ensure() may have refreshed last_used_at after the candidate query, before this lock.
            if !matches!(still_idle(&self.db, user, vmid).await, Ok(true)) { continue; }
            let vmid = vmid as u32;
            match self.prov.status(vmid).await {
                Ok(i) if i.status == "running" => {
                    // Never start a stopped runtime just to probe it, or kill detached work when its daemon is unavailable.
                    let Some(handle) = self.hub.handle(vmid) else { continue; };
                    let probe = tokio::time::timeout(Duration::from_secs(5), handle.exec_collect(provider_probe())).await;
                    let can_stop = matches!(probe, Ok(Ok(ref output)) if matches!(provider_sessions_present(output), Ok(false)));
                    if !can_stop { continue; }
                    self.hub.disconnect(vmid);
                    match self.prov.stop(vmid, 30).await {
                        Ok(()) => tracing::info!(vmid, %user, "stopped idle sandbox"),
                        Err(e) => tracing::warn!(vmid, error = %e, "stopping idle sandbox failed"),
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(vmid, error = %e, "sandbox status failed"),
            }
        }
    }

    #[cfg(test)]
    pub async fn test(db: PgPool) -> Arc<Self> {
        use harness_provisioner::{
            control::{ControlConfig, PeerBinding},
            pki,
            pve::{PveClient, PveConfig},
            sandbox::SandboxSettings,
            secret::Secret,
        };

        let pve = PveClient::new(&PveConfig {
            base_url: "https://127.0.0.1:1".into(),
            node: "test".into(),
            token_id: "test@pve!test".into(),
            token_secret: Secret::new("test".into()),
            fingerprint_sha256: "00".repeat(32),
            request_timeout: Duration::from_secs(1),
        })
        .unwrap();
        let prov = Provisioner::new(
            pve,
            SandboxSettings {
                template_vmid: 9000,
                pool: "agents".into(),
                storage: "local-lvm".into(),
                bridge: "agentnet".into(),
                firewall_group: "sandbox".into(),
                max_snapshots: 3,
                plan: Default::default(),
                firewall_settle_s: 0,
            },
        );
        let ca = pki::generate_ca("test").unwrap();
        let issuer = pki::Issuer::from_pem(&ca.cert_pem, &ca.key_pem).unwrap();
        let srv = issuer.issue_server(&["127.0.0.1".parse().unwrap()], &[], 1).unwrap();
        let (hub, _, _) = control::serve(ControlConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            ca_cert_pem: ca.cert_pem,
            ca_key_pem: ca.key_pem,
            server_cert_pem: srv.cert_pem,
            server_key_pem: srv.key_pem,
            binding: PeerBinding::Unchecked,
        })
        .await
        .unwrap();
        Arc::new(Self { prov, hub, db, locks: Mutex::new(HashMap::new()) })
    }
}

#[cfg(test)] mod tests;
