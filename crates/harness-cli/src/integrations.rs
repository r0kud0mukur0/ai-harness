//! Integrations: connectors (MCP servers), approvals, secrets and the
//! sandbox network rules.

use std::io::{IsTerminal, Read};

use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::Client;
use crate::output::{self, emit};
use crate::{chats, mcp, resolve, s};

#[derive(Subcommand)]
pub enum ConnectorCmd {
    /// List your connectors and the ones shared with everyone.
    #[command(alias = "ls")]
    List,
    /// Show one connector (id, prefix or name).
    Get {
        connector: String,
        /// Also show its URL or command (owner or admin only)
        #[arg(long)]
        configuration: bool,
    },
    /// Add a connector from the catalog (--from-catalog) or by URL or command.
    #[command(alias = "create")]
    Add {
        /// Catalog id from `burrow connector catalog`, e.g. linear
        #[arg(long, conflicts_with_all = ["url", "command", "body", "body_file"])]
        from_catalog: Option<String>,
        /// Name: lowercase letters, digits and _ (default: the catalog id)
        #[arg(long)]
        name: Option<String>,
        /// HTTPS address of a remote connector
        #[arg(long, conflicts_with = "command")]
        url: Option<String>,
        /// Command that starts a local connector in your sandbox
        #[arg(long)]
        command: Option<String>,
        /// Request header NAME=VALUE; values must reference a saved secret: {{secret:NAME}}
        #[arg(long = "header", value_name = "NAME=VALUE")]
        headers: Vec<String>,
        /// Saved secret holding the catalog connector's API key (see `burrow secret list`)
        #[arg(long)]
        secret: Option<String>,
        /// Admins: add it for everyone
        #[arg(long)]
        global: bool,
        #[command(flatten)]
        input: mcp::Body,
    },
    /// Turn a connector on or off.
    Update {
        connector: String,
        #[arg(long, action = clap::ArgAction::Set, required = true)]
        enabled: Option<bool>,
    },
    /// Turn a connector on.
    Enable { connector: String },
    /// Turn a connector off without removing it.
    Disable { connector: String },
    /// Reconnect and reload a connector's tools.
    Refresh { connector: String },
    /// Remove a connector.
    #[command(alias = "rm")]
    Delete {
        connector: String,
        #[arg(long)]
        yes: bool,
    },
    /// Browse connectors you can add, optionally filtered by a word.
    Catalog { query: Option<String> },
    /// Sign in to a connector's account: prints the page to open in a browser.
    Signin { connector: String },
    /// Sign out of a connector's account.
    Signout {
        connector: String,
        #[arg(long)]
        yes: bool,
    },
    /// Which projects can use a connector: show it, or set --all / --project.
    Scope {
        connector: String,
        /// Every project
        #[arg(long, conflicts_with = "project")]
        all: bool,
        /// Only these projects (id, prefix or name; repeat for more)
        #[arg(long)]
        project: Vec<String>,
    },
    /// Background tasks started by connectors.
    #[command(subcommand)]
    Task(mcp::Task),
    /// Questions connectors are waiting for you to answer.
    #[command(subcommand, alias = "elicitation")]
    Question(mcp::Elicitation),
    /// Skills a connector offers.
    #[command(subcommand)]
    Skill(mcp::Skill),
}

#[derive(Subcommand)]
pub enum ApprovalCmd {
    /// List tool actions waiting for your approval.
    #[command(alias = "ls")]
    List,
    /// Allow one waiting action (id or prefix).
    Approve { approval: String },
    /// Refuse one waiting action (id or prefix).
    Deny { approval: String },
}

