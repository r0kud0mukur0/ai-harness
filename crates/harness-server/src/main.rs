mod chat_mode;
mod browser;
mod access;
mod accounts;
mod activity;
mod agent;
mod advisor;
mod api;
mod approvals;
#[cfg(test)]
mod artifact_db_tests;
#[cfg(test)]
mod artifact_ai_tests;
mod artifacts;
mod artifact_calc;
mod artifact_tools;
mod artifact_pwa;
mod auth;
mod autonomy;
mod compact;
mod context;
#[cfg(test)]
mod context_tests;
mod project_scan;
mod provider_auth;
mod egress;
mod mcp;
mod apple;
mod mcp_oauth;
mod integration_scopes;
mod sandbox_cfg;
#[cfg(test)]
mod sandbox_tests;
mod secrets;
mod config;
mod db;
#[cfg(test)]
mod e2e_admin_users;
#[cfg(test)]
mod e2e_activity;
#[cfg(test)]
mod e2e_identity;
mod engine;
mod engine_sched;
mod learning;
mod lifeos;
mod rag;
mod meetings;
mod error;
mod events;
mod import_openwebui;
mod oidc;
mod runs;
mod sandboxes;
mod settings;
mod sharing;
mod ship;
mod projects;
mod project_sharing;
mod store;
mod tailscale;
mod tls;
mod tools;
mod provider_bridge;
mod tool_dispatch;
#[cfg(test)]
mod code_mode_tests;
mod workspace;

use std::{io::BufRead, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, bail};
use tracing_subscriber::{EnvFilter, prelude::*};

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub cfg: config::Config,
    pub db: sqlx::PgPool,
    pub engine: engine::Engine,
    pub http: reqwest::Client,
    pub access: Option<access::AccessVerifier>,
    pub tailscale: Option<tailscale::TailscaleConfig>,
    pub login_throttle: auth::LoginThrottle,
    pub runs: runs::Registry,
    /// Engine time by priority class (interactive first, learning last and preemptible).
    pub engine_slots: engine_sched::Scheduler,
    pub learning: learning::Hub,
    /// Advisor: one in-flight review per user.
    pub advisor: advisor::Hub,
    pub captures: lifeos::capture::Queue,
    pub sandboxes: Option<Arc<sandboxes::Sandboxes>>,
    /// Egress proxy, secrets, MCP and compaction settings (sandbox workstream).
    pub sbx: sandbox_cfg::SandboxExt,
    /// Remote control: per-user live events, approvals, CLI agent connections.
    pub events: events::Hub,
    pub approvals: approvals::Approvals,
    pub agents: agent::AgentHub,
    pub autonomy: Arc<autonomy::Hub>,
    /// Files, knowledge bases and retrieval (HARNESS_RAG=0 turns it off).
    pub rag: Option<Arc<rag::Rag>>,
    /// Google sign-in (None = not configured).
    pub google: Option<Arc<oidc::Google>>,
    pub apple: Option<Arc<apple::Apple>>,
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
                                               print a one-time invite code
  harness import-hermes --email E [--dir ~/.hermes] [--include-bundled] [--overwrite]
                                               import Hermes memories and skills into an account
  harness import-openwebui --source-url URL [--dry-run] [--model-map a=b,..] [--report FILE]
                                               import a restored OpenWebUI pg_dump (never the live DB)";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// `BURROW_*` settings are the new names for `HARNESS_*` ones. A `BURROW_X` value
/// fills `HARNESS_X` when that is unset, so either spelling works.
fn alias_burrow_env() {
    let aliases: Vec<(String, std::ffi::OsString)> = std::env::vars_os()
        .filter_map(|(k, v)| {
            let k = k.into_string().ok()?;
            let rest = k.strip_prefix("BURROW_")?;
            let target = format!("HARNESS_{rest}");
            std::env::var_os(&target).is_none().then_some((target, v))
        })
        .collect();
    for (k, v) in aliases {
        // SAFETY: called first thing in `main`, before the runtime or any other thread starts.
        unsafe { std::env::set_var(k, v) };
    }
}

fn main() -> anyhow::Result<()> {
    alias_burrow_env();
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run())
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer()
            .with_filter(tracing_subscriber::filter::filter_fn(|metadata|mcp::files::transport_log_allowed(metadata.target())))
            .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "harness=info,tower_http=info".into())))
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve().await,
        Some("create-admin") => create_admin(&args).await,
        Some("invite") => invite(&args).await,
        Some("import-hermes") => import_hermes(&args).await,
        Some("import-openwebui") => import_openwebui::run(&args).await,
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

async fn import_hermes(args: &[String]) -> anyhow::Result<()> {
    let email = accounts::normalize_email(&flag(args, "--email").context("--email is required")?).map_err(anyhow::Error::msg)?;
    let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap_or_else(|_| ".".into());
    let dir = flag(args, "--dir").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::Path::new(&home).join(".hermes"));
    let mut req = learning::hermes::read_hermes_home(&dir, args.iter().any(|a| a == "--include-bundled"))?;
    req.overwrite = args.iter().any(|a| a == "--overwrite");
    let db = db_only().await?;
    let uid: uuid::Uuid = sqlx::query_scalar("SELECT id FROM users WHERE email = $1").bind(&email).fetch_optional(&db).await?.context("no such account")?;
    let rep = learning::hermes::import(&db, uid, req).await?;
    println!("{}", serde_json::to_string_pretty(&rep)?);
    Ok(())
}

