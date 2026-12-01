//! Background review: after a run, look back at the conversation and propose
//! memory and skill updates.
//!
//! One engine call per review, in the engine's lowest priority class: it only
//! starts on an idle engine and gives way the moment someone chats (the call is
//! dropped and retried later). The model gets Hermes's combined review prompt
//! (MIT, Copyright (c) 2025 Nous Research) plus the current memory and the
//! full text of the relevant skills, and answers with a JSON list of
//! operations, which go through the same tools and guards as the agent's own
//! writes. A tainted conversation stages everything for approval.

use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::{RunLearning, changes::Card, conversation_taint, memory, settings, skills, tools};
use crate::{AppState, db, engine::ChatMessage, engine_sched::Priority, store};

const COMBINED_PROMPT: &str = include_str!("prompts/combined_review.txt");

const OUTPUT_CONTRACT: &str = r#"

---
How to answer (this review has no tools): reply with ONLY one JSON object, no prose around it:

{"memory": [{"target": "user" | "memory", "action": "add" | "patch" | "remove", "content": "...", "old_text": "..."}],
 "skills": [{"action": "create", "name": "class-level-name", "category": "...", "description": "Use when <trigger>. <behavior>.", "triggers": ["phrase", "..."], "content": "markdown body: procedure, pitfalls, verification"},
            {"action": "patch", "name": "existing-skill", "old_string": "exact text copied from the skill below", "new_string": "..."},
            {"action": "write_file", "name": "existing-skill", "file_path": "references/topic.md", "file_content": "..."}],
 "summary": "one short sentence, or 'Nothing to save.'"}

Rules for this format:
- The current memory entries and the full text of the relevant skills are shown below. They count as freshly loaded for read-before-write; patch old_string/old_text must be copied exactly from them.
- "patch" on memory edits one span inside one entry (old_text = that span, content = its replacement). "remove" deletes the entry containing old_text.
- Never repeat an entry that already exists. Never delete a skill.
- Empty lists are fine when nothing is worth saving."#;

/// Count the finished turn; review when the counters say so.
pub async fn maybe_review(state: &AppState, rl: &RunLearning) -> anyhow::Result<()> {
    let cfg = &state.learning.cfg;
    let mut tx = db::tenant_tx(&state.db, rl.owner).await?;
    if !settings(&mut tx).await?.review_enabled {
        tx.commit().await?;
        return Ok(());
    }
    let (turns, steps): (i32, i32) = sqlx::query_as(
        "INSERT INTO learning_review_state (conversation_id, owner_id, turns_since, tool_steps_since)
         VALUES ($1, $2, 1, $3)
         ON CONFLICT (conversation_id) DO UPDATE SET
            turns_since = learning_review_state.turns_since + 1,
            tool_steps_since = learning_review_state.tool_steps_since + $3
         RETURNING turns_since, tool_steps_since",
    )
    .bind(rl.conversation_id)
    .bind(rl.owner)
    .bind(rl.tool_steps)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let due = (cfg.review_every_turns > 0 && turns >= cfg.review_every_turns)
        || (cfg.review_every_tool_steps > 0 && steps >= cfg.review_every_tool_steps);
    if due {
        review_conversation(state, rl.owner, rl.conversation_id, false).await?;
    }
    Ok(())
}

/// Clip to `n` chars with an ellipsis.
fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

/// Engine call on the learning class: waits for an idle engine and retries
/// whenever an interactive request preempts it. Gives up after `deadline`.
pub(super) async fn complete_low_priority(state: &AppState, model: &str, messages: &[ChatMessage], max_tokens: u32, deadline: Duration) -> anyhow::Result<String> {
    let expires = Instant::now() + deadline;
    loop {
        let permit = tokio::select! {
            p = state.engine_slots.acquire(Priority::Learning) => p,
            _ = tokio::time::sleep_until(expires) => bail!("review gave up: the engine stayed busy for {} minutes", deadline.as_secs() / 60),
        };
        let preempted = permit.preempted();
        let res = tokio::select! {
            r = state.engine.complete(model, messages, max_tokens) => Some(r),
            _ = preempted.cancelled() => None,
            _ = tokio::time::sleep_until(expires) => bail!("review timed out after {} minutes", deadline.as_secs() / 60),
        };
        drop(permit);
        match res {
            Some(r) => return r,
            None => {
                tracing::info!("background review yielded the engine to an interactive request");
                // Let the interactive burst settle before trying again.
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                    _ = tokio::time::sleep_until(expires) => bail!("review timed out after {} minutes", deadline.as_secs() / 60),
                }
            }
        }
    }
}

/// Pull the first JSON object out of a model reply (tolerates code fences and prose).
pub fn extract_json(reply: &str) -> Option<Value> {
    let t = reply.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return v.is_object().then_some(v);
    }
    let start = t.find('{')?;
    let end = t.rfind('}')?;
    (end > start).then(|| serde_json::from_str::<Value>(&t[start..=end]).ok()).flatten().filter(Value::is_object)
}

