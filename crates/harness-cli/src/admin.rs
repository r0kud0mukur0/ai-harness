//! `burrow admin`: people, invites, groups, grants, audit, usage, sign-in
//! policy and server-wide automation controls. Admin accounts only.

use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::Client;
use crate::output;
use crate::{access, autonomy, s, users};

#[derive(Subcommand)]
pub enum AdminCmd {
    /// People on this server: list, add, roles, passwords, disable and delete.
    #[command(subcommand)]
    User(users::UserCmd),
    /// Invite codes for new accounts.
    #[command(subcommand)]
    Invite(InviteCmd),
    /// Groups of people for sharing.
    #[command(subcommand)]
    Group(access::GroupCmd),
    /// Access grants on knowledge bases and other resources.
    #[command(subcommand)]
    Grant(access::GrantCmd),
    /// The audit log of admin and sharing actions.
    #[command(subcommand)]
    Audit(access::AuditCmd),
    /// Usage over the last days: people, chats, messages and tokens.
    Stats {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(i32).range(1..=365))]
        days: i32,
    },
    /// Who may sign in with Google, and what happens to new Google accounts.
    #[command(subcommand)]
    Auth(AuthCmd),
    /// Pause, resume or stop background work for everyone, and per-person limits.
    #[command(subcommand)]
    Automation(AutomationCmd),
}

#[derive(Subcommand)]
pub enum InviteCmd {
    /// List invite codes and whether they were used.
    #[command(alias = "ls")]
    List,
    /// Create an invite code (printed once).
    Create {
        #[arg(long, default_value = "user", value_parser = ["user", "admin"])]
        role: String,
        /// Only this email address can use it
        #[arg(long)]
        email: Option<String>,
        /// Days until it expires
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
}

#[derive(Subcommand)]
pub enum AuthCmd {
    /// Show the Google sign-in policy.
    Get,
    /// Change the Google sign-in policy; options you leave out stay as they are.
    Set {
        /// New Google accounts: invite (an invite is required), pending (an admin approves) or user
        #[arg(long, value_parser = ["invite", "pending", "user"])]
        signup: Option<String>,
        /// Allowed email domain (repeat; replaces the list)
        #[arg(long = "domain")]
        domains: Vec<String>,
        /// Always-allowed email address (repeat; replaces the list)
        #[arg(long = "email")]
        emails: Vec<String>,
        /// Allow any domain
        #[arg(long, conflicts_with = "domains")]
        clear_domains: bool,
        /// Remove every always-allowed address
        #[arg(long, conflicts_with = "emails")]
        clear_emails: bool,
    },
}

#[derive(Subcommand)]
pub enum AutomationCmd {
    /// Pause background work for everyone.
    Pause,
    /// Resume background work for everyone.
    Resume,
    /// Stop every running reply and sandbox on the server.
    StopAll {
        #[arg(long)]
        yes: bool,
    },
    /// Show one person's automation usage and limits (email or id).
    Status { user: String },
    /// Change one person's automation limits (email or id).
    Budget {
        user: String,
        #[command(flatten)]
        fields: autonomy::BudgetFields,
    },
}

async fn user_id(c: &Client, user: &str) -> anyhow::Result<uuid::Uuid> {
    if let Ok(id) = uuid::Uuid::parse_str(user.trim()) {
        return Ok(id);
    }
    let u = users::find(c, user).await?;
    Ok(uuid::Uuid::parse_str(&s(&u["id"]))?)
}

pub async fn run(c: &Client, cmd: AdminCmd) -> anyhow::Result<()> {
    let json_out = output::json();
    match cmd {
        AdminCmd::User(u) => users::run(c, u).await,
        AdminCmd::Group(command) => access::run_group(c, access::GroupArgs { command }, json_out).await,
        AdminCmd::Grant(command) => access::run_grant(c, access::GrantArgs { command }, json_out).await,
        AdminCmd::Audit(command) => access::run_audit(c, access::AuditArgs { command }, json_out).await,
        AdminCmd::Invite(InviteCmd::List) => {
            let v = c.get("/v1/admin/invites").await?;
            if json_out {
                output::print_json(&v);
                return Ok(());
            }
            let rows: Vec<Vec<String>> = v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|i| {
                    let state = if !i["used_at"].is_null() {
                        format!("used {}", output::cell(&i["used_at"]))
                    } else if i["expires_at"].as_str().is_some_and(|e| e < now_iso().as_str()) {
                        "expired".into()
                    } else {
                        "open".into()
                    };
                    vec![crate::short(&s(&i["id"])).to_string(), s(&i["role"]), output::cell(&i["email"]), output::cell(&i["created_at"]), output::cell(&i["expires_at"]), state]
                })
                .collect();
            output::table(&["ID", "ROLE", "EMAIL", "CREATED", "EXPIRES", "STATE"], rows);
            Ok(())
        }
        AdminCmd::Invite(InviteCmd::Create { role, email, days }) => invite(c, role, email, days).await,
        AdminCmd::Stats { days } => {
            let v = c.get(&format!("/v1/admin/stats?days={days}")).await?;
            if json_out {
                output::print_json(&v);
                return Ok(());
            }
            let t = &v["totals"];
            output::kv_pairs(&[
                ("Period", format!("last {} days", s(&v["days"]))),
                ("People", format!("{} ({} active)", s(&t["users"]), s(&t["active_users"]))),
                ("Chats", s(&t["conversations"])),
                ("Messages", s(&t["messages"])),
                ("Tokens in", s(&t["prompt_tokens"])),
                ("Tokens out", s(&t["completion_tokens"])),
                ("Failed replies", s(&t["failed_runs"])),
            ]);
            println!();
            let rows: Vec<Vec<String>> = v["users"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|u| vec![s(&u["email"]), s(&u["conversations"]), s(&u["messages"]), s(&u["prompt_tokens"]), s(&u["completion_tokens"]), output::cell(&u["last_message_at"])])
                .collect();
            output::table(&["EMAIL", "CHATS", "MESSAGES", "TOKENS IN", "TOKENS OUT", "LAST MESSAGE"], rows);
            Ok(())
        }
        AdminCmd::Auth(AuthCmd::Get) => {
            let v = c.get("/v1/admin/settings/auth").await?;
            if json_out {
                output::print_json(&v);
                return Ok(());
            }
            auth_kv(&v);
            Ok(())
        }
        AdminCmd::Auth(AuthCmd::Set { signup, domains, emails, clear_domains, clear_emails }) => {
            if signup.is_none() && domains.is_empty() && emails.is_empty() && !clear_domains && !clear_emails {
                return Err(output::usage("nothing to change: give --signup, --domain, --email, --clear-domains or --clear-emails"));
            }
            let cur = c.get("/v1/admin/settings/auth").await?;
            let mut body = json!({
                "google_allowed_domains": cur["google_allowed_domains"],
                "google_allowed_emails": cur["google_allowed_emails"],
                "google_signup": cur["google_signup"],
            });
            if let Some(sg) = signup {
                body["google_signup"] = json!(sg);
            }
            if clear_domains {
                body["google_allowed_domains"] = json!([]);
            } else if !domains.is_empty() {
                body["google_allowed_domains"] = json!(domains);
            }
            if clear_emails {
                body["google_allowed_emails"] = json!([]);
            } else if !emails.is_empty() {
                body["google_allowed_emails"] = json!(emails);
            }
            let v = c.call(Method::PUT, "/v1/admin/settings/auth", Some(&body)).await?;
            if json_out {
                output::print_json(&v);
            } else {
                auth_kv(&v);
                output::done("Sign-in policy saved.");
            }
            Ok(())
        }
        AdminCmd::Automation(a) => {
            let cmd = match a {
                AutomationCmd::Pause => autonomy::Autonomy::Pause { global: true },
                AutomationCmd::Resume => autonomy::Autonomy::Resume { global: true },
                AutomationCmd::StopAll { yes } => autonomy::Autonomy::Kill { yes, global: true },
                AutomationCmd::Status { user } => autonomy::Autonomy::UserStatus { id: user_id(c, &user).await? },
                AutomationCmd::Budget { user, fields } => autonomy::Autonomy::UserBudget { id: user_id(c, &user).await?, fields },
            };
            autonomy::run(c, autonomy::Command::Autonomy { command: cmd }, json_out).await
        }
    }
}

