//! `subagent` and `subagent-fork` (Wave 4, guide §12.1).
//!
//! `ToolSubAgent` delegates one *tool call*; `agent-team` delegates a whole
//! roster. Between them sits the common case: hand one bounded task to one
//! fresh model conversation and get back a single report, so the main
//! agent's context never fills with the child's exploration.
//!
//! Two shapes, one implementation, differing only in what the child starts
//! from — and the description says which, because it decides how the caller
//! must write the task (dsh's `providerWording`):
//!
//! - **`subagent`** — an empty conversation. The child knows nothing the
//!   caller does not spell out, so the task must be self-contained.
//! - **`subagent-fork`** — seeded with the parent session's *completed*
//!   turns. The in-flight turn is deliberately excluded: forking mid-turn
//!   would hand the child a half-written exchange (an assistant message
//!   whose tool results have not landed yet), which reads as a truncated
//!   conversation and, in native mode, is an invalid request.
//!
//! A child is a session of its own (dsh port plan 4.1): it has a name, its
//! conversation is logged as it happens ([`ChildLog`]), and the operator can
//! open it. The call blocks until the report is in, unless it asks for
//! `background=true`: then the report arrives as a message of its own, and
//! wakes the session if it has gone idle (4.2).
//!
//! **`send-message`** continues an agent: one that is running reads the
//! message at its next step, one that has finished starts another turn on
//! the conversation it already had. **`list-agents`** says who there is.
//!
//! Children run on a restricted registry ([`crate::control::CHILD_EXCLUDED`]):
//! no harness controls, and no further delegation — recursion would
//! otherwise only unwind at `ToolSubAgent::max_depth`, after spending a
//! full conversation at every level.

use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use llm::client::{ChatMessage, LlmClient};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::agent::EventSink;
use crate::crew::Posted;
use crate::registry::SkillRegistry;
use crate::runner::{self, RunSpec};
use crate::skill::{Skill, SkillContext, SkillOutcome};
use crate::subagent::{ChildLog, ChildSessions, ChildStart, ToolSubAgent};

pub const SUBAGENT_NAME: &str = "subagent";
pub const SUBAGENT_FORK_NAME: &str = "subagent-fork";
pub const SEND_MESSAGE_NAME: &str = "send-message";
pub const LIST_AGENTS_NAME: &str = "list-agents";

/// Wall clock for one turn of a child.
const CHILD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Tool calls one delegated child may make before it must answer with what
/// it has. Higher than a teammate's budget (a child works alone, so it
/// cannot lean on anyone else's findings) and well under the main agent's.
const MAX_CHILD_HOPS: u8 = 8;

/// Cap on the report crossing back. A child exists to *shrink* what reaches
/// the parent's context; an unbounded report defeats the point.
const MAX_REPORT_CHARS: usize = 6000;

/// What a root agent is called by the agents under it.
pub const LEAD: &str = "lead";

/// A child's name: 1-32 lower-case letters, digits or hyphens, starting
/// with a letter, and not the root's.
pub fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && name != LEAD
}

/// One agent's words as another reads them (dsh's framing).
fn message_from(from: &str, text: &str) -> String {
    format!("Agent {from} sent a message:\n\n{text}")
}

/// A message that opens a child's turn: the words, then what becomes of the
/// answer.
fn task_message(from: &str, task: &str) -> String {
    format!(
        "{}\n\n\
         Your final answer is delivered automatically if your parent is still online. \
         Include the result and relevant evidence in that answer; the parent does not \
         receive your full transcript, tool output, or reasoning.",
        message_from(from, task)
    )
}

/// What the parent is told when an agent it was not waiting for ends (dsh's
/// texts). `reason` is the machine-readable half.
fn settlement_notice(name: &str, reason: &str, closing: Option<&str>) -> String {
    let what = match reason {
        "stop" => "finished and will do no further work unless you send it more.",
        "interrupted" | "timeout" => "was stopped before it finished.",
        _ => "failed before it finished.",
    };
    let closing = match closing.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => format!("Its closing message:\n\n{text}"),
        None => "It left no closing message.".to_string(),
    };
    format!("Background subagent {name} {what}\nStop reason: {reason}\n{closing}")
}