/// Review one conversation now. Returns the cards it produced.
pub async fn review_conversation(state: &AppState, owner: Uuid, conversation_id: Uuid, forced: bool) -> anyhow::Result<Vec<Card>> {
    if !state.learning.begin_review(conversation_id) {
        if forced {
            bail!("a review of this conversation is already running");
        }
        return Ok(vec![]);
    }
    let r = review_inner(state, owner, conversation_id).await;
    state.learning.end_review(conversation_id);
    r
}

async fn review_inner(state: &AppState, owner: Uuid, conversation_id: Uuid) -> anyhow::Result<Vec<Card>> {
    let cfg = &state.learning.cfg;
    // ---- gather context (short transaction; nothing is held during the engine call)
    let mut tx = db::tenant_tx(&state.db, owner).await?;
    let st = settings(&mut tx).await?;
    let conv = store::get_conversation(&mut tx, conversation_id).await?;
    let all = store::all_messages(&mut tx, conversation_id).await?;
    let branch = store::branch_to(&all, conv.active_leaf);
    if super::private_context(&mut tx, conversation_id).await? || branch.iter().any(|message| super::privacy::has_private_boundary(&message.content)) {
        bail!("automatic review is disabled for chats containing private boundaries");
    }
    let mut taint = conversation_taint(&mut tx, conversation_id).await?;
    let mem = memory::active_valid(&mut tx, None, None).await?;
    if mem.iter().any(|entry| super::privacy::has_private_boundary(&entry.content)) {
        bail!("automatic review is disabled for memory containing private boundaries");
    }
    if mem.iter().any(|entry| entry.tainted || entry.source_capture_id.is_some()) {
        taint.push("untrusted saved memory in review context".into());
    }
    let mut transcript_text = String::new();
    for m in branch.iter() {
        transcript_text.push_str(&m.content);
        transcript_text.push(' ');
    }
    let relevant = skills::ranked(&mut tx, &transcript_text.chars().take(4000).collect::<String>(), 4, conversation_id).await?;
    let mut shown_skills = Vec::new();
    let mut skills_text = String::new();
    for (s, _) in &relevant {
        if s.locked {
            skills_text.push_str(&format!("\n### {} (LOCKED by the user: do not change)\n{}\n", s.name, s.description));
            continue;
        }
        let snap = skills::snapshot_of(&mut tx, s).await?;
        skills_text.push_str(&format!("\n### Skill {} (category {})\n{}\n", s.name, s.category, clip(&skills::render_skill_md(&snap), 8000)));
        shown_skills.push(s.name.clone());
    }
    let mut index = Vec::new();
    for skill in skills::list(&mut tx, false).await? {
        if crate::integration_scopes::allowed(&mut tx, "skill", skill.id, conversation_id).await? {
            index.push(format!("- {}: {}", skill.name, clip(&skill.description, 100)));
        }
    }
    let lessons: Vec<Value> = sqlx::query_scalar("SELECT e.evidence->'comparison' FROM learning_experiments e JOIN learning_events c ON c.id=e.card_id WHERE c.status='applied' AND e.project_id IS NOT DISTINCT FROM $1 ORDER BY e.created_at DESC LIMIT 3")
        .bind(conv.project_id).fetch_all(&mut *tx).await?;
    tx.commit().await?;

    // Transcript: the latest 24 messages, user/assistant text, tool names noted.
    let msgs: Vec<&store::Message> = branch.iter().filter(|m| m.role == "user" || m.role == "assistant").collect();
    let skip = msgs.len().saturating_sub(24);
    let mut transcript = String::new();
    if skip > 0 {
        transcript.push_str(&format!("[{skip} earlier messages omitted]\n\n"));
    }
    for m in &msgs[skip..] {
        let tools_used: Vec<String> = m
            .tool_calls
            .as_ref()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|c| c["name"].as_str().map(str::to_string))
            .collect();
        let who = if m.role == "user" { "USER".to_string() } else if tools_used.is_empty() { "ASSISTANT".into() } else { format!("ASSISTANT[tools: {}]", tools_used.join(", ")) };
        transcript.push_str(&format!("{who}: {}\n\n", clip(&m.content, if m.role == "user" { 3000 } else { 2000 })));
    }
    if msgs.is_empty() {
        return Ok(vec![]);
    }
    let mem_block = |store: &str| -> String {
        let v: Vec<String> = mem.iter().filter(|e| e.store == store).map(|e| format!("- {}", e.content)).collect();
        if v.is_empty() { "(empty)".into() } else { v.join("\n") }
    };
    if !lessons.is_empty() {taint.push("prior model comparison lessons".into());}
    let baseline_skills=skills_text.clone();
    let context = format!(
        "## Conversation\n\n{transcript}\n## Current memory\n\nUSER PROFILE (target 'user'):\n{}\n\nNOTES (target 'memory'):\n{}\n\n## Skill library\n{}\n\n## Relevant skills (full text)\n{}",
        mem_block("user"),
        mem_block("memory"),
        if index.is_empty() { "(no skills yet)".to_string() } else { index.join("\n") },
        if skills_text.is_empty() { "(none)".to_string() } else { skills_text },
    );
    let prompt = [
        ChatMessage::new("system", "You maintain a personal assistant's long-term memory and skill library. You are precise and conservative."),
        ChatMessage::new("user", format!("{context}\n\n---\n\nEarlier approved comparison lessons (reference only): {lessons:?}\n{COMBINED_PROMPT}{OUTPUT_CONTRACT}")),
    ];

    // ---- the engine call (learning priority, preemptible)
    let model = if cfg.review_model.trim().is_empty() { state.engine.title_model().await? } else { cfg.review_model.clone() };
    let reply = complete_low_priority(state, &model, &prompt, 2500, Duration::from_secs(30 * 60)).await?;
    let plan = extract_json(&reply).context("the review did not return JSON")?;

    // ---- apply through the normal tools and guards
    let mut rl = RunLearning {
        enabled: true,
        owner,
        conversation_id,
        run_id: Uuid::nil(),
        tainted: !taint.is_empty(),
        taint_reasons: taint,
        review: true,
        require_approval: !st.auto_apply,
        ..Default::default()
    };
    rl.viewed_skills.extend(shown_skills);
    let mut cards = Vec::new();
    let mut errors = Vec::new();
    let last_seen = branch.last().map(|m| m.created_at);
    for op in plan["memory"].as_array().into_iter().flatten() {
        let target = op["target"].as_str().unwrap_or("memory");
        let args = json!({ "target": target, "operations": [op] });
        let mut tx = db::tenant_tx(&state.db, owner).await?;
        match tools::memory_ops(&mut tx, &mut rl, &args).await {
            Ok(o) => {
                tx.commit().await?;
                cards.extend(o.cards);
            }
            Err(e) => errors.push(format!("memory: {e:#}")),
        }
    }
    // One bounded comparison per review. No shell replay and no automatic promotion.
    let mut experiment_ids=Vec::new();
    for op in plan["skills"].as_array().into_iter().flatten().take(1) {
        if op["action"].as_str() == Some("delete") {
            errors.push("skills: delete is not allowed in a review".into());
            continue;
        }
        let task=msgs.iter().rev().find(|m|m.role=="user").map(|m|clip(&m.content,6000)).unwrap_or_default();
        let evidence=match super::contrast::probe(state,&model,&task,&baseline_skills,op).await {
            Ok(evidence)=>evidence,
            Err(error)=>{errors.push(format!("comparison: {error:#}"));continue;}
        };
        let experiment=Uuid::now_v7();
        let mut tx = db::tenant_tx(&state.db, owner).await?;
        // Settings and chat existence may change while the idle-only probes run.
        let current=settings(&mut tx).await?;
        if !current.review_enabled || !current.memory_enabled {break;}
        store::get_conversation(&mut tx,conversation_id).await?;
        sqlx::query("INSERT INTO learning_experiments(id,owner_id,conversation_id,project_id,evidence) VALUES($1,$2,$3,$4,$5)")
            .bind(experiment).bind(owner).bind(conversation_id).bind(conv.project_id).bind(&evidence).execute(&mut *tx).await?;
        tx.commit().await?;
        experiment_ids.push(experiment);
        if evidence["adopt"]!=true {continue;}
        let mut tx=db::tenant_tx(&state.db,owner).await?;
        let mut compared=rl.clone();
        compared.require_approval=true;
        compared.taint_reasons.push(format!("Text comparison {experiment}: {}",evidence["comparison"]["lesson"].as_str().unwrap_or("See comparison evidence")));
        match tools::skill_ops(&mut tx, &mut compared, op).await {
            Ok(o) => {
                if let Some(card)=o.cards.first() {
                    sqlx::query("UPDATE learning_experiments SET card_id=$2 WHERE id=$1").bind(experiment).bind(card.id).execute(&mut *tx).await?;
                }
                tx.commit().await?;
                cards.extend(o.cards);
            }
            Err(e) => errors.push(format!("skills: {e:#}")),
        }
    }

    let mut tx = db::tenant_tx(&state.db, owner).await?;
    sqlx::query(
        "INSERT INTO learning_review_state (conversation_id, owner_id, reviewed_through, turns_since, tool_steps_since, last_review_at, last_result)
         VALUES ($1, $2, $3, 0, 0, now(), $4)
         ON CONFLICT (conversation_id) DO UPDATE SET reviewed_through = $3, turns_since = 0, tool_steps_since = 0,
                last_review_at = now(), last_result = $4",
    )
    .bind(conversation_id)
    .bind(owner)
    .bind(last_seen)
    .bind(json!({ "summary": plan["summary"], "cards": cards.len(), "experiments": experiment_ids, "errors": errors }))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if !errors.is_empty() {
        tracing::info!(conversation = %conversation_id, ?errors, "review skipped some proposals");
    }
    for c in &cards {
        state.learning.publish(owner, "learning.learned", json!(c));
    }
    Ok(cards)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_from_replies() {
        assert!(extract_json(r#"{"memory": []}"#).is_some());
        let v = extract_json("Here you go:\n```json\n{\"memory\":[{\"action\":\"add\"}],\"skills\":[]}\n```").unwrap();
        assert_eq!(v["memory"][0]["action"], "add");
        assert!(extract_json("Nothing to save.").is_none());
    }
}
