//! One output contract for every command.
//!
//! - Data goes to stdout; confirmations ("Deleted …", "Done.") go to stderr.
//! - Default: aligned tables with a header row for lists, `Key: value` blocks
//!   for single objects.
//! - `--json`: compact JSON for every command, errors included
//!   (`{"error":{"code":"…","message":"…"}}`).
//! - Exit codes: 0 ok, 1 other failure, 2 usage, 3 not signed in, 4 not found,
//!   5 permission, 6 network or server.

use std::sync::OnceLock;

use serde_json::{Value, json};
use unicode_width::UnicodeWidthStr;

use crate::client::ApiError;
use crate::terminal::{self, BOLD, RESET};

#[derive(Clone, Copy, Debug, Default)]
pub struct Opts {
    pub json: bool,
    pub quiet: bool,
}

static OPTS: OnceLock<Opts> = OnceLock::new();

pub fn init(opts: Opts) {
    let _ = OPTS.set(opts);
}

fn opts() -> Opts {
    OPTS.get().copied().unwrap_or_default()
}

/// `--json` was given (anywhere on the command line).
pub fn json() -> bool {
    opts().json
}

/// `--quiet`: no confirmations or progress on stderr.
pub fn quiet() -> bool {
    opts().quiet
}

/// Print data: compact JSON under `--json`, a table or `Key: value` block otherwise.
pub fn emit(v: &Value) {
    if json() {
        print_json(v);
    } else {
        human(v);
    }
}

/// Compact JSON on one line.
pub fn print_json(v: &Value) {
    println!("{}", serde_json::to_string(v).unwrap_or_else(|_| v.to_string()));
}

/// A confirmation such as "Deleted chat 1a2b3c4d." Always stderr; silent with `--quiet` or `--json`.
pub fn done(msg: impl AsRef<str>) {
    if !quiet() && !json() {
        eprintln!("{}", terminal::visible(msg.as_ref()));
    }
}

/// Under `--json` print `v`; otherwise print a confirmation.
pub fn done_or_json(v: &Value, msg: impl AsRef<str>) {
    if json() {
        print_json(v);
    } else {
        done(msg);
    }
}

/// Human rendering of an arbitrary API value.
pub fn human(v: &Value) {
    match v {
        Value::Null => done("Done."),
        Value::Array(rows) => auto_table(rows),
        Value::Object(map) => {
            // A list envelope: {"data": [...], "next_before": ...}.
            let lists: Vec<&String> = map.iter().filter(|(_, v)| is_row_list(v)).map(|(k, _)| k).collect();
            let scalars_only = map.iter().all(|(k, v)| lists.contains(&k) || !v.is_object() && !v.is_array());
            if lists.len() == 1 && scalars_only {
                let key = lists[0];
                auto_table(map[key].as_array().map(Vec::as_slice).unwrap_or(&[]));
                let rest: Vec<(String, String)> = map
                    .iter()
                    .filter(|(k, v)| *k != key && !v.is_null())
                    .map(|(k, v)| (label(k), cell(v)))
                    .collect();
                if !rest.is_empty() {
                    println!();
                    kv(&rest);
                }
            } else {
                block(v, 0);
            }
        }
        other => println!("{}", cell(other)),
    }
}

fn is_row_list(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(Value::is_object))
}

/// Preferred column order for auto tables; other scalar fields follow.
const PREFERRED: &[&str] = &[
    "id", "name", "title", "label", "email", "role", "status", "state", "kind", "type", "action", "pattern", "scope",
    "enabled", "pinned", "archived", "visibility", "model", "auth", "description", "hosts", "updated_at", "last_seen_at",
    "created_at", "expires_at",
];

fn auto_table(rows: &[Value]) {
    if rows.is_empty() {
        done("No items.");
        return;
    }
    if !rows.iter().all(Value::is_object) {
        for r in rows {
            println!("{}", cell(r));
        }
        return;
    }
    let first = rows[0].as_object().expect("object");
    let usable = |k: &str| rows.iter().any(|r| r.get(k).is_some_and(|v| !v.is_object() && !(v.is_array() && v.as_array().is_some_and(|a| a.iter().any(|x| x.is_object())))));
    let mut cols: Vec<String> = PREFERRED.iter().filter(|k| first.contains_key(**k) && usable(k)).map(|k| k.to_string()).collect();
    for k in first.keys() {
        if cols.len() >= 6 {
            break;
        }
        if !cols.contains(k) && usable(k) && !k.ends_with("_id") {
            cols.push(k.clone());
        }
    }
    cols.truncate(7);
    let headers: Vec<String> = cols.iter().map(|c| label(c).to_uppercase()).collect();
    let data: Vec<Vec<String>> = rows.iter().map(|r| cols.iter().map(|c| truncate(&cell(&r[c.as_str()]), 60)).collect()).collect();
    table(&headers.iter().map(String::as_str).collect::<Vec<_>>(), data);
}