const SUBAGENT_DESCRIPTION: &str = "Delegate one bounded task to a fresh \
    agent with an empty conversation, and get back a single report. It sees \
    nothing of this conversation, so write the task standalone: state the \
    goal, the paths, and what to report back.";

const SUBAGENT_FORK_DESCRIPTION: &str = "Delegate one bounded task to a child \
    agent that inherits this conversation's completed turns, and get back a \
    single report. It has read what you have read, so write the task as a \
    follow-up instruction rather than repeating context.";

/// One delegated-conversation tool. `fork` selects which of the two names,
/// descriptions and seeds this instance provides.
pub struct Subagent {
    /// Set once by the backend after the registry is built. `Weak` because
    /// the registry also holds this skill.
    registry: OnceLock<Weak<SkillRegistry>>,
    fork:     bool,
}

impl Subagent {
    /// A child starting from an empty conversation.
    pub fn fresh() -> Self {
        Self { registry: OnceLock::new(), fork: false }
    }

    /// A child seeded with the parent's completed turns.
    pub fn forking() -> Self {
        Self { registry: OnceLock::new(), fork: true }
    }

    /// Give children access to the live skill catalogue. Must be called
    /// after the registry is wrapped in its final `Arc`; calling it twice
    /// is a no-op.
    pub fn attach_registry(&self, registry: &Arc<SkillRegistry>) {
        let _ = self.registry.set(Arc::downgrade(registry));
    }
}

/// The registry a child sees: the live one minus every skill a runtime-owned
/// child must not reach — or, for a fork on its parent's own prompt, the
/// live one with those skills refusing.
fn child_registry(
    slot: &OnceLock<Weak<SkillRegistry>>,
    shared: bool,
) -> Option<Arc<SkillRegistry>> {
    let live = slot.get().and_then(Weak::upgrade)?;
    Some(Arc::new(if shared {
        live.refusing(
            crate::control::CHILD_EXCLUDED,
            "a delegated agent cannot use this tool; carry on without it and say in your report \
             what it would have been needed for",
        )
    } else {
        live.excluding(crate::control::CHILD_EXCLUDED)
    }))
}

#[async_trait]
impl Skill for Subagent {
    fn name(&self) -> &str {
        if self.fork { SUBAGENT_FORK_NAME } else { SUBAGENT_NAME }
    }

    fn description(&self) -> &str {
        if self.fork { SUBAGENT_FORK_DESCRIPTION } else { SUBAGENT_DESCRIPTION }
    }

    fn positional_args(&self) -> Vec<String> {
        vec!["task".into()]
    }

    fn optional_args(&self) -> Vec<String> {
        vec!["name".into(), "background".into()]
    }

