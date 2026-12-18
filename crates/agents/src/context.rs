//! Context-window management: trim the oldest conversation turns when the
//! assembled history would overflow the model's prompt budget.
//!
//! Without this, `build_history` sends the entire session every turn; once
//! the sum crosses the server's context length the request either errors or
//! the server silently drops the *front* of the prompt — which is where the
//! system message with the tool contract lives. Trimming from the oldest
//! user/assistant messages instead keeps the contract and the recent
//! conversation intact and inserts a visible marker so the model knows
//! history is missing rather than hallucinating it.

use llm::client::{ChatMessage, ChatContent};
use llm::tokenize::approx_tokens;

/// Result of a trim pass: the (possibly shortened) history and how many
/// messages were dropped.
pub struct TrimReport {
    pub messages: Vec<ChatMessage>,
    pub dropped:  usize,
}

/// Prefix of the trimmer's wire-only marker. Exported so a reader of a
/// request can tell that message apart from anything the log holds — it is
/// inserted here and never appended to a session.
pub const CONTEXT_NOTICE_PREFIX: &str = "[context notice:";

/// Trim `messages` to fit `budget_tokens` (approximate). The leading system
/// message (if any), the compaction checkpoints right after it and the final
/// message are never dropped. Oldest messages go first, a native call with
/// its results; when anything was dropped, a short user-role marker is
/// inserted right after the kept head so the model knows.
pub fn trim_to_budget(messages: Vec<ChatMessage>, budget_tokens: u32) -> TrimReport {
    // Each message is measured once: a long session has thousands, and
    // re-summing them per dropped message made a trim quadratic.
    let cost: Vec<u32> = messages.iter().map(|m| approx_tokens(&m.content.text()) + 4).collect();
    let mut total: u32 = cost.iter().sum();

    if total <= budget_tokens {
        return TrimReport { messages, dropped: 0 };
    }

    let mut msgs = messages;
    let sys_count = usize::from(
        msgs.first().map(|m| m.role == "system").unwrap_or(false),
    );
    // The protected head: the system prompt and any compaction checkpoints
    // right after it (long-session plan A2). Dropping a checkpoint drops
    // everything the session knew before it.
    let head = sys_count
        + msgs[sys_count..]
            .iter()
            .take_while(|m| crate::compact::is_checkpoint(&m.content.text()))
            .count();
    let kept_summary = head > sys_count;

    // Drop oldest first, always keeping the head and at least the final
    // message (the user's current request). A unit is one message, or an
    // assistant message with native `tool_calls` together with the tool
    // results that answer it: a server refuses a result without its call.
    let mut cut = head;
    while total > budget_tokens && cut + 1 < msgs.len() {
        let unit = unit_len(&msgs[cut..]);
        if cut + unit >= msgs.len() {
            break; // the unit reaches the final message
        }
        total -= cost[cut..cut + unit].iter().sum::<u32>();
        cut += unit;
    }
    let dropped = cut - head;
    msgs.drain(head..cut);

    if dropped > 0 {
        let after = if kept_summary { " after the summary" } else { "" };
        msgs.insert(
            head,
            ChatMessage {
                role: "user".into(),
                content: ChatContent::Text(format!(
                    "{CONTEXT_NOTICE_PREFIX} the {dropped} oldest message(s){after} of this \
                     conversation were removed to fit the model's context \
                     window. Do not assume their contents.]"
                )),
                tool_calls: None,
                tool_call_id: None,
            },
        );
    }

    TrimReport { messages: msgs, dropped }
}

/// How many messages at the start of `msgs` must leave together: an
/// assistant message with native tool calls and the tool results after it,
/// or a run of tool results whose call is already gone, or one message.
fn unit_len(msgs: &[ChatMessage]) -> usize {
    let Some(first) = msgs.first() else { return 0 };
    let results = |from: &[ChatMessage]| from.iter().take_while(|m| m.role == "tool").count();
    let calls = first.role == "assistant"
        && first
            .tool_calls
            .as_ref()
            .is_some_and(|c| c.as_array().map_or(true, |a| !a.is_empty()));
    if calls {
        1 + results(&msgs[1..])
    } else if first.role == "tool" {
        results(msgs)
    } else {
        1
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage::text(role, content)
    }

    #[test]
    fn under_budget_is_untouched() {
        let msgs = vec![msg("system", "sys"), msg("user", "hi")];
        let r = trim_to_budget(msgs, 1000);
        assert_eq!(r.dropped, 0);
        assert_eq!(r.messages.len(), 2);
    }

    #[test]
    fn drops_oldest_keeps_system_and_last() {
        let long = "x".repeat(400); // ~100 tokens each
        let msgs = vec![
            msg("system", "sys"),
            msg("user", &long),
            msg("assistant", &long),
            msg("user", "latest question"),
        ];
        // Budget fits system + marker + last message only.
        let r = trim_to_budget(msgs, 60);
        assert!(r.dropped >= 2);
        assert_eq!(r.messages[0].role, "system");
        assert!(r.messages[1].content.text().contains("context notice"));
        assert_eq!(
            r.messages.last().unwrap().content.text(),
            "latest question"
        );
    }

    /// Long-session plan A2.
    #[test]
    fn the_summary_is_kept_and_a_native_pair_leaves_together() {
        let long = "x".repeat(400);
        let summary = crate::compact::summary_message("what happened so far");
        let call = ChatMessage {
            role: "assistant".into(),
            content: ChatContent::Text(String::new()),
            tool_calls: Some(serde_json::json!([{ "id": "c1", "type": "function" }])),
            tool_call_id: None,
        };
        let result = ChatMessage {
            role: "tool".into(),
            content: ChatContent::Text(long.clone()),
            tool_calls: None,
            tool_call_id: Some("c1".into()),
        };
        let msgs = vec![
            msg("system", "sys"),
            msg("user", &summary),
            call,
            result,
            msg("assistant", &long),
            msg("user", "latest question"),
        ];
        let r = trim_to_budget(msgs, 60);
        let roles: Vec<&str> = r.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "user", "user"], "{roles:?}");
        assert!(crate::compact::is_checkpoint(&r.messages[1].content.text()), "summary kept");
        assert!(r.messages[2].content.text().contains("oldest message(s) after the summary"));
        assert_eq!(r.dropped, 3);
        assert!(r.messages.iter().all(|m| m.role != "tool"), "no orphaned result");

        // A budget that fits the pair keeps both halves of it.
        let pair = vec![
            msg("system", "sys"),
            msg("user", &long),
            ChatMessage { tool_calls: Some(serde_json::json!([{ "id": "c2" }])), ..msg("assistant", "") },
            ChatMessage { tool_call_id: Some("c2".into()), ..msg("tool", "ok") },
            msg("user", "latest"),
        ];
        let r = trim_to_budget(pair, 40);
        let roles: Vec<&str> = r.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "tool", "user"], "{roles:?}");
    }

    #[test]
    fn never_drops_final_message() {
        let huge = "x".repeat(4000);
        let msgs = vec![msg("user", &huge)];
        let r = trim_to_budget(msgs, 10);
        assert_eq!(r.dropped, 0);
        assert_eq!(r.messages.len(), 1);
    }
}