/// An aligned table with a header row.
pub fn table(headers: &[&str], rows: Vec<Vec<String>>) {
    if json() {
        let list: Vec<Value> = rows
            .iter()
            .map(|r| Value::Object(headers.iter().zip(r).map(|(h, c)| (h.to_lowercase().replace(' ', "_"), json!(c))).collect()))
            .collect();
        print_json(&json!(list));
        return;
    }
    if rows.is_empty() {
        done("No items.");
        return;
    }
    let mut widths: Vec<usize> = headers.iter().map(|h| h.width()).collect();
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(c.width());
            }
        }
    }
    let line = |cells: Vec<String>| -> String {
        let last = cells.len().saturating_sub(1);
        let mut out = String::new();
        for (i, c) in cells.iter().enumerate() {
            out.push_str(c);
            if i < last {
                out.push_str(&" ".repeat(widths[i].saturating_sub(c.width()) + 2));
            }
        }
        out.trim_end().to_string()
    };
    println!("{BOLD}{}{RESET}", line(headers.iter().map(|h| h.to_string()).collect()));
    for r in rows {
        println!("{}", line(r.into_iter().map(|c| terminal::visible(&c)).collect()));
    }
}

/// `Key: value` lines with aligned values.
pub fn kv(pairs: &[(String, String)]) {
    let w = pairs.iter().map(|(k, _)| k.width()).max().unwrap_or(0);
    for (k, v) in pairs {
        let pad = " ".repeat(w - k.width());
        let v = terminal::visible(v);
        if v.contains('\n') {
            println!("{k}:");
            for l in v.lines() {
                println!("  {l}");
            }
        } else {
            println!("{k}:{pad} {v}");
        }
    }
}

/// Convenience for literal pairs.
pub fn kv_pairs(pairs: &[(&str, String)]) {
    if json() {
        let obj: serde_json::Map<String, Value> = pairs.iter().map(|(k, v)| (k.to_lowercase().replace(' ', "_"), json!(v))).collect();
        print_json(&Value::Object(obj));
        return;
    }
    kv(&pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<Vec<_>>());
}

fn block(v: &Value, depth: usize) {
    let indent = "  ".repeat(depth);
    match v {
        Value::Object(map) => {
            let scalars: Vec<(String, String)> = map
                .iter()
                .filter(|(_, v)| !v.is_object() && !(v.is_array() && !is_scalar_list(v)))
                .map(|(k, v)| (format!("{indent}{}", label(k)), cell(v)))
                .collect();
            kv(&scalars);
            for (k, v) in map {
                if v.is_object() && v.as_object().is_some_and(|o| !o.is_empty()) {
                    println!("{indent}{}:", label(k));
                    block(v, depth + 1);
                } else if v.is_array() && !is_scalar_list(v) {
                    let rows = v.as_array().map(Vec::as_slice).unwrap_or(&[]);
                    println!("{indent}{}: {}", label(k), if rows.is_empty() { "(none)" } else { "" });
                    for (i, r) in rows.iter().enumerate() {
                        println!("{indent}  {}.", i + 1);
                        block(r, depth + 2);
                    }
                }
            }
        }
        other => println!("{indent}{}", cell(other)),
    }
}

fn is_scalar_list(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(|x| !x.is_object() && !x.is_array()))
}

/// "updated_at" -> "Updated at".
pub fn label(key: &str) -> String {
    let s = key.replace('_', " ");
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => s,
    }
}

/// One value as table/kv text; timestamps shortened, nulls as "-".
pub fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.into(),
        Value::String(s) => short_time(s).unwrap_or_else(|| s.clone()),
        Value::Array(a) => a.iter().map(cell).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// "2026-12-01T10:22:33.123Z" -> "2026-12-01 10:22".
