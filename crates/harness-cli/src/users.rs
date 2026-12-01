//! `burrow user …` (admin) and `burrow passwd`.

use anyhow::bail;
use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::Client;

#[derive(Subcommand)]
pub enum UserCmd {
    /// List users with last sign-in and 30-day usage
    List {
        #[arg(short, long)]
        search: Option<String>,
    },
    /// Create a user (prints a generated password once unless --password is given)
    Add {
        email: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "user", value_parser = ["user", "admin"])]
        role: String,
        /// Initial password (at least 10 characters); omit to generate one
        #[arg(long)]
        password: Option<String>,
        /// Do not make them change the password at the next sign-in
        #[arg(long)]
        no_force_change: bool,
    },
    /// Change a user's role
    SetRole {
        email: String,
        #[arg(value_parser = ["user", "admin", "pending"])]
        role: String,
    },
    /// Set a new password (generated unless --password is given); signs them out
    ResetPassword {
        email: String,
        #[arg(long)]
        password: Option<String>,
        #[arg(long)]
        no_force_change: bool,
    },
    /// Disable a user and sign them out everywhere
    Disable { email: String },
    /// Enable a disabled user
    Enable { email: String },
    /// Delete a user, their chats and sandbox
    #[command(name = "delete", alias = "rm")]
    Rm {
        email: String,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
    },
}

pub(crate) async fn find(c: &Client, email: &str) -> anyhow::Result<Value> {
    let want = email.trim().to_lowercase();
    let list = c.get(&format!("/v1/admin/users?q={}", crate::urlencode(&want))).await?;
    match list["data"].as_array().and_then(|a| a.iter().find(|u| u["email"] == json!(want))) {
        Some(u) => Ok(u.clone()),
        None => Err(crate::output::not_found(format!("no user with email {want}"))),
    }
}

fn shown_once(password: &Value) {
    if let Some(p) = password.as_str() {
        println!("{p}");
        eprintln!("Generated password, shown once. Give it to the user privately.");
    }
}

pub async fn run(c: &Client, cmd: UserCmd) -> anyhow::Result<()> {
    match cmd {
        UserCmd::List { search } => {
            let path = match search {
                Some(q) => format!("/v1/admin/users?q={}", crate::urlencode(&q)),
                None => "/v1/admin/users".into(),
            };
            let list = c.get(&path).await?;
            println!("{:<32} {:<20} {:<7} {:<9} {:<16} {:>8}", "EMAIL", "NAME", "ROLE", "STATUS", "LAST LOGIN", "MSGS 30D");
            for u in list["data"].as_array().cloned().unwrap_or_default() {
                let status = if u["disabled"] == json!(true) {
                    "disabled"
                } else if u["placeholder"] == json!(true) {
                    "imported"
                } else if u["must_change_password"] == json!(true) {
                    "temp-pw"
                } else {
                    "active"
                };
                let last = u["last_login_at"].as_str().and_then(|s| s.get(..16)).map(|s| s.replace('T', " "));
                println!(
                    "{:<32} {:<20} {:<7} {:<9} {:<16} {:>8}",
                    crate::s(&u["email"]),
                    crate::s(&u["name"]).chars().take(20).collect::<String>(),
                    crate::s(&u["role"]),
                    status,
                    last.as_deref().unwrap_or("never"),
                    u["messages_30d"].as_i64().unwrap_or(0)
                );
            }
            Ok(())
        }
        UserCmd::Add { email, name, role, password, no_force_change } => {
            let r = c
                .post(
                    "/v1/admin/users",
                    &json!({ "email": email, "name": name, "role": role, "password": password, "must_change_password": !no_force_change }),
                )
                .await?;
            crate::output::done(format!("created {} ({})", crate::s(&r["user"]["email"]), crate::s(&r["user"]["role"])));
            shown_once(&r["password"]);
            Ok(())
        }
        UserCmd::SetRole { email, role } => {
            let u = find(c, &email).await?;
            c.call(Method::PATCH, &format!("/v1/admin/users/{}", crate::s(&u["id"])), Some(&json!({ "role": role }))).await?;
            println!("{} is now {role}", crate::s(&u["email"]));
            Ok(())
        }
        UserCmd::ResetPassword { email, password, no_force_change } => {
            let u = find(c, &email).await?;
            let r = c
                .post(
                    &format!("/v1/admin/users/{}/password", crate::s(&u["id"])),
                    &json!({ "password": password, "must_change_password": !no_force_change }),
                )
                .await?;
            eprintln!("password reset for {}; their devices were signed out", crate::s(&u["email"]));
            shown_once(&r["password"]);
            Ok(())
        }
        UserCmd::Disable { email } => set_disabled(c, &email, true).await,
        UserCmd::Enable { email } => set_disabled(c, &email, false).await,
        UserCmd::Rm { email, yes } => {
            let u = find(c, &email).await?;
            if !yes {
                let answer = crate::prompt(&format!("Delete {} and all their chats? Type the email to confirm", crate::s(&u["email"])), None)?;
                if answer.trim().to_lowercase() != crate::s(&u["email"]) {
                    bail!("not confirmed");
                }
            }
            c.delete(&format!("/v1/admin/users/{}", crate::s(&u["id"])), None).await?;
            crate::output::done(format!("deleted {}", crate::s(&u["email"])));
            Ok(())
        }
    }
}

async fn set_disabled(c: &Client, email: &str, disabled: bool) -> anyhow::Result<()> {
    let u = find(c, email).await?;
    c.call(Method::PATCH, &format!("/v1/admin/users/{}", crate::s(&u["id"])), Some(&json!({ "disabled": disabled }))).await?;
    println!("{} {}", crate::s(&u["email"]), if disabled { "disabled and signed out" } else { "enabled" });
    Ok(())
}

/// Change your own password (also clears a temporary one set by an admin).
pub async fn passwd(c: &Client) -> anyhow::Result<()> {
    let current = rpassword::prompt_password("Current password: ")?;
    let new = rpassword::prompt_password("New password (at least 10 characters): ")?;
    if new.len() < 10 {
        bail!("the new password needs at least 10 characters");
    }
    if rpassword::prompt_password("New password again: ")? != new {
        bail!("the passwords do not match");
    }
    c.post("/v1/me/password", &json!({ "current": current, "new": new })).await?;
    println!("password changed; your other devices were signed out");
    Ok(())
}
