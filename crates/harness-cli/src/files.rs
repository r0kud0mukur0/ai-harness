//! Owner files and knowledge bases (docs/API.md, "Files and knowledge").
//!
//! File bytes never enter model context through these commands: uploads send
//! the local file straight to `/v1/files`, downloads stream to an explicitly
//! chosen new file. Both directions are bounded. Human output escapes terminal
//! control characters from untrusted names; `--json` prints the exact API
//! envelope.

use std::fs::OpenOptions;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Subcommand;
use futures::StreamExt;
use reqwest::Method;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::client::Client;

/// Matches the server's default `HARNESS_MAX_UPLOAD_MB` (25); `--max-bytes` overrides it.
const DEFAULT_MAX_BYTES: u64 = 25 * 1024 * 1024;
const DISABLED: &str = "files and knowledge bases are disabled on this server (HARNESS_RAG=0)";

#[derive(Subcommand)]
pub enum File {
    /// List your files, newest first
    List {
        /// Files per page (1–500, server default 100)
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=500))]
        limit: Option<u16>,
        /// Only files created before this RFC 3339 time (a previous next_before)
        #[arg(long)]
        before: Option<String>,
        /// Only this kind
        #[arg(long, value_parser = ["document", "image"])]
        kind: Option<String>,
    },
    /// Show a file's metadata and the knowledge bases containing it
    Get { id: Uuid },
    /// Upload a local file, optionally straight into one of your knowledge bases
    Upload {
        /// Local file to send
        path: PathBuf,
        /// Stored name (default: the file's basename)
        #[arg(long)]
        name: Option<String>,
        /// MIME type override (default: guessed from the file extension)
        #[arg(long)]
        mime: Option<String>,
        /// Also add the upload to this knowledge base
        #[arg(long)]
        knowledge: Option<Uuid>,
        /// Refuse files larger than this (default 25 MiB, the server's default cap)
        #[arg(long)]
        max_bytes: Option<u64>,
    },
    /// Download a file's original bytes to a new local file
    Download {
        id: Uuid,
        /// New local file to create; an existing path is never overwritten
        #[arg(long)]
        output: PathBuf,
        /// Refuse downloads larger than this (default 25 MiB)
        #[arg(long)]
        max_bytes: Option<u64>,
    },
    /// Show a document's extracted text ({id, name, status, pages})
    Text { id: Uuid },
    /// Delete a file from every base and from disk
    Delete {
        id: Uuid,
        /// Required when stdin is not interactive
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum Knowledge {
    /// List your knowledge bases, then those shared with you (read-only)
    List,
    /// Show a base, its files, and (only for the owner) its shares
    Get { id: Uuid },
    /// Create a knowledge base
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Rename a base or change its description (owner only; grantees get 403)
    Update {
        id: Uuid,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Delete a base; --delete-files also deletes files in no other base
    Delete {
        id: Uuid,
        #[arg(long)]
        delete_files: bool,
        /// Required when stdin is not interactive
        #[arg(long)]
        yes: bool,
    },
    /// Add one of your files to a base (owner only)
    AddFile { id: Uuid, file: Uuid },
    /// Remove a file from a base; the file itself stays
    RemoveFile {
        id: Uuid,
        file: Uuid,
        /// Required when stdin is not interactive
        #[arg(long)]
        yes: bool,
    },
    /// Share a base read-only with another user, by email (owner only)
    Share { id: Uuid, #[arg(long)] email: String },
    /// Remove a share; a grantee may pass their own user id to leave
    Unshare {
        id: Uuid,
        user: Uuid,
        /// Required when stdin is not interactive
        #[arg(long)]
        yes: bool,
    },
    /// Leave a shared base: removes only your own direct share or direct grant
    Leave { id: Uuid },
    /// Search a base and inspect the matching chunks (retrieval quality)
    Search {
        id: Uuid,
        #[arg(long)]
        query: String,
        /// Matches to return (1–50, server default 8)
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=50))]
        limit: Option<u16>,
    },
}

