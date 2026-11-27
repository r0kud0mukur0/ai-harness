//! `harness-provisioner` CLI: sandbox lifecycle, PKI bootstrap, the control
//! endpoint, and an end-to-end `verify` round trip.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use harness_provisioner::config::FileConfig;
use harness_provisioner::control::{self, PtyEvent};
use harness_provisioner::proto::{self, ExecRequest, PtyOpenRequest};
use harness_provisioner::pve::{Form, PveClient};
use harness_provisioner::{Provisioner, SandboxSpec, pki};

#[derive(Parser)]
#[command(name = "harness-provisioner", version, about = "Harness per-user Proxmox sandboxes")]
struct Cli {
    #[arg(long, short, default_value = "/opt/ai-harness/provisioner.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct SpecArgs {
    #[arg(long, default_value_t = 2)]
    cores: u32,
    #[arg(long, default_value_t = 1024)]
    memory_mb: u32,
    #[arg(long, default_value_t = 8)]
    workspace_gb: u32,
    #[arg(long)]
    full: bool,
    #[arg(long)]
    owner: Option<String>,
}

impl SpecArgs {
    fn spec(&self, vmid: u32) -> SandboxSpec {
        let mut s = SandboxSpec::new(vmid);
        s.cores = self.cores;
        s.memory_mb = self.memory_mb;
        s.workspace_gb = self.workspace_gb;
        s.full_clone = self.full;
        s.owner = self.owner.clone();
        s
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the control-channel CA and the control endpoint's certificate.
    PkiInit {
        /// Directory for public material (CA cert, server cert).
        #[arg(long)]
        public_dir: PathBuf,
        /// Directory for private keys (files are written 0600).
        #[arg(long)]
        secret_dir: PathBuf,
        #[arg(long, default_value = "10.88.0.1")]
        ip: Vec<IpAddr>,
    },
    /// Check API reachability, the pinned certificate and the token.
    Ping,
    Create {
        vmid: u32,
        #[command(flatten)]
        spec: SpecArgs,
    },
    Start { vmid: u32 },
    Stop {
        vmid: u32,
        #[arg(long, default_value_t = 20)]
        timeout_s: u32,
    },
    Status { vmid: u32 },
    List,
    Snapshot { vmid: u32, name: String, #[arg(long)] description: Option<String> },
    Snapshots { vmid: u32 },
    Rollback { vmid: u32, name: String },
    DeleteSnapshot { vmid: u32, name: String },
    Destroy { vmid: u32 },
    /// Run the control endpoint until interrupted (sandboxes stay connected).
    Serve {
        /// Grant a one-time enrollment permit for these VMIDs (10 minutes).
        #[arg(long)]
        allow_enroll: Vec<u32>,
    },
    /// End-to-end check: create, start, connect, exec/files/pty, destroy.
    Verify {
        vmid: u32,
        #[arg(long, default_value = "uname -a")]
        cmd: String,
        /// Keep the sandbox instead of destroying it.
        #[arg(long)]
        keep: bool,
        /// Also try to enable `nesting` with the token; the start guard must strip it.
        #[arg(long)]
        probe_nesting: bool,
        #[command(flatten)]
        spec: SpecArgs,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "harness_provisioner=info".into()),
        )
        .with_target(false)
        .init();
    let cli = Cli::parse();

    if let Cmd::PkiInit { public_dir, secret_dir, ip } = &cli.cmd {
        return pki_init(public_dir, secret_dir, ip);
    }

    let cfg = FileConfig::load(&cli.config)?;
    let pve = PveClient::new(&cfg.pve()?)?;
    let prov = Provisioner::new(pve, cfg.sandbox.clone());

    match cli.cmd {
        Cmd::PkiInit { .. } => unreachable!(),
        Cmd::Ping => {
            let v = prov.pve.version().await?;
            println!("Proxmox API ok: {}", v.get("version").and_then(|x| x.as_str()).unwrap_or("?"));
            let n = prov.list().await?.len();
            println!("pool {:?}: {n} sandbox(es) visible", prov.settings.pool);
        }
        Cmd::Create { vmid, spec } => print_json(&prov.create(&spec.spec(vmid)).await?),
        Cmd::Start { vmid } => prov.start(vmid).await?,
        Cmd::Stop { vmid, timeout_s } => prov.stop(vmid, timeout_s).await?,
        Cmd::Status { vmid } => print_json(&prov.status(vmid).await?),
        Cmd::List => print_json(&prov.list().await?),
        Cmd::Snapshot { vmid, name, description } => prov.snapshot(vmid, &name, description.as_deref()).await?,
        Cmd::Snapshots { vmid } => {
            for s in prov.snapshots(vmid).await? {
                println!("{}\t{}", s.name, s.description.unwrap_or_default().trim());
            }
        }
        Cmd::Rollback { vmid, name } => prov.rollback(vmid, &name).await?,
        Cmd::DeleteSnapshot { vmid, name } => prov.delete_snapshot(vmid, &name).await?,
        Cmd::Destroy { vmid } => prov.destroy(vmid).await?,
        Cmd::Serve { allow_enroll } => {
            let (hub, addr, task) = control::serve(cfg.control()?).await?;
            for v in allow_enroll {
                hub.allow_enrollment(v, Duration::from_secs(600));
            }
            println!("control endpoint listening on {addr}");
            tokio::select! {
                _ = task => {}
                _ = tokio::signal::ctrl_c() => hub.shutdown(),
            }
        }
        Cmd::Verify { vmid, cmd, keep, probe_nesting, spec } => {
            verify(&prov, &cfg, vmid, &cmd, keep, probe_nesting, &spec.spec(vmid)).await?
        }
    }
    Ok(())
}

fn print_json<T: serde::Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn step(t: &Instant, msg: &str) {
    println!("[{:>6.1}s] {msg}", t.elapsed().as_secs_f64());
}

async fn verify(
    prov: &Provisioner,
    cfg: &FileConfig,
    vmid: u32,
    cmd: &str,
    keep: bool,
    probe_nesting: bool,
    spec: &SandboxSpec,
) -> Result<()> {
    let t = Instant::now();
    let (hub, addr, _task) = control::serve(cfg.control()?).await?;
    step(&t, &format!("control endpoint listening on {addr}"));

    let info = prov.create(spec).await.context("create")?;
    step(&t, &format!("created CT {} ({}) ip {} [{}]", info.vmid, info.hostname, info.ip, info.status));

    let outcome = async {
        if probe_nesting {
            // PVE 9.2 lets VM.Allocate toggle `nesting` on unprivileged CTs, so
            // the token may well succeed here; what must hold is that the
            // provisioner strips it before the sandbox ever starts.
            let form: Form = vec![("features", "nesting=1".into())];
            match prov.pve.update_config(vmid, &form).await {
                Ok(()) => step(&t, "nesting probe: the token CAN set nesting=1 (PVE gates it on VM.Allocate); start guard must strip it"),
                Err(e) => step(&t, &format!("nesting probe: refused by Proxmox ({e})")),
            }
        }

        hub.allow_enrollment(vmid, Duration::from_secs(300));
        prov.start(vmid).await.context("start")?;
        if prov.pve.lxc_config(vmid).await?.contains_key("features") {
            bail!("SECURITY: CT {vmid} started with LXC features set");
        }
        step(&t, "started (no LXC features set)");

        let h = hub.wait_connected(vmid, Duration::from_secs(120)).await.context("waiting for sandboxd")?;
        step(&t, &format!("sandboxd connected (daemon {}, protocol {})", h.hello().daemon_version, h.hello().protocol));
        step(&t, &format!("ping rtt {:?}", h.ping().await?));

        let out = h.exec_collect(ExecRequest::shell(cmd).timeout_ms(30_000)).await?;
        step(&t, &format!("exec {cmd:?} -> exit {:?}", out.status.code));
        print!("{}", out.stdout_lossy());
        if !out.stderr.is_empty() {
            eprint!("{}", out.stderr_lossy());
        }
        if !out.status.success() {
            bail!("command failed: {:?}", out.status);
        }

        let who = h.exec_collect(ExecRequest::shell("id -un; pwd; ip -4 -o addr show eth0 | awk '{print $4}'")).await?;
        step(&t, &format!("identity/cwd/ip: {}", who.stdout_lossy().replace('\n', " | ")));

        let reach = h
            .exec_collect(ExecRequest::shell(
                "for t in 192.168.1.1:443 192.168.1.20:8006 1.1.1.1:443 10.88.0.1:22 10.88.0.1:3000 10.88.0.1:7443; do \
                   s=$(date +%s); if timeout 3 bash -c \"</dev/tcp/${t%:*}/${t#*:}\" 2>/dev/null; then r=open; elif [ $(( $(date +%s) - s )) -ge 3 ]; then r=dropped; else r=refused; fi; echo \"$t $r\"; done",
            ).timeout_ms(30_000))
            .await?;
        step(&t, &format!("egress probe: {}", reach.stdout_lossy().replace('\n', " | ")));

        let files = h.files();
        files.write("verify/hello.txt", b"hello from the control plane\n", true).await?;
        let back = files.read("verify/hello.txt", 1024).await?;
        let listing = files.list("verify").await?;
        let escape = files.read("/etc/shadow", 1024).await;
        step(
            &t,
            &format!(
                "files: wrote+read {} bytes, list={:?}, /etc/shadow -> {}",
                back.len(),
                listing.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
                match escape {
                    Ok(_) => "READ (BAD)".to_string(),
                    Err(e) => format!("refused ({e})"),
                }
            ),
        );

        let mut pty = h.pty(PtyOpenRequest { argv: Some(vec!["/bin/sh".into()]), ..Default::default() }).await?;
        pty.write(b"echo pty-$((6*7)); exit\n").await?;
        let mut seen = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, pty.next()).await {
            match ev? {
                PtyEvent::Output(d) => seen.extend(d),
                PtyEvent::Exited(_) => break,
            }
        }
        let seen = String::from_utf8_lossy(&seen);
        step(&t, &format!("pty: {}", if seen.contains("pty-42") { "ok (saw pty-42)" } else { "NO OUTPUT" }));

        let health = h.health().await?;
        step(
            &t,
            &format!(
                "health: kernel {} mem {}/{} MiB workspace free {} MiB",
                health.kernel,
                health.mem_available_kb / 1024,
                health.mem_total_kb / 1024,
                health.workspace_free_bytes / (1024 * 1024)
            ),
        );
        Ok(())
    }
    .await;

