//! The forward proxy itself (HTTP/1.1, `CONNECT` and absolute-form requests).
//!
//! * `CONNECT host:port` opens a byte tunnel (HTTPS, git over TLS, …) after the
//!   host and port pass the policy and every resolved address is public.
//! * `GET http://host/path` (any method) is forwarded one request per
//!   connection with `Connection: close`. Header values may carry
//!   `{{secret:NAME}}` placeholders; the proxy substitutes the user's secret
//!   only if the destination host matches the secret's bound hosts, and then
//!   always sends the request over TLS (port 443 unless another was given), so
//!   a secret never crosses the network in clear and the sandbox never holds it.
//!   A placeholder that cannot be filled refuses the request instead of being
//!   sent on.
//!
//! The proxy connects to exactly the address it checked (no DNS rebinding).

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime},
};

use rustls_pki_types::ServerName;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream},
};

use crate::{
    net::resolve_public_all,
    policy::{ClientPolicy, Decision, LogEntry, PolicySource, normalize_host},
};

const MAX_HEAD: usize = 64 * 1024;
use crate::policy::PLACEHOLDER_OPEN;

#[derive(Clone, Debug)]
pub struct ProxyConfig {
    /// Administrator-pinned HTTPS origin for the single local-model bridge route.
    /// Never exposed as a CONNECT tunnel or a general private-network destination.
    pub provider_bridge: Option<(String, SocketAddr)>,
    /// Simultaneous connections per client address.
    pub max_conns_per_client: usize,
    /// Close a tunnel after this long without traffic in either direction.
    pub idle_timeout: Duration,
    /// Close any connection after this long.
    pub max_lifetime: Duration,
    pub connect_timeout: Duration,
    /// Time allowed for the client to send its request head.
    pub head_timeout: Duration,
    /// Testing only: permit private destinations. Never set in production.
    #[doc(hidden)]
    pub allow_private_destinations: bool,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            provider_bridge: None,
            max_conns_per_client: 64,
            idle_timeout: Duration::from_secs(300),
            max_lifetime: Duration::from_secs(4 * 3600),
            connect_timeout: Duration::from_secs(8),
            head_timeout: Duration::from_secs(30),
            allow_private_destinations: false,
        }
    }
}

pub struct Proxy<P> {
    cfg: ProxyConfig,
    policy: Arc<P>,
    tls: Arc<rustls::ClientConfig>,
    active: Mutex<HashMap<IpAddr, usize>>,
}

/// Error returned to the client as an HTTP status.
struct Refusal {
    status: u16,
    decision: Decision,
    reason: String,
}

impl Refusal {
    fn denied(reason: impl Into<String>) -> Self {
        Self { status: 403, decision: Decision::Denied, reason: reason.into() }
    }
    fn bad(reason: impl Into<String>) -> Self {
        Self { status: 400, decision: Decision::Denied, reason: reason.into() }
    }
    fn upstream(reason: impl Into<String>) -> Self {
        Self { status: 502, decision: Decision::Allowed, reason: reason.into() }
    }
}

pub fn default_tls() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(cfg)
}

impl<P: PolicySource> Proxy<P> {
    pub fn new(cfg: ProxyConfig, policy: Arc<P>) -> Arc<Self> {
        Self::with_tls(cfg, policy, default_tls())
    }

    pub fn with_tls(cfg: ProxyConfig, policy: Arc<P>, tls: Arc<rustls::ClientConfig>) -> Arc<Self> {
        Arc::new(Self { cfg, policy, tls, active: Mutex::new(HashMap::new()) })
    }

