//! Restart repair and brief (dsh port plan 2.5, long-session plan C2).
//!
//! A backend that stops mid-turn — a crash, or the frontend restarting it
//! after a rebuild — leaves a log that ends inside a turn: tool calls with
//! no result, no `TurnEnd`, background jobs that died with the process.
//! On load, [`repair`] closes that tail with synthetic rows so the next
//! request is well-formed, and appends one notice that tells the model what
//! did not survive. It never starts a turn: resuming is the operator's call
//! (decision D2).
//!
//! The two closer texts are dsh's (`packages/core/session/src/repair.ts`),
//! because the distinction they draw is the one that matters to a model
//! deciding whether to run a call again: a call recorded as started may
//! have done its work; one never started did not.

use sica_core::event::{ContextSource, EventKind, SessionEvent, SurfaceOp};

use crate::sessions_store::SessionLog;

/// For a call the log recorded as started but has no result for.
pub const OUTCOME_UNKNOWN: &str = "The tool call was interrupted after it was recorded, but no \
     result was durably recorded. Its outcome is unknown. Decide whether to retry from the tool \
     semantics: retry only if the operation is read-only or idempotent; if it may have side \
     effects, first verify external state or ask the user. Do not retry blindly.";

/// For a call the model asked for that the harness never started.
pub const NOT_STARTED: &str =
    "The tool call was interrupted before the Harness recorded it as started. Retry it if it is still needed.";

/// `TurnEnd.finish_reason` of a turn closed here.
pub const INTERRUPTED: &str = "interrupted";

/// `JobFinished.status` of a job that died with the process.
pub const JOB_LOST: &str = "lost: the app restarted while it ran";

/// What [`repair`] did, for the brief and the operator's log line.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Repair {
    /// The turn that was cut off, when one was.
    pub turn: Option<u64>,
    /// Calls closed with [`OUTCOME_UNKNOWN`].
    pub unknown: usize,
    /// Calls closed with [`NOT_STARTED`].
    pub not_started: usize,
    /// Background jobs that were running: `(id, command)`.
    pub lost_jobs: Vec<(String, String)>,
}

impl Repair {
    pub fn is_empty(&self) -> bool {
        self.turn.is_none() && self.lost_jobs.is_empty()
    }

    /// The model-facing notice: what the restart cost, said once.
    pub fn brief(&self) -> String {
        let mut out = String::from("The app restarted while this session was working.");
        if self.turn.is_some() {
            let calls = self.unknown + self.not_started;
            if calls > 0 {
                out.push_str(&format!(
                    " The turn in progress was cut off; {calls} tool call(s) in it have no result \
                     and are marked as interrupted above."
                ));
            } else {
                out.push_str(" The turn in progress was cut off before it finished.");
            }
        }
        if !self.lost_jobs.is_empty() {
            let jobs: Vec<String> =
                self.lost_jobs.iter().map(|(id, cmd)| format!("`{id}` ({cmd})")).collect();
            out.push_str(&format!(
                " Background job(s) {} ended with the app; anything they did after the last \
                 output you read is unknown, and `job-output` can no longer read them.",
                jobs.join(", ")
            ));
        }
        out.push_str(" Nothing was resumed automatically; wait for the user's next message.");
        out
    }
}

/// The texts an open turn is closed with, by cause (dsh's
/// `openTurnClosers`). A restart and a fork say different things about the
/// same unanswered call: after a restart nobody finished it; after a fork
/// the parent may have.
pub struct CloseTexts {
    /// For a call recorded as started with no result.
    pub started: &'static str,
    /// For a native call the model asked for that was never started.
    pub not_started: &'static str,
    /// `TurnEnd.finish_reason`.
    pub finish: &'static str,
}

pub const RESTARTED: CloseTexts =
    CloseTexts { started: OUTCOME_UNKNOWN, not_started: NOT_STARTED, finish: INTERRUPTED };

/// dsh's forked wording (`packages/core/session/src/repair.ts:37-40`).
pub const FORKED: CloseTexts = CloseTexts {
    started: "The history inherited by this branch records this tool call starting but does not \
         include its result. The parent session may have completed it after the fork point. Decide \
         whether to retry from the tool semantics: retry only if the operation is read-only or \
         idempotent; if it may have side effects, first verify external state or ask the user. Do \
         not retry blindly.",
    not_started: "The history inherited by this branch has no record of this tool call starting. \
         The parent session may have executed it after the fork point. Decide whether to retry \
         from the tool semantics: retry only if the operation is read-only or idempotent; if it \
         may have side effects, first verify external state or ask the user. Do not retry blindly.",
    finish: "forked",
};

