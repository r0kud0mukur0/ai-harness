//! In-process end-to-end test: the real control endpoint and the real
//! sandboxd client over TLS on loopback (enrollment, mTLS, exec, files, PTY,
//! permit enforcement). Unix only, because sandboxd runs `/bin/sh`.
#![cfg(unix)]

use std::time::Duration;

use harness_provisioner::control::{self, ControlConfig, PeerBinding, PtyEvent};
use harness_provisioner::pki;
use harness_provisioner::proto::{ExecRequest, PtyOpenRequest};

struct Env {
    _dir: tempfile::TempDir,
    cfg: sandboxd::config::Config,
    hub: harness_provisioner::ControlHub,
}

async fn setup() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let ca = pki::generate_ca("test").unwrap();
    let issuer = pki::Issuer::from_pem(&ca.cert_pem, &ca.key_pem).unwrap();
    let srv = issuer.issue_server(&["127.0.0.1".parse().unwrap()], &[], 1).unwrap();
    let (hub, addr, _task) = control::serve(ControlConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        ca_cert_pem: ca.cert_pem.clone(),
        ca_key_pem: ca.key_pem,
        server_cert_pem: srv.cert_pem,
        server_key_pem: srv.key_pem,
        binding: PeerBinding::Unchecked,
    })
    .await
    .unwrap();

    let ca_path = dir.path().join("ca.pem");
    std::fs::write(&ca_path, &ca.cert_pem).unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = sandboxd::config::Config::default();
    cfg.control = addr.to_string();
    cfg.ca_cert = ca_path;
    cfg.state_dir = dir.path().join("state");
    cfg.workspace = ws;
    cfg.agent_user = "nonexistent-test-user".into();
    cfg.vmid = Some(2001);
    Env { _dir: dir, cfg, hub }
}