pub async fn run_file(c: &Client, cmd: File, json_out: bool) -> anyhow::Result<()> {
    match cmd {
        File::List { limit, before, kind } => {
            let mut parts: Vec<(&str, Option<String>)> = Vec::new();
            parts.push(("limit", limit.map(|l| l.to_string())));
            parts.push(("before", before));
            parts.push(("kind", kind));
            let v = c.get(&query("/v1/files", &parts)).await.map_err(|e| disabled(e, false))?;
            if json_out {
                print_json(&v);
            } else {
                for f in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}\t{}\t{}\t{}\t{}", s(&f["id"]), s(&f["name"]), s(&f["kind"]), s(&f["status"]), s(&f["size_bytes"]), s(&f["created_at"]));
                }
                if let Some(next) = v["next_before"].as_str() {
                    eprintln!("(more files: --before {next})");
                }
            }
        }
        File::Get { id } => {
            let v = c.get(&format!("/v1/files/{id}")).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                print_file(&v);
                let kbs: Vec<String> = v["knowledge_ids"].as_array().cloned().unwrap_or_default().iter().map(|k| s(k)).collect();
                println!("knowledge_ids: {}", kbs.join(", "));
            }
        }
        File::Upload { path, name, mime, knowledge, max_bytes } => {
            let v = upload(c, &path, name, mime, knowledge, max_bytes.unwrap_or(DEFAULT_MAX_BYTES)).await?;
            if json_out {
                print_json(&v);
            } else {
                println!("uploaded {} {} ({} bytes, {})", s(&v["id"]), s(&v["name"]), s(&v["size_bytes"]), s(&v["status"]));
            }
        }
        File::Download { id, output, max_bytes } => return download(c, id, &output, max_bytes.unwrap_or(DEFAULT_MAX_BYTES), json_out).await,
        File::Text { id } => {
            let v = c.get(&format!("/v1/files/{id}/text")).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                println!("id: {}", s(&v["id"]));
                println!("name: {}", s(&v["name"]));
                println!("status: {}", s(&v["status"]));
                match v["pages"].as_array() {
                    Some(pages) => {
                        for (i, p) in pages.iter().enumerate() {
                            println!("── page {}\n{}", i + 1, s(p));
                        }
                    }
                    None => println!("pages: (no extracted text)"),
                }
            }
        }
        File::Delete { id, yes } => {
            confirm("Delete this file from every knowledge base and from disk?", yes)?;
            let v = c.delete(&format!("/v1/files/{id}"), None).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("deleted file {id}"));
            }
        }
    }
    Ok(())
}

