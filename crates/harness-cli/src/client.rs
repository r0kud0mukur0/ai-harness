//! HTTP client for the Harness API (docs/API.md).
//!
//! Every request carries the Cloudflare Access service-token headers when one
//! is configured. Access checks them; a server reached directly (for example
//! through split DNS on the local network) ignores them, so the same URL and
//! settings work in both places.

use std::time::Duration;

use anyhow::{Context, bail};
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use reqwest::{Method, StatusCode, header};
use serde_json::Value;

use crate::store::{self, Config};

pub struct Client {
    pub base: String,
    http: reqwest::Client,
    stream_http: reqwest::Client,
    token: Option<String>,
}

/// One server-sent event.
#[derive(Debug)]
pub struct Event {
    pub id: Option<u64>,
    pub kind: String,
    pub data: Value,
}

impl Client {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let base = cfg.server();
        let token = std::env::var("HARNESS_TOKEN").ok().filter(|t| !t.is_empty()).or_else(|| store::get_secret(&store::session_key(&base)));
        Self::with_token(cfg, token)
    }

    pub fn with_token(cfg: &Config, token: Option<String>) -> anyhow::Result<Self> {
        let base = cfg.server();
        let mut headers = header::HeaderMap::new();
        let id = std::env::var("CF_ACCESS_CLIENT_ID").ok().filter(|s| !s.is_empty()).or_else(|| cfg.service_token_id.clone());
        let secret = std::env::var("CF_ACCESS_CLIENT_SECRET").ok().filter(|s| !s.is_empty()).or_else(|| store::get_secret(store::SERVICE_SECRET_KEY));
        if let (Some(id), Some(secret)) = (id, secret) {
            headers.insert("CF-Access-Client-Id", header::HeaderValue::from_str(&id)?);
            let mut v = header::HeaderValue::from_str(&secret)?;
            v.set_sensitive(true);
            headers.insert("CF-Access-Client-Secret", v);
        }
        let ua = format!("harness-cli/{}", env!("CARGO_PKG_VERSION"));
        let build = |timeout: Option<Duration>| {
            let mut b = reqwest::Client::builder()
                .default_headers(headers.clone())
                .user_agent(ua.clone())
                // Access answers unauthenticated requests with a redirect to its login page.
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10));
            if let Some(t) = timeout {
                b = b.timeout(t);
            }
            b.build()
        };
        Ok(Self { base, http: build(Some(Duration::from_secs(60)))?, stream_http: build(None)?, token })
    }

    pub fn signed_in(&self) -> bool {
        self.token.is_some()
    }

    fn req(&self, http: &reqwest::Client, method: Method, path: &str) -> reqwest::RequestBuilder {
        let r = http.request(method, format!("{}{}", self.base, path));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }

    pub async fn call(&self, method: Method, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
        let mut r = self.req(&self.http, method.clone(), path);
        if let Some(b) = body {
            r = r.json(b);
        }
        let resp = r.send().await.map_err(|e| connect_error(&self.base, e))?;
        let resp = check(resp).await?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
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

    /// POST (or GET) that answers with an event stream.
    pub async fn stream(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        extra: &[(&str, String)],
    ) -> anyhow::Result<impl Stream<Item = anyhow::Result<Event>> + Unpin + use<>> {
        let mut r = self.req(&self.stream_http, method, path).header(header::ACCEPT, "text/event-stream");
        for (k, v) in extra {
            r = r.header(*k, v);
        }
        if let Some(b) = body {
            r = r.json(b);
        }
        let resp = r.send().await.map_err(|e| connect_error(&self.base, e))?;
        let resp = check(resp).await?;
        Ok(Box::pin(resp.bytes_stream().eventsource().map(|ev| {
            let ev = ev.map_err(|e| anyhow::anyhow!("stream interrupted: {e}"))?;
            let data = if ev.data.is_empty() { Value::Null } else { serde_json::from_str(&ev.data).unwrap_or(Value::String(ev.data)) };
            Ok(Event { id: ev.id.parse().ok(), kind: ev.event, data })
        })))
    }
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
            bail!(
                "Cloudflare Access stopped the request: set or fix the service token with `harness-cli login --service-token`"
            );
        }
        bail!("unexpected redirect ({status}) to {to}");
    }
    let text = resp.text().await.unwrap_or_default();
    let msg = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| text.chars().take(200).collect());
    match status {
        StatusCode::UNAUTHORIZED => bail!("not signed in or the session expired: run `harness-cli login` ({msg})"),
        StatusCode::FORBIDDEN if text.contains("<html") || text.contains("cloudflare") => {
            bail!("Cloudflare Access refused the service token: check it with `harness-cli login --service-token`")
        }
        _ => bail!("{msg} ({status})"),
    }
}
