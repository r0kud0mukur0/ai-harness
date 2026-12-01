//! Sign in to the official Claude Code and Codex CLIs from any client.
//!
//! The CLIs run in the account's own workspace runtime, exactly as in the
//! project terminal. Login runs inside a detached tmux session there; clients
//! read its screen (sign-in URL, device code, prompts) and can send a line of
//! input back (for example the code Claude shows after the browser step).
//! Credentials never leave the runtime and are never returned by this API.

use anyhow::{Context, ensure};
use axum::{
    Json,
    extract::{Path, State},
};
use harness_provisioner::proto::ExecRequest;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    AppState,
    auth::AuthUser,
    error::{ApiError, ApiResult},
};

const PRELUDE: &str = r#"export PATH="$HOME/.local/harness-clis/node_modules/.bin:$HOME/.local/bin:$PATH"
[ ! -f /etc/harness-provider.env ] || . /etc/harness-provider.env
T="tmux -L harness-providers"
"#;

fn provider(p: &str) -> ApiResult<&'static str> {
    match p {
        "claude" => Ok("claude"),
        "codex" => Ok("codex"),
        _ => Err(ApiError::NotFound),
    }
}

/// Commands are fixed per provider; nothing from the request is interpolated.
fn commands(p: &str) -> (&'static str, &'static str, &'static str) {
    // (login, status, logout)
    if p == "codex" {
        ("codex login --device-auth", "codex login status", "codex logout")
    } else {
        ("claude auth login", "claude auth status", "claude auth logout")
    }
}

async fn runtime(st: &AppState, u: &AuthUser) -> ApiResult<harness_provisioner::SandboxHandle> {
    let allowed = st.cfg.tools_enabled && crate::sandbox_cfg::sandbox_allowed(st, &u.user).await;
    if !allowed {
        return Err(ApiError::Forbidden("The workspace runtime is not enabled for this account.".into()));
    }
    let manager = st.sandboxes.as_ref().ok_or_else(|| ApiError::BadRequest("This server has no workspace runtime.".into()))?;
    manager.ensure(u.user.id).await.map_err(|e| ApiError::Upstream(format!("Could not start the workspace runtime: {e}")))
}

async fn sh(h: &harness_provisioner::SandboxHandle, script: String, stdin: Option<String>, timeout_ms: u64) -> anyhow::Result<(i32, String)> {
    let mut req = ExecRequest::shell(format!("{PRELUDE}{script}")).timeout_ms(timeout_ms);
    if let Some(input) = stdin {
        req = req.stdin(input.into_bytes());
    }
    req.max_output_bytes = Some(65536);
    let out = h.exec_collect(req).await.context("runtime command failed")?;
    let text = format!("{}{}", out.stdout_lossy(), out.stderr_lossy());
    Ok((out.status.code.unwrap_or(-1), text))
}

/// Remove terminal escape sequences and trailing blank lines.
pub fn clean(screen: &str) -> String {
    let mut out = String::with_capacity(screen.len());
    let mut chars = screen.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(&n) = chars.peek() {
                    chars.next();
                    if n.is_ascii_alphabetic() || n == '~' {
                        break;
                    }
                }
            } else if chars.peek() == Some(&']') {
                // OSC: until BEL or ST.
                while let Some(n) = chars.next() {
                    if n == '\u{7}' {
                        break;
                    }
                    if n == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            } else {
                chars.next();
            }
        } else if c == '\r' || (c.is_control() && c != '\n' && c != '\t') {
            continue;
        } else {
            out.push(c);
        }
    }
    out.trim_end().to_string()
}