#[tokio::test]
async fn enroll_connect_exec_files_pty() {
    if sandboxd::runtime::is_root() {
        eprintln!("skipping: tests must not run as root");
        return;
    }
    let env = setup().await;

    // Without a permit, enrollment is refused.
    let err = sandboxd::net::enroll(&env.cfg, 2001, "sbx-2001").await.unwrap_err();
    assert!(format!("{err:#}").contains("no enrollment permit"), "{err:#}");
    // Hostname must match the VMID.
    env.hub.allow_enrollment(2001, Duration::from_secs(30));
    let err = sandboxd::net::enroll(&env.cfg, 2001, "sbx-9").await.unwrap_err();
    assert!(format!("{err:#}").contains("does not match"), "{err:#}");

    env.hub.allow_enrollment(2001, Duration::from_secs(30));
    let rt = std::sync::Arc::new(sandboxd::runtime::Runtime::new(env.cfg.clone()).unwrap());
    let cfg = env.cfg.clone();
    let client = tokio::spawn(async move { sandboxd::connect_once(&cfg, &rt, 2001, "sbx-2001").await });

    let h = env.hub.wait_connected(2001, Duration::from_secs(10)).await.unwrap();
    assert!(sandboxd::net::has_identity(&env.cfg));
    // Permit was single-use.
    let err = sandboxd::net::enroll(&env.cfg, 2001, "sbx-2001").await.unwrap_err();
    assert!(format!("{err:#}").contains("no enrollment permit"));

    h.ping().await.unwrap();
    let out = h.exec_collect(ExecRequest::shell("echo out; echo err >&2; pwd; exit 7")).await.unwrap();
    assert_eq!(out.status.code, Some(7));
    assert!(out.stdout_lossy().starts_with("out\n"));
    assert!(out.stdout_lossy().trim_end().ends_with("workspace"));
    assert_eq!(out.stderr_lossy(), "err\n");

    // Cancellation.
    let mut s = h.exec(ExecRequest::shell("sleep 30")).await.unwrap();
    s.cancel().await.unwrap();
    let mut cancelled = false;
    while let Some(ev) = s.next().await {
        if let control::ExecEvent::Exited(st) = ev.unwrap() {
            cancelled = st.cancelled;
        }
    }
    assert!(cancelled);

    // Files, including a payload larger than one write chunk.
    let big = vec![b'x'; harness_provisioner::proto::MAX_FILE_WRITE_BYTES + 10];
    h.files().write("d/big.bin", &big, true).await.unwrap();
    assert_eq!(h.files().read("d/big.bin", 10 << 20).await.unwrap().len(), big.len());
    assert_eq!(h.files().stat("d/big.bin").await.unwrap().size, big.len() as u64);
    assert!(h.files().read("../../etc/passwd", 1024).await.is_err());
    h.files().delete("d", true).await.unwrap();
    assert!(h.files().list("").await.unwrap().is_empty());

    // PTY.
    let mut pty = h.pty(PtyOpenRequest { argv: Some(vec!["/bin/sh".into()]), ..Default::default() }).await.unwrap();
    pty.resize(100, 30).await.unwrap();
    pty.write(b"echo pty-$((6*7)); exit\n").await.unwrap();
    let mut seen = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), pty.next()).await.unwrap() {
            Some(Ok(PtyEvent::Output(d))) => seen.extend(d),
            Some(Ok(PtyEvent::Exited(_))) | None => break,
            Some(Err(e)) => panic!("{e}"),
        }
    }
    assert!(String::from_utf8_lossy(&seen).contains("pty-42"));

    // Raw-mode PTY as a byte pipe (how MCP stdio servers are carried): after
    // the marker, bytes go through unchanged, without echo or CR insertion.
    let mut raw = h
        .pty(PtyOpenRequest { argv: Some(control::raw_pty_argv("cat", "/dev/null")), ..Default::default() })
        .await
        .unwrap();
    let mut pre = Vec::new();
    let after = loop {
        match tokio::time::timeout(Duration::from_secs(10), raw.next()).await.unwrap() {
            Some(Ok(PtyEvent::Output(d))) => {
                pre.extend(d);
                if let Some(p) = pre.windows(control::RAW_PTY_READY.len()).position(|w| w == control::RAW_PTY_READY) {
                    break pre[p + control::RAW_PTY_READY.len()..].to_vec();
                }
            }
            other => panic!("no ready marker: {other:?}"),
        }
    };
    let payload: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1}\n{\"x\":\"\\u00e9 tab\there\"}\n";
    raw.writer().write(payload).await.unwrap();
    let mut got: Vec<u8> = after.into_iter().skip_while(|b| *b == b'\n' || *b == b'\r').collect();
    while got.len() < payload.len() {
        match tokio::time::timeout(Duration::from_secs(10), raw.next()).await.unwrap() {
            Some(Ok(PtyEvent::Output(d))) => got.extend(d),
            other => panic!("pty ended early: {other:?}"),
        }
    }
    assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(payload), "raw PTY must not echo or rewrite bytes");
    raw.writer().close().await.unwrap();

    let health = h.health().await.unwrap();
    assert_eq!(health.protocol, harness_provisioner::proto::PROTOCOL_VERSION);

    // Disconnect from the control side ends the client's session.
    env.hub.disconnect(2001);
    let r = tokio::time::timeout(Duration::from_secs(10), client).await.unwrap().unwrap();
    assert!(r.is_ok(), "{r:?}");
    assert!(env.hub.handle(2001).is_none());
}

#[tokio::test]
async fn connect_requires_certificate() {
    let env = setup().await;
    // No identity on disk: dialing /v1/connect without a client cert gets a
    // rejection asking to re-enroll.
    let mut ws = sandboxd::net::dial(&env.cfg, harness_provisioner::proto::CONNECT_PATH, false).await.unwrap();
    use futures_util::{SinkExt, StreamExt};
    let hello = harness_provisioner::proto::Hello {
        protocol: harness_provisioner::proto::PROTOCOL_VERSION,
        vmid: 2001,
        hostname: "sbx-2001".into(),
        daemon_version: "test".into(),
        capabilities: vec![],
    };
    ws.send(tokio_tungstenite::tungstenite::Message::Text(harness_provisioner::proto::encode(&hello).into()))
        .await
        .unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    let text = reply.into_text().unwrap();
    let w: harness_provisioner::proto::Welcome = harness_provisioner::proto::decode(&text).unwrap();
    match w {
        harness_provisioner::proto::Welcome::Rejected { reason } => assert!(reason.contains("re-enroll")),
        other => panic!("{other:?}"),
    }
    assert!(env.hub.handle(2001).is_none());
}