/// A turn left open at the end of a log, and the rows that close it.
pub struct OpenTurn {
    pub turn_id: u64,
    pub started: usize,
    pub not_started: usize,
    pub closers: Vec<EventKind>,
}

/// The rows that close the turn still open at the end of `events`, if one
/// is: a result for every recorded call without one, one for every native
/// call id the last reply asked for that never started, then the `TurnEnd`.
pub fn open_turn_closers(events: &[SessionEvent], texts: &CloseTexts) -> Option<OpenTurn> {
    let mut open: Option<(u64, usize)> = None; // (turn id, index of its TurnStart)
    for (i, ev) in events.iter().enumerate() {
        match &ev.kind {
            EventKind::TurnStart { turn_id, .. } => open = Some((*turn_id, i)),
            EventKind::TurnEnd { .. } => open = None,
            _ => {}
        }
    }
    let (turn_id, start) = open?;
    let mut out = OpenTurn { turn_id, started: 0, not_started: 0, closers: Vec::new() };
    let span = &events[start..];
    let answered: std::collections::HashSet<u64> = span
        .iter()
        .filter_map(|ev| match &ev.kind {
            EventKind::ToolResult { call_seq, .. } => Some(*call_seq),
            _ => None,
        })
        .collect();
    let mut started_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut hops: u32 = 0;
    for ev in span {
        match &ev.kind {
            EventKind::AssistantMessage { surface: SurfaceOp::Append, .. } => hops += 1,
            EventKind::ToolCall { name, call_id, .. } => {
                if let Some(id) = call_id {
                    started_ids.insert(id.clone());
                }
                if !answered.contains(&ev.seq) {
                    out.started += 1;
                    out.closers.push(EventKind::ToolResult {
                        surface: SurfaceOp::Append,
                        call_seq: ev.seq,
                        skill: name.clone(),
                        tool_call_id: call_id.clone(),
                        ok: false,
                        summary: texts.started.into(),
                        trusted: true,
                        pruned: false,
                    });
                }
            }
            _ => {}
        }
    }
    // Native calls the model asked for in its last reply that never
    // reached a `ToolCall` row. A server refuses a history whose
    // `tool_calls` go unanswered, so each gets its closer. (A text
    // protocol call that never started needs none: the reply is plain
    // text to the server, and the brief says the turn was cut off.)
    let last_reply = span.iter().rev().find_map(|ev| match &ev.kind {
        EventKind::AssistantMessage { surface: SurfaceOp::Append, tool_calls: Some(json), .. } => {
            Some((ev.seq, json.clone()))
        }
        _ => None,
    });
    if let Some((seq, json)) = last_reply {
        let calls: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap_or_default();
        for call in calls {
            let Some(id) = call.get("id").and_then(|v| v.as_str()) else { continue };
            if started_ids.contains(id) {
                continue;
            }
            let name = call
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            out.not_started += 1;
            out.closers.push(EventKind::ToolResult {
                surface: SurfaceOp::Append,
                call_seq: seq,
                skill: name,
                tool_call_id: Some(id.to_string()),
                ok: false,
                summary: texts.not_started.into(),
                trusted: true,
                pruned: false,
            });
        }
    }
    out.closers.push(EventKind::TurnEnd {
        turn_id,
        finish_reason: texts.finish.into(),
        hops: hops.min(u32::from(u8::MAX)) as u8,
    });
    Some(out)
}

