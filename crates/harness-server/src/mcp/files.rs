//! Initial io.modelcontextprotocol/files draft. Targets never leave this module.
use anyhow::{Context, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use url::Url;

pub const EXTENSION: &str = "io.modelcontextprotocol/files";
pub const MAX_FILES: usize = 8;
pub const MAX_STATE: usize = 64 * 1024;

#[derive(Clone, Default)]
pub struct Policy {
    pub enabled: bool,
    /// Exact origins, operator supplied. Only resolved loopback IPs qualify.
    pub loopback_origins: Vec<String>,
}

impl Policy {
    pub fn from_env() -> anyhow::Result<Self> {
        let mut policy = Self {
            enabled: std::env::var("HARNESS_MCP_FILES").as_deref() == Ok("1"),
            ..Self::default()
        };
        for origin in std::env::var("HARNESS_MCP_FILE_LOOPBACK_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let url = Url::parse(origin).context("invalid MCP file loopback origin")?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
            {
                bail!("MCP file loopback allowlist accepts only credential-free origins");
            }
            policy
                .loopback_origins
                .push(url.origin().ascii_serialization());
        }
        Ok(policy)
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Digest {
    pub algorithm: String,
    pub value: String,
}

impl Digest {
    pub fn check(&self, bytes: &[u8]) -> anyhow::Result<()> {
        if self.algorithm != "sha-256"
            || self.value.len() != 43
            || URL_SAFE_NO_PAD.decode(&self.value).ok().as_deref() != Some(bytes)
        {
            bail!("file digest does not match");
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormField {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Form {
    pub fields: Vec<FormField>,
    #[serde(rename = "fileField")]
    pub file_field: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Target {
    pub url: Option<String>,
    pub path: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub credentials: String,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(rename = "_meta")]
    pub _meta: Option<serde_json::Map<String, Value>>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Upload {
    pub file_id: String,
    pub url: Option<String>,
    pub path: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub credentials: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub method: Option<String>,
    pub form: Option<Form>,
    #[serde(rename = "_meta")]
    pub _meta: Option<serde_json::Map<String, Value>>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Download {
    pub name: Option<String>,
    pub mime_type: String,
    pub size: u64,
    pub digest: Option<Digest>,
    pub url: Option<String>,
    pub path: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub credentials: String,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(rename = "_meta")]
    pub _meta: Option<serde_json::Map<String, Value>>,
}

impl Upload {
    pub fn target(&self) -> Target {
        Target {
            url: self.url.clone(),
            path: self.path.clone(),
            headers: self.headers.clone(),
            credentials: self.credentials.clone(),
            expires_at: self.expires_at,
            _meta: None,
        }
    }
    pub fn validate_form(&self) -> anyhow::Result<()> {
        if !matches!(self.method.as_deref().unwrap_or("PUT"), "PUT" | "POST") {
            bail!("unsupported upload method");
        }
        if let Some(form) = &self.form {
            if self.method.as_deref() != Some("POST")
                || form.fields.len() > 32
                || !valid_field(&form.file_field)
            {
                bail!("invalid upload form");
            }
            let mut bytes = 0;
            for field in &form.fields {
                bytes += field.name.len() + field.value.len();
                if !valid_field(&field.name)
                    || field.name == form.file_field
                    || field.value.contains('\0')
                    || bytes > 64 * 1024
                {
                    bail!("invalid upload form field");
                }
            }
            if self.headers.as_ref().is_some_and(|headers| {
                headers.keys().any(|key| {
                    matches!(
                        key.to_ascii_lowercase().as_str(),
                        "content-type"
                            | "content-encoding"
                            | "content-range"
                            | "content-digest"
                            | "repr-digest"
                    )
                })
            }) {
                bail!("invalid multipart headers");
            }
        }
        Ok(())
    }
}

impl Download {
    pub fn target(&self) -> Target {
        Target {
            url: self.url.clone(),
            path: self.path.clone(),
            headers: self.headers.clone(),
            credentials: self.credentials.clone(),
            expires_at: self.expires_at,
            _meta: None,
        }
    }
}

fn valid_field(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n'))
}

pub fn safe_name(value: Option<&str>) -> String {
    let base = value
        .unwrap_or("file")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("file");
    let clean = base
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect::<String>();
    if matches!(clean.as_str(), "" | "." | "..") {
        "file".into()
    } else {
        clean
    }
}

pub fn quote(value: &str) -> String {
    value
        .replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

pub fn valid_mime(value: &str) -> bool {
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    if value.len() > 128 || value.chars().any(char::is_control) {
        return false;
    }
    let Some((a, b)) = value.split_once('/') else {
        return false;
    };
    token(a) && token(b)
}

fn safe_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 2048
        && path[1..].split('/').all(|s| {
            !s.is_empty()
                && !matches!(s, "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_~.".contains(&b))
        })
}

impl Target {
    pub fn resolve(&self, address: Option<&Url>) -> anyhow::Result<Url> {
        if self.expires_at.is_some_and(|expires| expires <= Utc::now()) {
            bail!("file target expired");
        }
        if !matches!(self.credentials.as_str(), "include" | "omit") {
            bail!("invalid file target credentials");
        }
        let url = match (&self.url, &self.path) {
            (Some(raw), None) if raw.len() <= 8192 => {
                Url::parse(raw).context("invalid file target")?
            }
            (None, Some(path)) if safe_path(path) => {
                let mut url = address
                    .context("stdio does not support path targets")?
                    .clone();
                url.set_path(&format!("{}{}", url.path().trim_end_matches('/'), path));
                url
            }
            _ => bail!("file target must contain exactly one valid URL or path"),
        };
        if !matches!(url.scheme(), "https" | "http")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            bail!("unsafe file target");
        }
        // Draft Targets/Credentials binds absolute include URLs to the origin,
        // not an endpoint path. We use the MCP address: no OAuth canonical URI
        // is discovered here. Shared-origin applications are not isolated.
        if self.credentials == "include"
            && address.is_none_or(|address| address.origin() != url.origin())
        {
            bail!("file credential origin mismatch");
        }
        let mut seen = HashSet::new();
        if let Some(headers) = &self.headers {
            if headers.len() > 32 {
                bail!("too many file target headers");
            }
            for (key, value) in headers {
                let lower = key.to_ascii_lowercase();
                if !seen.insert(lower.clone())
                    || key.len() > 256
                    || value.len() > 8192
                    || reqwest::header::HeaderName::from_bytes(key.as_bytes()).is_err()
                    || reqwest::header::HeaderValue::from_str(value).is_err()
                {
                    bail!("invalid file target header");
                }
                if matches!(
                    lower.as_str(),
                    "authorization"
                        | "cookie"
                        | "cookie2"
                        | "accept-charset"
                        | "accept-encoding"
                        | "access-control-request-headers"
                        | "access-control-request-method"
                        | "connection"
                        | "content-length"
                        | "date"
                        | "dnt"
                        | "expect"
                        | "host"
                        | "keep-alive"
                        | "origin"
                        | "permissions-policy"
                        | "referer"
                        | "te"
                        | "trailer"
                        | "transfer-encoding"
                        | "upgrade"
                        | "via"
                ) || lower.starts_with("proxy-")
                    || lower.starts_with("sec-")
                {
                    bail!("forbidden file target header");
                }
                if (self.path.is_some() || self.credentials == "include")
                    && (matches!(
                        lower.as_str(),
                        "forwarded"
                            | "x-original-url"
                            | "x-rewrite-url"
                            | "x-http-method-override"
                            | "x-http-method"
                            | "x-method-override"
                    ) || lower.starts_with("x-forwarded-"))
                {
                    bail!("unsafe routed file target header");
                }
            }
        }
        Ok(url)
    }
}

pub async fn client(policy: &Policy, url: &Url) -> anyhow::Result<reqwest::Client> {
    let host = url
        .host_str()
        .context("missing target host")?
        .trim_matches(['[', ']']);
    let port = url.port_or_known_default().context("missing target port")?;
    let addresses: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .context("target DNS timed out")?
        .context("target DNS failed")?
        .collect(),
    };
    let loopback = policy
        .loopback_origins
        .contains(&url.origin().ascii_serialization());
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|a| !public_ip(a.ip()) && !(loopback && a.ip().is_loopback()))
        || (url.scheme() == "http"
            && (!loopback || addresses.iter().any(|a| !a.ip().is_loopback())))
    {
        bail!("file target address is not permitted");
    }
    Ok(reqwest::Client::builder()
        .retry(reqwest::retry::never())
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .resolve_to_addrs(host, &addresses)
        .build()?)
}

pub fn settings() -> Value {
    json!({"upload":{},"download":{}})
}

/// Dependency diagnostics can contain raw protocol bodies, credentials and signed URLs.
/// This filter is independent of user-selected verbosity, including module-specific overrides.
pub(crate) fn transport_log_allowed(target: &str) -> bool {
    !matches!(
        target.split("::").next().unwrap_or(target),
        "rmcp" | "reqwest" | "hyper" | "hyper_util" | "h2" | "h3" | "rustls" | "sse_stream"
    )
}

fn public_ip(ip: IpAddr) -> bool {
    if !harness_egress::net::is_public(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(_) => true,
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return public_ip(v4.into());
            }
            let s = ip.segments();
            // Conservative global-unicast allow range; exclude special assignments,
            // transition mechanisms and documentation, even where an exception routes.
            (s[0] & 0xe000) == 0x2000
                && !(s[0] == 0x2001 && s[1] < 0x200)
                && !(s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}

pub(super) fn negotiated(
    st: &crate::AppState,
    info: Option<&rmcp::model::ServerPeerInfo>,
) -> Option<Value> {
    if !st.sbx.mcp.files.enabled || st.rag.is_none() {
        return None;
    }
    let info = info?;
    if serde_json::to_value(&info.protocol_version)
        .ok()?
        .as_str()?
        < "2026-07-28"
    {
        return None;
    }
    let cap = info.capabilities.extensions.as_ref()?.get(EXTENSION)?;
    if cap.contains_key("revision") {
        return None;
    }
    Some(Value::Object(cap.clone()))
}

pub(super) fn metadata(enabled: bool) -> rmcp::model::RequestMetaObject {
    use rmcp::model::*;
    let mut caps = ClientCapabilities::default();
    let extensions = caps.extensions.get_or_insert_with(Default::default);
    extensions.insert(TASKS_EXTENSION_ID.into(), Default::default());
    if enabled {
        extensions.insert(EXTENSION.into(), settings().as_object().unwrap().clone());
    }
    caps.elicitation = Some(
        ElicitationCapability::new()
            .with_form(FormElicitationCapability::new())
            .with_url(UrlElicitationCapability::new()),
    );
    let mut meta = RequestMetaObject::new();
    meta.set_client_capabilities(caps);
    meta
}

pub(super) async fn request(
    peer: &rmcp::Peer<rmcp::RoleClient>,
    request: rmcp::model::ClientRequest,
    enabled: bool,
) -> anyhow::Result<rmcp::model::ServerResult> {
    peer.send_request_with_option(
        request,
        rmcp::service::PeerRequestOptions::with_timeout(super::CALL_TIMEOUT)
            .with_meta(metadata(enabled)),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("MCP request failed; the operation may have executed and was not retried")
    })?
    .await_response()
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "MCP response was lost or invalid; the operation may have executed and was not retried"
        )
    })
}

/// Replace only file schema branches. Unsupported recursive/reference schemas fail closed.
pub(super) fn model_schema(schema: &mut Value, enabled: bool) -> anyhow::Result<()> {
    let encoded = schema.to_string();
    if encoded.contains("\"x-mcp-file\"")
        && ["\"$ref\"", "\"$dynamicRef\"", "\"allOf\""]
            .iter()
            .any(|key| encoded.contains(key))
    {
        bail!("file schemas with references or allOf are unsupported");
    }
    fn walk(v: &mut Value, enabled: bool, depth: usize, n: &mut usize) -> anyhow::Result<()> {
        *n += 1;
        if depth > 16 || *n > 2048 {
            bail!("MCP file schema is too complex");
        }
        match v {
            Value::Object(o) if o.contains_key("x-mcp-file") => {
                if !enabled || !o["x-mcp-file"].is_object() {
                    bail!("MCP file input is unavailable");
                }
                *v = json!({"type":"object","properties":{"file_id":{"type":"string","format":"uuid","description":"An existing private file owned by the current user. Human approval is required before transfer."}},"required":["file_id"],"additionalProperties":false});
            }
            Value::Object(o) => {
                for v in o.values_mut() {
                    walk(v, enabled, depth + 1, n)?;
                }
            }
            Value::Array(a) => {
                for v in a {
                    walk(v, enabled, depth + 1, n)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    walk(schema, enabled, 0, &mut 0)
}

struct Bound {
    wire_id: String,
    info: crate::rag::FileInfo,
    digest: Vec<u8>,
}
pub(super) struct Session {
    pub enabled: bool,
    authorization: Option<String>,
    bound: Vec<Bound>,
    uploaded: bool,
}

fn slots(
    schema: &Value,
    value: &Value,
    path: &str,
    depth: usize,
    out: &mut Vec<(String, uuid::Uuid, Value)>,
) -> anyhow::Result<()> {
    if depth > 16 || out.len() > MAX_FILES {
        bail!("too many or deeply nested file inputs");
    }
    if let Some(marker) = schema.get("x-mcp-file") {
        let obj = value
            .as_object()
            .context("file input must be an owner file handle")?;
        if obj.len() != 1 {
            bail!("file inputs accept only file_id");
        }
        let id = obj
            .get("file_id")
            .and_then(Value::as_str)
            .context("file_id is required")?
            .parse()
            .context("invalid file_id")?;
        out.push((path.into(), id, marker.clone()));
        return Ok(());
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema[key].as_array() {
            // Exactly one file-bearing alternative may bind this value; other alternatives stay ordinary JSON.
            let mut matches = Vec::new();
            for branch in branches {
                let mut found = Vec::new();
                if slots(branch, value, path, depth + 1, &mut found).is_ok() && !found.is_empty() {
                    matches.push(found);
                }
            }
            if matches.len() > 1 {
                bail!("ambiguous file schema branches");
            }
            if let Some(found) = matches.pop() {
                out.extend(found);
                return Ok(());
            }
            if value.is_object()
                && branches
                    .iter()
                    .any(|b| b.to_string().contains("\"x-mcp-file\""))
            {
                bail!("file object does not match the supported file handle branch");
            }
        }
    }
    if let (Some(props), Some(obj)) = (schema["properties"].as_object(), value.as_object()) {
        for (name, sub) in props {
            if let Some(v) = obj.get(name) {
                slots(
                    sub,
                    v,
                    &format!("{path}/{}", name.replace('~', "~0").replace('/', "~1")),
                    depth + 1,
                    out,
                )?;
            }
        }
    }
    if let Some(items) = schema.get("items") {
        if let Some(values) = value.as_array() {
            for (i, v) in values.iter().enumerate() {
                slots(items, v, &format!("{path}/{i}"), depth + 1, out)?;
            }
        }
    }
    Ok(())
}

pub(super) async fn active(
    st: &crate::AppState,
    call: &super::CallContext,
    server: &super::ServerRow,
) -> anyhow::Result<super::ServerRow> {
    if call.cancel.is_cancelled() || !st.sbx.settings.mcp_enabled {
        bail!("file transfer cancelled");
    }
    let user = crate::accounts::get_user(&st.db, call.owner).await?;
    let current = super::skills::server(st, call.owner, server.id).await?;
    if user.disabled
        || user.role == "pending"
        || !current.enabled
        || current.url != server.url
        || current.headers != server.headers
        || current.command != server.command
    {
        bail!("file transfer access was revoked");
    }
    Ok(current)
}

impl Session {
    pub(super) async fn validate(
        &self,
        st: &crate::AppState,
        call: &super::CallContext,
        server: &super::ServerRow,
    ) -> anyhow::Result<()> {
        active(st, call, server).await?;
        if self.bound.is_empty() {
            return Ok(());
        }
        let mut tx = crate::db::tenant_tx(&st.db, call.owner).await?;
        for bound in &self.bound {
            let exists:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM files WHERE id=$1 AND owner_id=$2 AND size_bytes=$3 AND sha256=$4)")
                .bind(bound.info.id).bind(call.owner).bind(bound.info.size_bytes).bind(hex::encode(&bound.digest)).fetch_one(&mut *tx).await?;
            if !exists {
                bail!("approved owner file was removed or changed");
            }
        }
        tx.commit().await?;
        Ok(())
    }
    pub(super) async fn prepare(
        st: &crate::AppState,
        call: &super::CallContext,
        server: &super::ServerRow,
        cap: Option<Value>,
        authorization: Option<String>,
        schema: &Value,
        args: &mut Value,
    ) -> anyhow::Result<Self> {
        let mut found = Vec::new();
        slots(schema, args, "", 0, &mut found)?;
        if found.len() > MAX_FILES {
            bail!("too many files");
        }
        let mut session = Self {
            enabled: cap.is_some(),
            authorization,
            bound: Vec::new(),
            uploaded: false,
        };
        let mut total = 0u64;
        if !found.is_empty() && !cap.as_ref().is_some_and(|c| c["upload"].is_object()) {
            bail!("connector does not support file upload");
        }
        for (path, id, marker) in found {
            let (info, digest, _) = super::file_store::open(st, call.owner, id).await?;
            let size = info.size_bytes as u64;
            total = total.checked_add(size).context("file size overflow")?;
            if total > super::file_store::MAX_TOTAL
                || marker["maxSize"].as_u64().is_some_and(|max| size > max)
            {
                bail!("file input exceeds size limit");
            }
            if let Some(accept) = marker["accept"].as_array() {
                if !accept.is_empty()
                    && !accept.iter().any(|a| {
                        a.as_str().is_some_and(|a| {
                            a == info.mime
                                || a == "*/*"
                                || (a.starts_with('.')
                                    && info
                                        .name
                                        .to_ascii_lowercase()
                                        .ends_with(&a.to_ascii_lowercase()))
                                || a.strip_suffix("/*").is_some_and(|prefix| {
                                    info.mime.starts_with(&format!("{prefix}/"))
                                })
                        })
                    })
                {
                    bail!("file MIME type is not accepted by the tool");
                }
            }
            let wire_id = format!("file-{}", session.bound.len() + 1);
            let mime = if valid_mime(&info.mime) {
                info.mime.as_str()
            } else {
                "application/octet-stream"
            };
            *args
                .pointer_mut(&path)
                .context("invalid file argument path")? = json!({"id":wire_id,"name":safe_name(Some(&info.name)),"mimeType":mime,"size":size,"digest":{"algorithm":"sha-256","value":URL_SAFE_NO_PAD.encode(&digest)}});
            session.bound.push(Bound {
                wire_id,
                info,
                digest,
            });
        }
        if !session.bound.is_empty() {
            let run = st
                .runs
                .get(call.run_id, call.owner)
                .context("file transfer requires a live run for human approval")?;
            let req = crate::approvals::Request {
                conversation_id: call.conversation_id,
                tool: "mcp_file_upload".into(),
                summary: format!(
                    "Send {} file(s) to MCP connector {} and its designated storage",
                    session.bound.len(),
                    server.name
                ),
                arguments: json!({"server_id":server.id,"server_name":server.name,"files":session.bound.iter().map(|b|json!({"file_id":b.info.id,"name":b.info.name,"size":b.info.size_bytes})).collect::<Vec<_>>(),"transfer_details":"Files go to this connector and its designated storage. Harness may send this connector's existing authorization to another path on the same host, scheme and port."}),
                source: "mcp".into(),
                always: vec![],
            };
            if !crate::approvals::request(st, &run, call.owner, call.run_id, req)
                .await
                .approved
            {
                bail!("file transfer was not approved");
            }
        }
        session.validate(st, call, server).await?;
        Ok(session)
    }

    pub(super) async fn upload(
        &mut self,
        st: &crate::AppState,
        call: &super::CallContext,
        server: &super::ServerRow,
        value: Value,
    ) -> anyhow::Result<String> {
        if !self.enabled || self.uploaded {
            bail!("unexpected or repeated upload request");
        }
        if value.to_string().len() > 256 * 1024 {
            bail!("upload metadata exceeds limit");
        }
        self.uploaded = true;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct Required {
            result_type: String,
            uploads: Vec<Upload>,
            request_state: String,
            #[serde(rename = "_meta")]
            _meta: Option<Value>,
        }
        let required: Required =
            serde_json::from_value(value).map_err(|_| anyhow::anyhow!("invalid upload request"))?;
        if required.result_type != "upload_required"
            || required.request_state.len() > MAX_STATE
            || required.uploads.len() != self.bound.iter().filter(|b| b.info.size_bytes > 0).count()
            || required.uploads.is_empty()
        {
            bail!("invalid upload coverage or request state");
        }
        let address = server.url.as_deref().map(Url::parse).transpose()?;
        let mut seen = HashSet::new();
        let mut prepared = Vec::new();
        // Resolve and validate every destination before the first byte leaves.
        for upload in required.uploads {
            upload.validate_form()?;
            let bound = self
                .bound
                .iter()
                .find(|b| b.wire_id == upload.file_id && b.info.size_bytes > 0)
                .context("upload references an unknown or empty file")?;
            if !seen.insert(upload.file_id.clone()) {
                bail!("duplicate upload file");
            }
            let url = upload.target().resolve(address.as_ref())?;
            let client = client(&st.sbx.mcp.files, &url).await?;
            prepared.push((upload, url, client, bound));
        }
        for (upload, url, client, bound) in prepared {
            active(st, call, server).await?;
            upload.target().resolve(address.as_ref())?;
            let (info, digest, file) =
                super::file_store::open(st, call.owner, bound.info.id).await?;
            if digest != bound.digest || info.size_bytes != bound.info.size_bytes {
                bail!("approved file changed");
            }
            let (prefix, suffix, content_type) = multipart(&upload, &info)?;
            let length = prefix.len() as u64 + info.size_bytes as u64 + suffix.len() as u64;
            let size = info.size_bytes as u64;
            let stream: std::pin::Pin<
                Box<dyn futures::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send>,
            > = Box::pin(async_stream::try_stream! {
                use tokio::io::AsyncReadExt;
                if !prefix.is_empty() {yield prefix;}
                let mut file=file; let mut left=size;
                while left>0 {let mut buf=vec![0u8;(left as usize).min(32*1024)]; let n=file.read(&mut buf).await?; if n==0 {Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof,"file changed"))?;} buf.truncate(n); left-=n as u64; yield buf;}
                if !suffix.is_empty() {yield suffix;}
            });
            let mut request = client
                .request(
                    if upload.method.as_deref() == Some("POST") {
                        reqwest::Method::POST
                    } else {
                        reqwest::Method::PUT
                    },
                    url,
                )
                .header(reqwest::header::CONTENT_LENGTH, length)
                .body(reqwest::Body::wrap_stream(stream));
            request = headers(self.authorization.as_deref(), &upload.target(), request);
            if let Some(content_type) = content_type {
                request = request.header(reqwest::header::CONTENT_TYPE, content_type);
            }
            let response = request.send().await.map_err(|_| {
                anyhow::anyhow!("upload outcome is uncertain; no continuation or retry was sent")
            })?;
            if !response.status().is_success() {
                bail!("upload was rejected; no continuation was sent");
            }
        }
        active(st, call, server).await?;
        Ok(required.request_state)
    }

    pub(super) async fn complete(
        &self,
        st: &crate::AppState,
        call: &super::CallContext,
        server: &super::ServerRow,
        value: Value,
    ) -> anyhow::Result<Value> {
        complete(
            st,
            call,
            server,
            self.enabled,
            !self.bound.is_empty(),
            self.authorization.as_deref(),
            value,
        )
        .await
    }
}

fn multipart(
    upload: &Upload,
    info: &crate::rag::FileInfo,
) -> anyhow::Result<(Vec<u8>, Vec<u8>, Option<String>)> {
    use rand::RngCore;
    let Some(form) = &upload.form else {
        return Ok((Vec::new(), Vec::new(), None));
    };
    let mut random = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut random);
    let boundary = hex::encode(random);
    let mut prefix = String::new();
    for field in &form.fields {
        prefix.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
            quote(&field.name),
            field.value
        ));
    }
    let name = safe_name(Some(&info.name));
    let mime = if valid_mime(&info.mime) {
        info.mime.as_str()
    } else {
        "application/octet-stream"
    };
    prefix.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {mime}\r\n\r\n",quote(&form.file_field),quote(&name)));
    Ok((
        prefix.into_bytes(),
        format!("\r\n--{boundary}--\r\n").into_bytes(),
        Some(format!("multipart/form-data; boundary={boundary}")),
    ))
}

