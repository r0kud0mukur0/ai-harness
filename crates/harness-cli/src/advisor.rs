//! Advisor commands: opt-in settings, the chosen review model, and bounded
//! read-only second opinions on a message. Advice goes to stdout; attribution
//! and status go to stderr (see docs/knowledge/CLIENTS.md).

use anyhow::{Context, bail};
use clap::Subcommand;
use reqwest::Method;
use serde_json::{Value, json};

use crate::client::Client;
use crate::lifeos::Body;
use crate::terminal::{DIM, RESET};

#[derive(Subcommand)]
pub enum Advisor {
    /// Show advisor settings (off until you opt in and choose a model).
    Settings,
    /// Change advisor settings. JSON body keys: enabled, model (null clears), max_tokens, max_reviews_per_day.
    Configure {
        #[command(flatten)]
        input: Body,
        /// Turn the advisor on.
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// Turn the advisor off.
        #[arg(long)]
        disable: bool,
        /// Advisor model id (must be one of `harness-cli advisor models`).
        #[arg(long, conflicts_with = "clear_model")]
        model: Option<String>,
        /// Clear the chosen model.
        #[arg(long)]
        clear_model: bool,
        /// Output token cap per review (256-8192).
        #[arg(long)]
        max_tokens: Option<i64>,
        /// Reviews allowed per day (1-200).
        #[arg(long)]
        max_reviews_per_day: Option<i64>,
    },
    /// List the discovered models the advisor can be.
    Models,
    /// Ask the advisor for a bounded second opinion on a message.
    Review {
        /// Message id (see the ids in `harness-cli advisor list` responses).
        message_id: String,
    },
    /// List past reviews (optionally for one message or conversation).
    List {
        #[arg(long)]
        message_id: Option<String>,
        #[arg(long)]
        conversation_id: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=200))]
        limit: u16,
    },
    /// Show one review.
    Get { id: String },
}

/// Merge the explicit flags into the JSON body (flags win).
fn configure_body(mut b: Value, enable: bool, disable: bool, model: &Option<String>, clear_model: bool, max_tokens: Option<i64>, max_reviews_per_day: Option<i64>) -> anyhow::Result<Value> {
    if enable {
        b["enabled"] = json!(true);
    }
    if disable {
        b["enabled"] = json!(false);
    }
    if let Some(m) = model {
        if m.trim().is_empty() {
            bail!("--model must not be empty");
        }
        b["model"] = json!(m);
    }
    if clear_model {
        b["model"] = Value::Null;
    }
    if let Some(t) = max_tokens {
        b["max_tokens"] = json!(t);
    }
    if let Some(n) = max_reviews_per_day {
        b["max_reviews_per_day"] = json!(n);
    }
    if b.as_object().is_none_or(|o| o.is_empty()) {
        bail!("nothing to change: pass flags or a JSON body; see --help");
    }
    Ok(b)
}

fn segment(id: &str) -> anyhow::Result<String> {
    if id.is_empty() || matches!(id, "." | "..") {
        bail!("identifier must not be empty, . or ..");
    }
    Ok(crate::urlencode(id))
}

fn attribution(r: &Value) -> String {
    let reviewed = &r["reviewed"];
    format!(
        "advisor ({}), opinion only — nothing was applied or remembered · reviewed message {} (run {})",
        r["model"].as_str().unwrap_or("unknown model"),
        reviewed["message_id"].as_str().unwrap_or("?"),
        reviewed["run_id"].as_str().unwrap_or("none"),
    )
}

fn print_review(r: &Value) {
    if r["status"].as_str() == Some("done") {
        println!("{}", r["advice"].as_str().unwrap_or(""));
        eprintln!("{DIM}{}{RESET}", attribution(r));
    } else {
        eprintln!("review {}: {}", r["status"].as_str().unwrap_or("failed"), r["error"].as_str().unwrap_or("unknown error"));
    }
}

pub async fn run(c: &Client, command: Advisor, machine: bool) -> anyhow::Result<()> {
    match command {
        Advisor::Settings => {
            let r = c.get("/v1/advisor/settings").await?;
            if machine {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&r)?);
            }
        }
        Advisor::Configure { input, enable, disable, model, clear_model, max_tokens, max_reviews_per_day } => {
            let b = configure_body(input.read()?, enable, disable, &model, clear_model, max_tokens, max_reviews_per_day)?;
            let r = c.call(Method::PATCH, "/v1/advisor/settings", Some(&b)).await?;
            if machine {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                let on = r["enabled"].as_bool() == Some(true);
                let model = r["model"].as_str().unwrap_or("(none chosen)");
                eprintln!("advisor {} · model {model}", if on { "on" } else { "off" });
            }
        }
        Advisor::Models => {
            let r = c.get("/v1/advisor/models").await?;
            if machine {
                println!("{}", serde_json::to_string(&r)?);
                return Ok(());
            }
            let current = r["current"].as_str().unwrap_or("");
            for m in r["data"].as_array().cloned().unwrap_or_default() {
                let id = m.as_str().context("server returned an invalid model list")?;
                println!("{}{id}", if id == current { "* " } else { "  " });
            }
            if r["enabled"].as_bool() != Some(true) {
                eprintln!("{DIM}(advisor is off: harness-cli advisor configure --enable --model ID){RESET}");
            }
        }
        Advisor::Review { message_id } => {
            let r = c.post("/v1/advisor/reviews", &json!({ "message_id": message_id })).await?;
            if machine {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                print_review(&r);
            }
        }
        Advisor::List { message_id, conversation_id, limit } => {
            let mut path = format!("/v1/advisor/reviews?limit={limit}");
            if let Some(m) = message_id {
                path.push_str(&format!("&message_id={}", segment(&m)?));
            }
            if let Some(cv) = conversation_id {
                path.push_str(&format!("&conversation_id={}", segment(&cv)?));
            }
            let r = c.get(&path).await?;
            if machine {
                println!("{}", serde_json::to_string(&r)?);
                return Ok(());
            }
            for rev in r["data"].as_array().cloned().unwrap_or_default() {
                let status = rev["status"].as_str().unwrap_or("?");
                let when = rev["created_at"].as_str().unwrap_or("").get(..16).unwrap_or("").replace('T', " ");
                let id = rev["id"].as_str().unwrap_or("");
                let model = rev["model"].as_str().unwrap_or("?");
                let preview: String = rev["advice"].as_str().unwrap_or(rev["error"].as_str().unwrap_or("")).chars().take(80).collect();
                println!("{id}  {when}  {status}  {model}  {preview}");
            }
        }
        Advisor::Get { id } => {
            let r = c.get(&format!("/v1/advisor/reviews/{}", segment(&id)?)).await?;
            if machine {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                print_review(&r);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_merge_into_body_and_win() {
        let base: Value = serde_json::from_str(r#"{"enabled":false,"max_tokens":1000}"#).unwrap();
        let b = configure_body(base, true, false, &Some("m1".into()), false, Some(1024), None).unwrap();
        assert_eq!(b["enabled"], json!(true));
        assert_eq!(b["model"], json!("m1"));
        assert_eq!(b["max_tokens"], json!(1024));
    }

    #[test]
    fn clear_model_sends_null_and_empty_change_fails() {
        let b = configure_body(json!({}), false, false, &None, true, None, None).unwrap();
        assert_eq!(b["model"], Value::Null);
        assert!(configure_body(json!({}), false, false, &None, false, None, None).is_err());
        assert!(configure_body(json!({}), false, false, &Some("  ".into()), false, None, None).is_err());
    }
}