#[derive(Subcommand)]
pub enum SecretCmd {
    /// List your saved secrets (names and allowed hosts only, never values).
    #[command(alias = "ls")]
    List,
    /// Save or replace a secret; asks for the value without echoing it.
    Set {
        /// Letters, digits and _ (at most 64)
        name: String,
        /// Host the secret may be sent to (repeat; at least one)
        #[arg(long = "host", required = true)]
        hosts: Vec<String>,
        /// Read the value from stdin instead of asking
        #[arg(long)]
        value_stdin: bool,
    },
    /// Delete a secret.
    #[command(alias = "rm")]
    Delete {
        name: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum SandboxCmd {
    /// Show whether your sandbox, network rules and secrets are available.
    Status,
    /// Which websites your sandbox may reach.
    #[command(subcommand)]
    Rule(RuleCmd),
    /// Recent network requests from your sandbox, newest first.
    Log {
        #[arg(short = 'n', long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
    },
}

#[derive(Subcommand)]
pub enum RuleCmd {
    /// List network rules (yours and the server's).
    #[command(alias = "ls")]
    List,
    /// Allow or block a host pattern, e.g. api.github.com or *.example.com.
    Add {
        pattern: String,
        #[arg(value_parser = ["allow", "deny"])]
        action: String,
        /// Admins: apply to everyone
        #[arg(long)]
        global: bool,
    },
    /// Delete a rule (id, prefix or pattern).
    #[command(alias = "rm")]
    Delete {
        rule: String,
        #[arg(long)]
        yes: bool,
    },
}

async fn connector_id(c: &Client, input: &str) -> anyhow::Result<uuid::Uuid> {
    resolve::uuid(c, &resolve::CONNECTOR, input).await
}

/// Run an `mcp` command with the shared output rules.
async fn mcp_run(c: &Client, cmd: mcp::Command) -> anyhow::Result<()> {
    mcp::run(c, cmd, output::json()).await.map_err(|e| {
        let (code, _) = output::classify(&e);
        let msg = mcp::terminal_safe(&format!("{e:#}"));
        match code {
            output::EXIT_NOT_FOUND => output::not_found(msg),
            output::EXIT_AUTH => output::err(output::Kind::NotSignedIn, msg),
            output::EXIT_PERMISSION => output::err(output::Kind::Permission, msg),
            output::EXIT_NETWORK => output::err(output::Kind::Network, msg),
            _ => anyhow::anyhow!("{msg}"),
        }
    })
}

pub async fn connector(c: &Client, cmd: ConnectorCmd) -> anyhow::Result<()> {
    use mcp::{Command as M, Server};
    match cmd {
        ConnectorCmd::List => mcp_run(c, M::Server(Server::List)).await,
        ConnectorCmd::Get { connector, configuration } => {
            let id = connector_id(c, &connector).await?;
            mcp_run(c, M::Server(Server::Get { id, configuration })).await
        }
        ConnectorCmd::Add { from_catalog, name, url, command, headers, secret, global, input } => {
            let mut body = if input.body.is_some() || input.body_file.is_some() {
                return mcp_run(c, M::Server(Server::Create { input })).await;
            } else {
                json!({})
            };
            let mut hdrs = serde_json::Map::new();
            for h in headers {
                let (k, v) = h.split_once('=').ok_or_else(|| output::usage(format!("--header {h}: use NAME=VALUE")))?;
                hdrs.insert(k.trim().to_string(), json!(v.trim()));
            }
            if let Some(id) = from_catalog {
                let cat = c.get("/v1/mcp/catalog").await?;
                let entry = cat["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|e| e["id"].as_str() == Some(id.as_str()))
                    .cloned()
                    .ok_or_else(|| output::not_found(format!("no catalog connector {id}; see `burrow connector catalog`")))?;
                body["name"] = json!(name.clone().unwrap_or_else(|| id.clone()));
                body["transport"] = json!("http");
                body["url"] = entry["url"].clone();
                if let Some(header) = entry["auth"].as_str().and_then(|a| a.strip_prefix("key:")) {
                    let secret = secret.ok_or_else(|| {
                        output::usage(format!("{} needs an API key: save it with `burrow secret set NAME --host HOST`, then pass --secret NAME", s(&entry["name"])))
                    })?;
                    hdrs.insert(header.to_string(), json!(format!("{{{{secret:{secret}}}}}")));
                }
            } else {
                body["name"] = json!(name.ok_or_else(|| output::usage("give --name (or --from-catalog ID)"))?);
                match (url, command) {
                    (Some(u), None) => {
                        body["transport"] = json!("http");
                        body["url"] = json!(u);
                    }
                    (None, Some(cmd)) => {
                        body["transport"] = json!("stdio");
                        body["command"] = json!(cmd);
                    }
                    _ => return Err(output::usage("give --url, --command or --from-catalog")),
                }
            }
            if !hdrs.is_empty() {
                body["headers"] = Value::Object(hdrs);
            }
            if global {
                body["scope"] = json!("global");
            }
            let input = mcp::Body { body_file: None, body: Some(body.to_string()) };
            mcp_run(c, M::Server(Server::Create { input })).await
        }
        ConnectorCmd::Update { connector, enabled } => {
            let id = connector_id(c, &connector).await?;
            mcp_run(c, M::Server(if enabled == Some(true) { Server::Enable { id } } else { Server::Disable { id } })).await
        }
        ConnectorCmd::Enable { connector } => {
            let id = connector_id(c, &connector).await?;
            mcp_run(c, M::Server(Server::Enable { id })).await
        }
        ConnectorCmd::Disable { connector } => {
            let id = connector_id(c, &connector).await?;
            mcp_run(c, M::Server(Server::Disable { id })).await
        }
        ConnectorCmd::Refresh { connector } => {
            let id = connector_id(c, &connector).await?;
            mcp_run(c, M::Server(Server::Refresh { id })).await
        }
        ConnectorCmd::Delete { connector, yes } => {
            let id = connector_id(c, &connector).await?;
            chats::confirm(yes, &format!("Remove connector {connector}?"))?;
            c.delete(&format!("/v1/mcp/servers/{id}"), None).await?;
            output::done_or_json(&json!({ "deleted": id }), format!("Removed connector {connector}."));
            Ok(())
        }
        ConnectorCmd::Catalog { query } => {
            let v = c.get("/v1/mcp/catalog").await?;
            let q = query.map(|q| q.to_lowercase());
            let rows: Vec<Value> = v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| q.as_ref().is_none_or(|q| e.to_string().to_lowercase().contains(q)))
                .cloned()
                .collect();
            if output::json() {
                output::print_json(&json!({ "data": rows }));
                return Ok(());
            }
            let table: Vec<Vec<String>> = rows
                .iter()
                .map(|e| {
                    let auth = match e["auth"].as_str().unwrap_or("") {
                        "oauth" => "sign in".to_string(),
                        "none" => "none".to_string(),
                        a if a.starts_with("key:") => "API key".to_string(),
                        a => a.to_string(),
                    };
                    vec![s(&e["id"]), s(&e["name"]), auth, output::truncate(&s(&e["description"]), 60)]
                })
                .collect();
            output::table(&["ID", "NAME", "ACCOUNT", "DESCRIPTION"], table);
            Ok(())
        }
        ConnectorCmd::Signin { connector } => {
            let id = connector_id(c, &connector).await?;
            let v = c.post(&format!("/v1/mcp/servers/{id}/signin"), &json!({})).await?;
            if output::json() {
                output::print_json(&v);
            } else {
                println!("{}", crate::terminal::visible(&s(&v["url"])));
                output::done("Open this page in a browser to finish signing in.");
            }
            Ok(())
        }
        ConnectorCmd::Signout { connector, yes } => {
            let id = connector_id(c, &connector).await?;
            chats::confirm(yes, &format!("Sign out of {connector}?"))?;
            c.delete(&format!("/v1/mcp/servers/{id}/signin"), None).await?;
            output::done_or_json(&json!({ "signed_out": id }), format!("Signed out of {connector}."));
            Ok(())
        }
        ConnectorCmd::Scope { connector, all, project } => {
            let id = connector_id(c, &connector).await?;
            let path = format!("/v1/integration-scopes/mcp/{id}");
            let v = if all || !project.is_empty() {
                let mut ids = Vec::new();
                for p in &project {
                    ids.push(resolve::project(c, p).await?);
                }
                c.call(Method::PUT, &path, Some(&json!({ "all_projects": all, "project_ids": ids }))).await?
            } else {
                c.get(&path).await?
            };
            emit(&v);
            Ok(())
        }
        ConnectorCmd::Task(t) => mcp_run(c, M::Task(t)).await,
        ConnectorCmd::Question(q) => mcp_run(c, M::Elicitation(q)).await,
        ConnectorCmd::Skill(s) => mcp_run(c, M::Skill(s)).await,
    }
}

const APPROVAL: resolve::Source<'static> =
    resolve::Source { what: "approval", path: "/v1/approvals", list_keys: &["data"], id_key: "approval_id", name_keys: &["summary"] };

pub async fn approval(c: &Client, cmd: ApprovalCmd) -> anyhow::Result<()> {
    use mcp::{Approval, Command as M, Decision};
    match cmd {
        ApprovalCmd::List => mcp_run(c, M::Approval(Approval::List)).await,
        ApprovalCmd::Approve { approval } => {
            let id = resolve::uuid(c, &APPROVAL, &approval).await?;
            mcp_run(c, M::Approval(Approval::Answer { id, decision: Decision::Approve })).await
        }
        ApprovalCmd::Deny { approval } => {
            let id = resolve::uuid(c, &APPROVAL, &approval).await?;
            mcp_run(c, M::Approval(Approval::Answer { id, decision: Decision::Deny })).await
        }
    }
}

pub async fn secret(c: &Client, cmd: SecretCmd) -> anyhow::Result<()> {
    match cmd {
        SecretCmd::List => {
            let v = c.get("/v1/me/secrets").await?;
            if output::json() {
                output::print_json(&v);
                return Ok(());
            }
            let rows: Vec<Vec<String>> = v["secrets"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|x| vec![s(&x["name"]), output::cell(&x["hosts"]), output::cell(&x["updated_at"])])
                .collect();
            output::table(&["NAME", "HOSTS", "UPDATED"], rows);
            Ok(())
        }
        SecretCmd::Set { name, hosts, value_stdin } => {
            let value = if value_stdin {
                let mut v = String::new();
                std::io::stdin().take(16 * 1024 + 2).read_to_string(&mut v)?;
                v.trim_end_matches(['\r', '\n']).to_string()
            } else if std::io::stdin().is_terminal() {
                rpassword::prompt_password(format!("Value for {name} (hidden): "))?
            } else {
                return Err(output::usage("pass --value-stdin to read the secret from a pipe"));
            };
            if value.is_empty() {
                return Err(output::usage("the secret value is empty"));
            }
            let v = c.call(Method::PUT, &format!("/v1/me/secrets/{}", crate::urlencode(&name)), Some(&json!({ "value": value, "hosts": hosts }))).await?;
            output::done_or_json(&v, format!("Saved secret {name}. Use it in a connector header as {{{{secret:{name}}}}}."));
            Ok(())
        }
        SecretCmd::Delete { name, yes } => {
            chats::confirm(yes, &format!("Delete secret {name}?"))?;
            c.delete(&format!("/v1/me/secrets/{}", crate::urlencode(&name)), None).await?;
            output::done_or_json(&json!({ "deleted": name }), format!("Deleted secret {name}."));
            Ok(())
        }
    }
}

pub async fn sandbox(c: &Client, cmd: SandboxCmd) -> anyhow::Result<()> {
    match cmd {
        SandboxCmd::Status => {
            let v = c.get("/v1/sandbox").await?;
            if output::json() {
                output::print_json(&v);
                return Ok(());
            }
            let yn = |b: &Value| if b == &json!(true) { "yes".to_string() } else { "no".to_string() };
            output::kv_pairs(&[
                ("Sandbox available", yn(&v["available"])),
                ("Allowed for you", yn(&v["allowed"])),
                ("Network rules", if v["egress"]["enabled"] == json!(true) { format!("on ({})", s(&v["egress"]["mode"])) } else { "off".into() }),
                ("You can add allow rules", yn(&v["egress"]["user_rules"])),
                ("Secrets", if v["secrets"] == json!(true) { "available".into() } else { "not enabled on this server".into() }),
                ("Connectors", yn(&v["mcp"])),
            ]);
            Ok(())
        }
        SandboxCmd::Rule(RuleCmd::List) => {
            let v = c.get("/v1/sandbox/egress/rules").await?;
            if output::json() {
                output::print_json(&v);
                return Ok(());
            }
            let rows: Vec<Vec<String>> = ["mine", "global"]
                .iter()
                .flat_map(|k| v[*k].as_array().cloned().unwrap_or_default())
                .map(|r| vec![crate::short(&s(&r["id"])).to_string(), s(&r["pattern"]), s(&r["action"]), if r["scope"] == "global" { "everyone".into() } else { "you".into() }])
                .collect();
            output::table(&["ID", "PATTERN", "ACTION", "APPLIES TO"], rows);
            output::done(format!("Default for other hosts: {}", s(&v["mode"])));
            Ok(())
        }
        SandboxCmd::Rule(RuleCmd::Add { pattern, action, global }) => {
            let body = json!({ "pattern": pattern, "action": action, "scope": if global { "global" } else { "mine" } });
            let v = c.post("/v1/sandbox/egress/rules", &body).await?;
            output::done_or_json(&v, format!("Added: {action} {}.", s(&v["pattern"])));
            Ok(())
        }
        SandboxCmd::Rule(RuleCmd::Delete { rule, yes }) => {
            let id = resolve::rule(c, &rule).await?;
            chats::confirm(yes, &format!("Delete rule {rule}?"))?;
            c.delete(&format!("/v1/sandbox/egress/rules/{id}"), None).await?;
            output::done_or_json(&json!({ "deleted": id }), format!("Deleted rule {rule}."));
            Ok(())
        }
        SandboxCmd::Log { limit } => {
            let v = c.get(&format!("/v1/sandbox/egress/log?limit={limit}")).await?;
            if output::json() {
                output::print_json(&v);
                return Ok(());
            }
            let rows: Vec<Vec<String>> = v["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| {
                    vec![
                        output::cell(&e["at"]),
                        s(&e["method"]),
                        format!("{}:{}", s(&e["host"]), s(&e["port"])),
                        s(&e["decision"]),
                        output::truncate(&s(&e["reason"]), 40),
                    ]
                })
                .collect();
            output::table(&["TIME", "METHOD", "HOST", "DECISION", "REASON"], rows);
            Ok(())
        }
    }
}