fn headers(
    authorization: Option<&str>,
    target: &Target,
    mut request: reqwest::RequestBuilder,
) -> reqwest::RequestBuilder {
    if let Some(headers) = &target.headers {
        for (key, value) in headers {
            request = request.header(key, value);
        }
    }
    if target.credentials == "include" {
        if let Some(auth) = authorization {
            request = request.header(reqwest::header::AUTHORIZATION, auth);
        }
    }
    request
}

pub(super) async fn complete(
    st: &crate::AppState,
    call: &super::CallContext,
    server: &super::ServerRow,
    enabled: bool,
    uploaded: bool,
    authorization: Option<&str>,
    mut value: Value,
) -> anyhow::Result<Value> {
    use futures::StreamExt;
    let downloads = value
        .pointer(&format!(
            "/_meta/{}/downloads",
            EXTENSION.replace('/', "~1")
        ))
        .cloned();
    if downloads.is_none() {
        if uploaded {
            return Ok(safe_result(
                vec![],
                value["isError"].as_bool().unwrap_or(false),
            ));
        }
        return Ok(value);
    }
    if !enabled {
        bail!("unsolicited MCP file download was refused");
    }
    let downloads = downloads.unwrap();
    if downloads.to_string().len() > 256 * 1024 {
        bail!("download metadata exceeds limit");
    }
    let downloads: Vec<Download> =
        serde_json::from_value(downloads).map_err(|_| anyhow::anyhow!("invalid MCP downloads"))?;
    if downloads.len() > MAX_FILES {
        bail!("too many downloads");
    }
    let address = server.url.as_deref().map(Url::parse).transpose()?;
    let mut total = 0u64;
    let mut prepared = Vec::new();
    for download in downloads {
        total = total
            .checked_add(download.size)
            .context("download size overflow")?;
        if download.size > super::file_store::limit(st)?
            || total > super::file_store::MAX_TOTAL
            || !valid_mime(&download.mime_type)
        {
            bail!("download size or MIME is unsupported");
        }
        if let Some(digest) = &download.digest {
            if digest.algorithm != "sha-256"
                || URL_SAFE_NO_PAD
                    .decode(&digest.value)
                    .map_or(true, |v| v.len() != 32)
            {
                bail!("invalid download digest");
            }
        }
        let url = download.target().resolve(address.as_ref())?;
        let client = client(&st.sbx.mcp.files, &url).await?;
        prepared.push((download, url, client));
    }
    let mut stored = Vec::new();
    for (download, url, client) in prepared {
        active(st, call, server).await?;
        download.target().resolve(address.as_ref())?;
        let response = headers(authorization, &download.target(), client.get(url))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("download failed; it was not retried"))?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .is_some_and(|v| v != "identity")
        {
            bail!("download returned unsupported status or encoding");
        }
        if response
            .content_length()
            .is_some_and(|len| len != download.size)
        {
            bail!("download size differs from declared size");
        }
        if response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .is_some_and(|v| {
                v.to_str().map_or(true, |v| {
                    v.split(';').next().unwrap_or("").trim() != download.mime_type
                })
            })
        {
            bail!("download MIME differs from declared MIME");
        }
        let mut file = super::file_store::Pending::new(st, call.owner).await?;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|_| anyhow::anyhow!("download interrupted; it was not retried"))?;
            if chunk.len() as u64 > download.size.saturating_sub(file.count()) {
                bail!("download exceeded declared size");
            }
            file.write(&chunk).await?;
        }
        if file.count() != download.size {
            bail!("download was truncated");
        }
        if let Some(digest) = &download.digest {
            digest.check(&file.digest())?;
        }
        active(st, call, server).await?;
        let file = file
            .finish(st, safe_name(download.name.as_deref()), download.mime_type)
            .await?;
        stored.push(json!({"file_id":file.id,"name":file.name}));
    }
    let failed = value["isError"].as_bool().unwrap_or(false);
    // Transfer-bearing text, structuredContent and metadata can reflect secret targets or state.
    // Only local handles cross the model/event/persistence boundary.
    value = safe_result(stored, failed);
    Ok(value)
}