    /// Accept connections forever.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((sock, peer)) => {
                    let this = self.clone();
                    tokio::spawn(async move { this.handle(sock, peer).await });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "egress accept failed");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    fn acquire(self: &Arc<Self>, client: IpAddr) -> Option<SlotGuard<P>> {
        let mut a = self.active.lock().unwrap();
        let n = a.entry(client).or_insert(0);
        if *n >= self.cfg.max_conns_per_client {
            return None;
        }
        *n += 1;
        Some(SlotGuard { proxy: self.clone(), client })
    }

    async fn handle(self: Arc<Self>, mut sock: TcpStream, peer: SocketAddr) {
        let client = match peer.ip() {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
            ip => ip,
        };
        let _ = sock.set_nodelay(true);
        let started = Instant::now();
        let Some(_slot) = self.acquire(client) else {
            let _ = respond(&mut sock, 429, "too many connections from this sandbox").await;
            return;
        };
        let (head, rest) = match tokio::time::timeout(self.cfg.head_timeout, read_head(&mut sock)).await {
            Ok(Ok(v)) => v,
            Ok(Err(reason)) => {
                let _ = respond(&mut sock, 400, &reason).await;
                return;
            }
            Err(_) => return,
        };
        let policy = self.policy.policy_for(client).await;
        let mut entry = LogEntry {
            at: SystemTime::now(),
            subject: policy.as_ref().map(|p| p.subject.clone()),
            client,
            method: String::new(),
            host: String::new(),
            port: 0,
            decision: Decision::Denied,
            reason: String::new(),
            bytes_up: 0,
            bytes_down: 0,
            duration_ms: 0,
            secrets: Vec::new(),
        };
        let outcome = match &policy {
            None => Err(Refusal::denied("unknown client address")),
            Some(p) => self.process(&mut sock, &head, &rest, p, &mut entry).await,
        };
        match outcome {
            Ok(()) => entry.decision = Decision::Allowed,
            Err(r) => {
                entry.decision = r.decision;
                entry.reason = r.reason.clone();
                let _ = respond(&mut sock, r.status, &r.reason).await;
            }
        }
        entry.duration_ms = started.elapsed().as_millis() as u64;
        self.policy.record(entry);
    }

    async fn process(
        &self,
        sock: &mut TcpStream,
        head: &[u8],
        rest: &[u8],
        policy: &ClientPolicy,
        entry: &mut LogEntry,
    ) -> Result<(), Refusal> {
        let mut headers = [httparse::EMPTY_HEADER; 96];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(head) {
            Ok(httparse::Status::Complete(_)) => {}
            _ => return Err(Refusal::bad("malformed request")),
        }
        let method = req.method.unwrap_or("").to_string();
        let target = req.path.unwrap_or("").to_string();
        entry.method = method.clone();

        if method.eq_ignore_ascii_case("CONNECT") {
            let (host, port) = split_authority(&target).ok_or_else(|| Refusal::bad("CONNECT needs host:port"))?;
            entry.host = host.clone();
            entry.port = port;
            let addr = self.check(policy, &host, port).await?;
            let upstream = self.connect(addr).await?;
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.map_err(|e| Refusal::upstream(e.to_string()))?;
            let mut upstream = upstream;
            if !rest.is_empty() {
                upstream.write_all(rest).await.map_err(|e| Refusal::upstream(e.to_string()))?;
            }
            let (up, down) = self.splice(sock, upstream).await;
            entry.bytes_up = up + rest.len() as u64;
            entry.bytes_down = down;
            return Ok(());
        }

        // Absolute-form request: http://host[:port]/path
        let url = url::Url::parse(&target).map_err(|_| Refusal::bad("use an absolute http:// URL or CONNECT"))?;
        if url.scheme() != "http" {
            return Err(Refusal::bad("only http:// URLs can be sent as plain requests; use CONNECT for https"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Refusal::bad("URLs with credentials are not allowed"));
        }
        let host = normalize_host(url.host_str().ok_or_else(|| Refusal::bad("URL has no host"))?);
        entry.host = host.clone();

        if host == "harness-provider.internal" {
            if !policy.port_allowed(80) {return Err(Refusal::denied("bridge port is disabled"));}
            policy.decide_host(&host).map_err(Refusal::denied)?;
            let (origin, address)=self.cfg.provider_bridge.as_ref().ok_or_else(||Refusal::denied("local model bridge is not configured"))?;
            if method!="POST" || url.path()!="/v1/provider-bridge/completions" || url.query().is_some() || url.port().is_some() {
                return Err(Refusal::denied("only the local model completion route is available"));
            }
            let values=|name:&str|req.headers.iter().filter(|h|h.name.eq_ignore_ascii_case(name)).map(|h|h.value).collect::<Vec<_>>();
            let lengths=values("content-length");
            let auth=values("authorization");
            if lengths.len()!=1 || auth.len()!=1 || !auth[0].starts_with(b"Bearer hpb_") || !values("transfer-encoding").is_empty() {
                return Err(Refusal::bad("bridge requires one capability and a fixed content length"));
            }
            let length=std::str::from_utf8(lengths[0]).ok().and_then(|v|v.parse::<usize>().ok()).filter(|n|*n>0 && *n<=384*1024).ok_or_else(||Refusal::bad("bridge body exceeds its limit"))?;
            if rest.len()>length {return Err(Refusal::bad("pipelining is not allowed on the bridge"));}
            let mut body=rest.to_vec();
            let received=body.len();body.resize(length,0);
            tokio::time::timeout(self.cfg.head_timeout,sock.read_exact(&mut body[received..])).await
                .map_err(|_|Refusal::bad("bridge body timeout"))?.map_err(|_|Refusal::bad("incomplete bridge body"))?;
            let tcp=self.connect(vec![*address]).await?;
            let name=ServerName::try_from(origin.clone()).map_err(|_|Refusal::bad("invalid bridge TLS name"))?;
            let connector=tokio_rustls::TlsConnector::from(self.tls.clone());
            let mut upstream=tokio::time::timeout(self.cfg.connect_timeout,connector.connect(name,tcp)).await
                .map_err(|_|Refusal::upstream("bridge TLS timeout"))?.map_err(|_|Refusal::upstream("bridge TLS verification failed"))?;
            let mut request=format!("POST /v1/provider-bridge/completions HTTP/1.1\r\nHost: {origin}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\nAuthorization: ").into_bytes();
            request.extend_from_slice(auth[0]);request.extend_from_slice(b"\r\n\r\n");request.extend_from_slice(&body);
            upstream.write_all(&request).await.map_err(|_|Refusal::upstream("bridge write failed"))?;
            entry.port=address.port();entry.bytes_up=request.len() as u64;
            // Never forward subsequent client bytes: this is one fixed request, not a tunnel.
            entry.bytes_down=tokio::time::timeout(Duration::from_secs(240),tokio::io::copy(&mut upstream.take(256*1024),sock)).await
                .map_err(|_|Refusal::upstream("bridge response timeout"))?.map_err(|_|Refusal::upstream("bridge response failed"))?;
            return Ok(());
        }

        // Rebuild the head: hop-by-hop headers out, placeholders filled, one request per connection.
        let mut out_headers = Vec::new();
        let mut used = Vec::new();
        for h in req.headers.iter() {
            let name = h.name.to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "connection" | "proxy-connection" | "keep-alive" | "proxy-authorization" | "te" | "trailer" | "upgrade" | "host"
            ) {
                continue;
            }
            let value = match std::str::from_utf8(h.value) {
                Ok(v) => {
                    let (v, names) = substitute(v, policy, &host).map_err(Refusal::denied)?;
                    used.extend(names);
                    v.into_bytes()
                }
                Err(_) if contains(h.value, PLACEHOLDER_OPEN.as_bytes()) => return Err(Refusal::bad("placeholder in a non-UTF-8 header")),
                Err(_) => h.value.to_vec(),
            };
            out_headers.push((h.name.to_string(), value));
        }
        used.sort();
        used.dedup();
        let tls = !used.is_empty();
        let port = match (tls, url.port()) {
            (false, p) => p.unwrap_or(80),
            (true, Some(p)) if p != 80 => p,
            (true, _) => 443,
        };
        entry.port = port;
        entry.secrets = used;
        let addr = self.check(policy, &host, port).await?;

        let default_port = if tls { 443 } else { 80 };
        let host_header = if port == default_port { url.host_str().unwrap_or(&host).to_string() } else { format!("{}:{port}", url.host_str().unwrap_or(&host)) };
        let mut path = url.path().to_string();
        if let Some(q) = url.query() {
            path.push('?');
            path.push_str(q);
        }
        let mut buf = Vec::with_capacity(head.len() + 64);
        buf.extend_from_slice(format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n").as_bytes());
        for (n, v) in &out_headers {
            buf.extend_from_slice(n.as_bytes());
            buf.extend_from_slice(b": ");
            buf.extend_from_slice(v);
            buf.extend_from_slice(b"\r\n");
        }
        buf.extend_from_slice(b"Connection: close\r\n\r\n");
        buf.extend_from_slice(rest);

        let tcp = self.connect(addr).await?;
        let (up, down) = if tls {
            let name = ServerName::try_from(url.host_str().unwrap_or(&host).trim_start_matches('[').trim_end_matches(']').to_string())
                .map_err(|_| Refusal::bad("invalid host name for TLS"))?;
            let connector = tokio_rustls::TlsConnector::from(self.tls.clone());
            let mut s = tokio::time::timeout(self.cfg.connect_timeout, connector.connect(name, tcp))
                .await
                .map_err(|_| Refusal::upstream("TLS handshake timed out"))?
                .map_err(|e| Refusal::upstream(format!("TLS handshake failed: {e}")))?;
            s.write_all(&buf).await.map_err(|e| Refusal::upstream(e.to_string()))?;
            self.splice(sock, s).await
        } else {
            let mut s = tcp;
            s.write_all(&buf).await.map_err(|e| Refusal::upstream(e.to_string()))?;
            self.splice(sock, s).await
        };
        entry.bytes_up = up + rest.len() as u64;
        entry.bytes_down = down;
        Ok(())
    }

    /// Port, name policy and address checks; returns the address to connect to.
    async fn check(&self, policy: &ClientPolicy, host: &str, port: u16) -> Result<Vec<SocketAddr>, Refusal> {
        if !policy.port_allowed(port) {
            return Err(Refusal::denied(format!("port {port} is not allowed")));
        }
        policy.decide_host(host).map_err(Refusal::denied)?;
        if self.cfg.allow_private_destinations {
            let mut all: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await.map_err(|e| Refusal::upstream(e.to_string()))?.collect();
            all.sort_by_key(|a| !a.is_ipv4());
            return if all.is_empty() { Err(Refusal::upstream("no address")) } else { Ok(all) };
        }
        resolve_public_all(host, port).await.map_err(Refusal::denied)
    }

    /// Connect to the first of up to three checked addresses that answers.
    async fn connect(&self, addrs: Vec<SocketAddr>) -> Result<TcpStream, Refusal> {
        let mut last = Refusal::upstream("no address");
        for addr in addrs.into_iter().take(3) {
            match tokio::time::timeout(self.cfg.connect_timeout, TcpStream::connect(addr)).await {
                Ok(Ok(s)) => {
                    let _ = s.set_nodelay(true);
                    return Ok(s);
                }
                Ok(Err(e)) => last = Refusal::upstream(format!("connecting to {addr}: {e}")),
                Err(_) => last = Refusal { status: 504, decision: Decision::Allowed, reason: format!("connecting to {addr} timed out") },
            }
        }
        Err(last)
    }

    /// Copy both ways until both sides finish, the tunnel idles out or hits its lifetime.
    /// Returns (bytes client→upstream, bytes upstream→client).
    async fn splice<B: AsyncRead + AsyncWrite + Unpin>(&self, client: &mut TcpStream, upstream: B) -> (u64, u64) {
        let epoch = Instant::now();
        let last = Arc::new(AtomicU64::new(0));
        let mut a = Tracked { inner: client, last: last.clone(), epoch, read: 0 };
        let mut b = Tracked { inner: upstream, last: last.clone(), epoch, read: 0 };
        {
            let copy = tokio::io::copy_bidirectional(&mut a, &mut b);
            tokio::pin!(copy);
            let lifetime = tokio::time::sleep(self.cfg.max_lifetime);
            tokio::pin!(lifetime);
            let mut tick = tokio::time::interval(Duration::from_secs(1).min(self.cfg.idle_timeout));
            loop {
                tokio::select! {
                    _ = &mut copy => break,
                    _ = &mut lifetime => break,
                    _ = tick.tick() => {
                        let idle = epoch.elapsed().saturating_sub(Duration::from_millis(last.load(Ordering::Relaxed)));
                        if idle >= self.cfg.idle_timeout { break; }
                    }
                }
            }
        }
        (a.read, b.read)
    }
}