fn auth_kv(v: &Value) {
    let list = |x: &Value| {
        let a = output::cell(x);
        if a.is_empty() { "(any)".to_string() } else { a }
    };
    output::kv_pairs(&[
        ("Google sign-in", if v["google_configured"] == json!(false) { "not configured on this server".into() } else { "available".into() }),
        ("New Google accounts", s(&v["google_signup"])),
        ("Allowed domains", list(&v["google_allowed_domains"])),
        ("Always-allowed emails", { let e = output::cell(&v["google_allowed_emails"]); if e.is_empty() { "(none)".into() } else { e } }),
    ]);
}

fn now_iso() -> String {
    // Seconds since the epoch to an ISO date-time, without a time crate.
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub async fn invite(c: &Client, role: String, email: Option<String>, days: u32) -> anyhow::Result<()> {
    let r = c.post("/v1/admin/invites", &json!({ "role": role, "email": email, "days": days })).await?;
    if output::json() {
        output::print_json(&r);
        return Ok(());
    }
    println!("{}", s(&r["code"]));
    output::done(format!("{role} invite, expires {}", output::cell(&r["invite"]["expires_at"])));
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn now_iso_is_a_timestamp() {
        let n = super::now_iso();
        assert_eq!(n.len(), 19);
        assert!(n.starts_with("20"));
        assert_eq!(&n[10..11], "T");
    }
}
