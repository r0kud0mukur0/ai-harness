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
            let vmid = vmid as u32;
            match self.prov.status(vmid).await {
                Ok(i) if i.status == "running" => {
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
}