struct SlotGuard<P: PolicySource> {
    proxy: Arc<Proxy<P>>,
    client: IpAddr,
}

impl<P: PolicySource> Drop for SlotGuard<P> {
    fn drop(&mut self) {
        let mut a = self.proxy.active.lock().unwrap();
        if let Some(n) = a.get_mut(&self.client) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                a.remove(&self.client);
            }
        }
    }
}

/// Stream wrapper that counts bytes read and records the time of the last activity.
struct Tracked<S> {
    inner: S,
    last: Arc<AtomicU64>,
    epoch: Instant,
    read: u64,
}

impl<S> Tracked<S> {
    fn touch(&self) {
        self.last.store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tracked<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        if n > 0 {
            self.read += n as u64;
            self.touch();
        }
        r
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tracked<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Read up to the end of the request head. Returns (head, bytes after it).
async fn read_head(sock: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = sock.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed before the request head".into());
        }
        let scan_from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = find(&buf[scan_from..], b"\r\n\r\n") {
            let end = scan_from + p + 4;
            let rest = buf.split_off(end);
            return Ok((buf, rest));
        }
        if buf.len() > MAX_HEAD {
            return Err("request head too large".into());
        }
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

fn contains(h: &[u8], n: &[u8]) -> bool {
    find(h, n).is_some()
}

/// `host:port` or `[v6]:port`.
fn split_authority(a: &str) -> Option<(String, u16)> {
    let (h, p) = if let Some(rest) = a.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        (h, after.strip_prefix(':')?)
    } else {
        a.rsplit_once(':')?
    };
    let port: u16 = p.parse().ok()?;
    let host = normalize_host(h);
    (!host.is_empty() && port != 0).then_some((host, port))
}

/// Fill `{{secret:NAME}}` placeholders from the client's secrets.
fn substitute(value: &str, policy: &ClientPolicy, host: &str) -> Result<(String, Vec<String>), String> {
    crate::policy::fill_placeholders(value, &policy.secrets, host)
}

async fn respond(sock: &mut TcpStream, status: u16, reason: &str) -> std::io::Result<()> {
    let text = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let body = format!("harness egress: {reason}\n");
    let msg = format!(
        "HTTP/1.1 {status} {text}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nX-Harness-Egress: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
        if status == 403 { "denied" } else { "error" }
    );
    sock.write_all(msg.as_bytes()).await?;
    sock.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Action, Mode, Rule, SecretBinding};