/// Close the open tail of `log`, if any, and append the brief. Returns
/// what was done; an empty [`Repair`] means the log was balanced and
/// nothing was written.
pub fn repair(log: &mut SessionLog) -> Repair {
    let mut out = Repair::default();
    let mut closers: Vec<EventKind> = Vec::new();
    if let Some(open) = open_turn_closers(&log.events, &RESTARTED) {
        out.turn = Some(open.turn_id);
        out.unknown = open.started;
        out.not_started = open.not_started;
        closers = open.closers;
    }

    // --- background jobs that were running -----------------------------
    // Paired in log order rather than by id alone: ids restart at `-1` with
    // every process, so a later `cli-1` must not close an earlier one.
    let mut running: Vec<(String, String)> = Vec::new();
    for ev in &log.events {
        match &ev.kind {
            EventKind::JobStarted { id, command, .. } => running.push((id.clone(), command.clone())),
            EventKind::JobFinished { id, .. } => {
                if let Some(i) = running.iter().position(|(r, _)| r == id) {
                    running.remove(i);
                }
            }
            _ => {}
        }
    }
    for (id, _) in &running {
        closers.push(EventKind::JobFinished { id: id.clone(), status: JOB_LOST.into(), exit_code: None });
    }
    out.lost_jobs = running;

    if out.is_empty() {
        return out;
    }
    for kind in closers {
        log.append(kind);
    }
    log.append(EventKind::ContextInjected {
        surface: SurfaceOp::Append,
        source: ContextSource::RestartNotice,
        content: out.brief(),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sica_core::event::TurnSource;

    fn log_with(kinds: Vec<EventKind>) -> SessionLog {
        let mut log = SessionLog::new(1, "t");
        for k in kinds {
            log.append(k);
        }
        log
    }

    fn call(name: &str, id: Option<&str>) -> EventKind {
        EventKind::ToolCall {
            name: name.into(),
            args_preview: String::new(),
            expectation: String::new(),
            call_id: id.map(str::to_string),
            args_json: None,
        }
    }

    #[test]
    fn a_balanced_log_is_left_alone() {
        let mut log = log_with(vec![
            EventKind::TurnStart { turn_id: 1, source: TurnSource::Human },
            EventKind::TurnEnd { turn_id: 1, finish_reason: "stop".into(), hops: 1 },
        ]);
        let before = log.events.len();
        assert!(repair(&mut log).is_empty());
        assert_eq!(log.events.len(), before);
    }

    #[test]
    fn an_open_turn_gets_closers_for_started_and_unstarted_calls() {
        let mut log = log_with(vec![
            EventKind::TurnStart { turn_id: 4, source: TurnSource::Human },
            EventKind::UserMessage { surface: SurfaceOp::Append, content: "go".into(), images: Vec::new() },
            EventKind::AssistantMessage {
                surface: SurfaceOp::Append,
                content: String::new(),
                reasoning: None,
                tool_calls: Some(
                    r#"[{"id":"a","type":"function","function":{"name":"run-cli","arguments":"{}"}},
                        {"id":"b","type":"function","function":{"name":"read-file","arguments":"{}"}}]"#
                        .into(),
                ),
            },
            call("run-cli", Some("a")),
        ]);
        let r = repair(&mut log);
        assert_eq!(r.turn, Some(4));
        assert_eq!((r.unknown, r.not_started), (1, 1));
        let tail: Vec<&EventKind> = log.events.iter().rev().take(4).rev().map(|e| &e.kind).collect();
        assert!(matches!(tail[0], EventKind::ToolResult { summary, tool_call_id: Some(id), ok: false, .. }
            if summary == OUTCOME_UNKNOWN && id == "a"));
        assert!(matches!(tail[1], EventKind::ToolResult { summary, tool_call_id: Some(id), .. }
            if summary == NOT_STARTED && id == "b"));
        assert!(matches!(tail[2], EventKind::TurnEnd { turn_id: 4, finish_reason, hops: 1 }
            if finish_reason == INTERRUPTED));
        assert!(matches!(tail[3], EventKind::ContextInjected { source: ContextSource::RestartNotice, content, .. }
            if content.contains("2 tool call(s)")));
        // Repaired once is repaired for good.
        assert!(repair(&mut log).is_empty());
    }

    /// A fork cut inside a turn closes it with the branch's own wording:
    /// the parent may have finished the call after the fork point.
    #[test]
    fn a_fork_closes_its_open_turn_in_its_own_words() {
        let log = log_with(vec![
            EventKind::TurnStart { turn_id: 2, source: TurnSource::Human },
            EventKind::UserMessage { surface: SurfaceOp::Append, content: "go".into(), images: Vec::new() },
            call("run-cli", None),
        ]);
        let open = open_turn_closers(&log.events, &FORKED).expect("the turn is open");
        assert_eq!((open.turn_id, open.started, open.not_started), (2, 1, 0));
        assert!(matches!(&open.closers[0], EventKind::ToolResult { summary, .. }
            if summary.starts_with("The history inherited by this branch records this tool call starting")));
        assert!(matches!(&open.closers[1], EventKind::TurnEnd { finish_reason, .. } if finish_reason == "forked"));
    }

    #[test]
    fn jobs_that_died_with_the_process_are_closed_and_named() {
        let started = |id: &str, cmd: &str| EventKind::JobStarted {
            id: id.into(),
            kind: "cli".into(),
            command: cmd.into(),
        };
        let mut log = log_with(vec![
            started("cli-1", "cargo build"),
            EventKind::JobFinished { id: "cli-1".into(), status: "exit 0".into(), exit_code: Some(0) },
            // The next process reuses the id; this one is still running.
            started("cli-1", "npm test"),
        ]);
        let r = repair(&mut log);
        assert_eq!(r.turn, None);
        assert_eq!(r.lost_jobs, vec![("cli-1".to_string(), "npm test".to_string())]);
        let brief = r.brief();
        assert!(brief.contains("`cli-1` (npm test)"), "{brief}");
        assert!(repair(&mut log).is_empty(), "the lost job is closed now");
    }
}