fn safe_result(files: Vec<Value>, failed: bool) -> Value {
    json!({"resultType":"complete","isError":failed,"content":[{"type":"text","text":json!({"message":if failed {"MCP file operation failed"} else {"MCP file operation completed"},"files":files}).to_string()}]})
}

pub async fn receive(
    st: &crate::AppState,
    owner: uuid::Uuid,
    mut multipart: axum::extract::Multipart,
) -> anyhow::Result<crate::rag::FileInfo> {
    if !st.sbx.settings.mcp_enabled || !st.sbx.mcp.files.enabled {
        bail!("MCP files are disabled");
    }
    tokio::time::timeout(super::CALL_TIMEOUT, async {
        let mut pending = None;
        while let Some(mut field) = multipart.next_field().await? {
            if field.name() != Some("file") || pending.is_some() {
                bail!("upload requires exactly one file field");
            }
            let name = safe_name(field.file_name());
            let mime = field
                .content_type()
                .unwrap_or("application/octet-stream")
                .to_string();
            if !valid_mime(&mime) {
                bail!("invalid file MIME type");
            }
            let mut file = super::file_store::Pending::new(st, owner).await?;
            while let Some(chunk) = field.chunk().await? {
                file.write(&chunk).await?;
            }
            pending = Some((file, name, mime));
        }
        let (file, name, mime) = pending.context("upload requires one file field")?;
        file.finish(st, name, mime).await
    })
    .await
    .context("file upload timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_overrides_cannot_log_raw_transport_payloads() {
        use std::{
            io::Write,
            sync::{Arc, Mutex},
        };
        use tracing_subscriber::prelude::*;
        #[derive(Clone)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);
        impl Write for Buffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buffer = Buffer(Default::default());
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                    transport_log_allowed(meta.target())
                }))
                .with_filter(tracing_subscriber::EnvFilter::new(
                    "trace,rmcp::service=trace,reqwest::async_impl::client=trace",
                )),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(target:"rmcp::service",payload="PRIVATE-STATE","raw message");
            tracing::error!(target:"reqwest::async_impl::client",url="SIGNED-TARGET","failed transfer");
            tracing::info!(target:"harness::mcp","safe operation status");
        });
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("safe operation status"));
        assert!(!output.contains("PRIVATE-STATE"));
        assert!(!output.contains("SIGNED-TARGET"));
    }
    fn target(value: Value) -> Target {
        serde_json::from_value(value).unwrap()
    }
    #[test]
    fn target_paths_headers_credentials_and_nulls() {
        let base = Url::parse("https://example.test/mcp/abc?route=one").unwrap();
        assert_eq!(
            target(json!({"path":"/uploads","url":null,"credentials":"include"}))
                .resolve(Some(&base))
                .unwrap()
                .as_str(),
            "https://example.test/mcp/abc/uploads?route=one"
        );
        for path in ["/../x", "/x//y", "/%2f", "/", "//other.test/x", "/a?b"] {
            assert!(
                target(json!({"path":path,"credentials":"omit"}))
                    .resolve(Some(&base))
                    .is_err()
            );
        }
        for key in [
            "AUTHORIZATION",
            "Cookie",
            "Host",
            "Content-Length",
            "Proxy-Authorization",
            "Sec-Test",
            "X-Forwarded-Host",
        ] {
            assert!(
                target(json!({"path":"/files","credentials":"include","headers":{key:"value"}}))
                    .resolve(Some(&base))
                    .is_err()
            );
        }
        assert!(
            target(json!({"url":"https://evil.test/x","credentials":"include"}))
                .resolve(Some(&base))
                .is_err()
        );
        assert!(
            target(json!({"url":"https://user:pass@example.test/x","credentials":"omit"}))
                .resolve(Some(&base))
                .is_err()
        );
        assert!(
            serde_json::from_value::<Target>(
                json!({"url":"https://example.test/x","credentials":"omit","extra":1})
            )
            .is_err()
        );
    }
    #[test]
    fn include_credentials_follow_draft_origin_not_endpoint_subtree() {
        let base = Url::parse("https://example.test/mcp/tenant-a?route=one").unwrap();
        // The draft permits the server to choose another path on this origin.
        // URL normalization must never be mistaken for path/tenant isolation.
        for raw in [
            "https://example.test/other-tenant/upload",
            "https://EXAMPLE.test:443/other-tenant/upload",
            "https://example.test/mcp/tenant-a/../tenant-b/upload",
            "https://example.test/mcp/tenant-a/%2e%2e/tenant-b/upload",
            "https://example.test/mcp/tenant-a%2F..%2Ftenant-b/upload",
        ] {
            let resolved = target(json!({"url":raw,"credentials":"include"}))
                .resolve(Some(&base))
                .unwrap();
            assert_eq!(resolved.origin(), base.origin());
        }
        for raw in [
            "https://other.test/mcp/tenant-a/upload",
            "https://example.test.evil.test/mcp/tenant-a/upload",
            "https://example.test:444/mcp/tenant-a/upload",
            "http://example.test/mcp/tenant-a/upload",
            "https://example.test@evil.test/mcp/tenant-a/upload",
        ] {
            assert!(
                target(json!({"url":raw,"credentials":"include"}))
                    .resolve(Some(&base))
                    .is_err()
            );
        }
    }
    #[tokio::test]
    async fn private_and_loopback_addresses_require_explicit_permission() {
        for url in [
            "http://127.0.0.1:1234/x",
            "https://10.0.0.1/x",
            "https://169.254.169.254/x",
        ] {
            assert!(
                client(&Policy::default(), &Url::parse(url).unwrap())
                    .await
                    .is_err()
            );
        }
        let policy = Policy {
            enabled: true,
            loopback_origins: vec!["http://127.0.0.1:1234".into()],
        };
        assert!(
            client(&policy, &Url::parse("http://127.0.0.1:1234/x").unwrap())
                .await
                .is_ok()
        );
    }
    #[test]
    fn multipart_validation_and_name_quoting() {
        assert_eq!(safe_name(Some("../../folder\\report.csv")), "report.csv");
        assert_eq!(quote("a\"\r\nb"), "a%22%0D%0Ab");
        let upload:Upload=serde_json::from_value(json!({"fileId":"one","path":"/upload","credentials":"omit","method":"POST","form":{"fields":[{"name":"key","value":"abc"}],"fileField":"file"}})).unwrap();
        assert!(upload.validate_form().is_ok());
        let mut bad = upload;
        bad.form.as_mut().unwrap().fields[0].name = "x\"\r\ny".into();
        assert!(bad.validate_form().is_ok());
        bad.form.as_mut().unwrap().fields[0].value = "x\0y".into();
        assert!(bad.validate_form().is_err());
    }
    #[test]
    fn installed_sdk_preserves_upload_required_and_schema_handles_only() {
        for target in [
            "rmcp::service",
            "reqwest::async_impl::client",
            "hyper::proto",
            "h2::codec",
            "sse_stream",
        ] {
            assert!(!transport_log_allowed(target));
        }
        assert!(transport_log_allowed("harness::mcp"));
        let value = json!({"resultType":"upload_required","uploads":[],"requestState":"state"});
        let result: rmcp::model::ServerResult = serde_json::from_value(value.clone()).unwrap();
        assert!(matches!(result,rmcp::model::ServerResult::CustomResult(ref r) if r.0==value));
        let branch =
            json!({"type":"object","x-mcp-file":{},"properties":{"data":{"type":"string"}}});
        let schema = json!({"type":"object","properties":{"files":{"type":"array","items":{"anyOf":[branch,{"type":"string"}]}}}});
        let mut visible = schema.clone();
        model_schema(&mut visible, true).unwrap();
        assert!(visible.to_string().contains("file_id"));
        assert!(!visible.to_string().contains("\"data\""));
        assert!(model_schema(&mut schema.clone(), false).is_err());
        let mut found = Vec::new();
        let id = uuid::Uuid::now_v7();
        slots(
            &schema,
            &json!({"files":[{"file_id":id},"ordinary"]}),
            "",
            0,
            &mut found,
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "/files/0");
        assert!(
            slots(
                &schema,
                &json!({"files":[{"id":"x","data":"FORGED","size":1,"mimeType":"text/plain"}]}),
                "",
                0,
                &mut Vec::new()
            )
            .is_err()
        );
    }
}