    if keep {
        step(&t, "keeping sandbox (--keep)");
    } else {
        hub.disconnect(vmid);
        match prov.destroy(vmid).await {
            Ok(()) => step(&t, &format!("destroyed CT {vmid}")),
            Err(e) => eprintln!("WARNING: destroying CT {vmid} failed: {e}"),
        }
    }
    hub.shutdown();
    outcome?;
    step(&t, "verify OK");
    Ok(())
}

fn pki_init(public_dir: &Path, secret_dir: &Path, ips: &[IpAddr]) -> Result<()> {
    let files = [
        public_dir.join("sandbox-ca.pem"),
        public_dir.join("control.pem"),
        secret_dir.join("sandbox-ca.key"),
        secret_dir.join("control.key"),
    ];
    for f in &files {
        if f.exists() {
            bail!("{} already exists; refusing to overwrite", f.display());
        }
    }
    std::fs::create_dir_all(public_dir)?;
    std::fs::create_dir_all(secret_dir)?;
    // Keys are written 0600; the directory's own mode is left alone because
    // other services may share it.
    let ca = pki::generate_ca("Harness sandbox CA")?;
    let issuer = pki::Issuer::from_pem(&ca.cert_pem, &ca.key_pem)?;
    let srv = issuer.issue_server(ips, &[], 825)?;
    write_file(&files[0], &ca.cert_pem, 0o644)?;
    write_file(&files[1], &srv.cert_pem, 0o644)?;
    write_file(&files[2], &ca.key_pem, 0o600)?;
    write_file(&files[3], &srv.key_pem, 0o600)?;
    for f in &files {
        println!("wrote {}", f.display());
    }
    let _ = proto::PROTOCOL_VERSION;
    Ok(())
}

fn write_file(p: &Path, data: &str, mode: u32) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(mode);
    }
    let _ = mode;
    let mut f = o.open(p).with_context(|| format!("creating {}", p.display()))?;
    f.write_all(data.as_bytes())?;
    Ok(())
}