    fn prompt_guidance(&self) -> Option<&'static str> {
        Some(
            "Delegate a self-contained investigation with subagent (or \
             subagent-fork to hand over this conversation) when the work \
             would otherwise flood your context; you get back one report. With \
             'background=true' you keep working and the report arrives as a \
             message. When only waiting for their results remains, end your \
             turn instead of sleeping or polling; the next result starts a new \
             turn.",
        )
    }

    /// A full child conversation with up to `MAX_CHILD_HOPS` tool calls.
    /// The 120 s default would kill it mid-exploration.
    fn timeout(&self) -> Duration {
        CHILD_TIMEOUT
    }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let task = match args.get("task").and_then(|v| v.as_str()) {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => return fail("missing or empty `task` arg — say what the child should do"),
        };
        let name = match args.get("name").and_then(|v| v.as_str()).map(str::trim) {
            None | Some("") => None,
            Some(n) if valid_name(n) => Some(n.to_string()),
            Some(n) => {
                return fail(&format!(
                    "invalid agent name `{n}`: use 1-32 lower-case letters, digits or hyphens, \
                     starting with a letter, and not `{LEAD}`"
                ))
            }
        };
        let Some(client) = ctx.sub.summarizer.clone() else {
            return fail(
                "delegation needs an LLM but none is attached to this call — \
                 connect an LLM and retry",
            );
        };
        // A fork on its parent's exact prompt (port plan 4.3): the server has
        // just read that conversation, and reads only what follows it.
        let shared = ctx.sub.fork_system.clone().filter(|_| self.fork);
        let registry = child_registry(&self.registry, shared.is_some());
        let catalogue = registry
            .as_ref()
            .map(|r| r.catalogue_markdown_excluding(&[]))
            .filter(|c| !c.is_empty());

        // A fork with nothing to inherit is a `subagent` with a misleading
        // name: say so rather than silently running the other shape.
        let seed = if self.fork {
            match &ctx.sub.fork_seed {
                Some(s) if !s.is_empty() => s.as_ref().clone(),
                _ => {
                    return fail(
                        "nothing to fork — this conversation has no completed turn \
                         yet; use `subagent` with a self-contained task instead",
                    )
                }
            }
        } else {
            Vec::new()
        };

        let background = crate::control::flag_arg(args.get("background"));
        let charter = child_system(
            self.fork,
            catalogue.as_deref().filter(|_| shared.is_none()),
            ctx.sub.dialect,
        );
        let message = task_message(LEAD, &task);
        let (system, message) = match &shared {
            Some(parent) => (parent.to_string(), format!("{}\n\n{message}", fork_charter(&charter))),
            None => (charter, message),
        };
        let spec = RunSpec {
            label:    self.name().to_string(),
            system,
            seed,
            task:     message,
            max_hops: MAX_CHILD_HOPS,
            schema:   None,
            // Fresh conversation each time, so ids start at call-1.
            call_seq_start: 0,
        };
        let mut sub = child_sub(&ctx, background);
        let home = ctx.sub.children.clone().zip(ctx.sub.session_id);
        if background && home.is_none() {
            return fail("`background` needs a session to report back to — call it without");
        }
        if let Some((sink, parent)) = home.clone() {
            let seat = match sink.crew().reserve(parent, sub.cancel.clone().unwrap_or_default()) {
                Ok(seat) => seat,
                Err(full) => return fail(&full),
            };
            let start = ChildStart {
                parent,
                call_seq: ctx.sub.run_seq.or(ctx.sub.log_seq).unwrap_or(0),
                name,
                task: task.clone(),
                message: spec.task.clone(),
                system: spec.system.clone(),
                inherits: self.fork,
                shared: shared.is_some(),
            };
            match ChildLog::open(sink, start, seat).await {
                Ok(log) => {
                    sub.agent = Some(Arc::from(log.name.as_str()));
                    sub.child_log = Some(log);
                }
                Err(problem) => return fail(&problem),
            }
        }
        info!(
            skill = self.name(),
            seeded = spec.seed.len(),
            background,
            "delegate: starting child conversation"
        );
        ctx.sub.events.emit(protocol::Event::LogLine {
            level:   "INFO".into(),
            message: format!(
                "{}: delegating — {}",
                self.name(),
                crate::team::truncate_chars(&task, 120)
            ),
        });

        let transcript = runner::seed_transcript(&spec);
        let child = Child { client, registry, sub, transcript, spec };
        if let Some((sink, parent)) = home.filter(|_| background) {
            let name = child.name();
            child.detach(sink, parent);
            return SkillOutcome {
                ok: true,
                summary: format!(
                    "Agent `{name}` is working in the background. Its report arrives as a message \
                     when it finishes; do not wait for it with other calls. `{SEND_MESSAGE_NAME}` \
                     reaches it meanwhile."
                ),
            };
        }
        let cancel = child.sub.cancel.clone();
        match child.run().await.1 {
            Some(text) => SkillOutcome { ok: true, summary: text },
            None if runner::is_cancelled(&cancel) => {
                fail("the delegated agent was stopped before it finished")
            }
            None => fail("the delegated child produced nothing (every LLM call failed)"),
        }
    }
}

