//! End-to-end proxy behaviour against a local upstream.

use std::{
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use harness_egress::{Action, ClientPolicy, Decision, LogEntry, Mode, PolicySource, Proxy, ProxyConfig, Rule};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

struct TestPolicy {
    mode: Mode,
    rules: Vec<Rule>,
    ports: Vec<u16>,
    known: bool,
    log: Mutex<Vec<LogEntry>>,
}

impl PolicySource for TestPolicy {
    async fn policy_for(&self, _client: IpAddr) -> Option<ClientPolicy> {
        self.known.then(|| {
            let mut p = ClientPolicy::new("tester", self.mode, self.rules.clone());
            p.ports = self.ports.clone();
            p
        })
    }
    fn record(&self, entry: LogEntry) {
        self.log.lock().unwrap().push(entry);
    }
}

/// A tiny HTTP upstream that answers every connection with "hello" and echoes the request line.
async fn upstream() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("").to_string();
                let has_close = req.to_ascii_lowercase().contains("connection: close");
                let has_proxy_auth = req.to_ascii_lowercase().contains("proxy-authorization");
                let body = format!("hello {first} close={has_close} proxyauth={has_proxy_auth}");
                let _ = s
                    .write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
                    .await;
                let _ = s.shutdown().await;
            });
        }
    });
    port
}

async fn start(policy: Arc<TestPolicy>, allow_private: bool) -> std::net::SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let cfg = ProxyConfig { allow_private_destinations: allow_private, idle_timeout: Duration::from_secs(5), ..Default::default() };
    tokio::spawn(Proxy::new(cfg, policy).serve(l));
    addr
}

async fn send(proxy: std::net::SocketAddr, raw: &str) -> String {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut out = String::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_string(&mut out)).await.unwrap().unwrap();
    out
}

fn policy(mode: Mode, rules: Vec<Rule>, ports: Vec<u16>) -> Arc<TestPolicy> {
    Arc::new(TestPolicy { mode, rules, ports, known: true, log: Mutex::new(Vec::new()) })
}

fn allow(p: &str) -> Rule {
    Rule { pattern: p.into(), action: Action::Allow, admin: true }
}

#[tokio::test]
async fn provider_bridge_is_one_fixed_request_not_a_private_tunnel() {
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address=listener.local_addr().unwrap();
    let cfg=ProxyConfig {provider_bridge:Some(("example.org".into(),"127.0.0.1:9".parse().unwrap())),..Default::default()};
    tokio::spawn(Proxy::new(cfg,policy(Mode::Allowlist,vec![allow("harness-provider.internal")],vec![80,443])).serve(listener));
    for request in [
        "CONNECT harness-provider.internal:443 HTTP/1.1\r\n\r\n",
        "POST http://harness-provider.internal/v1/me HTTP/1.1\r\n\r\n",
        "GET http://harness-provider.internal/v1/provider-bridge/completions HTTP/1.1\r\n\r\n",
        "POST http://harness-provider.internal:8443/v1/provider-bridge/completions HTTP/1.1\r\n\r\n",
    ] {assert!(send(address,request).await.starts_with("HTTP/1.1 403"));}
    for headers in [
        "Authorization: Bearer hs_test\r\nContent-Length: 2",
        "Authorization: Bearer hpb_test\r\nContent-Length: 2\r\nContent-Length: 2",
        "Authorization: Bearer hpb_test\r\nContent-Length: 2\r\nTransfer-Encoding: chunked",
        "Authorization: Bearer hpb_test\r\nContent-Length: 999999",
    ] {
        let request=format!("POST http://harness-provider.internal/v1/provider-bridge/completions HTTP/1.1\r\n{headers}\r\n\r\n{{}}");
        assert!(send(address,&request).await.starts_with("HTTP/1.1 400"));
    }
    let request="POST http://harness-provider.internal/v1/provider-bridge/completions HTTP/1.1\r\nAuthorization: Bearer hpb_test\r\nContent-Length: 2\r\n\r\n{}GET /admin HTTP/1.1\r\n\r\n";
    assert!(send(address,request).await.starts_with("HTTP/1.1 400"));
}

