//! Account sign-in for remote MCP connectors (MCP authorization: OAuth 2.1 with
//! PKCE, protected-resource discovery and dynamic client registration).
//!
//! The access token is stored as an ordinary sealed secret, `MCP_<NAME>_TOKEN`,
//! bound to the connector's host, and the connector gets the header
//! `Authorization: Bearer {{secret:MCP_<NAME>_TOKEN}}`. The normal header path in
//! `mcp::connect_http` fills it in, so a token never reaches a sandbox or an API
//! response. The refresh token, the registered client and a sign-in in progress
//! live in `mcp_oauth`, sealed with the same key.
//!
//! Only a user's own connectors ("mine") can be signed in to: a connector shared
//! with everyone cannot carry one person's account.

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use base64::Engine;
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use crate::{AppState, db, mcp::ServerRow, secrets};

pub const CALLBACK_PATH: &str = "/v1/mcp/oauth/callback";
/// Marks a sign-in started from the iPhone app (not a base64url character).
pub const APP_SUFFIX: &str = ".app";
/// How long a started sign-in stays valid.
const PENDING_MINUTES: i32 = 15;

pub fn secret_name(server: &str) -> String {
    format!("MCP_{}_TOKEN", server.to_ascii_uppercase())
}

/// Where the provider sends the browser back to: `HARNESS_PUBLIC_URL`, else the
/// LAN domain the server already has a certificate for.
pub fn redirect_uri() -> Option<String> {
    let origin = std::env::var("HARNESS_PUBLIC_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("HARNESS_LAN_DOMAIN").ok().filter(|s| !s.trim().is_empty()).map(|d| format!("https://{}", d.trim())))?;
    Some(format!("{}{CALLBACK_PATH}", origin.trim().trim_end_matches('/')))
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    b64(&b)
}

fn origin(u: &Url) -> String {
    let mut o = format!("{}://{}", u.scheme(), u.host_str().unwrap_or_default());
    if let Some(p) = u.port() {
        o.push_str(&format!(":{p}"));
    }
    o
}

/// A client for one URL. Non-admins may only reach public https addresses.
async fn client_for(admin: bool, url: &Url) -> anyhow::Result<reqwest::Client> {
    if url.scheme() != "https" && !(admin && url.scheme() == "http") {
        bail!("sign-in endpoints must use https");
    }
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .user_agent("harness-mcp/0.1");
    if !admin {
        let host = url.host_str().context("URL has no host")?;
        let addr = harness_egress::net::resolve_public(host, url.port_or_known_default().unwrap_or(443))
            .await
            .map_err(anyhow::Error::msg)?;
        b = b.resolve(host, addr);
    }
    Ok(b.build()?)
}

async fn get_json(admin: bool, raw: &str) -> anyhow::Result<Value> {
    let url = Url::parse(raw)?;
    let r = client_for(admin, &url).await?.get(url).header("accept", "application/json").send().await?;
    if !r.status().is_success() {
        bail!("{raw} answered {}", r.status());
    }
    Ok(r.json().await?)
}

/// Pull `key="value"` out of a `WWW-Authenticate` header.
fn auth_param(header: &str, key: &str) -> Option<String> {
    let at = header.find(&format!("{key}="))? + key.len() + 1;
    let rest = &header[at..];
    let v = match rest.strip_prefix('"') {
        Some(q) => &q[..q.find('"')?],
        None => rest.split([',', ' ']).next()?,
    };
    Some(v.to_string())
}

#[derive(Debug, Clone)]
struct AuthMeta {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    scope: Option<String>,
}

async fn discover(admin: bool, mcp: &Url) -> anyhow::Result<AuthMeta> {
    // 1. Which authorization server protects this connector?
    let mut prm = Vec::new();
    let probe = client_for(admin, mcp)
        .await?
        .post(mcp.clone())
        .header("accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "harness", "version": "0.1"}}}))
        .send()
        .await;
    if let Ok(r) = probe {
        if let Some(h) = r.headers().get("www-authenticate").and_then(|v| v.to_str().ok()) {
            if let Some(u) = auth_param(h, "resource_metadata") {
                prm.push(u);
            }
        }
    }
    let o = origin(mcp);
    let path = mcp.path().trim_end_matches('/');
    if !path.is_empty() {
        prm.push(format!("{o}/.well-known/oauth-protected-resource{path}"));
    }
    prm.push(format!("{o}/.well-known/oauth-protected-resource"));
    let (mut issuer, mut scope) = (None, None);
    for u in prm {
        if let Ok(v) = get_json(admin, &u).await {
            issuer = v["authorization_servers"][0].as_str().map(str::to_owned);
            scope = v["scopes_supported"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty());
            if issuer.is_some() {
                break;
            }
        }
    }
    let issuer = issuer.unwrap_or_else(|| o.clone());
    // 2. That server's endpoints (RFC 8414, then OpenID discovery).
    let iu = Url::parse(&issuer).context("bad authorization server address")?;
    let io = origin(&iu);
    let ip = iu.path().trim_end_matches('/');
    let candidates = if ip.is_empty() {
        vec![format!("{io}/.well-known/oauth-authorization-server"), format!("{io}/.well-known/openid-configuration")]
    } else {
        vec![
            format!("{io}/.well-known/oauth-authorization-server{ip}"),
            format!("{io}/.well-known/openid-configuration{ip}"),
            format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/')),
        ]
    };
    for u in candidates {
        if let Ok(v) = get_json(admin, &u).await {
            if let (Some(a), Some(t)) = (v["authorization_endpoint"].as_str(), v["token_endpoint"].as_str()) {
                if scope.is_none() {
                    scope = v["scopes_supported"]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).filter(|s| *s != "openid").collect::<Vec<_>>().join(" "))
                        .filter(|s| !s.is_empty());
                }
                return Ok(AuthMeta {
                    issuer: issuer.clone(),
                    authorization_endpoint: a.into(),
                    token_endpoint: t.into(),
                    registration_endpoint: v["registration_endpoint"].as_str().map(str::to_owned),
                    scope,
                });
            }
        }
    }
    bail!("this connector does not offer account sign-in (no OAuth metadata found); add an API key instead")
}