/// The sub-agent a child's conversation runs with.
///
/// Nobody answers a child's approval prompt: it is told so in its system
/// prompt, and the refusal is immediate. Its token is its own, so stopping
/// the agent does not stop the turn that started it; in the background it
/// also outlives that turn.
fn child_sub(ctx: &SkillContext, background: bool) -> ToolSubAgent {
    let mut sub = ctx.sub.clone().with_ask_denied(true);
    sub.cancel = Some(match &ctx.sub.cancel {
        Some(turn) if !background => turn.child_token(),
        _ => CancellationToken::new(),
    });
    if background {
        sub.events = Arc::new(Detached(ctx.sub.events.clone()));
    }
    sub
}

/// Events of a background child. Its tool rows belong to no turn on screen —
/// the frontend files a tool event under the one that is running — and its
/// own session has them.
struct Detached(Arc<dyn EventSink>);

impl EventSink for Detached {
    fn emit(&self, event: protocol::Event) {
        use protocol::Event::{ToolCallFinished, ToolCallStarted};
        if !matches!(event, ToolCallStarted { .. } | ToolCallFinished { .. }) {
            self.0.emit(event);
        }
    }
}

/// One child conversation, ready to run.
struct Child {
    client:     LlmClient,
    registry:   Option<Arc<SkillRegistry>>,
    sub:        ToolSubAgent,
    transcript: Vec<ChatMessage>,
    spec:       RunSpec,
}

impl Child {
    fn name(&self) -> String {
        self.sub.child_log.as_ref().map(|l| l.name.clone()).unwrap_or_default()
    }

    /// Run it and close its log: why it ended, and its report.
    async fn run(mut self) -> (&'static str, Option<String>) {
        let cancel = self.sub.cancel.clone();
        let report = runner::run_conversation(
            &self.client,
            self.registry.as_ref(),
            &self.sub,
            &mut self.transcript,
            &self.spec,
            &cancel,
        )
        .await;
        let reason = match &report {
            Some(_) => "stop",
            None if runner::is_cancelled(&cancel) => "interrupted",
            None => "error",
        };
        if let Some(log) = &self.sub.child_log {
            log.end(reason, report.as_ref().map(|r| r.hops).unwrap_or(0)).await;
        }
        (reason, report.map(|r| self.render(&r)))
    }

    /// Run it on its own, and report through `sink` when it ends.
    fn detach(self, sink: Arc<dyn ChildSessions>, parent: u64) {
        let (name, log) = (self.name(), self.sub.child_log.clone());
        tokio::spawn(async move {
            let (reason, text) = match tokio::time::timeout(CHILD_TIMEOUT, self.run()).await {
                Ok(end) => end,
                Err(_) => ("timeout", None),
            };
            // Already closed unless the timeout dropped the run.
            if let Some(log) = log {
                log.end(reason, 0).await;
            }
            // One the person stopped is news, not a reason to start a turn.
            let wake = reason != "interrupted";
            let notice = settlement_notice(&name, reason, text.as_deref());
            sink.settled(parent, &name, notice, wake).await;
        });
    }

    /// The caller sees only this string, so the grounding caveat has to
    /// travel with it: an all-prose child run reads exactly like a
    /// researched one otherwise.
    fn render(&self, report: &runner::Report) -> String {
        let mut out = String::new();
        if !report.verified(false) {
            out.push_str(
                "**UNVERIFIED — the child made no successful tool call, so nothing \
                 below was checked against the machine. Treat every claim about \
                 files, commands or output as its guess.**\n\n",
            );
        }
        out.push_str(crate::team::truncate_chars(report.text.trim(), MAX_REPORT_CHARS).trim_end());
        info!(
            skill = %self.spec.label,
            tool_ok = report.tool_ok,
            tool_err = report.tool_err,
            hops = report.hops,
            "delegate: child finished"
        );
        out
    }
}

/// `send-message`: more work, or news, for an agent that already exists.
#[derive(Default)]
pub struct SendMessage {
    registry: OnceLock<Weak<SkillRegistry>>,
}

