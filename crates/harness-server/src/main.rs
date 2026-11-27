mod access;
mod accounts;
mod api;
mod auth;
mod config;
mod db;
mod engine;
mod error;
mod runs;
mod sandboxes;
mod store;
mod tls;
mod tools;

use std::{io::BufRead, sync::Arc, time::Duration};

use anyhow::{Context, bail};
use tokio::sync::Semaphore;
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub cfg: config::Config,
    pub db: sqlx::PgPool,
    pub engine: engine::Engine,
    pub http: reqwest::Client,
    pub access: Option<access::AccessVerifier>,
    pub login_throttle: auth::LoginThrottle,
    pub runs: runs::Registry,
    pub engine_slots: Arc<Semaphore>,
    pub sandboxes: Option<Arc<sandboxes::Sandboxes>>,
}

impl std::ops::Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

const USAGE: &str = "usage:
  harness [serve]                              run the server
  harness create-admin --email E --name N      password from HARNESS_ADMIN_PASSWORD or stdin
  harness invite [--role user|admin] [--email E] [--days N]
                                               print a one-time invite code";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "harness=info,tower_http=info".into()))
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve().await,
        Some("create-admin") => create_admin(&args).await,
        Some("invite") => invite(&args).await,
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown command {other:?}\n{USAGE}"),
    }
}

async fn db_only() -> anyhow::Result<sqlx::PgPool> {
    let url = std::env::var("DATABASE_URL").context("DATABASE_URL is required")?;
    db::connect(&url).await
}

async fn create_admin(args: &[String]) -> anyhow::Result<()> {
    let email = accounts::normalize_email(&flag(args, "--email").context("--email is required")?).map_err(anyhow::Error::msg)?;
    let name = flag(args, "--name").unwrap_or_else(|| email.split('@').next().unwrap_or("admin").to_string());
    let password = match std::env::var("HARNESS_ADMIN_PASSWORD") {
        Ok(p) if !p.is_empty() => p,
        _ => {
            eprintln!("password (one line on stdin):");
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            line.trim_end_matches(['\r', '\n']).to_string()
        }
    };
    accounts::validate_password(&password).map_err(anyhow::Error::msg)?;
    let db = db_only().await?;
    let hash = accounts::hash_password(password).await?;
    let u = accounts::create_user(&db, &email, &name, "admin", Some(&hash)).await?;
    println!("created admin {} ({})", u.email, u.id);
    Ok(())
}

async fn invite(args: &[String]) -> anyhow::Result<()> {
    let role = flag(args, "--role").unwrap_or_else(|| "user".into());
    if role != "user" && role != "admin" {
        bail!("--role must be user or admin");
    }
    let email = flag(args, "--email").map(|e| accounts::normalize_email(&e)).transpose().map_err(anyhow::Error::msg)?;
    let days: i64 = flag(args, "--days").map(|d| d.parse()).transpose()?.unwrap_or(7);
    let db = db_only().await?;
    let admin: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM users WHERE role = 'admin' AND NOT disabled ORDER BY created_at LIMIT 1")
            .fetch_optional(&db)
            .await?;
    // Before any admin exists, only an admin invite makes sense (bootstrap).
    let role = if admin.is_none() { "admin".to_string() } else { role };
    let (code, inv) = accounts::create_invite(&db, admin, &role, email.as_deref(), days.clamp(1, 30)).await?;
    println!("{code}");
    eprintln!("role {role}, expires {}", inv.expires_at);
    Ok(())
}

async fn serve() -> anyhow::Result<()> {
    let cfg = config::Config::from_env()?;
    let db = db::connect(&cfg.database_url).await?;

    let mut tx = db::system_tx(&db).await?;
    let orphaned = store::fail_orphaned_runs(&mut tx).await?;
    tx.commit().await?;
    if orphaned > 0 {
        tracing::warn!(orphaned, "marked runs left over from a previous process as failed");
    }
    if accounts::count_users(&db).await? == 0 {
        tracing::warn!("no accounts yet: run `harness create-admin --email you@example.com`");
    }

    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build()?;
    let engine = engine::Engine::new(&cfg)?;
    // Per-user sandboxes are optional: chat keeps working if Proxmox is unreachable.
    let sandboxes = match &cfg.provisioner_config {
        Some(path) => match sandboxes::Sandboxes::start(path, cfg.control_listen, db.clone()).await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "sandboxes disabled");
                None
            }
        },
        None => None,
    };
    let access = cfg.access.clone().map(|a| access::AccessVerifier::new(a, http.clone()));
    let state = AppState(Arc::new(Inner {
        engine_slots: Arc::new(Semaphore::new(cfg.max_concurrent_runs.max(1))),
        login_throttle: Default::default(),
        sandboxes: sandboxes.clone(),
        runs: Default::default(),
        access,
        http,
        engine,
        db,
        cfg: cfg.clone(),
    }));

    let sweeper = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            sweeper.runs.sweep();
        }
    });

    if let Some(sb) = sandboxes {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(300));
            loop {
                tick.tick().await;
                sb.stop_idle().await;
            }
        });
    }

    // HTTPS for the home network (pfSense points the hostname at the VM).
    // A failure here leaves the tunnel-facing API running.
    if let Some(lan) = tls::LanConfig::from_env()? {
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = tls::serve(st, lan).await {
                tracing::error!(error = format!("{e:#}"), "LAN HTTPS listener disabled");
            }
        });
    }

    tracing::info!(
        bind = %cfg.bind,
        engine = %cfg.engine_base_url,
        access = cfg.access.is_some(),
        "harness listening"
    );
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    axum::serve(listener, api::router(state)).with_graceful_shutdown(shutdown()).await?;
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}
