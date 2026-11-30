//! Context compaction for long conversations and tool-heavy runs.
//!
//! Displayed messages are never changed. What changes is the prompt sent to
//! the engine:
//!
//! 1. At run start, the newest stored summary checkpoint on the current branch
//!    replaces the messages it covers.
//! 2. When the prompt is still estimated above `compact_at` of the context
//!    window, old tool outputs are pruned first (in-run only), then the older
//!    part of the conversation is summarised with a small model and stored as a
//!    new checkpoint (`conversation_summaries`), keeping the most recent turns
//!    verbatim. The run emits `context.compacted`.
//!
//! Token counts are estimated (about 3.5 characters per token), which is
//! enough to decide *when*; the engine's own limit stays the hard stop.

use serde_json::json;
use uuid::Uuid;

use crate::{AppState, db, engine::ChatMessage, store::Message};

/// Most recent messages always kept verbatim.
const KEEP_RECENT: usize = 6;
/// Tool results newer than this many stay whole when pruning.
const KEEP_TOOL_RESULTS: usize = 4;
const SUMMARY_PREFIX: &str = "Summary of the earlier part of this conversation (older messages were compacted to save context):\n\n";

/// Ids of the branch messages that `chat::history` turns into prompt messages, in order.
pub fn branch_ids(branch: &[Message]) -> Vec<Uuid> {
    branch.iter().filter(|m| (m.role == "user" || m.role == "assistant") && !m.content.is_empty()).map(|m| m.id).collect()
}

pub fn estimate_tokens(history: &[ChatMessage]) -> usize {
    let chars: usize = history
        .iter()
        .map(|m| m.content.chars().count() + m.tool_calls.as_ref().map(|t| t.to_string().len()).unwrap_or(0) + 16)
        .sum();
    chars * 2 / 7
}

fn budget(st: &AppState) -> usize {
    (st.sbx.settings.context_tokens as f64 * st.sbx.settings.compact_at) as usize
}

/// Replace old tool outputs with a short stub. Returns how many were pruned.
pub fn prune_tool_outputs(history: &mut [ChatMessage]) -> usize {
    let tool_idx: Vec<usize> = history.iter().enumerate().filter(|(_, m)| m.role == "tool").map(|(i, _)| i).collect();
    let mut n = 0;
    for &i in tool_idx.iter().rev().skip(KEEP_TOOL_RESULTS) {
        let m = &mut history[i];
        let len = m.content.chars().count();
        if len > 600 {
            let head: String = m.content.chars().take(300).collect();
            m.content = format!("{head}\n…[older tool output pruned to save context; {len} characters originally]");
            n += 1;
        }
    }
    n
}

/// Index of the first non-system message.
fn first_conv(history: &[ChatMessage]) -> usize {
    history.iter().take_while(|m| m.role == "system").count()
}