impl SendMessage {
    /// See [`Subagent::attach_registry`].
    pub fn attach_registry(&self, registry: &Arc<SkillRegistry>) {
        let _ = self.registry.set(Arc::downgrade(registry));
    }
}

#[async_trait]
impl Skill for SendMessage {
    fn name(&self) -> &str {
        SEND_MESSAGE_NAME
    }

    fn description(&self) -> &str {
        "Send a message to an agent you delegated to. A running one reads it \
         at its next step; a finished one continues its conversation in the \
         background, and its answer arrives as a message."
    }

    fn positional_args(&self) -> Vec<String> {
        vec!["agent".into(), "message".into()]
    }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let arg = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let (agent, message) = (arg("agent"), arg("message"));
        if agent.is_empty() || message.is_empty() {
            return fail("both `agent` and `message` are required");
        }
        let Some((sink, parent)) = ctx.sub.children.clone().zip(ctx.sub.session_id) else {
            return fail("there are no agents outside a session");
        };
        let known = sink.list(parent).await;
        if !known.iter().any(|(name, _)| *name == agent) {
            let names: Vec<String> = known.iter().map(|(n, _)| format!("`{n}`")).collect();
            return fail(&if names.is_empty() {
                format!("no agent `{agent}` — nothing has been delegated in this session yet")
            } else {
                format!("no agent `{agent}` — this session has {}", names.join(", "))
            });
        }
        let delivered =
            || SkillOutcome { ok: true, summary: format!("message delivered to agent {agent}") };
        let crew = sink.crew();
        if crew.post(parent, &agent, &message_from(LEAD, &message)).await == Posted::Delivered {
            return delivered();
        }
        let Some(client) = ctx.sub.summarizer.clone() else {
            return fail("continuing an agent needs an LLM — connect one and retry");
        };
        let mut sub = child_sub(&ctx, true);
        let seat = match crew.reserve(parent, sub.cancel.clone().unwrap_or_default()) {
            Ok(seat) => seat,
            Err(full) => return fail(&full),
        };
        let past = match sink.resume(parent, &agent, task_message(LEAD, &message)).await {
            Ok(past) => past,
            Err(problem) => return fail(&problem),
        };
        sub.agent = Some(Arc::from(agent.as_str()));
        sub.child_log =
            Some(ChildLog::seated(sink.clone(), past.session_id, past.turn_id, agent.clone(), seat));
        let mut transcript = vec![ChatMessage::text("system", past.system.clone())];
        transcript.extend(past.messages);
        let spec = RunSpec {
            label:    agent.clone(),
            system:   past.system,
            seed:     Vec::new(),
            task:     String::new(),
            max_hops: MAX_CHILD_HOPS,
            schema:   None,
            call_seq_start: 0,
        };
        let registry = child_registry(&self.registry, past.shared);
        Child { client, registry, sub, transcript, spec }.detach(sink, parent);
        delivered()
    }
}

/// `list-agents`: who was delegated to here, and who is still working.
pub struct ListAgents;

#[async_trait]
impl Skill for ListAgents {
    fn name(&self) -> &str {
        LIST_AGENTS_NAME
    }

    fn description(&self) -> &str {
        "List the agents you delegated to in this session and whether each is \
         running."
    }

    fn positional_args(&self) -> Vec<String> {
        Vec::new()
    }

    async fn run(&self, _args: Value, ctx: SkillContext) -> SkillOutcome {
        let Some((sink, parent)) = ctx.sub.children.clone().zip(ctx.sub.session_id) else {
            return fail("there are no agents outside a session");
        };
        let running = sink.crew().running(parent);
        let mut out =
            format!("Agents running: {} (limit {})", running.len(), crate::limits::get().agents_running);
        for (name, description) in sink.list(parent).await {
            let state = if running.contains(&name) { "running" } else { "inactive" };
            out.push_str(&format!("\n{name} [{state}] — {description}"));
        }
        SkillOutcome { ok: true, summary: out }
    }
}