async fn register(admin: bool, meta: &AuthMeta, redirect: &str) -> anyhow::Result<(String, Option<String>)> {
    let endpoint = meta
        .registration_endpoint
        .as_deref()
        .context("this service needs a pre-registered app and does not allow automatic sign-in; add an API key instead")?;
    let url = Url::parse(endpoint)?;
    let r = client_for(admin, &url)
        .await?
        .post(url)
        .json(&json!({
            "client_name": "Self-Hosted Harness",
            "redirect_uris": [redirect],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
        .send()
        .await?;
    if !r.status().is_success() {
        bail!("the service refused to register Harness ({})", r.status());
    }
    let v: Value = r.json().await?;
    let id = v["client_id"].as_str().context("registration returned no client_id")?.to_string();
    Ok((id, v["client_secret"].as_str().map(str::to_owned)))
}

fn sealer(st: &AppState) -> anyhow::Result<&secrets::Sealer> {
    st.sbx.sealer.as_deref().ok_or_else(|| anyhow!("secrets are not enabled on this server (HARNESS_SECRETS_KEY_FILE)"))
}

fn http_url(s: &ServerRow) -> anyhow::Result<Url> {
    if s.transport != "http" {
        bail!("only web (https) connectors use account sign-in");
    }
    Url::parse(s.url.as_deref().context("connector has no URL")?).context("bad connector URL")
}

/// Start signing in: returns the provider page the user should open.
/// `app`: the iPhone app opened the page in a sign-in sheet; the callback then
/// hands back to `harness://` so the sheet closes by itself.
pub async fn start(st: &AppState, user: &crate::accounts::User, s: &ServerRow, app: bool) -> anyhow::Result<String> {
    if s.owner_id != Some(user.id) {
        bail!("only your own connectors can be signed in to");
    }
    let sealer = sealer(st)?;
    let redirect = redirect_uri().context("set HARNESS_PUBLIC_URL so the sign-in page can return to Harness")?;
    let mcp = http_url(s)?;
    let admin = user.is_admin();
    let meta = discover(admin, &mcp).await?;
    for e in [&meta.authorization_endpoint, &meta.token_endpoint] {
        let u = Url::parse(e).context("bad endpoint in sign-in metadata")?;
        if u.scheme() != "https" && !admin {
            bail!("sign-in endpoints must use https");
        }
    }
    let (client_id, client_secret) = register(admin, &meta, &redirect).await?;
    let verifier = random(48);
    let challenge = b64(&Sha256::digest(verifier.as_bytes()));
    let state = format!("{}{}", random(24), if app { APP_SUFFIX } else { "" });
    let (vn, vc) = sealer.seal(user.id, &format!("mcp_oauth_verifier:{}", s.id), &verifier)?;
    let client_sealed = match &client_secret {
        Some(c) => Some(sealer.seal(user.id, &format!("mcp_oauth_client:{}", s.id), c)?),
        None => None,
    };
    let mut tx = db::tenant_tx(&st.db, user.id).await?;
    sqlx::query(
        "INSERT INTO mcp_oauth (server_id, owner_id, issuer, token_endpoint, client_id, client_secret, client_nonce, scope, resource,
                                pending_state, pending_verifier, pending_nonce, pending_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now())
         ON CONFLICT (server_id) DO UPDATE SET issuer = $3, token_endpoint = $4, client_id = $5, client_secret = $6, client_nonce = $7,
             scope = $8, resource = $9, pending_state = $10, pending_verifier = $11, pending_nonce = $12, pending_at = now(), updated_at = now()",
    )
    .bind(s.id)
    .bind(user.id)
    .bind(&meta.issuer)
    .bind(&meta.token_endpoint)
    .bind(&client_id)
    .bind(client_sealed.as_ref().map(|c| c.1.clone()))
    .bind(client_sealed.as_ref().map(|c| c.0.clone()))
    .bind(&meta.scope)
    .bind(mcp.as_str())
    .bind(&state)
    .bind(vc)
    .bind(vn)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut auth = Url::parse(&meta.authorization_endpoint)?;
    {
        let mut q = auth.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", mcp.as_str());
        if let Some(scope) = &meta.scope {
            q.append_pair("scope", scope);
        }
    }
    Ok(auth.to_string())
}

#[derive(sqlx::FromRow)]
struct OauthRow {
    server_id: Uuid,
    owner_id: Uuid,
    token_endpoint: String,
    client_id: String,
    client_secret: Option<Vec<u8>>,
    client_nonce: Option<Vec<u8>>,
    refresh_token: Option<Vec<u8>>,
    refresh_nonce: Option<Vec<u8>>,
    resource: String,
    pending_verifier: Option<Vec<u8>>,
    pending_nonce: Option<Vec<u8>>,
}
const OAUTH_COLS: &str = "server_id, owner_id, token_endpoint, client_id, client_secret, client_nonce, refresh_token, refresh_nonce, resource, pending_verifier, pending_nonce";

fn open(sealer: &secrets::Sealer, owner: Uuid, name: &str, nonce: &Option<Vec<u8>>, ct: &Option<Vec<u8>>) -> anyhow::Result<Option<String>> {
    match (nonce, ct) {
        (Some(n), Some(c)) => Ok(Some(sealer.open(owner, name, n, c)?)),
        _ => Ok(None),
    }
}

async fn load_server(st: &AppState, owner: Uuid, id: Uuid) -> anyhow::Result<ServerRow> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let row: Option<ServerRow> = sqlx::query_as(&format!("SELECT {} FROM mcp_servers WHERE id = $1", crate::mcp::SERVER_COLS))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    row.context("connector no longer exists")
}

async fn owner_is_admin(st: &AppState, owner: Uuid) -> bool {
    crate::accounts::get_user(&st.db, owner).await.map(|u| u.is_admin()).unwrap_or(false)
}

/// The browser came back with `code` for `state`. Returns the connector name.
pub async fn finish(st: &AppState, state: &str, code: &str) -> anyhow::Result<String> {
    let sealer = sealer(st)?;
    let mut tx = db::system_tx(&st.db).await?;
    let row: Option<OauthRow> = sqlx::query_as(&format!(
        "UPDATE mcp_oauth SET pending_state = NULL WHERE pending_state = $1 AND pending_at > now() - make_interval(mins => $2)
         RETURNING {OAUTH_COLS}"
    ))
    .bind(state)
    .bind(PENDING_MINUTES)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let row = row.context("this sign-in link expired or was already used; start again from Harness")?;
    let verifier = open(sealer, row.owner_id, &format!("mcp_oauth_verifier:{}", row.server_id), &row.pending_nonce, &row.pending_verifier)?
        .context("sign-in state is incomplete; start again")?;
    let client_secret = open(sealer, row.owner_id, &format!("mcp_oauth_client:{}", row.server_id), &row.client_nonce, &row.client_secret)?;
    let redirect = redirect_uri().context("HARNESS_PUBLIC_URL is not set")?;
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("redirect_uri", redirect),
        ("client_id", row.client_id.clone()),
        ("code_verifier", verifier),
        ("resource", row.resource.clone()),
    ];
    if let Some(c) = client_secret {
        form.push(("client_secret", c));
    }
    let admin = owner_is_admin(st, row.owner_id).await;
    let tokens = token_request(admin, &row.token_endpoint, &form).await?;
    let server = load_server(st, row.owner_id, row.server_id).await?;
    store_tokens(st, sealer, row.owner_id, &server, &tokens).await?;
    // Connect now so the tool list is there when the user comes back.
    if let Err(e) = crate::mcp::refresh(st, row.owner_id, &server_with_auth(st, row.owner_id, row.server_id).await?).await {
        tracing::warn!(error = %e, "connector refresh after sign-in failed");
    }
    Ok(server.name)
}