/// Run-start compaction. `ids[k]` is the id of the k-th non-system message of `history`.
/// Returns the event payload when a new summary was written.
pub async fn prepare(
    st: &AppState,
    owner: Uuid,
    conversation_id: Uuid,
    history: &mut Vec<ChatMessage>,
    ids: &[Uuid],
    priority: crate::engine_sched::Priority,
    cancel: &tokio_util::sync::CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> Option<serde_json::Value> {
    let base = first_conv(history);
    if ids.len() != history.len() - base {
        tracing::warn!(%conversation_id, "compaction skipped: history and ids differ");
        return None;
    }
    // 1. Apply the newest checkpoint on this branch.
    let mut covered = 0; // number of conversation messages replaced by the summary
    let checkpoint = async {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        let r: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT through_message_id, summary FROM conversation_summaries
             WHERE conversation_id = $1 AND through_message_id = ANY($2) ORDER BY created_at DESC LIMIT 1",
        )
        .bind(conversation_id)
        .bind(ids)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(r)
    }
    .await;
    let mut summary_text: Option<String> = None;
    match checkpoint {
        Ok(Some((through, summary))) => {
            if let Some(k) = ids.iter().position(|i| *i == through) {
                covered = k + 1;
                history.splice(base..base + covered, [ChatMessage::new("system", format!("{SUMMARY_PREFIX}{summary}"))]);
                summary_text = Some(summary);
            }
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(error = %e, "loading summary checkpoint failed"),
    }

    // 2. Summarise further if still too big.
    if estimate_tokens(history) <= budget(st) {
        return None;
    }
    // After step 1 the history is: system…, [summary], ids[covered..] messages.
    let summary_slot = usize::from(summary_text.is_some());
    let remaining = ids.len() - covered;
    if remaining <= KEEP_RECENT {
        return None;
    }
    // Summarise everything except the last KEEP_RECENT messages; end on an assistant
    // message where possible so the kept part starts with a user turn.
    let mut take = remaining - KEEP_RECENT;
    let start = base + summary_slot;
    while take > 1 && history[start + take - 1].role != "assistant" {
        take -= 1;
    }
    let through = ids[covered + take - 1];
    let mut transcript = String::new();
    if let Some(prev) = &summary_text {
        transcript.push_str(&format!("EARLIER SUMMARY:\n{prev}\n\n"));
    }
    for m in &history[start..start + take] {
        let c: String = m.content.chars().take(6000).collect();
        transcript.push_str(&format!("{}: {c}\n\n", m.role.to_uppercase()));
    }
    // Keep the request itself within budget.
    let max_chars = budget(st) * 3;
    if transcript.chars().count() > max_chars {
        transcript = transcript.chars().skip(transcript.chars().count() - max_chars).collect();
    }
    let prompt = [
        ChatMessage::new(
            "system",
            "You compress chat history. Write a faithful, dense summary of the conversation below for the assistant to continue from: \
             the user's goals and preferences, decisions made, facts and numbers established, files, commands and code that matter, \
             and open questions. Use short bullet points. Do not invent anything. Write in the language of the conversation.",
        ),
        ChatMessage::new("user", transcript),
    ];
    let model = if st.sbx.settings.compact_model.trim().is_empty() {
        match st.engine.title_model().await {
            Ok(model) => model,
            Err(e) => {
                tracing::warn!(error = %e, "no model for compaction; sending the full history");
                return None;
            }
        }
    } else {
        st.sbx.settings.compact_model.clone()
    };
    let wait = |deadline| async move {
        match deadline {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending().await,
        }
    };
    let permit = tokio::select! {
        p = st.engine_slots.acquire(priority) => p,
        _ = cancel.cancelled() => return None,
        _ = wait(deadline) => return None,
    };
    let preempted = permit.preempted();
    let result = tokio::select! {
        r = st.engine.complete(&model, &prompt, 1500) => r,
        _ = preempted.cancelled() => return None,
        _ = cancel.cancelled() => return None,
        _ = wait(deadline) => return None,
    };
    drop(permit);
    let summary = match result {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        Ok(_) => return None,
        Err(e) => {
            tracing::warn!(error = %e, "compaction summary failed; sending the full history");
            return None;
        }
    };
    let saved = async {
        let mut tx = db::tenant_tx(&st.db, owner).await?;
        sqlx::query(
            "INSERT INTO conversation_summaries (id, owner_id, conversation_id, through_message_id, summary) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(db::new_id())
        .bind(owner)
        .bind(conversation_id)
        .bind(through)
        .bind(&summary)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    if let Err(e) = saved {
        tracing::warn!(error = %e, "saving summary checkpoint failed");
    }
    let before = estimate_tokens(history);
    history.splice(base..start + take, [ChatMessage::new("system", format!("{SUMMARY_PREFIX}{summary}"))]);
    Some(json!({ "reason": "conversation", "messages_summarized": covered + take, "tokens_before": before, "tokens_after": estimate_tokens(history) }))
}

/// Between tool steps: prune old tool output when the prompt grows past the budget.
pub fn trim_for_step(st: &AppState, history: &mut [ChatMessage]) -> Option<serde_json::Value> {
    let before = estimate_tokens(history);
    if before <= budget(st) {
        return None;
    }
    let n = prune_tool_outputs(history);
    (n > 0).then(|| json!({ "reason": "tool_output", "pruned": n, "tokens_before": before, "tokens_after": estimate_tokens(history) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_only_old_large_tool_outputs() {
        let mut h = vec![ChatMessage::new("system", "s")];
        for i in 0..7 {
            h.push(ChatMessage::new("tool", "x".repeat(if i == 0 { 10 } else { 2000 })));
        }
        let n = prune_tool_outputs(&mut h);
        // 7 tool results, newest 4 kept, of the 3 older ones the tiny one is left alone.
        assert_eq!(n, 2);
        assert!(h[2].content.contains("pruned"));
        assert_eq!(h[1].content.len(), 10);
        assert_eq!(h[7].content.len(), 2000);
    }

    #[test]
    fn estimate_is_monotonic() {
        let a = vec![ChatMessage::new("user", "hello")];
        let b = vec![ChatMessage::new("user", "hello".repeat(100))];
        assert!(estimate_tokens(&b) > estimate_tokens(&a));
    }
}