/// A fork's charter, sent with its task because the system prompt above it
/// is the parent's.
fn fork_charter(charter: &str) -> String {
    format!(
        "From here on you are not the main agent. {charter}\n\n\
         Call tools exactly as described at the start of this conversation, one per reply, at \
         most {MAX_CHILD_HOPS} in total. When you have what you need, reply with your final \
         report as plain text containing no tool call."
    )
}

/// The child's system prompt. Same grounding contract as a teammate's —
/// the failure mode is identical — plus the line that tells it which shape
/// it is, since that decides whether the seeded conversation is its own
/// work or someone else's.
fn child_system(fork: bool, catalogue: Option<&str>, dialect: protocol::ToolDialect) -> String {
    let mut charter = String::from(
        "You are a delegated agent inside the sica-rust desktop app, working \
         on ONE task handed to you by the main agent. You cannot ask \
         questions and nobody reads anything but your final report.\n\n\
         You cannot widen your permission scope. An operation that needs \
         approval is rejected: do not retry the denied operation; state the \
         limitation in your reply.\n\n\
         Delegation depth for `subagent`: current 1, maximum 1, remaining \
         levels 0. Do not call `subagent` at this depth; carry out the work \
         directly.\n\n",
    );
    if fork {
        charter.push_str(
            "The conversation above is the parent session's completed turns, \
             handed to you as context. Anything it shows a tool having done \
             really happened; anything still pending did not reach you.\n\n",
        );
    }
    if let Some(cat) = catalogue {
        charter.push_str(&format!(
            "You may use tools. To call one, {form}\
             One tool call per reply, at most {MAX_CHILD_HOPS} in total. When \
             you have what you need, reply with your final report as plain \
             text containing no tool-call line.\n\n\
             Available skills:\n{cat}\n\n",
            form = crate::dialect::child_form(dialect),
        ));
    }
    charter.push_str(
        "Keep your final report concise and factual. Quote exact values \
         (numbers, paths, errors) verbatim from tool output, and name the \
         files you actually opened. Start directly with content — no \
         preamble.\n\n\
         Grounding rule, and it is absolute: state a file's contents, a \
         command's output, or whether a path exists ONLY if a tool result in \
         this conversation shows it. You cannot see the disk otherwise. If \
         you have not run the tool, write `unverified:` in front of the claim \
         and name the call you would need — never invent output, and never \
         report a file as existing because the name sounds plausible.",
    );
    charter
}

