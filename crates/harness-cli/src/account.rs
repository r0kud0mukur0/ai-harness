//! `burrow account` and `burrow device`: your profile, password, account
//! deletion, custom instructions, Google link, and signed-in devices.

use std::io::{IsTerminal, Read};

use clap::Subcommand;
use serde_json::{Value, json};

use crate::client::Client;
use crate::output::{self, Kind};
use crate::store::{self, Config};
use crate::{chats, context, resolve, s, short, signed_in, users};

#[derive(Subcommand, Debug)]
pub enum AccountCmd {
    /// Show your name, email, role and server.
    #[command(alias = "show")]
    Get,
    /// Change your password (also replaces a temporary one from an admin).
    Password,
    /// Delete your account and everything it owns. This cannot be undone.
    Delete {
        /// Type your account email to confirm
        #[arg(long, value_name = "EMAIL", required = true)]
        confirm: String,
        /// Read the password from stdin instead of asking
        #[arg(long)]
        password_stdin: bool,
    },
    /// Custom instructions added to every chat.
    #[command(subcommand)]
    Instructions(context::Instructions),
    /// Remove the Google sign-in link (you keep signing in with your password).
    GoogleUnlink {
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum DeviceCmd {
    /// List the computers and phones signed in to your account.
    #[command(alias = "ls")]
    List,
    /// Sign a device out (id, prefix or name from `device list`).
    #[command(alias = "rm")]
    Revoke {
        device: String,
        /// Skip the confirmation question
        #[arg(long)]
        yes: bool,
    },
}

pub async fn whoami(cfg: &Config) -> anyhow::Result<()> {
    let c = signed_in(cfg)?;
    let me = c.get("/v1/me").await?;
    if output::json() {
        output::print_json(&json!({ "user": me["user"], "server": c.base }));
        return Ok(());
    }
    let u = &me["user"];
    println!("{} <{}> ({}) on {}", s(&u["name"]), s(&u["email"]), s(&u["role"]), c.base);
    Ok(())
}

pub async fn run(cfg: &mut Config, cmd: AccountCmd) -> anyhow::Result<()> {
    let c = signed_in(cfg)?;
    match cmd {
        AccountCmd::Get => {
            let me = c.get("/v1/me").await?;
            if output::json() {
                output::print_json(&json!({ "user": me["user"], "has_password": me["has_password"], "server": c.base }));
                return Ok(());
            }
            let u = &me["user"];
            let mut pairs = vec![
                ("Name", s(&u["name"])),
                ("Email", s(&u["email"])),
                ("Role", s(&u["role"])),
                ("Server", c.base.clone()),
                ("Password", if me["has_password"] == json!(false) { "not set (Google sign-in only)".into() } else { "set".into() }),
            ];
            if let Some(t) = u["created_at"].as_str() {
                pairs.push(("Member since", output::short_time(t).unwrap_or_else(|| t.to_string())));
            }
            output::kv_pairs(&pairs);
            Ok(())
        }
        AccountCmd::Password => users::passwd(&c).await,
        AccountCmd::Instructions(cmd) => context::instructions(&c, cmd, output::json()).await,
        AccountCmd::GoogleUnlink { yes } => {
            chats::confirm(yes, "Remove the Google sign-in link from your account?")?;
            c.delete("/v1/me/google", None).await?;
            output::done_or_json(&json!({ "google_linked": false }), "Google sign-in removed. Sign in with your email and password.");
            Ok(())
        }
        AccountCmd::Delete { confirm, password_stdin } => delete(cfg, &c, &confirm, password_stdin).await,
    }
}

async fn delete(cfg: &mut Config, c: &Client, confirm: &str, password_stdin: bool) -> anyhow::Result<()> {
    let me = c.get("/v1/me").await?;
    let email = s(&me["user"]["email"]);
    if confirm.trim().to_lowercase() != email.to_lowercase() {
        return Err(output::usage(format!("--confirm must be your account email ({email})")));
    }
    let mut body = json!({ "confirm_email": email });
    if me["has_password"] != json!(false) {
        let password = if password_stdin {
            let mut p = String::new();
            std::io::stdin().take(4096).read_to_string(&mut p)?;
            p.trim_end_matches(['\r', '\n']).to_string()
        } else if std::io::stdin().is_terminal() {
            rpassword::prompt_password("Password (hidden): ")?
        } else {
            return Err(output::usage("deleting the account needs your password: run it in a terminal or pass --password-stdin"));
        };
        body["password"] = json!(password);
    }
    c.delete("/v1/me", Some(&body)).await?;
    store::delete_secret(&store::session_key(&cfg.server()));
    cfg.last_conversation = None;
    cfg.save()?;
    output::done_or_json(&json!({ "deleted": email }), format!("Deleted the account {email} and signed out."));
    Ok(())
}

pub async fn device(cfg: &Config, cmd: DeviceCmd) -> anyhow::Result<()> {
    let c = signed_in(cfg)?;
    match cmd {
        DeviceCmd::List => {
            let v = c.get("/v1/auth/sessions").await?;
            if output::json() {
                output::print_json(&v);
                return Ok(());
            }
            let current = s(&v["current"]);
            let rows: Vec<Vec<String>> = v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| {
                    let id = s(&d["id"]);
                    vec![
                        short(&id).to_string(),
                        s(&d["label"]),
                        output::cell(&d["last_seen_at"]),
                        output::cell(&d["created_at"]),
                        if id == current { "this device".into() } else { String::new() },
                    ]
                })
                .collect();
            output::table(&["ID", "NAME", "LAST SEEN", "SIGNED IN", ""], rows);
            Ok(())
        }
        DeviceCmd::Revoke { device, yes } => {
            let v = c.get("/v1/auth/sessions").await?;
            let items: Vec<&Value> = v["data"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
            let id = if uuid::Uuid::parse_str(device.trim()).is_ok() { device.trim().to_string() } else { resolve::pick(&items, &resolve::DEVICE, &device)? };
            let current = s(&v["current"]) == id;
            let label = items.iter().find(|d| s(&d["id"]) == id).map(|d| s(&d["label"])).unwrap_or_default();
            let q = if current { "Sign out this computer?".to_string() } else { format!("Sign out \"{label}\" ({})?", short(&id)) };
            chats::confirm(yes, &q)?;
            c.delete(&format!("/v1/auth/sessions/{id}"), None).await.map_err(|e| {
                if output::classify(&e).0 == output::EXIT_NOT_FOUND { output::err(Kind::NotFound, format!("no signed-in device {device}")) } else { e }
            })?;
            if current {
                store::delete_secret(&store::session_key(&cfg.server()));
            }
            output::done_or_json(&json!({ "revoked": id }), format!("Signed out {}.", if current { "this computer".to_string() } else { format!("\"{label}\"") }));
            Ok(())
        }
    }
}