pub async fn run_knowledge(c: &Client, cmd: Knowledge, json_out: bool) -> anyhow::Result<()> {
    match cmd {
        Knowledge::List => {
            let v = c.get("/v1/knowledge").await.map_err(|e| disabled(e, false))?;
            if json_out {
                print_json(&v);
            } else {
                for k in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}\t{}\t{}\t{}", s(&k["id"]), s(&k["name"]), s(&k["owner_name"]), s(&k["file_count"]), s(&k["shared_with_me"]));
                }
            }
        }
        Knowledge::Get { id } => {
            let v = c.get(&format!("/v1/knowledge/{id}")).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                let k = &v["knowledge"];
                println!("id: {}", s(&k["id"]));
                println!("name: {}", s(&k["name"]));
                println!("owner: {}", s(&k["owner_name"]));
                println!("description: {}", s(&k["description"]));
                crate::output::done(format!("shared_with_me: {}", s(&k["shared_with_me"])));
                println!("files:");
                for f in v["files"].as_array().cloned().unwrap_or_default() {
                    println!("  {}\t{}\t{}\t{}", s(&f["id"]), s(&f["name"]), s(&f["kind"]), s(&f["status"]));
                }
                println!("shares:");
                for g in v["shares"].as_array().cloned().unwrap_or_default() {
                    println!("  {}\t{}\t{}", s(&g["user_id"]), s(&g["email"]), s(&g["name"]));
                }
            }
        }
        Knowledge::Create { name, description } => {
            let mut body = Map::new();
            body.insert("name".into(), json!(clean_name(&name)?));
            if let Some(d) = &description {
                check_description(d)?;
                body.insert("description".into(), json!(d));
            }
            let v = c.post("/v1/knowledge", &Value::Object(body)).await.map_err(|e| disabled(e, false))?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("created knowledge base {} {}", s(&v["id"]), s(&v["name"])));
            }
        }
        Knowledge::Update { id, name, description } => {
            if name.is_none() && description.is_none() {
                bail!("nothing to update (give --name or --description)");
            }
            let mut body = Map::new();
            if let Some(n) = &name {
                body.insert("name".into(), json!(clean_name(n)?));
            }
            if let Some(d) = &description {
                check_description(d)?;
                body.insert("description".into(), json!(d));
            }
            let v = c.call(Method::PATCH, &format!("/v1/knowledge/{id}"), Some(&Value::Object(body))).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("updated knowledge base {} {}", s(&v["id"]), s(&v["name"])));
            }
        }
        Knowledge::Delete { id, delete_files, yes } => {
            confirm(
                if delete_files {
                    "Delete this knowledge base and its files that are in no other base?"
                } else {
                    "Delete this knowledge base? Its files stay."
                },
                yes,
            )?;
            let path = if delete_files { format!("/v1/knowledge/{id}?delete_files=true") } else { format!("/v1/knowledge/{id}") };
            let v = c.delete(&path, None).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("deleted knowledge base {id}"));
            }
        }
        Knowledge::AddFile { id, file } => {
            let v = c.post(&format!("/v1/knowledge/{id}/files"), &json!({ "file_id": file.to_string() })).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                println!("added file {file} to knowledge base {id}");
            }
        }
        Knowledge::RemoveFile { id, file, yes } => {
            confirm("Remove this file from the knowledge base? The file itself stays.", yes)?;
            let v = c.delete(&format!("/v1/knowledge/{id}/files/{file}"), None).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("removed file {file} from knowledge base {id}"));
            }
        }
        Knowledge::Share { id, email } => {
            let email = email.trim().to_lowercase();
            if email.is_empty() {
                bail!("--email is required");
            }
            let v = c.post(&format!("/v1/knowledge/{id}/shares"), &json!({ "email": email })).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("shared knowledge base {id} with {} (read-only)", s(&v["email"])));
            }
        }
        Knowledge::Unshare { id, user, yes } => {
            confirm("Remove this share? The grantee loses read access to the base and its files.", yes)?;
            let v = c.delete(&format!("/v1/knowledge/{id}/shares/{user}"), None).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                crate::output::done(format!("removed {user} from knowledge base {id}"));
            }
        }
        Knowledge::Leave { id } => {
            let v = c.delete(&format!("/v1/knowledge/{id}/access"), None).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else if v["group_managed"].as_bool() == Some(true) {
                println!("left direct access to knowledge base {id}; group access remains");
            } else {
                println!("left knowledge base {id}");
            }
        }
        Knowledge::Search { id, query, limit } => {
            if query.trim().is_empty() {
                bail!("--query is empty");
            }
            let mut body = Map::new();
            body.insert("query".into(), json!(query));
            if let Some(l) = limit {
                body.insert("limit".into(), json!(l));
            }
            let v = c.post(&format!("/v1/knowledge/{id}/search"), &Value::Object(body)).await.map_err(|e| disabled(e, true))?;
            if json_out {
                print_json(&v);
            } else {
                for h in v["data"].as_array().cloned().unwrap_or_default() {
                    println!("{}\t{}\t{}\t{}\t{}", s(&h["file_id"]), s(&h["file_name"]), s(&h["page"]), s(&h["chunk"]), s(&h["score"]));
                    println!("{}", s(&h["content"]));
                }
            }
        }
    }
    Ok(())
}

// ---------- helpers ----------

/// The server answers 404 for a missing item and for the whole feature (HARNESS_RAG=0).
fn disabled(e: anyhow::Error, item: bool) -> anyhow::Error {
    if format!("{e:#}") == "not found (404 Not Found)" {
        if item {
            anyhow::anyhow!("not found (or {DISABLED})")
        } else {
            anyhow::anyhow!("{DISABLED}")
        }
    } else {
        e
    }
}

/// Human output escapes terminal control characters from untrusted names,
/// keeping newlines and tabs; JSON output stays exact.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push('\t'),
            c if (c as u32) < 0x20 || ((c as u32) >= 0x7f && (c as u32) <= 0x9f) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => esc(x),
        Value::Null => String::new(),
        other => esc(&other.to_string()),
    }
}

fn print_json(v: &Value) {
    crate::output::print_json(v);
}

fn print_file(f: &Value) {
    for key in ["id", "owner_id", "name", "mime", "size_bytes", "kind", "status", "error", "pages", "chars", "created_at"] {
        println!("{key}: {}", s(&f[key]));
    }
}