#[tokio::test]
async fn plain_http_is_forwarded_with_connection_close() {
    let up = upstream().await;
    let pol = policy(Mode::Allowlist, vec![allow("localhost")], vec![up]);
    let proxy = start(pol.clone(), true).await;
    let resp = send(proxy, &format!("GET http://localhost:{up}/x?y=1 HTTP/1.1\r\nHost: localhost:{up}\r\nProxy-Authorization: Basic Zm9v\r\n\r\n")).await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains("hello GET /x?y=1 HTTP/1.1 close=true proxyauth=false"), "{resp}");
    // The entry is recorded just after the client sees EOF.
    for _ in 0..50 {
        if !pol.log.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let log = pol.log.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].decision, Decision::Allowed);
    assert_eq!(log[0].host, "localhost");
    assert!(log[0].bytes_down > 0);
}

#[tokio::test]
async fn connect_tunnels_bytes() {
    let up = upstream().await;
    let pol = policy(Mode::Allowlist, vec![allow("localhost")], vec![up]);
    let proxy = start(pol.clone(), true).await;
    let resp = send(proxy, &format!("CONNECT localhost:{up} HTTP/1.1\r\nHost: localhost:{up}\r\n\r\nGET /inner HTTP/1.1\r\n\r\n")).await;
    assert!(resp.starts_with("HTTP/1.1 200 Connection Established\r\n\r\nHTTP/1.1 200 OK"), "{resp}");
    assert!(resp.contains("hello GET /inner"), "{resp}");
}

#[tokio::test]
async fn allowlist_denies_unlisted_hosts_and_ports() {
    let up = upstream().await;
    let pol = policy(Mode::Allowlist, vec![allow("example.org")], vec![up]);
    let proxy = start(pol.clone(), true).await;
    let resp = send(proxy, &format!("CONNECT localhost:{up} HTTP/1.1\r\n\r\n")).await;
    assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
    assert!(resp.contains("not on the allow list"), "{resp}");
    let resp = send(proxy, "CONNECT example.org:22 HTTP/1.1\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 403") && resp.contains("port 22"), "{resp}");
    assert!(pol.log.lock().unwrap().iter().all(|e| e.decision == Decision::Denied));
}

#[tokio::test]
async fn private_destinations_are_refused_even_when_allowed_by_name() {
    let up = upstream().await;
    // Denylist (everything allowed by name) and production address checks.
    let pol = policy(Mode::Denylist, vec![], vec![80, 443, up]);
    let proxy = start(pol.clone(), false).await;
    for target in [format!("localhost:{up}"), format!("127.0.0.1:{up}"), "192.168.1.1:443".into(), "10.88.0.1:443".into(), "169.254.169.254:80".into(), "[::1]:443".into()] {
        let resp = send(proxy, &format!("CONNECT {target} HTTP/1.1\r\n\r\n")).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{target}: {resp}");
    }
    let resp = send(proxy, "GET http://192.168.1.30/ HTTP/1.1\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
}

#[tokio::test]
async fn unknown_clients_and_unbound_secrets_are_refused() {
    let pol = Arc::new(TestPolicy { mode: Mode::Denylist, rules: vec![], ports: vec![80, 443], known: false, log: Mutex::new(Vec::new()) });
    let proxy = start(pol.clone(), true).await;
    let resp = send(proxy, "CONNECT example.org:443 HTTP/1.1\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 403") && resp.contains("unknown client"), "{resp}");

    let pol = policy(Mode::Denylist, vec![], vec![80, 443]);
    let proxy = start(pol, true).await;
    let resp = send(proxy, "GET http://example.org/ HTTP/1.1\r\nAuthorization: Bearer {{secret:gh}}\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 403") && resp.contains("no secret named"), "{resp}");
    let resp = send(proxy, "GET https://example.org/ HTTP/1.1\r\n\r\n").await;
    assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
}