pub fn short_time(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if s.len() >= 16 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':' {
        Some(format!("{} {}", &s[..10], &s[11..16]))
    } else {
        None
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    let one_line = s.replace(['\n', '\r'], " ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        one_line.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

// ---------- errors and exit codes ----------

pub const EXIT_FAIL: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_AUTH: i32 = 3;
pub const EXIT_NOT_FOUND: i32 = 4;
pub const EXIT_PERMISSION: i32 = 5;
pub const EXIT_NETWORK: i32 = 6;

/// A local error with a known category (not from the server).
#[derive(Debug)]
pub struct CliError {
    pub kind: Kind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Usage,
    NotSignedIn,
    NotFound,
    Permission,
    Network,
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for CliError {}

pub fn err(kind: Kind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(CliError { kind, message: message.into() })
}
pub fn not_found(message: impl Into<String>) -> anyhow::Error {
    err(Kind::NotFound, message)
}
pub fn usage(message: impl Into<String>) -> anyhow::Error {
    err(Kind::Usage, message)
}

/// (exit code, machine code) for an error.
pub fn classify(e: &anyhow::Error) -> (i32, &'static str) {
    for cause in e.chain() {
        if let Some(c) = cause.downcast_ref::<CliError>() {
            return match c.kind {
                Kind::Usage => (EXIT_USAGE, "usage"),
                Kind::NotSignedIn => (EXIT_AUTH, "not_signed_in"),
                Kind::NotFound => (EXIT_NOT_FOUND, "not_found"),
                Kind::Permission => (EXIT_PERMISSION, "permission_denied"),
                Kind::Network => (EXIT_NETWORK, "network"),
            };
        }
        if let Some(a) = cause.downcast_ref::<ApiError>() {
            return match a.status {
                401 => (EXIT_AUTH, "not_signed_in"),
                403 => (EXIT_PERMISSION, "permission_denied"),
                404 => (EXIT_NOT_FOUND, "not_found"),
                400 | 409 | 413 | 415 | 422 | 429 => (EXIT_FAIL, "rejected"),
                s if s >= 500 => (EXIT_NETWORK, "server_error"),
                _ if a.gate => (EXIT_PERMISSION, "access_gate"),
                _ => (EXIT_FAIL, "error"),
            };
        }
        if cause.downcast_ref::<reqwest::Error>().is_some() {
            return (EXIT_NETWORK, "network");
        }
    }
    let msg = format!("{e:#}");
    if msg.contains("not signed in") || msg.contains("no server yet") {
        (EXIT_AUTH, "not_signed_in")
    } else if msg.contains("can't reach") || msg.contains("connection closed") || msg.contains("connection changed") {
        (EXIT_NETWORK, "network")
    } else if msg.starts_with("no ") && msg.contains(" matches ") || msg.contains("not found") {
        (EXIT_NOT_FOUND, "not_found")
    } else {
        (EXIT_FAIL, "error")
    }
}

/// Print an error the way the output mode asks, and return the exit code.
pub fn report(e: &anyhow::Error) -> i32 {
    let (code, name) = classify(e);
    // Prefer the server's own error code when it sent one.
    let api_code = e.chain().find_map(|c| c.downcast_ref::<ApiError>()).and_then(|a| a.code.clone());
    let name = api_code.unwrap_or_else(|| name.to_string());
    let message = terminal::visible(&format!("{e:#}"));
    if json() {
        println!("{}", json!({ "error": { "code": name, "message": message } }));
    } else {
        eprintln!("error: {message}");
        if code == EXIT_AUTH {
            eprintln!("try: burrow login");
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_cells() {
        assert_eq!(label("updated_at"), "Updated at");
        assert_eq!(cell(&json!("2026-12-01T10:22:33.123Z")), "2026-12-01 10:22");
        assert_eq!(cell(&json!(null)), "-");
        assert_eq!(cell(&json!(true)), "yes");
        assert_eq!(cell(&json!(["a", "b"])), "a, b");
        assert_eq!(truncate("abcdef", 4), "abc…");
    }

    #[test]
    fn exit_codes_follow_the_contract() {
        let api = |status| anyhow::Error::new(ApiError { status, code: None, message: "x".into(), gate: false });
        assert_eq!(classify(&api(401)).0, EXIT_AUTH);
        assert_eq!(classify(&api(403)).0, EXIT_PERMISSION);
        assert_eq!(classify(&api(404)).0, EXIT_NOT_FOUND);
        assert_eq!(classify(&api(502)).0, EXIT_NETWORK);
        assert_eq!(classify(&api(400)).0, EXIT_FAIL);
        assert_eq!(classify(&not_found("no chat matches x")).0, EXIT_NOT_FOUND);
        assert_eq!(classify(&usage("bad")).0, EXIT_USAGE);
        assert_eq!(classify(&anyhow::anyhow!("not signed in to https://x: run `burrow login`")).0, EXIT_AUTH);
        assert_eq!(classify(&anyhow::anyhow!("can't reach https://x: timeout")).0, EXIT_NETWORK);
        assert_eq!(classify(&anyhow::anyhow!("something else")).0, EXIT_FAIL);
        // Context wrapping keeps the category.
        let wrapped = api(404).context("loading the chat");
        assert_eq!(classify(&wrapped).0, EXIT_NOT_FOUND);
    }
}