async fn serve() -> anyhow::Result<()> {
    let cfg = config::Config::from_env()?;
    let db = db::connect(&cfg.database_url).await?;

    let mut tx = db::system_tx(&db).await?;
    let orphaned = store::fail_orphaned_runs(&mut tx).await?;
    approvals::close_orphaned(&mut tx).await?;
    mcp::elicitation::close_orphaned(&mut tx).await?;
    ship::system_recover(&mut tx).await?;
    tx.commit().await?;
    if orphaned > 0 {
        tracing::warn!(orphaned, "marked runs left over from a previous process as failed");
    }
    autonomy::scheduler::recover(&db).await?;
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
    let sbx = start_sandbox_ext(&db, sandboxes.as_deref()).await?;
    let rag = rag::Rag::from_env(db.clone())?;
    if let Some(r) = &rag {
        r.resume_pending().await?;
    }
    let access = cfg.access.clone().map(|a| access::AccessVerifier::new(a, http.clone()));
    let tailscale = cfg.tailscale.clone();
    let autonomy = autonomy::Hub::new(&db).await?;
    let google = oidc::Google::from_env(http.clone())?.map(Arc::new);
    if let Some(g) = &google {
        tracing::info!(redirect_uri = %g.redirect_uri, "Google sign-in enabled");
    }
    let apple = apple::Apple::from_env(http.clone())?.map(Arc::new);
    if let Some(a) = &apple {
        tracing::info!(revocation = a.can_revoke(), "Sign in with Apple enabled");
    }
    let state = AppState(Arc::new(Inner {
        engine_slots: engine_sched::Scheduler::new(cfg.max_concurrent_runs.max(1)),
        learning: Default::default(),
        advisor: Default::default(),
        autonomy,
        captures: Default::default(),
        login_throttle: Default::default(),
        sandboxes: sandboxes.clone(),
        sbx,
        rag,
        google,
        apple,
        runs: Default::default(),
        events: Default::default(),
        approvals: Default::default(),
        agents: Default::default(),
        access,
        tailscale,
        http,
        engine,
        db,
        cfg: cfg.clone(),
    }));

    let weak = Arc::downgrade(&state.0);
    state.approvals.set_hook(Arc::new(move |owner, event| {
        let Some(inner) = weak.upgrade() else { return };
        let state = AppState(inner);
        let body = event["summary"].as_str().unwrap_or("A tool needs approval.").to_string();
        let conversation_id: Option<uuid::Uuid> = event["conversation_id"].as_str().and_then(|v| v.parse().ok());
        let run_id: Option<uuid::Uuid> = event["run_id"].as_str().and_then(|v| v.parse().ok());
        tokio::spawn(async move {
            let item = autonomy::inbox::NewItem {
                kind: "notice",
                title: "Approval needed",
                body: &body,
                conversation_id,
                run_id,
                schedule_id: None,
            };
            if let Err(e) = autonomy::inbox::deliver(&state, owner, item, true).await {
                tracing::warn!(error = format!("{e:#}"), "approval inbox delivery failed");
            }
        });
    }));

    mcp::tasks::recover(state.clone()).await;
    let sweeper = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            sweeper.runs.sweep();
            sweeper.sbx.mcp.sweep();
        }
    });

    learning::spawn_curator(state.clone());
    autonomy::scheduler::start(state.clone());
    lifeos::capture::spawn_worker(state.clone());

    if let Some(sb) = sandboxes {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(300));
            loop {
                tick.tick().await;
                sb.stop_idle().await;
            }
        });
    }

    // HTTPS on the local network (your router or local DNS points the hostname at this host).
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
        tailscale = cfg.tailscale.is_some(),
        "harness listening"
    );
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    axum::serve(listener, api::router(state).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

/// Secrets, the embedded egress proxy and the MCP manager. The proxy needs
/// sandboxes (it maps client addresses through their address plan).
async fn start_sandbox_ext(db: &sqlx::PgPool, sandboxes: Option<&sandboxes::Sandboxes>) -> anyhow::Result<sandbox_cfg::SandboxExt> {
    rustls::crypto::ring::default_provider().install_default().ok();
    let settings = sandbox_cfg::SandboxSettings::from_env()?;
    let sealer = match &settings.secrets_key_file {
        Some(p) => Some(Arc::new(secrets::Sealer::load_or_create(p)?)),
        None => None,
    };
    let egress = match (sandboxes, settings.egress_listen) {
        (Some(sb), Some(_)) => match egress::start(db.clone(), sb.plan(), &settings, sealer.clone()).await {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "egress proxy disabled; sandboxes have no internet");
                None
            }
        },
        (None, Some(_)) => {
            tracing::warn!("HARNESS_EGRESS_LISTEN is set but sandboxes are off; not starting the egress proxy");
            None
        }
        _ => None,
    };
    Ok(sandbox_cfg::SandboxExt { settings, sealer, egress, mcp: mcp::Manager::from_env()? })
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