/// URLs and device-style codes (ABCD-1234) found on the login screen.
pub fn extract(screen: &str) -> (Vec<String>, Option<String>) {
    let mut urls = Vec::new();
    // Long URLs may be wrapped by the terminal; join wrapped lines first.
    let joined = screen.replace("\n", " ");
    for word in joined.split_whitespace() {
        if let Some(start) = word.find("https://") {
            let url: String = word[start..]
                .trim_end_matches(|c: char| matches!(c, ')' | ']' | '.' | ',' | '"' | '\''))
                .to_string();
            if !urls.contains(&url) && url.len() > 10 {
                urls.push(url);
            }
        }
    }
    let code = screen
        .split(|c: char| c.is_whitespace())
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-'))
        .find(|w| {
            let parts: Vec<&str> = w.split('-').collect();
            parts.len() == 2
                && parts.iter().all(|p| (4..=6).contains(&p.len()) && p.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
        })
        .map(str::to_string);
    (urls, code)
}

async fn provider_state(h: &harness_provisioner::SandboxHandle, p: &str) -> anyhow::Result<Value> {
    let (_, status_cmd, _) = commands(p);
    let script = format!(
        r#"if ! command -v {p} >/dev/null 2>&1; then echo '__NOT_INSTALLED__'; exit 0; fi
echo "__VERSION__ $({p} --version 2>&1 | head -1)"
{status_cmd} 2>&1; echo "__STATUS__ $?"
if $T has-session -t harness-{p}-login 2>/dev/null; then echo '__LOGIN_SCREEN__'; $T capture-pane -p -J -S -80 -t harness-{p}-login; fi
"#
    );
    let (_, text) = sh(h, script, None, 30000).await?;
    if text.contains("__NOT_INSTALLED__") {
        return Ok(json!({"provider": p, "installed": false, "signed_in": false, "detail": format!("{p} is not installed in the workspace runtime.")}));
    }
    let version = text.lines().find_map(|l| l.strip_prefix("__VERSION__ ")).unwrap_or("").trim().to_string();
    let (before_screen, screen) = match text.split_once("__LOGIN_SCREEN__") {
        Some((a, b)) => (a.to_string(), Some(clean(b))),
        None => (text.clone(), None),
    };
    let code: i32 = before_screen
        .lines()
        .find_map(|l| l.strip_prefix("__STATUS__ "))
        .and_then(|c| c.trim().parse().ok())
        .unwrap_or(1);
    let detail: String = before_screen
        .lines()
        .filter(|l| !l.starts_with("__VERSION__") && !l.starts_with("__STATUS__"))
        .collect::<Vec<_>>()
        .join("\n");
    let detail = clean(&detail);
    let lower = detail.to_lowercase();
    let signed_in = code == 0 && !lower.contains("not logged in") && !lower.contains("not signed in") && !lower.contains("\"loggedin\": false") && !lower.contains("\"loggedin\":false");
    let login = screen.map(|s| {
        let (urls, device_code) = extract(&s);
        json!({"active": true, "screen": s, "urls": urls, "code": device_code})
    });
    Ok(json!({
        "provider": p,
        "installed": true,
        "version": version,
        "signed_in": signed_in,
        "detail": detail.chars().take(2000).collect::<String>(),
        "login": login,
    }))
}

/// GET /v1/providers: sign-in state of Claude Code and Codex in the runtime.
pub async fn list(State(st): State<AppState>, u: AuthUser) -> ApiResult<Json<Value>> {
    let h = runtime(&st, &u).await?;
    let mut data = Vec::new();
    for p in ["claude", "codex"] {
        data.push(provider_state(&h, p).await.map_err(|e| ApiError::Upstream(e.to_string()))?);
    }
    Ok(Json(json!({ "data": data })))
}

/// GET /v1/providers/{p}
pub async fn get(State(st): State<AppState>, u: AuthUser, Path(p): Path<String>) -> ApiResult<Json<Value>> {
    let p = provider(&p)?;
    let h = runtime(&st, &u).await?;
    Ok(Json(provider_state(&h, p).await.map_err(|e| ApiError::Upstream(e.to_string()))?))
}

/// POST /v1/providers/{p}/login: start (or restart) the official login flow.
pub async fn login(State(st): State<AppState>, u: AuthUser, Path(p): Path<String>) -> ApiResult<Json<Value>> {
    let p = provider(&p)?;
    let h = runtime(&st, &u).await?;
    let (login_cmd, _, _) = commands(p);
    let script = format!(
        r#"command -v {p} >/dev/null 2>&1 || {{ echo "{p} is not installed in this workspace runtime." >&2; exit 3; }}
command -v tmux >/dev/null 2>&1 || {{ echo "tmux is not installed in this workspace runtime." >&2; exit 3; }}
$T kill-session -t harness-{p}-login 2>/dev/null || true
$T new-session -d -x 200 -y 50 -s harness-{p}-login "{login_cmd}; echo; echo '[sign-in finished: you can close this]'; sleep 600"
for i in 1 2 3 4 5 6 7 8; do sleep 1; if $T capture-pane -p -t harness-{p}-login | grep -q 'https://'; then break; fi; done
"#
    );
    let (code, text) = sh(&h, script, None, 30000).await.map_err(|e| ApiError::Upstream(e.to_string()))?;
    if code != 0 {
        return Err(ApiError::BadRequest(clean(&text)));
    }
    Ok(Json(provider_state(&h, p).await.map_err(|e| ApiError::Upstream(e.to_string()))?))
}

#[derive(Deserialize)]
pub struct Input {
    /// A line of text to type (sent literally, then Enter), e.g. Claude's authentication code.
    #[serde(default)]
    text: Option<String>,
    /// Or one special key: enter, up, down, escape.
    #[serde(default)]
    key: Option<String>,
}

/// POST /v1/providers/{p}/login/input: type into the login screen.
pub async fn input(State(st): State<AppState>, u: AuthUser, Path(p): Path<String>, Json(body): Json<Input>) -> ApiResult<Json<Value>> {
    let p = provider(&p)?;
    let h = runtime(&st, &u).await?;
    let (script, stdin) = match (body.text, body.key.as_deref()) {
        (Some(text), _) => {
            let text = text.trim().to_string();
            if text.is_empty() || text.chars().count() > 4000 || text.chars().any(|c| c.is_control()) {
                return Err(ApiError::BadRequest("enter one line of text (up to 4000 characters)".into()));
            }
            // The text arrives on stdin and is passed as one quoted argument.
            (format!(r#"$T has-session -t harness-{p}-login 2>/dev/null || {{ echo 'No sign-in is in progress. Start it again.' >&2; exit 3; }}
$T send-keys -t harness-{p}-login -l "$(cat)"; $T send-keys -t harness-{p}-login Enter; sleep 3"#), Some(text))
        }
        (None, Some(key)) => {
            let key = match key {
                "enter" => "Enter",
                "up" => "Up",
                "down" => "Down",
                "escape" => "Escape",
                _ => return Err(ApiError::BadRequest("key must be enter, up, down or escape".into())),
            };
            (format!(r#"$T has-session -t harness-{p}-login 2>/dev/null || {{ echo 'No sign-in is in progress. Start it again.' >&2; exit 3; }}
$T send-keys -t harness-{p}-login {key}; sleep 2"#), None)
        }
        (None, None) => return Err(ApiError::BadRequest("send text or key".into())),
    };
    let (code, text) = sh(&h, script, stdin, 20000).await.map_err(|e| ApiError::Upstream(e.to_string()))?;
    if code != 0 {
        return Err(ApiError::BadRequest(clean(&text)));
    }
    Ok(Json(provider_state(&h, p).await.map_err(|e| ApiError::Upstream(e.to_string()))?))
}

/// DELETE /v1/providers/{p}/login: cancel a sign-in in progress.
pub async fn cancel(State(st): State<AppState>, u: AuthUser, Path(p): Path<String>) -> ApiResult<Json<Value>> {
    let p = provider(&p)?;
    let h = runtime(&st, &u).await?;
    sh(&h, format!("$T kill-session -t harness-{p}-login 2>/dev/null || true"), None, 10000)
        .await
        .map_err(|e| ApiError::Upstream(e.to_string()))?;
    Ok(Json(provider_state(&h, p).await.map_err(|e| ApiError::Upstream(e.to_string()))?))
}

/// POST /v1/providers/{p}/logout: sign the CLI out in the runtime.
pub async fn logout(State(st): State<AppState>, u: AuthUser, Path(p): Path<String>) -> ApiResult<Json<Value>> {
    let p = provider(&p)?;
    let h = runtime(&st, &u).await?;
    let (_, _, logout_cmd) = commands(p);
    let (code, text) = sh(&h, format!("$T kill-session -t harness-{p}-login 2>/dev/null || true\n{logout_cmd} 2>&1"), None, 30000)
        .await
        .map_err(|e| ApiError::Upstream(e.to_string()))?;
    ensure_ok(code, &text)?;
    Ok(Json(provider_state(&h, p).await.map_err(|e| ApiError::Upstream(e.to_string()))?))
}

fn ensure_ok(code: i32, text: &str) -> ApiResult<()> {
    let r: anyhow::Result<()> = (|| {
        ensure!(code == 0, "{}", clean(text));
        Ok(())
    })();
    r.map_err(|e| ApiError::BadRequest(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_escape_sequences() {
        assert_eq!(clean("\u{1b}[1mHello\u{1b}[0m\r\nworld\n\n"), "Hello\nworld");
        assert_eq!(clean("\u{1b}]8;;https://x\u{7}link\u{1b}]8;;\u{7}"), "link");
    }

    #[test]
    fn finds_urls_and_device_codes() {
        let screen = "Open https://auth.openai.com/codex/device\nEnter code: ABCD-1234 (expires in 15m)";
        let (urls, code) = extract(screen);
        assert_eq!(urls, vec!["https://auth.openai.com/codex/device".to_string()]);
        assert_eq!(code.as_deref(), Some("ABCD-1234"));
        let (_, none) = extract("version 2.1.333 build-2026");
        assert_eq!(none, None);
    }

    #[test]
    fn only_known_providers() {
        assert!(provider("claude").is_ok());
        assert!(provider("codex").is_ok());
        assert!(provider("claude;rm").is_err());
    }
}