async fn server_with_auth(st: &AppState, owner: Uuid, id: Uuid) -> anyhow::Result<ServerRow> {
    load_server(st, owner, id).await
}

async fn token_request(admin: bool, endpoint: &str, form: &[(&str, String)]) -> anyhow::Result<Value> {
    let url = Url::parse(endpoint)?;
    let r = client_for(admin, &url).await?.post(url).header("accept", "application/json").form(form).send().await?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or(Value::Null);
    if !status.is_success() || v["access_token"].as_str().is_none() {
        let why = v["error_description"].as_str().or(v["error"].as_str()).unwrap_or("no token returned");
        bail!("the service did not issue a token ({status}: {why})");
    }
    Ok(v)
}

async fn store_tokens(st: &AppState, sealer: &secrets::Sealer, owner: Uuid, s: &ServerRow, t: &Value) -> anyhow::Result<()> {
    let access = t["access_token"].as_str().context("no access token")?;
    if access.contains(['\r', '\n']) || access.len() > 16 * 1024 {
        bail!("the service returned an unusable token");
    }
    let host = http_url(s)?.host_str().context("connector URL has no host")?.to_ascii_lowercase();
    let name = secret_name(&s.name);
    let expires: Option<DateTime<Utc>> = t["expires_in"].as_i64().map(|secs| Utc::now() + chrono::Duration::seconds(secs.clamp(30, 400 * 86400)));
    let refresh = match t["refresh_token"].as_str() {
        Some(r) => Some(sealer.seal(owner, &format!("mcp_oauth_refresh:{}", s.id), r)?),
        None => None,
    };
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    secrets::put(&mut tx, sealer, owner, &name, access, &[host]).await?;
    sqlx::query(
        "UPDATE mcp_oauth SET connected_at = now(), expires_at = $2, updated_at = now(), pending_verifier = NULL, pending_nonce = NULL,
             refresh_token = COALESCE($3, refresh_token), refresh_nonce = COALESCE($4, refresh_nonce) WHERE server_id = $1",
    )
    .bind(s.id)
    .bind(expires)
    .bind(refresh.as_ref().map(|r| r.1.clone()))
    .bind(refresh.as_ref().map(|r| r.0.clone()))
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE mcp_servers SET headers = headers || jsonb_build_object('Authorization', $2::text) WHERE id = $1")
        .bind(s.id)
        .bind(format!("Bearer {{{{secret:{name}}}}}"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    st.sbx.invalidate_egress();
    st.sbx.mcp.forget_server(s.id);
    Ok(())
}

/// Before connecting: renew a signed-in connector's token if it is about to expire.
/// Failures are logged; the connection attempt then reports the real error.
pub async fn ensure_fresh(st: &AppState, s: &ServerRow) {
    let Some(owner) = s.owner_id else { return };
    let Some(sealer) = st.sbx.sealer.as_deref() else { return };
    let res: anyhow::Result<()> = async {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let row: Option<OauthRow> = sqlx::query_as(&format!(
            "SELECT {OAUTH_COLS} FROM mcp_oauth WHERE server_id = $1 AND connected_at IS NOT NULL
               AND refresh_token IS NOT NULL AND expires_at < now() + interval '2 minutes'"
        ))
        .bind(s.id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(row) = row else { return Ok(()) };
        let refresh = open(sealer, owner, &format!("mcp_oauth_refresh:{}", s.id), &row.refresh_nonce, &row.refresh_token)?
            .context("refresh token missing")?;
        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh),
            ("client_id", row.client_id.clone()),
            ("resource", row.resource.clone()),
        ];
        if let Some(c) = open(sealer, owner, &format!("mcp_oauth_client:{}", s.id), &row.client_nonce, &row.client_secret)? {
            form.push(("client_secret", c));
        }
        let tokens = token_request(owner_is_admin(st, owner).await, &row.token_endpoint, &form).await?;
        store_tokens(st, sealer, owner, s, &tokens).await
    }
    .await;
    if let Err(e) = res {
        tracing::warn!(server = %s.name, error = %e, "connector token refresh failed");
    }
}

/// Sign out: forget the tokens and the Authorization header.
pub async fn sign_out(st: &AppState, owner: Uuid, s: &ServerRow) -> anyhow::Result<bool> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let gone = sqlx::query("DELETE FROM mcp_oauth WHERE server_id = $1").bind(s.id).execute(&mut *tx).await?.rows_affected() > 0;
    if gone {
        secrets::delete(&mut tx, &secret_name(&s.name)).await?;
        sqlx::query("UPDATE mcp_servers SET headers = headers - 'Authorization' WHERE id = $1").bind(s.id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    st.sbx.invalidate_egress();
    st.sbx.mcp.forget_server(s.id);
    Ok(gone)
}

/// Sign-in state of the user's connectors: id -> (connected, expires_at, pending).
pub async fn status(st: &AppState, owner: Uuid) -> sqlx::Result<std::collections::HashMap<Uuid, Value>> {
    let mut tx = db::tenant_tx(&st.db, owner).await?;
    let rows: Vec<(Uuid, Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> =
        sqlx::query_as("SELECT server_id, connected_at, expires_at, pending_at FROM mcp_oauth").fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|(id, connected, expires, pending)| {
            (id, json!({"connected": connected.is_some(), "connected_at": connected, "expires_at": expires, "pending": pending.is_some() && connected.is_none()}))
        })
        .collect())
}

/// Well-known remote connectors people can add with one tap.
pub fn catalog() -> Value {
    let c = |id: &str, name: &str, url: &str, auth: &str, about: &str| json!({"id": id, "name": name, "url": url, "auth": auth, "description": about});
    json!([
        c("expo", "Expo", "https://mcp.expo.dev/mcp", "oauth", "EAS builds, TestFlight feedback, app store reviews and Expo docs."),
        c("revenuecat", "RevenueCat", "https://mcp.revenuecat.ai/mcp", "oauth", "Subscriptions, offerings, paywalls and revenue charts."),
        c("mobbin", "Mobbin", "https://api.mobbin.com/mcp", "oauth", "Search real app screens and flows for design reference."),
        c("linear", "Linear", "https://mcp.linear.app/mcp", "oauth", "Issues, projects and cycles."),
        c("notion", "Notion", "https://mcp.notion.com/mcp", "oauth", "Search, read and update Notion pages and databases."),
        c("sentry", "Sentry", "https://mcp.sentry.dev/mcp", "oauth", "Errors, issues and releases."),
        c("stripe", "Stripe", "https://mcp.stripe.com", "oauth", "Customers, payments, products and Stripe docs."),
        c("atlassian", "Jira and Confluence", "https://mcp.atlassian.com/v1/mcp", "oauth", "Jira issues and Confluence pages."),
        c("intercom", "Intercom", "https://mcp.intercom.com/mcp", "oauth", "Conversations and contacts."),
        c("figma", "Figma", "https://mcp.figma.com/mcp", "oauth", "Read designs and components (Figma may limit which apps can sign in)."),
        c("context7", "Context7", "https://mcp.context7.com/mcp", "none", "Up-to-date library documentation. No account needed."),
        c("twenty_first", "21st.dev Magic", "https://21st.dev/api/mcp", "key:x-api-key", "UI component generation. Needs an API key from 21st.dev."),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_resource_metadata_from_www_authenticate() {
        let h = r#"Bearer error="invalid_token", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource/mcp""#;
        assert_eq!(auth_param(h, "resource_metadata").as_deref(), Some("https://mcp.example.com/.well-known/oauth-protected-resource/mcp"));
        assert_eq!(auth_param("Bearer realm=x, scope=a", "scope").as_deref(), Some("a"));
        assert_eq!(auth_param("Bearer realm=x", "resource_metadata"), None);
    }

    #[test]
    fn token_secret_names_are_valid_secret_names() {
        for n in ["expo", "twenty_first", "a1"] {
            assert!(secrets::valid_name(&secret_name(n)), "{n}");
        }
    }

    #[test]
    fn catalog_entries_are_complete() {
        for e in catalog().as_array().unwrap() {
            assert!(e["url"].as_str().unwrap().starts_with("https://"));
            assert!(e["id"].as_str().unwrap().bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
        }
    }
}

#[cfg(test)]
mod live {
    /// Probe each catalog entry's sign-in metadata. Network; run with --ignored.
    #[tokio::test]
    #[ignore]
    async fn catalog_discovery() {
        for e in super::catalog().as_array().unwrap() {
            if e["auth"] != "oauth" {
                continue;
            }
            let url = url::Url::parse(e["url"].as_str().unwrap()).unwrap();
            match super::discover(false, &url).await {
                Ok(m) => println!("OK   {:<14} registration={} scope={:?}", e["id"].as_str().unwrap(), m.registration_endpoint.is_some(), m.scope),
                Err(err) => println!("FAIL {:<14} {err:#}", e["id"].as_str().unwrap()),
            }
        }
    }
}