    fn policy() -> ClientPolicy {
        let mut p = ClientPolicy::new("u1", Mode::Allowlist, vec![Rule { pattern: "*.github.com".into(), action: Action::Allow, admin: false }]);
        p.secrets.push(SecretBinding { name: "gh".into(), hosts: vec!["api.github.com".into()], value: "tok123".into() });
        p
    }

    #[test]
    fn substitution_is_host_bound() {
        let p = policy();
        let (v, n) = substitute("Bearer {{secret:gh}}", &p, "api.github.com").unwrap();
        assert_eq!(v, "Bearer tok123");
        assert_eq!(n, vec!["gh"]);
        assert!(substitute("Bearer {{secret:gh}}", &p, "evil.github.com").is_err());
        assert!(substitute("Bearer {{secret:nope}}", &p, "api.github.com").is_err());
        assert!(substitute("Bearer {{secret:gh", &p, "api.github.com").is_err());
        assert_eq!(substitute("plain", &p, "x").unwrap().0, "plain");
    }

    #[test]
    fn authority() {
        assert_eq!(split_authority("Example.com:443"), Some(("example.com".into(), 443)));
        assert_eq!(split_authority("[2606:4700::1]:443"), Some(("2606:4700::1".into(), 443)));
        assert_eq!(split_authority("example.com"), None);
        assert_eq!(split_authority("example.com:0"), None);
    }
}
