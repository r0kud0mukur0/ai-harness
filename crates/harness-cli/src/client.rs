//! HTTP client for the Burrow API (docs/API.md).
//!
//! Probe the configured origin without credentials before choosing direct or
//! configured Access headers. Account identity and the server URL never change.

use std::{sync::Arc, time::{Duration, Instant}};

use anyhow::{Context, bail};
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use reqwest::{Method, StatusCode, header};
use serde_json::Value;

use crate::store::{self, Config, Connection};

#[cfg(test)]
mod connection_tests;

#[derive(Clone)]
pub struct Client {
    pub base: String,
    http: reqwest::Client,
    stream_http: reqwest::Client,
    token: Option<String>,
    access_headers: header::HeaderMap,
    route: Arc<tokio::sync::Mutex<Option<Route>>>,
    probe: bool,
}

struct Route { checked: Instant, direct: bool, tailscale: bool }

/// One server-sent event.
#[derive(Debug)]
pub struct Event {
    pub id: Option<u64>,
    pub kind: String,
    pub data: Value,
}

impl Client {
    #[cfg(test)]
    pub fn fixture(base: String) -> Self {
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(3)).build().unwrap();
        Self { base, http: http.clone(), stream_http: http, token: Some("fixture-token".into()), access_headers: header::HeaderMap::new(), route: Arc::default(), probe: false }
    }
    /// MCP client calls use a bounded response and never retry a mutation.
    pub async fn mcp_call(&self, method: Method, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
        let read = method == Method::GET;
        let mut req = self.req(&self.http, method, path).await;
        if let Some(body) = body { req = req.json(body); }
        bounded_json(self.send(&self.http, req, read).await?).await
    }

    pub async fn mcp_upload(&self, path: &std::path::Path) -> anyhow::Result<Value> {
        use std::io::Read;
        let file = std::fs::File::open(path)?;
        anyhow::ensure!(file.metadata()?.is_file(), "upload requires a regular file");
        let mut bytes = Vec::new();
        file.take(FILE_LIMIT + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() as u64 <= FILE_LIMIT, "file exceeds 25 MiB");
        let name: String = path.file_name().context("file needs a name")?.to_string_lossy().chars().map(|c| if c.is_control() || matches!(c, '"' | '\\' | '/') { '_' } else { c }).collect();
        let boundary = format!("harness-{}", uuid::Uuid::new_v4());
        let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
        body.extend(bytes); body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        let req = self.req(&self.http, Method::POST, "/v1/mcp/files").await.header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}")).body(body);
        bounded_json(self.send(&self.http, req, false).await?).await
    }

    /// Explicit local destination, exclusive creation and cleanup on error/drop.
    pub async fn mcp_download(&self, id: uuid::Uuid, output: &std::path::Path) -> anyhow::Result<u64> {
        use std::io::Write;
        let req = self.req(&self.http, Method::GET, &format!("/v1/files/{id}/content")).await;
        let response = self.send(&self.http, req, true).await?;
        if !response.status().is_success() { bounded_json(response).await?; bail!("download failed"); }
        anyhow::ensure!(response.content_length().is_none_or(|n| n <= FILE_LIMIT), "download exceeds 25 MiB");
        let mut options = std::fs::OpenOptions::new(); options.write(true).create_new(true);
        #[cfg(unix)] { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
        let file = options.open(output).context("cannot create destination (existing files are never overwritten)")?;
        let mut guard = Download { path: output.to_owned(), file: Some(file), complete: false };
        let mut stream = response.bytes_stream(); let mut total = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?; total += chunk.len() as u64;
            anyhow::ensure!(total <= FILE_LIMIT, "download exceeds 25 MiB");
            guard.file.as_mut().unwrap().write_all(&chunk)?;
        }
        guard.file.as_mut().unwrap().sync_all()?; guard.complete = true;
        Ok(total)
    }
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let base = cfg.server();
        let token = std::env::var("HARNESS_TOKEN").ok().filter(|t| !t.is_empty()).or_else(|| store::get_secret(&store::session_key(&base)));
        Self::with_token(cfg, token)
    }

    pub fn with_token(cfg: &Config, token: Option<String>) -> anyhow::Result<Self> {
        let base = cfg.server();
        let mut headers = header::HeaderMap::new();
        // Saved Access headers apply only to a Cloudflare Access connection;
        // environment variables are explicit and always apply.
        let use_saved = matches!(cfg.connection, None | Some(Connection::Cloudflare));
        let id = std::env::var("CF_ACCESS_CLIENT_ID")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| if use_saved { cfg.service_token_id.clone() } else { None });
        let secret = std::env::var("CF_ACCESS_CLIENT_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| if use_saved { store::get_secret(store::SERVICE_SECRET_KEY) } else { None });
        if let (Some(id), Some(secret)) = (id, secret) {
            headers.insert("CF-Access-Client-Id", header::HeaderValue::from_str(&id)?);
            let mut v = header::HeaderValue::from_str(&secret)?;
            v.set_sensitive(true);
            headers.insert("CF-Access-Client-Secret", v);
        }
        let ua = format!("burrow/{}", env!("CARGO_PKG_VERSION"));
        let build = |timeout: Option<Duration>| {
            let mut b = reqwest::Client::builder()
                .user_agent(ua.clone())
                // Access answers unauthenticated requests with a redirect to its login page.
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10));
            if let Some(t) = timeout {
                b = b.timeout(t);
            }
            b.build()
        };
        let url = reqwest::Url::parse(&base).context("invalid server URL")?;
        anyhow::ensure!(matches!(url.scheme(), "http" | "https") && url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none(), "server URL must be HTTP(S) without credentials, query or fragment");
        Ok(Self { base, http: build(Some(Duration::from_secs(60)))?, stream_http: build(None)?, token, access_headers: headers, route: Arc::default(), probe: true })
    }

    pub fn signed_in(&self) -> bool {
        self.token.is_some()
    }

    async fn req(&self, http: &reqwest::Client, method: Method, path: &str) -> reqwest::RequestBuilder {
        let direct = self.direct().await;
        let mut r = http.request(method, format!("{}{}", self.base, path));
        if !direct { r = r.headers(self.access_headers.clone()); }
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    async fn direct(&self) -> bool {
        if !self.probe { return true; }
        let mut route = self.route.lock().await;
        if let Some(cached) = route.as_ref().filter(|r| r.checked.elapsed() < Duration::from_secs(15)) { return cached.direct; }
        // This endpoint passes through the Access gate but requires no account
        // token. /info, /healthz and a generic 401 cannot prove gate admission.
        let probe = async {
            let mut response = self.http.get(format!("{}/v1/connection", self.base)).timeout(Duration::from_secs(2)).send().await.ok()?;
            if response.status() != StatusCode::OK { return None; }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if bytes.len() + chunk.len() > 8192 { return None; }
                bytes.extend_from_slice(&chunk);
            }
            let value: Value = serde_json::from_slice(&bytes).ok()?;
            (is_server_name(&value["name"]) && value["connection_probe"] == 1).then_some(value["tailscale"].as_bool().unwrap_or(false))
        }.await;
        *route = Some(Route { checked: Instant::now(), direct: probe.is_some(), tailscale: probe == Some(true) });
        probe.is_some()
    }

    pub async fn connection_label(&self) -> &'static str {
        self.direct().await;
        match self.route.lock().await.as_ref() {
            Some(Route { direct: true, tailscale: true, .. }) => "Tailscale",
            Some(Route { direct: true, .. }) => "Direct",
            _ if !self.access_headers.is_empty() => "Cloudflare Access",
            _ => "Configured connection",
        }
    }

    /// Replay only read requests, once, after re-probing a changed route. POST,
    /// PATCH and DELETE are never replayed, including idempotency-keyed sends.
    /// A gate-looking response (401/403/redirect) invalidates the cached route
    /// and re-probes; if the selected direct/configured route changed, a
    /// recoverable error explains the connection change so the caller can retry.
    async fn send(&self, http: &reqwest::Client, request: reqwest::RequestBuilder, read: bool) -> anyhow::Result<reqwest::Response> {
        // Capture the route the request was resolved with, without holding the
        // mutex across the network call.
        let original_direct = if self.probe { self.direct().await } else { true };
        let retry = if read { request.try_clone() } else { None };
        let response = request.send().await;
        let gate = match &response {
            Ok(r) => r.status().is_redirection() || matches!(r.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            Err(_) => false,
        };
        if gate && self.probe {
            *self.route.lock().await = None;
            let direct = self.direct().await;
            if direct != original_direct {
                if let Some(retry) = retry {
                    let mut request = retry.build()?;
                    request.headers_mut().remove("CF-Access-Client-Id");
                    request.headers_mut().remove("CF-Access-Client-Secret");
                    if !direct { request.headers_mut().extend(self.access_headers.clone()); }
                    return http.execute(request).await.map_err(|e| connect_error(&self.base, e));
                }
                bail!("the connection changed while sending (direct route {}); retry the request", if direct { "now available" } else { "no longer available" });
            }
        }
        response.map_err(|e| connect_error(&self.base, e))
    }

    pub async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
        self.call_timeout(method,path,body,Duration::from_secs(60)).await
    }

    pub async fn call_timeout(&self, method: Method, path: &str, body: Option<&Value>, timeout: Duration) -> anyhow::Result<Value> {
        let read = method == Method::GET;
        let mut r = self.req(&self.http, method, path).await.timeout(timeout);
        if let Some(b) = body {
            r = r.json(b);
        }
        let resp = self.send(&self.http, r, read).await?;
        let resp = check(resp).await?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let text = resp.text().await?;
        if text.is_empty() { Ok(Value::Null) } else { serde_json::from_str(&text).context("the server sent something that is not JSON") }
    }

    pub async fn download(&self, path: &str, limit: usize) -> anyhow::Result<Vec<u8>> {
        let req = self.req(&self.http,Method::GET,path).await;
        let mut resp=check(self.send(&self.http, req, true).await?).await?;
        let mut bytes=Vec::new();
        while let Some(chunk)=resp.chunk().await? {
            if chunk.len()>limit.saturating_sub(bytes.len()) { bail!("download exceeds the size limit"); }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Like [`Client::call`] with extra headers (e.g. `Idempotency-Key`).
    pub async fn call_with_headers(&self, method: Method, path: &str, body: Option<&Value>, extra: &[(&str, String)]) -> anyhow::Result<Value> {
        let read = method == Method::GET;
        let mut r = self.req(&self.http, method, path).await;
        for (k, v) in extra {
            r = r.header(*k, v);
        }
        if let Some(b) = body {
            r = r.json(b);
        }
        let resp = self.send(&self.http, r, read).await?;
        let resp = check(resp).await?;
        let text = resp.text().await?;
        if text.is_empty() { Ok(Value::Null) } else { serde_json::from_str(&text).context("the server sent something that is not JSON") }
    }

    pub async fn get(&self, path: &str) -> anyhow::Result<Value> {
        self.call(Method::GET, path, None).await
    }
    pub async fn post(&self, path: &str, body: &Value) -> anyhow::Result<Value> {
        self.call(Method::POST, path, Some(body)).await
    }
    pub async fn delete(&self, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
        self.call(Method::DELETE, path, body).await
    }

    /// POST a raw body (for example a multipart form) and parse the JSON reply.
    pub async fn post_raw(&self, path: &str, content_type: String, body: Vec<u8>) -> anyhow::Result<Value> {
        let req = self
            .req(&self.http, Method::POST, path).await
            .header(header::CONTENT_TYPE, content_type)
            .body(body);
        let resp = self.send(&self.http, req, false).await?;
        let resp = check(resp).await?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let text = resp.text().await?;
        if text.is_empty() { Ok(Value::Null) } else { serde_json::from_str(&text).context("the server sent something that is not JSON") }
    }

    /// GET raw bytes as a stream after the usual error checks (file downloads).
    pub async fn get_raw(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        let req = self.req(&self.http, Method::GET, path).await;
        let resp = self.send(&self.http, req, true).await?;
        check(resp).await
    }

    /// POST (or GET) that answers with an event stream.
    pub async fn stream(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        extra: &[(&str, String)],
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<Event>> + Unpin + use<>> {
        let read = method == Method::GET;
        let mut r = self.req(&self.stream_http, method, path).await.header(header::ACCEPT, "text/event-stream");
        for (k, v) in extra {
            r = r.header(*k, v);
        }
        if let Some(b) = body {
            r = r.json(b);
        }
        let resp = self.send(&self.stream_http, r, read).await?;
        let resp = check(resp).await?;
        Ok(Box::pin(resp.bytes_stream().eventsource().map(|ev| {
            let ev = ev.map_err(|e| anyhow::anyhow!("stream interrupted: {e}"))?;
            let data = if ev.data.is_empty() { Value::Null } else { serde_json::from_str(&ev.data).unwrap_or(Value::String(ev.data)) };
            Ok(Event { id: ev.id.parse().ok(), kind: ev.event, data })
        })))
    }
}

const FILE_LIMIT: u64 = 25 * 1024 * 1024;
struct Download { path: std::path::PathBuf, file: Option<std::fs::File>, complete: bool }
impl Drop for Download { fn drop(&mut self) { self.file.take(); if !self.complete { let _ = std::fs::remove_file(&self.path); } } }
async fn bounded_json(response: reqwest::Response) -> anyhow::Result<Value> {
    let status = response.status(); let mut stream = response.bytes_stream(); let mut body = Vec::new();
    while let Some(chunk) = stream.next().await { let chunk = chunk?; anyhow::ensure!(body.len() + chunk.len() <= 2 * 1024 * 1024, "response exceeds 2 MiB"); body.extend(chunk); }
    let value = if body.is_empty() { Value::Null } else { serde_json::from_slice::<Value>(&body).context("server returned non-JSON response")? };
    if !status.is_success() {
        return Err(ApiError { status: status.as_u16(), code: value["error"]["code"].as_str().map(str::to_string), message: format!("{} ({status})", value["error"]["message"].as_str().unwrap_or("request failed")), gate: false }.into());
    }
    Ok(value)
}

/// The name a server reports at `/v1/connection`; servers from before the
/// rename to Burrow report "AI Harness".
pub(crate) fn is_server_name(name: &Value) -> bool {
    matches!(name.as_str(), Some("Burrow" | "AI Harness"))
}

fn connect_error(base: &str, e: reqwest::Error) -> anyhow::Error {
    if e.is_connect() || e.is_timeout() {
        anyhow::anyhow!("can't reach {base}: {e}")
    } else {
        anyhow::Error::new(e)
    }
}

async fn check(resp: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    if status.is_redirection() {
        let to = resp.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or("");
        if to.contains("cloudflareaccess.com") {
            return Err(ApiError { status: status.as_u16(), code: None, gate: true, message: "Cloudflare Access stopped the request: set or fix the service token with `burrow login --service-token`".into() }.into());
        }
        bail!("unexpected redirect ({status}) to {to}");
    }
    let text = resp.text().await.unwrap_or_default();
    let parsed = serde_json::from_str::<Value>(&text).ok();
    let msg = parsed
        .as_ref()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| text.chars().take(200).collect());
    if parsed.as_ref().and_then(|v| v["error"]["code"].as_str()) == Some("tailscale_required") {
        bail!("the server only accepts Tailscale connections: use its .ts.net address with Tailscale on");
    }
    let code = parsed.as_ref().and_then(|v| v["error"]["code"].as_str().map(str::to_string));
    let err = |message: String, gate: bool| -> anyhow::Error { ApiError { status: status.as_u16(), code: code.clone(), message, gate }.into() };
    Err(match status {
        StatusCode::UNAUTHORIZED => err(format!("not signed in or the session expired: run `burrow login` ({msg})"), false),
        StatusCode::FORBIDDEN if text.contains("password_change_required") => {
            err("your admin set a temporary password: run `burrow account password` to choose your own".into(), false)
        }
        StatusCode::FORBIDDEN if text.contains("<html") || text.contains("cloudflare") => {
            err("Cloudflare Access refused the service token: check it with `burrow login --service-token`".into(), true)
        }
        _ => err(format!("{msg} ({status})"), false),
    })
}

/// An error answer from the server. `Display` is the user-facing message.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub code: Option<String>,
    pub message: String,
    /// Refused by an access gate in front of the server, not by Burrow.
    pub gate: bool,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ApiError {}