fn fail(msg: &str) -> SkillOutcome {
    SkillOutcome { ok: false, summary: msg.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child is taught the call format its connection uses.
    #[test]
    fn the_childs_charter_follows_the_dialect() {
        let cat = Some("- **read-file** ('<path>')");
        let line = child_system(false, cat, protocol::ToolDialect::Line);
        assert!(line.contains("reply with a SINGLE line of exactly this form"), "{line}");
        assert!(!line.contains("<tool_call>"), "{line}");
        let hermes = child_system(false, cat, protocol::ToolDialect::Hermes);
        assert!(hermes.contains("<tool_call>\n    {\"name\": \"read-file\""), "{hermes}");
        assert!(!hermes.contains("SINGLE line"), "{hermes}");
        assert!(hermes.contains("One tool call per reply"), "{hermes}");
        // With no tools there is no call format to state.
        assert_eq!(
            child_system(false, None, protocol::ToolDialect::Line),
            child_system(false, None, protocol::ToolDialect::Hermes),
        );
    }
    use crate::subagent::ToolSubAgent;
    use protocol::Event;
    use std::sync::Mutex;

    struct Silent;
    impl crate::agent::EventSink for Silent {
        fn emit(&self, _ev: Event) {}
    }

    struct Capture(Mutex<Vec<Event>>);
    impl crate::agent::EventSink for Capture {
        fn emit(&self, ev: Event) {
            self.0.lock().unwrap().push(ev);
        }
    }

    fn ctx() -> SkillContext {
        SkillContext { sub: ToolSubAgent::root(Arc::new(Silent)) }
    }

    #[test]
    fn the_two_shapes_differ_in_name_and_in_what_the_task_must_say() {
        let fresh = Subagent::fresh();
        let fork = Subagent::forking();
        assert_eq!(fresh.name(), SUBAGENT_NAME);
        assert_eq!(fork.name(), SUBAGENT_FORK_NAME);
        // The description is what tells the caller how to write the task.
        assert!(fresh.description().contains("standalone"));
        assert!(fork.description().contains("inherits"));
        assert_ne!(fresh.description(), fork.description());
    }

    #[test]
    fn a_settlement_notice_says_how_it_ended_and_what_it_left() {
        let done = settlement_notice("scout", "stop", Some("  beta.txt \n"));
        assert!(done.starts_with("Background subagent scout finished and will do no further work"));
        assert!(done.contains("\nStop reason: stop\n"));
        assert!(done.ends_with("Its closing message:\n\nbeta.txt"));
        let failed = settlement_notice("scout", "error", None);
        assert!(failed.contains("failed before it finished."));
        assert!(failed.ends_with("It left no closing message."));
        assert!(settlement_notice("a", "timeout", None).contains("was stopped before"));
    }

    /// 4.3: a fork on its parent's prompt sees the same catalogue, word for
    /// word, and the tools it may not use refuse when called.
    #[tokio::test]
    async fn a_shared_prompt_keeps_the_catalogue_and_refuses_at_the_call() {
        let mut live = SkillRegistry::new();
        live.register(Arc::new(Subagent::fresh()));
        live.register(Arc::new(ListAgents));
        let live = Arc::new(live);
        let slot = OnceLock::new();
        let _ = slot.set(Arc::downgrade(&live));
        let shared = child_registry(&slot, true).unwrap();
        assert_eq!(shared.catalogue_markdown(), live.catalogue_markdown());
        let out = shared.get(SUBAGENT_NAME).unwrap().run(Value::Null, ctx()).await;
        assert!(!out.ok && out.summary.contains("cannot use this tool"), "{}", out.summary);
        assert!(child_registry(&slot, false).unwrap().get(SUBAGENT_NAME).is_none());
    }

    /// Tool rows of a background agent would land in whatever turn is on
    /// screen.
    #[test]
    fn a_background_agent_shows_no_tool_rows_of_its_own() {
        let seen = Arc::new(Capture(Mutex::new(Vec::new())));
        let sink = Detached(seen.clone());
        sink.emit(Event::LogLine { level: "INFO".into(), message: "kept".into() });
        sink.emit(Event::ToolCallStarted {
            id: 1,
            parent_id: None,
            depth: 1,
            name: "grep".into(),
            args_preview: String::new(),
            expectation: String::new(),
            args_json: String::new(),
            call_seq: 0,
        });
        assert_eq!(seen.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn agent_names_follow_the_rule() {
        for ok in ["a", "scout", "agent-1", "x2"] {
            assert!(valid_name(ok), "{ok}");
        }
        let long = "a".repeat(33);
        for bad in ["", "lead", "Scout", "1st", "a b", "-a", "a_b", long.as_str()] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn missing_task_fails_before_needing_an_llm() {
        let out = Subagent::fresh().run(serde_json::json!({}), ctx()).await;
        assert!(!out.ok);
        assert!(out.summary.contains("`task`"), "{}", out.summary);
        let out = Subagent::fresh()
            .run(serde_json::json!({"task": "   "}), ctx())
            .await;
        assert!(!out.ok);
    }

    #[tokio::test]
    async fn without_an_llm_it_fails_cleanly_rather_than_hanging() {
        let out = Subagent::fresh()
            .run(serde_json::json!({"task": "look at README"}), ctx())
            .await;
        assert!(!out.ok);
        assert!(out.summary.contains("needs an LLM"), "{}", out.summary);
    }

    #[tokio::test]
    async fn forking_with_no_completed_turn_says_so_instead_of_running_fresh() {
        // `fork_seed` is unset: silently behaving like `subagent` would hide
        // that the child never saw the conversation the caller assumed.
        let cap = Arc::new(Capture(Mutex::new(Vec::new())));
        let sub = ToolSubAgent::root(cap).with_summarizer(llm::client::LlmClient::new(
            "http://127.0.0.1:1",
            "m",
            None,
        ));
        let out = Subagent::forking()
            .run(serde_json::json!({"task": "continue"}), SkillContext { sub })
            .await;
        assert!(!out.ok);
        assert!(out.summary.contains("nothing to fork"), "{}", out.summary);
    }

    struct Echo;
    #[async_trait]
    impl Skill for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn positional_args(&self) -> Vec<String> {
            vec!["text".into()]
        }
        async fn run(&self, args: Value, _ctx: SkillContext) -> SkillOutcome {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            SkillOutcome { ok: true, summary: format!("echoed {text}") }
        }
    }

    /// One whole child conversation on a connection whose dialect is
    /// `hermes`: the child's prompt teaches that form, a call it botches is
    /// corrected in that form (with no switch offered), and a call written
    /// in it runs.
    #[tokio::test]
    async fn a_child_is_taught_and_corrected_in_the_connections_dialect() {
        use llm::mock::{Behaviour, MockServer};
        // The mock pops from the back, so the script reads last reply first.
        let server = MockServer::start(vec![
            Behaviour::ok("The echo tool answered: echoed hi"),
            Behaviour::ok("<tool_call>\n{\"name\": \"echo\", \"arguments\": {\"text\": \"hi\"}}\n</tool_call>"),
            // First: a JSON body the lenient reader cannot repair.
            Behaviour::ok("```tool_call\n{\"skill\": \"echo\", \"args\": {\"text\": \"hi\"}, }\n```"),
        ])
        .await
        .unwrap();

        let mut reg = SkillRegistry::new();
        reg.register(Arc::new(Echo));
        let reg = Arc::new(reg);
        let subagent = Subagent::fresh();
        subagent.attach_registry(&reg);
        let sub = ToolSubAgent::root(Arc::new(Silent))
            .with_summarizer(llm::client::LlmClient::new(server.base_url.clone(), "m", None))
            .with_dialect(protocol::ToolDialect::Hermes);
        let out = subagent
            .run(serde_json::json!({"task": "say hi through echo"}), SkillContext { sub })
            .await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("echoed hi"), "{}", out.summary);

        let requests = server.requests().await;
        assert_eq!(requests.len(), 3, "prompt, correction, result");
        let first = &requests[0].1;
        assert!(first.contains("reply with exactly this form and nothing else"), "{first}");
        assert!(first.contains("<tool_call>"), "{first}");
        assert!(!first.contains("SINGLE line"), "{first}");
        let second = &requests[1].1;
        assert!(second.contains("in the `hermes` format this session uses"), "{second}");
        assert!(!second.contains("set-dialect"), "a child cannot switch: {second}");
        assert!(requests[2].1.contains("echoed hi"), "the hermes call ran");
    }

    #[test]
    fn child_system_states_the_grounding_rule_and_the_seed_provenance() {
        let fresh = child_system(false, Some("- **read-file** ('path') — read"), protocol::ToolDialect::Line);
        assert!(fresh.contains("Grounding rule"));
        assert!(fresh.contains("read-file"));
        assert!(!fresh.contains("parent session's completed turns"));
        let forked = child_system(true, None, protocol::ToolDialect::Line);
        assert!(forked.contains("parent session's completed turns"));
        assert!(forked.contains("Grounding rule"));
    }

    #[test]
    fn children_cannot_delegate_further_or_reach_harness_controls() {
        for name in [SUBAGENT_NAME, SUBAGENT_FORK_NAME, crate::team::AGENT_TEAM_NAME] {
            assert!(
                crate::control::CHILD_EXCLUDED.contains(&name),
                "{name} must be hidden from a delegated child"
            );
        }
        assert!(crate::control::CHILD_EXCLUDED.contains(&crate::control::ASK_USER_NAME));
    }
}