fn query(path: &str, fields: &[(&str, Option<String>)]) -> String {
    let parts: Vec<_> = fields.iter().filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={}", crate::urlencode(v)))).collect();
    if parts.is_empty() { path.into() } else { format!("{path}?{}", parts.join("&")) }
}

fn confirm(message: &str, yes: bool) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        bail!("{message} Noninteractive use requires --yes; nothing changed.");
    }
    eprint!("{message}\nType yes to continue: ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() != "yes" {
        bail!("cancelled; nothing changed");
    }
    Ok(())
}

/// The server trims and clips names at 200 characters; reject worse input locally.
fn clean_name(name: &str) -> anyhow::Result<String> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 200 {
        bail!("name must be 1 to 200 characters");
    }
    if n.chars().any(|c| c.is_control()) {
        bail!("name must not contain control characters");
    }
    Ok(n.to_string())
}

fn check_description(d: &str) -> anyhow::Result<()> {
    if d.chars().count() > 2000 {
        bail!("description is at most 2000 characters");
    }
    Ok(())
}

/// A multipart part filename lands in a header line; reject what could break it.
fn clean_file_name(name: &str) -> anyhow::Result<String> {
    let n = clean_name(name)?;
    if n.contains('"') || n == "." || n == ".." {
        bail!("the file name cannot contain a double quote or be . or ..");
    }
    Ok(n)
}

/// Simple `type/subtype` without parameters, as the file APIs expect.
fn clean_mime(mime: &str) -> anyhow::Result<String> {
    let m = mime.trim().to_ascii_lowercase();
    let ok = m.len() <= 200
        && m.split_once('/').is_some_and(|(t, s)| {
            !t.is_empty() && !s.is_empty() && m.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'+' | b'.' | b'/'))
        });
    if !ok {
        bail!("mime must be a simple type/subtype (for example text/plain)");
    }
    Ok(m)
}

/// Guessed from the extension; the server re-checks signatures and names itself.
fn guess_mime(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "html" | "htm" => "text/html",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        _ => "application/octet-stream",
    }
}

/// One `file` field plus an optional `knowledge_id` text field. The boundary is
/// generated here, so a file containing it verbatim is not a concern in
/// practice; the server parses the form and re-sanitizes the name.
fn multipart_body(knowledge: Option<Uuid>, name: &str, mime: &str, data: &[u8]) -> (String, Vec<u8>) {
    let boundary = format!("harness-cli-{}", Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(data.len() + 512);
    if let Some(kb) = knowledge {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"knowledge_id\"\r\n\r\n{kb}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn upload(c: &Client, path: &Path, name: Option<String>, mime: Option<String>, knowledge: Option<Uuid>, max: u64) -> anyhow::Result<Value> {
    let meta = std::fs::metadata(path).with_context(|| format!("can't read {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() == 0 {
        bail!("{} is empty; the server rejects empty files", path.display());
    }
    if meta.len() > max {
        bail!("{} is {} bytes, above the {max} byte limit (raise it with --max-bytes)", path.display(), meta.len());
    }
    let name = match name {
        Some(n) => clean_file_name(&n)?,
        None => clean_file_name(path.file_name().and_then(|n| n.to_str()).context("the file name is not valid UTF-8; give --name")?)?,
    };
    let mime = match mime {
        Some(m) => clean_mime(&m)?,
        None => guess_mime(path).to_string(),
    };
    let mut data = Vec::new();
    std::fs::File::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .take(max + 1)
        .read_to_end(&mut data)
        .with_context(|| format!("reading {}", path.display()))?;
    if data.len() as u64 > max {
        bail!("{} grew past the {max} byte limit while reading", path.display());
    }
    let (content_type, body) = multipart_body(knowledge, &name, &mime, &data);
    c.post_raw("/v1/files", content_type, body).await.map_err(|e| disabled(e, false))
}

/// Upload one file for `burrow chat --attach` with the default size limit.
pub(crate) async fn upload_for_chat(c: &Client, path: &Path) -> anyhow::Result<Value> {
    upload(c, path, None, None, None, DEFAULT_MAX_BYTES).await
}

/// Download to the explicitly selected path only: create a new file (never
/// overwrite), bound the streamed bytes, and remove a partial file when the
/// transfer fails or is cancelled.
async fn download(c: &Client, id: Uuid, output: &Path, max: u64, json_out: bool) -> anyhow::Result<()> {
    let resp = c.get_raw(&format!("/v1/files/{id}/content")).await.map_err(|e| disabled(e, true))?;
    if let Some(len) = resp.content_length() {
        if len > max {
            bail!("the file is {len} bytes, above the {max} byte limit (raise it with --max-bytes)");
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(output).with_context(|| format!("creating {}; existing files are never overwritten", output.display()))?;
    let mut written: u64 = 0;
    let result: anyhow::Result<()> = async {
        let mut stream = resp.bytes_stream();
        loop {
            tokio::select! {
                chunk = stream.next() => match chunk {
                    Some(chunk) => {
                        let chunk = chunk.context("the download was interrupted")?;
                        written += chunk.len() as u64;
                        if written > max {
                            bail!("the download exceeded the {max} byte limit");
                        }
                        file.write_all(&chunk).context("writing the download")?;
                    }
                    None => break Ok(()),
                },
                _ = tokio::signal::ctrl_c() => bail!("cancelled"),
            }
        }
    }
        .await;
    match result {
        Ok(()) => {
            file.sync_all().context("finishing the download")?;
            drop(file);
            if json_out {
                print_json(&json!({ "output": output, "bytes": written }));
            } else {
                println!("downloaded {written} bytes to {}", output.display());
            }
            Ok(())
        }
        Err(e) => {
            drop(file);
            let _ = std::fs::remove_file(output);
            Err(e.context(format!("removed the partial file {}", output.display())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guess_mime_covers_supported_kinds() {
        fn p(n: &str) -> &Path {
            Path::new(n)
        }
        assert_eq!(guess_mime(p("a.pdf")), "application/pdf");
        assert_eq!(guess_mime(p("a.DOCX")), "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
        assert_eq!(guess_mime(p("a.html")), "text/html");
        assert_eq!(guess_mime(p("a.md")), "text/markdown");
        assert_eq!(guess_mime(p("a.png")), "image/png");
        assert_eq!(guess_mime(p("a.JPG")), "image/jpeg");
        assert_eq!(guess_mime(p("a.heic")), "image/heic");
        assert_eq!(guess_mime(p("a.rs")), "application/octet-stream");
        assert_eq!(guess_mime(p("noext")), "application/octet-stream");
    }

    #[test]
    fn clean_name_bounds_and_controls() {
        assert_eq!(clean_name("  notes  ").unwrap(), "notes");
        assert!(clean_name("   ").is_err());
        assert!(clean_name(&"x".repeat(200)).is_ok());
        assert!(clean_name(&"x".repeat(201)).is_err());
        assert!(clean_name("a\u{1b}b").is_err());
        assert!(clean_name("a\nb").is_err());
        assert!(clean_name("a\tb").is_err());
    }

    #[test]
    fn clean_file_name_rejects_header_breakers() {
        assert!(clean_file_name("a\"b").is_err());
        assert!(clean_file_name(".").is_err());
        assert!(clean_file_name("..").is_err());
        assert!(clean_file_name("a\rb").is_err());
        assert_eq!(clean_file_name("report final.pdf").unwrap(), "report final.pdf");
    }

    #[test]
    fn clean_mime_simple_type_subtype() {
        assert_eq!(clean_mime(" Text/Markdown ").unwrap(), "text/markdown");
        assert_eq!(clean_mime("application/vnd.openxmlformats-officedocument.wordprocessingml.document").unwrap(), "application/vnd.openxmlformats-officedocument.wordprocessingml.document");
        for bad in ["text", "/plain", "text/", "text/plain; charset=utf-8", "text/pl ain", "text/plain\r\nX: 1", ""] {
            assert!(clean_mime(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn description_bound() {
        assert!(check_description(&"x".repeat(2000)).is_ok());
        assert!(check_description(&"x".repeat(2001)).is_err());
    }

    #[test]
    fn multipart_has_exactly_one_file_field_and_safe_headers() {
        let kb = Uuid::nil();
        let (ct, body) = multipart_body(Some(kb), "a.txt", "text/plain", b"hello");
        assert!(ct.starts_with("multipart/form-data; boundary=harness-cli-"));
        let boundary = ct.strip_prefix("multipart/form-data; boundary=").unwrap();
        let text = String::from_utf8(body).unwrap();
        assert_eq!(text.matches("name=\"file\"").count(), 1);
        assert_eq!(text.matches("name=\"knowledge_id\"").count(), 1);
        assert!(text.contains(&format!("name=\"knowledge_id\"\r\n\r\n{kb}\r\n")));
        assert!(text.contains("filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\nhello\r\n"));
        assert!(text.ends_with(&format!("--{boundary}--\r\n")));
        // Without a knowledge base the form has only the file field.
        let (_, body) = multipart_body(None, "a.txt", "text/plain", b"hi");
        let text = String::from_utf8(body).unwrap();
        assert!(!text.contains("knowledge_id"));
    }

    #[test]
    fn query_encodes_in_stable_order() {
        assert_eq!(query("/v1/files", &[("limit", None), ("before", None), ("kind", None)]), "/v1/files");
        assert_eq!(
            query("/v1/files", &[("limit", Some("5".into())), ("before", Some("2026-01-01T00:00:00Z".into())), ("kind", Some("document".into()))]),
            "/v1/files?limit=5&before=2026-01-01T00%3A00%3A00Z&kind=document"
        );
    }

    #[test]
    fn disabled_maps_only_plain_not_found() {
        let e = anyhow::anyhow!("not found (404 Not Found)");
        assert_eq!(format!("{:#}", disabled(e, false)), DISABLED);
        let e = anyhow::anyhow!("not found (404 Not Found)");
        assert!(format!("{:#}", disabled(e, true)).starts_with("not found (or files and knowledge bases are disabled"));
        let e = anyhow::anyhow!("no Burrow user has that email (400 Bad Request)");
        assert_eq!(format!("{:#}", disabled(e, false)), "no Burrow user has that email (400 Bad Request)");
    }

    #[test]
    fn esc_controls() {
        assert_eq!(esc("a\nb\tc"), "a\nb\tc");
        assert_eq!(esc("\u{1b}]52;c;YQ==\u{7}"), "\\u{1b}]52;c;YQ==\\u{7}");
        assert_eq!(esc("\u{9b}31m\u{7f}"), "\\u{9b}31m\\u{7f}");
    }

    #[test]
    fn clap_parses_all_subcommands() {
        use clap::Parser;
        #[derive(Parser)]
        struct CliF {
            #[command(subcommand)]
            cmd: File,
        }
        #[derive(Parser)]
        struct CliK {
            #[command(subcommand)]
            cmd: Knowledge,
        }
        let id = "00000000-0000-4000-8000-000000000001";
        assert!(CliF::try_parse_from(["x", "list", "--limit", "5", "--kind", "document"]).is_ok());
        assert!(CliF::try_parse_from(["x", "list", "--limit", "0"]).is_err());
        assert!(CliF::try_parse_from(["x", "list", "--kind", "file"]).is_err());
        assert!(CliF::try_parse_from(["x", "get", id]).is_ok());
        assert!(CliF::try_parse_from(["x", "get", "not-a-uuid"]).is_err());
        assert!(CliF::try_parse_from(["x", "upload", "a.txt", "--knowledge", id, "--max-bytes", "1000"]).is_ok());
        assert!(CliF::try_parse_from(["x", "download", id]).is_err());
        assert!(CliF::try_parse_from(["x", "download", id, "--output", "out.bin"]).is_ok());
        assert!(CliF::try_parse_from(["x", "delete", id, "--yes"]).is_ok());
        assert!(CliK::try_parse_from(["x", "create", "--name", "Docs"]).is_ok());
        assert!(CliK::try_parse_from(["x", "update", id, "--description", "d"]).is_ok());
        assert!(CliK::try_parse_from(["x", "delete", id, "--delete-files", "--yes"]).is_ok());
        assert!(CliK::try_parse_from(["x", "add-file", id, id]).is_ok());
        assert!(CliK::try_parse_from(["x", "share", id, "--email", "a@b.c"]).is_ok());
        assert!(CliK::try_parse_from(["x", "unshare", id, id, "--yes"]).is_ok());
        assert!(CliK::try_parse_from(["x", "search", id, "--query", "q", "--limit", "10"]).is_ok());
        assert!(CliK::try_parse_from(["x", "search", id, "--query", "q", "--limit", "51"]).is_err());
    }
}
