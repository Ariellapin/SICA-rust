//! Chat session bookkeeping + LLM connection wiring used by the dispatcher.
//!
//! Sessions are append-only event logs ([`SessionLog`]); the history sent
//! to the model is derived from them on every hop. Nothing in this module
//! mutates a message list — every persistence site is an [`append_event`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use base64::Engine as _;
use protocol::{Event, Frame, LlmOptions, LlmState, MessageDump, PermissionMode, SessionDump, SessionMeta, UserImage};
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use agents::goal::Goal;
use agents::meter::TokenMeter;
use agents::pipeline::{PermissionPolicy, PlanModePolicy, ReadBeforeEdit, RepeatReminder, ToolPolicy};
use agents::{
    BrokerSet, EventSink, SkillRegistry, ToolFailureSink, ToolSubAgent,
};
use llm::client::{ChatContent, ChatMessage, ContentPart, ImageUrl, LlmClient};
use sica_core::event::{ContextSource, EventKind, SurfaceEntry, SurfaceOp, TurnSource};
use sica_core::message::{Message, Role};

use crate::hooks;
use crate::inbox::{Inbound, Inbox};
use crate::sessions_store::{self, SessionLog};
use crate::title_gen;
use crate::verdict;

/// Hard cap on tool hops within one user message. Stops a model from
/// ping-ponging skill calls forever when it cannot decide a final answer.
/// Generous because the documented workflow spends hops on `read-file`ing
/// `skills/*.md` contracts before the real calls.
/// `limits::tool_hops`, 12 unless the person changed it.
fn max_tool_hops() -> u8 {
    agents::limits::get().tool_hops.min(u8::MAX as u32) as u8
}

/// Replies per turn that may carry nothing but reasoning before the turn
/// ends as `empty` (and goes to the completion check). Each one is answered
/// with `runner::empty_reply_correction` and a retry with thinking off.
const MAX_EMPTY_NUDGES: u8 = 2;

/// Bytes of a reasoning-only reply's thinking handed back with the nudge
/// when no drafted call was found in it.
const REASONING_TAIL_BYTES: usize = 1200;

/// Nudges spent on the reasoning-only stall in progress.
///
/// [`MAX_EMPTY_NUDGES`] is a budget per *stall*, not per turn: it guards
/// against a model that answers the nudge with another reasoning-only
/// reply, not against a long turn that stalls more than twice with real
/// work in between. `sessions/112` spent both nudges on two stalls it
/// recovered from in full — text, a tool call, an outcome — and then
/// ended its turn on a third with nothing left to send, so the operator
/// read "still replied with reasoning only after 2 request(s) to act"
/// about a model that had complied with both.
#[derive(Default)]
struct EmptyReplyBudget {
    spent: u8,
}

impl EmptyReplyBudget {
    /// A reasoning-only reply arrived. `Some(n)` is the nudge to send, the
    /// `n`th of [`MAX_EMPTY_NUDGES`] for this stall; `None` means the stall
    /// has already been answered that many times and the turn ends.
    fn nudge(&mut self) -> Option<u8> {
        if self.spent >= MAX_EMPTY_NUDGES {
            return None;
        }
        self.spent += 1;
        Some(self.spent)
    }

    /// A reply that said or called something: the stall is over, and a
    /// later one in the same turn starts from the full budget.
    fn recovered(&mut self) {
        self.spent = 0;
    }
}

/// Largest resolved-argument blob recorded on a durable `ToolCall`. Past it
/// the field is omitted and a rebuilt row falls back to `args_preview`; the
/// whole log is parsed at every backend start, so a megabyte of `write-file`
/// body would be paid for on every one.
const LOGGED_ARGS_JSON_MAX: usize = 64 * 1024;

/// Title given to a freshly minted session. Used both at creation time and
/// as the trigger for the auto-title agent — if the title still matches
/// this format after the first response, we replace it with a summary.
pub fn default_title(id: u64) -> String {
    format!("Session {id}")
}

pub type Sessions = Arc<Mutex<HashMap<u64, SessionLog>>>;

#[derive(Clone)]
pub struct ChatHub {
    pub sessions:      Sessions,
    pub next_id:       Arc<AtomicU64>,
    pub next_turn:     Arc<AtomicU64>,
    pub llm:           Arc<Mutex<Option<LlmClient>>>,
    pub llm_state:     Arc<Mutex<LlmState>>,
    pub out_tx:        mpsc::UnboundedSender<Frame>,
    pub event_sink:    Arc<dyn EventSink>,
    /// Skill catalogue used to dispatch `tool_call` blocks parsed from the
    /// assistant's reply. Shared (immutable post-startup) so cloning a hub
    /// does not copy the map.
    pub skills:        Arc<SkillRegistry>,
    /// Forwards each failed sub-agent tool call into the idealist daemon.
    /// `None` only in test contexts where the daemon isn't running.
    pub failure_sink:  Option<Arc<dyn ToolFailureSink>>,
    /// One cancellation token per session for the currently-running user
    /// turn. `InterruptTurn` looks the session's token up and fires it,
    /// which propagates into `run_turn` / `chat_stream`. The `u64` is a
    /// monotonically-increasing marker so a finishing turn can avoid
    /// removing a *later* turn's token from the slot.
    pub active_turns:  Arc<Mutex<HashMap<u64, (u64, CancellationToken)>>>,
    pub next_marker:   Arc<AtomicU64>,
    /// Options the FE sent with the last successful `ConnectLlm`.
    pub llm_opts:      Arc<Mutex<LlmOptions>>,
    /// Effective prompt window (configured or auto-detected at connect).
    pub context_window: Arc<AtomicU32>,
    /// Repeat-tool-reminder policy per session (`agents::pipeline`). A new
    /// user message drops the entry; every sub-agent of the session shares
    /// the instance, so denied calls count exactly like executed ones.
    pub repeat:        Arc<Mutex<HashMap<u64, Arc<RepeatReminder>>>>,
    /// Observed file versions per session for read-before-edit.
    pub read_seen:     Arc<Mutex<HashMap<u64, Arc<ReadBeforeEdit>>>>,
    /// Permission mode per session. Absent = default (`WorkspaceWrite`);
    /// restored from the log's latest `PermissionMode` event on load.
    pub permissions:   Arc<Mutex<HashMap<u64, PermissionMode>>>,
    /// Plan-mode flag per session; restored from the log on load.
    pub plans:         Arc<Mutex<HashMap<u64, bool>>>,
    /// Selected agent preset per session (guide §5.2), restored from the
    /// log's latest `AgentPreset` event. Absent = no preset: the default
    /// persona-less prompt against the full registry.
    pub presets:       Arc<Mutex<HashMap<u64, String>>>,
    /// Human-in-the-loop rendezvous for pipeline approvals and questions.
    pub brokers:       Arc<BrokerSet>,
    /// Usage-anchored token meter per session (`agents::meter`). Anchored on
    /// the provider's own `usage` after each successful request; cleared on
    /// reconnect.
    pub meters:        Arc<Mutex<HashMap<u64, TokenMeter>>>,
    /// What is waiting to enter each session's loop (`crate::inbox`): user
    /// messages sent while a turn was running, mid-turn steers, and context
    /// the runtime wants the model to see at its next step.
    pub inbox:         Arc<Inbox>,
    /// Background jobs (`agents::jobs`). `main.rs` builds this *before* the
    /// skill registry — the shell skills need it to start a job — and
    /// hands it over with [`Self::with_jobs`], so the hub and the skills
    /// share one registry.
    pub jobs:          Arc<agents::JobRegistry>,
    /// The delegated agents running now (`agents::crew`).
    pub crew:          Arc<agents::crew::Crew>,
    /// Durable objective per session (`agents::goal`), restored from the
    /// log's latest `GoalChange` on load.
    pub goals:         Arc<Mutex<HashMap<u64, Goal>>>,
    /// Sessions whose goal is *armed* — the round driver only opens rounds
    /// for these. Deliberately not persisted and empty at startup: a
    /// backend restart must never resume an autonomous loop on its own, so
    /// a restored active goal waits for `/goal continue`.
    pub goal_armed:    Arc<Mutex<HashSet<u64>>>,
    /// Continuation turns the completion check has opened per session,
    /// since that session's last human message (`backend::verdict`).
    /// Process-local for the same reason `goal_armed` is: a restart must
    /// not resume a continuation the person never saw.
    pub auto_cont:     Arc<Mutex<HashMap<u64, verdict::Spent>>>,
    pub next_goal_id:  Arc<AtomicU64>,
    /// User hooks from `.sica/hooks.json` (guide §13.1). Read once at
    /// startup: a hooks file that could change under a running turn
    /// would make two calls in one turn answer to different rules.
    pub hooks:         Arc<hooks::HookConfig>,
    /// The workspace registry (guide §3.9): which directories the user
    /// has registered, and the manual order of the sessions in each.
    /// Invisible to models — no skill reads it.
    pub workspaces:    Arc<crate::workspaces::Registry>,
    /// Active reminders per session (guide §12.8), a fold of the log's
    /// `Schedule` rows kept resident so the timer never re-reads a log to
    /// find out nothing is due.
    pub schedules:     Arc<Mutex<HashMap<u64, Vec<sica_core::project::ScheduleRecord>>>>,
    /// The scheduled tasks (port plan Wave 5), which no session owns.
    pub tasks:         Arc<agents::tasks::Store>,
    /// Sessions whose approval policy is `never` (guide §10.2): an `Ask`
    /// is refused deterministically instead of reaching the broker.
    /// Restored from the log's `Command { name: "approval" }` rows.
    pub approval_never: Arc<Mutex<HashSet<u64>>>,
    /// Long-term memory (`memories/long-term.json`). One instance for the
    /// whole process — the tools, the background keeper and Settings all
    /// write through it — so its lock really does serialise every
    /// read-modify-write of the document.
    pub memory:        Arc<agents::long_term::Store>,
}

/// Wave-3 per-session control plane, shared with the turn task: the pieces
/// a dispatch needs beyond the skill map (policies, brokers, mode maps).
/// Cloned into the spawned turn so the loop sees mode flips live.
#[derive(Clone)]
struct ControlState {
    events:       Arc<dyn EventSink>,
    failure_sink: Option<Arc<dyn ToolFailureSink>>,
    permissions:  Arc<Mutex<HashMap<u64, PermissionMode>>>,
    plans:        Arc<Mutex<HashMap<u64, bool>>>,
    repeat:       Arc<Mutex<HashMap<u64, Arc<RepeatReminder>>>>,
    read_seen:    Arc<Mutex<HashMap<u64, Arc<ReadBeforeEdit>>>>,
    brokers:      Arc<BrokerSet>,
    goals:        Arc<Mutex<HashMap<u64, Goal>>>,
    /// Who opened the turn this state belongs to. The goal skills' authority
    /// check reads it: an automatic round may not set or pause its own
    /// objective. Carried here rather than passed down four call layers.
    turn_source:  TurnSource,
    /// Sessions whose goal is *armed*. Process-local by design (§12.3) —
    /// see `ControlState::armed`.
    arm_set:      Arc<Mutex<HashSet<u64>>>,
    /// See [`ChatHub::auto_cont`].
    auto_cont:    Arc<Mutex<HashMap<u64, verdict::Spent>>>,
    next_goal:    Arc<AtomicU64>,
    /// User hooks, so a dispatch can put `HooksPolicy` in the pipeline.
    hooks:        Arc<hooks::HookConfig>,
    /// Where an orchestrated run's durable rows go (§6.11).
    runs:         Arc<dyn agents::subagent::RunNotifier>,
    /// Where a delegated child's conversation is recorded (port plan 4.1).
    children:     Arc<dyn agents::subagent::ChildSessions>,
    /// See [`ChatHub::schedules`].
    schedules:    Arc<Mutex<HashMap<u64, Vec<sica_core::project::ScheduleRecord>>>>,
    /// See [`ChatHub::tasks`].
    tasks:        Arc<agents::tasks::Store>,
    /// See [`ChatHub::approval_never`].
    approval_never: Arc<Mutex<HashSet<u64>>>,
    /// See [`ChatHub::memory`].
    memory:       Arc<agents::long_term::Store>,
    /// The live connection options. `set-dialect` writes the call syntax
    /// here, and every hop reads it back when it builds the prompt.
    llm_opts:     Arc<Mutex<LlmOptions>>,
}

impl ControlState {
    async fn mode(&self, session_id: u64) -> PermissionMode {
        self.permissions
            .lock()
            .await
            .get(&session_id)
            .copied()
            .unwrap_or_default()
    }

    async fn plan_active(&self, session_id: u64) -> bool {
        self.plans.lock().await.get(&session_id).copied().unwrap_or(false)
    }

    async fn reminder(&self, session_id: u64) -> Arc<RepeatReminder> {
        self.repeat
            .lock()
            .await
            .entry(session_id)
            .or_insert_with(|| Arc::new(RepeatReminder::new()))
            .clone()
    }

    async fn reader(&self, session_id: u64, cwd: &Path) -> Arc<ReadBeforeEdit> {
        self.read_seen
            .lock()
            .await
            .entry(session_id)
            .or_insert_with(|| Arc::new(ReadBeforeEdit::new(cwd.to_path_buf())))
            .clone()
    }

    /// One fully-wired sub-agent for a main-agent dispatch: policies from
    /// the session's live mode/plan, shared per-session policy state, the
    /// broker rendezvous, and the usual summarizer / cancel / spill / sink.
    async fn sub_agent(
        &self,
        sessions: &Sessions,
        session_id: u64,
        client: &LlmClient,
        cancel: CancellationToken,
    ) -> ToolSubAgent {
        let mode = self.mode(session_id).await;
        let plan = self.plan_active(session_id).await;
        let reminder = self.reminder(session_id).await;
        // The session's own working directory (guide §3.9): every policy
        // that fences a path, and every skill that resolves one, has to
        // agree on it, so it is resolved once here and handed down.
        let root = session_cwd(sessions, session_id).await;
        let reader = self.reader(session_id, &root).await;
        // The hook policy goes in only when hooks are configured: an
        // always-present policy that answers `Allow` still costs a lock and
        // a payload build on every call, and the common case is no hooks.
        let mut policies: Vec<Arc<dyn ToolPolicy>> = vec![
            Arc::new(PermissionPolicy { mode, workspace_root: root.clone() }) as Arc<dyn ToolPolicy>,
            Arc::new(PlanModePolicy { active: plan }) as Arc<dyn ToolPolicy>,
            reader as Arc<dyn ToolPolicy>,
            reminder as Arc<dyn ToolPolicy>,
        ];
        if !self.hooks.is_empty() {
            policies.push(Arc::new(crate::hooks::HooksPolicy {
                config:   self.hooks.clone(),
                sessions: sessions.clone(),
                events:   self.events.clone(),
            }) as Arc<dyn ToolPolicy>);
        }
        let mut sub = ToolSubAgent::root(self.events.clone())
            .with_summarizer(client.clone())
            .with_cancel(cancel)
            .with_spill_label(session_id.to_string())
            .with_brokers(self.brokers.clone())
            .with_session(session_id)
            .with_plan_active(plan)
            .with_cwd(Some(root))
            .with_runs(self.runs.clone())
            .with_children(self.children.clone())
            .with_policies(policies)
            .with_ask_denied(self.approval_never.lock().await.contains(&session_id))
            // Read per dispatch, so a `set-dialect` earlier in the turn
            // already reaches the children this call starts. Passed
            // whatever the tool mode: a child is text-protocol even when
            // the main agent uses native function calling.
            .with_dialect(self.llm_opts.lock().await.tool_dialect);
        if let Some(fs) = self.failure_sink.clone() {
            sub = sub.with_failure_sink(fs);
        }
        // `subagent-fork` seeds its child from this; absent on a session
        // whose first turn has not finished yet, and the skill says so
        // rather than silently running a fresh child.
        if let Some((seed, system)) = fork_seed(sessions, session_id).await {
            sub = sub.with_fork_seed(seed);
            sub.fork_system = system;
        }
        sub
    }

    /// Feed one pipeline notice to the model as `ToolNotice` context plus a
    /// WARN log line. The reminder advises — it never blocks the call.
    async fn inject_notices(
        &self,
        sessions: &Sessions,
        session_id: u64,
        notices: Vec<String>,
    ) {
        for notice in notices {
            warn!(session_id, "repeat-tool reminder issued");
            self.events.emit(Event::LogLine {
                level: "WARN".into(),
                message: "loop guard: called repeatedly with identical arguments — \
                          reminder injected"
                    .into(),
            });
            append_event(sessions, session_id, EventKind::ContextInjected {
                surface: SurfaceOp::Append,
                source: ContextSource::ToolNotice,
                content: notice,
            })
            .await;
        }
    }

    /// Manual repeat counting for outcomes that bypassed the pipeline
    /// (hop-limit, unknown skill): failed and unknown calls count too — a
    /// model hammering a failing call is exactly the loop worth breaking.
    async fn observe(
        &self,
        sessions: &Sessions,
        session_id: u64,
        skill: &str,
        args: &serde_json::Value,
    ) {
        let notice = self.reminder(session_id).await.observe(skill, args);
        if let Some(notice) = notice {
            self.inject_notices(sessions, session_id, vec![notice]).await;
        }
    }

    /// Run a harness-control skill (`todo-write`, `exit-plan-mode`) without
    /// a sub-agent: both mutate the session log, and `exit-plan-mode`
    /// concludes the turn. Chips are emitted here so the transcript shows
    /// the call like any other. Returns the outcome and whether the turn
    /// ends now.
    #[allow(clippy::too_many_arguments)]
    /// This session's goal, if it has one.
    async fn goal(&self, session_id: u64) -> Option<Goal> {
        self.goals.lock().await.get(&session_id).cloned()
    }

    /// Whether the round driver may open rounds for this session. Process
    /// state, never persisted: an active goal comes back disarmed after a
    /// restart and waits for a human to say continue.
    async fn armed(&self, session_id: u64) -> bool {
        self.arm_set.lock().await.contains(&session_id)
    }

    /// What the completion check has spent on the human message the
    /// current turn descends from.
    async fn auto_continues(&self, session_id: u64) -> verdict::Spent {
        self.auto_cont.lock().await.get(&session_id).copied().unwrap_or_default()
    }

    /// Count one continuation, returning its 1-based attempt number. Bumped
    /// *before* the turn runs, so a continuation that crashes still costs an
    /// attempt — the same reasoning that records a goal round up front.
    async fn bump_auto_continue(&self, session_id: u64) -> u8 {
        self.auto_cont.lock().await.entry(session_id).or_default().open()
    }

    /// The continuation that just ended got work done: it does not count
    /// against the stalled allowance (`verdict::Spent`).
    async fn refund_auto_continue(&self, session_id: u64) {
        if let Some(spent) = self.auto_cont.lock().await.get_mut(&session_id) {
            spent.refund();
        }
    }

    async fn set_armed(&self, session_id: u64, on: bool) {
        let mut g = self.arm_set.lock().await;
        if on {
            g.insert(session_id);
        } else {
            g.remove(&session_id);
        }
    }

    /// Persist a goal change, remember it, and push it to the FE. Every
    /// mutation goes through here so the three copies — log, memory,
    /// frontend — cannot drift.
    async fn put_goal(&self, sessions: &Sessions, session_id: u64, goal: Goal) {
        append_event(sessions, session_id, EventKind::GoalChange {
            goal_id:        goal.id,
            revision:       goal.revision,
            objective:      goal.objective.clone(),
            phase:          goal.phase,
            rounds_started: goal.rounds_started,
            max_rounds:     goal.max_rounds,
            blocker:        goal.blocker.clone(),
        })
        .await;
        // A goal that can no longer run rounds is disarmed as a matter of
        // course: leaving it armed would restart the loop the moment
        // someone resumed it.
        if !goal.rounds_left() {
            self.set_armed(session_id, false).await;
        }
        let armed = self.armed(session_id).await;
        self.events.emit(Event::GoalChanged {
            session_id,
            goal: Some(goal_dump(&goal, armed)),
        });
        self.goals.lock().await.insert(session_id, goal);
    }

    /// `set-dialect`: the model picks the call syntax the text protocol
    /// teaches it (`agents::dialect`). The live options change at once, so
    /// the next hop's prompt carries the new form; `ToolDialectChanged`
    /// has the frontend write it to the provider's file, which is what
    /// makes the choice last past this connection.
    async fn dialect_control(&self, args: &serde_json::Value) -> agents::SkillOutcome {
        let dialect = match agents::dialect::parse_arg(args) {
            Ok(d) => d,
            Err(summary) => return agents::SkillOutcome { ok: false, summary },
        };
        let previous = {
            let mut opts = self.llm_opts.lock().await;
            if opts.tool_mode.native() {
                return agents::SkillOutcome {
                    ok: false,
                    summary: "this connection uses native function calling — there is no \
                              text call format to change"
                        .into(),
                };
            }
            std::mem::replace(&mut opts.tool_dialect, dialect)
        };
        if previous != dialect {
            self.events.emit(Event::LogLine {
                level:   "INFO".into(),
                message: format!(
                    "LLM: the model switched its tool-call format from `{}` to `{}`",
                    previous.label(),
                    dialect.label(),
                ),
            });
            self.events.emit(Event::ToolDialectChanged { dialect });
        }
        agents::SkillOutcome { ok: true, summary: agents::dialect::switched_message(dialect) }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_control(
        &self,
        sessions: &Sessions,
        name: &str,
        args: &serde_json::Value,
        args_preview: &str,
        expectation: &str,
        session_id: u64,
        call_seq: u64,
        cancel: &CancellationToken,
    ) -> (agents::SkillOutcome, bool) {
        let id = agents::subagent::next_tool_id();
        let started = std::time::Instant::now();
        self.events.emit(Event::ToolCallStarted {
            id,
            parent_id: None,
            depth: 0,
            name: name.to_string(),
            args_preview: args_preview.to_string(),
            expectation: expectation.to_string(),
            args_json: args.to_string(),
            call_seq,
        });
        let (outcome, conclude) = self
            .handle_control_body(sessions, name, args, session_id, cancel)
            .await;
        self.events.emit(Event::ToolCallFinished {
            id,
            ok: outcome.ok,
            summary: outcome.summary.clone(),
            // Harness controls have no summariser between them and the model.
            output: outcome.summary.clone(),
            duration_ms: started.elapsed().as_millis() as u64,
        });
        (outcome, conclude)
    }

    async fn handle_control_body(
        &self,
        sessions: &Sessions,
        name: &str,
        args: &serde_json::Value,
        session_id: u64,
        cancel: &CancellationToken,
    ) -> (agents::SkillOutcome, bool) {
        let source = self.turn_source;
        let fail = |summary: &str| agents::SkillOutcome { ok: false, summary: summary.into() };
        if name == agents::control::TODO_WRITE_NAME {
            // Accepts the real array as well as its JSON text — the tool
            // schema says `string`, native models often send the array.
            let raw = args.get("items").unwrap_or(&serde_json::Value::Null).clone();
            match agents::control::parse_todo_items(&raw) {
                Err(e) => (fail(&e), false),
                Ok(items) => {
                    let total = items.len();
                    let active = items
                        .iter()
                        .filter(|t| t.status == protocol::TodoStatus::InProgress)
                        .count();
                    append_event(sessions, session_id, EventKind::TodoWrite {
                        items: items.clone(),
                    })
                    .await;
                    self.events.emit(Event::TodosChanged { session_id, items });
                    (
                        agents::SkillOutcome {
                            ok: true,
                            summary: format!(
                                "todo list updated: {total} items, {active} in progress"
                            ),
                        },
                        false,
                    )
                }
            }
        } else if name == agents::control::EXIT_PLAN_MODE_NAME {
            let plan = args
                .get("plan")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if plan.is_empty() {
                return (
                    fail("missing or empty `plan` arg — pass the full plan markdown"),
                    false,
                );
            }
            if !self.plan_active(session_id).await {
                return (
                    fail("`exit-plan-mode` outside plan mode — nothing to exit"),
                    false,
                );
            }
            let question = format!(
                "The agent proposes this plan for approval:\n\n{plan}\n\n\
                 Approve it (leaves plan mode), or keep planning?"
            );
            let options = vec!["Approve".to_string(), "Keep planning".to_string()];
            match self
                .brokers
                .ask_question(
                    &self.events,
                    session_id,
                    &question,
                    None,
                    &options,
                    false,
                    Some(cancel.clone()),
                )
                .await
            {
                None => (
                    fail("plan review got no answer (timeout or interrupt) — staying in plan mode"),
                    false,
                ),
                Some(answer) if answer.trim().eq_ignore_ascii_case("approve") => {
                    self.plans.lock().await.insert(session_id, false);
                    append_event(sessions, session_id, EventKind::PlanMode { active: false }).await;
                    self.events.emit(Event::PlanModeChanged { session_id, active: false });
                    self.events.emit(Event::LogLine {
                        level: "INFO".into(),
                        message: "plan approved — plan mode off".into(),
                    });
                    (
                        agents::SkillOutcome {
                            ok: true,
                            summary: "plan approved by the user — plan mode is now off; \
                                      execute or summarise the plan directly"
                                .into(),
                        },
                        true,
                    )
                }
                Some(feedback) => (
                    fail(&format!("keeping plan mode: {feedback}")),
                    false,
                ),
            }
        } else if agents::control::is_schedule_skill(name) {
            (self.schedule_control(sessions, name, args, session_id).await, false)
        } else if agents::tasks::is_task_skill(name) {
            let cwd = session_cwd(sessions, session_id).await;
            let by = agents::tasks::Caller { session_id, cwd: &cwd, source };
            let done = agents::tasks::control(&self.tasks, name, args, &by, now_secs());
            if done.is_ok() && name != agents::tasks::TASK_LIST_NAME {
                self.events.emit(Event::ScheduledTasksChanged { tasks: self.tasks.list() });
            }
            let outcome = match done {
                Ok(summary) => agents::SkillOutcome { ok: true, summary },
                Err(e) => fail(&e),
            };
            (outcome, false)
        } else if agents::remember::is_memory_skill(name) {
            (self.memory_control(sessions, name, args, session_id).await, false)
        } else if name == agents::dialect::SET_DIALECT_NAME {
            (self.dialect_control(args).await, false)
        } else if name == agents::goal::CREATE_GOAL_NAME {
            let objective = args
                .get("objective")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(objective) = objective else {
                return (
                    fail("missing `objective` — say what the goal is, concretely"),
                    false,
                );
            };
            if !agents::goal::human_turn(source) {
                return (
                    fail(
                        "only the user can set a goal — an automatic round cannot \
                         give itself a new objective",
                    ),
                    false,
                );
            }
            if let Some(existing) = self.goal(session_id).await {
                if !existing.phase.is_terminal() {
                    return (
                        fail(&format!(
                            "this session already has a goal — finish or block it \
                             first:\n{}",
                            existing.summary()
                        )),
                        false,
                    );
                }
            }
            let max_rounds = agents::goal::parse_max_rounds(args.get("max_rounds"));
            let id = self.next_goal.fetch_add(1, Ordering::Relaxed);
            let goal = Goal::new(id, objective.to_string(), max_rounds);
            // A goal created in a human turn is armed by that same
            // instruction; nothing else ever arms one implicitly.
            self.set_armed(session_id, true).await;
            let summary = goal.summary();
            self.put_goal(sessions, session_id, goal).await;
            self.events.emit(Event::LogLine {
                level:   "INFO".into(),
                message: format!("goal set ({max_rounds} rounds max): {objective}"),
            });
            (
                agents::SkillOutcome {
                    ok: true,
                    summary: format!(
                        "{summary}\n\nA fresh round opens against this objective each \
                         time you go idle, until it is complete, blocked, paused by \
                         the user, or the round budget runs out."
                    ),
                },
                false,
            )
        } else if name == agents::goal::GET_GOAL_NAME {
            match self.goal(session_id).await {
                Some(goal) => {
                    let armed = self.armed(session_id).await;
                    (
                        agents::SkillOutcome {
                            ok: true,
                            summary: format!(
                                "{}\nrounds armed: {armed}",
                                goal.summary()
                            ),
                        },
                        false,
                    )
                }
                None => (fail("this session has no goal"), false),
            }
        } else if name == agents::goal::UPDATE_GOAL_NAME {
            let Some(goal) = self.goal(session_id).await else {
                return (fail("this session has no goal to update"), false);
            };
            let revision = args
                .get("revision")
                .and_then(|v| match v {
                    serde_json::Value::Number(n) => n.as_u64().map(|n| n as u32),
                    serde_json::Value::String(s) => s.trim().parse::<u32>().ok(),
                    _ => None,
                });
            let Some(revision) = revision else {
                return (
                    fail(&format!(
                        "missing or unreadable `revision` — the goal is at revision {}",
                        goal.revision
                    )),
                    false,
                );
            };
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let action = match agents::goal::GoalAction::parse(action) {
                Ok(a) => a,
                Err(e) => return (fail(&e), false),
            };
            let note = args.get("note").and_then(|v| v.as_str());
            // Authority first, then compare-and-set: a caller who may not
            // take this action should be told that, not handed a revision
            // error it would go on to "fix".
            if let Err(e) =
                agents::goal::authorize(action, &goal, agents::goal::human_turn(source), 0)
            {
                return (fail(&e), false);
            }
            match agents::goal::apply(&goal, revision, action, note) {
                Err(e) => (fail(&e), false),
                Ok(next) => {
                    if next.phase != protocol::GoalPhase::Active {
                        self.set_armed(session_id, false).await;
                    }
                    let summary = next.summary();
                    self.put_goal(sessions, session_id, next).await;
                    self.events.emit(Event::LogLine {
                        level:   "INFO".into(),
                        message: format!("goal {}", summary.lines().next().unwrap_or("")),
                    });
                    (agents::SkillOutcome { ok: true, summary }, false)
                }
            }
        } else {
            (fail(&format!("unknown control skill `{name}`")), false)
        }
    }

    /// Dispatch one native call sequentially: unknown skills, control
    /// skills, exclusive skills, and the over-limit synthesised errors.
    /// Returns whether the turn concludes now (`exit-plan-mode`).
    #[allow(clippy::too_many_arguments)]
    async fn run_native_one(
        &self,
        sessions: &Sessions,
        session_id: u64,
        skills: &SkillRegistry,
        call: &agents::turn::NativeToolCall,
        over_limit: bool,
        ptc: bool,
        client: &LlmClient,
        cancel: &CancellationToken,
    ) -> BatchEnd {
        let call_seq = append_event(sessions, session_id, EventKind::ToolCall {
            name: call.name.clone(),
            args_preview: format!("{} {}", call.name, call.arguments),
            expectation: String::new(),
            call_id: Some(call.id.clone()),
            args_json: Some(call.arguments.clone()),
        })
        .await
        .unwrap_or(0);
        // The recorded call is durable before its body runs (guide §3.2).
        if let Err(e) = checkpoint(sessions, session_id).await {
            let msg = format!("{ABORTED_BEFORE_DISPATCH}: session log could not be flushed ({e})");
            append_tool_result(sessions, session_id, call_seq, &call.name, Some(&call.id), false, &msg, true)
                .await;
            return BatchEnd::Aborted;
        }
        if over_limit {
            let msg = format!("tool-hop limit ({}) reached — call not executed", max_tool_hops());
            append_tool_result(sessions, session_id, call_seq, &call.name, Some(&call.id), false, &msg, true)
                .await;
            let args = serde_json::from_str(&call.arguments)
                .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()));
            self.observe(sessions, session_id, &call.name, &args).await;
            return BatchEnd::Continue;
        }
        // Guide §7: under PTC the model announced one data tool, so a call
        // naming any other is refused here — before the policy pipeline, and
        // resolved from the mode the request was actually built with, so a
        // preset can never announce one surface and execute another.
        if ptc && !agents::ptc::direct_callable(&call.name) {
            let msg = agents::ptc::direct_call_refused(&call.name);
            append_tool_result(sessions, session_id, call_seq, &call.name, Some(&call.id), false, &msg, true)
                .await;
            return BatchEnd::Continue;
        }
        if agents::control::is_control_skill(&call.name) {
            let args: serde_json::Value = match serde_json::from_str(&call.arguments) {
                Ok(v) => v,
                Err(e) => {
                    let msg = format!("invalid JSON in tool-call arguments ({e}); raw: {}", call.arguments);
                    append_tool_result(sessions, session_id, call_seq, &call.name, Some(&call.id), false, &msg, true)
                        .await;
                    return BatchEnd::Continue;
                }
            };
            let preview = format!("{} {}", call.name, call.arguments);
            let (outcome, conclude) = self
                .handle_control(sessions, &call.name, &args, &preview, "", session_id, call_seq, cancel)
                .await;
            let trusted = agents::control::control_trusted(&call.name);
            append_tool_result(sessions, session_id, call_seq, &call.name, Some(&call.id), outcome.ok, &outcome.summary, trusted)
                .await;
            return if conclude { BatchEnd::Concluded } else { BatchEnd::Continue };
        }
        let Some(skill) = skills.get(&call.name) else {
            let msg = skills.unknown_skill_message(&call.name);
            append_tool_result(sessions, session_id, call_seq, &call.name, Some(&call.id), false, &msg, true)
                .await;
            let args = serde_json::Value::String(call.arguments.clone());
            self.observe(sessions, session_id, &call.name, &args).await;
            return BatchEnd::Continue;
        };
        let args: serde_json::Value = match serde_json::from_str(&call.arguments) {
            Ok(v) => v,
            Err(e) => {
                let msg = format!(
                    "invalid JSON in tool-call arguments ({e}); raw: {}",
                    call.arguments
                );
                append_tool_result(sessions, session_id, call_seq, &call.name, Some(&call.id), false, &msg, true)
                    .await;
                return BatchEnd::Continue;
            }
        };
        let raw_args: Vec<String> = args
            .as_object()
            .map(|m| {
                m.values()
                    .map(|v| match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let sub = self
            .sub_agent(sessions, session_id, client, cancel.clone())
            .await
            .with_log_seq(call_seq);
        let report = sub
            .run_report(agents::ToolInvocation {
                skill: &*skill,
                args,
                raw_args,
                expectation: String::new(),
            })
            .await;
        self.after_report(sessions, session_id, call_seq, &call.name, Some(&call.id), skill.trusted(), report)
            .await;
        BatchEnd::Continue
    }

    /// Shared tail for a sub-agent dispatch: approval audit, result,
    /// instruction reconciliation, repeat notices (counted in the pipeline).
    #[allow(clippy::too_many_arguments)]
    async fn after_report(
        &self,
        sessions: &Sessions,
        session_id: u64,
        call_seq: u64,
        skill_name: &str,
        tool_call_id: Option<&str>,
        trusted: bool,
        report: agents::subagent::RunReport,
    ) {
        if let Some(rec) = report.approval {
            append_event(sessions, session_id, EventKind::Approval {
                skill: rec.skill,
                args_preview: rec.args_preview,
                decision: rec.decision.to_string(),
            })
            .await;
        }
        append_tool_result(
            sessions,
            session_id,
            call_seq,
            skill_name,
            tool_call_id,
            report.outcome.ok,
            &report.outcome.summary,
            trusted,
        )
        .await;
        if report.outcome.ok && is_fs_skill(skill_name) {
            reconcile_instructions_after_fs(sessions, &self.events, session_id).await;
        }
        self.inject_notices(sessions, session_id, report.notices).await;
    }

    /// Answer native calls the batch never ran. An assistant message that
    /// carries `tool_calls` needs exactly one `tool` result per id — a
    /// dangling call poisons the next request's template — so a batch cut
    /// short (`exit-plan-mode` concluded the turn) still records a failed
    /// result for every remaining id.
    async fn answer_unrun(
        &self,
        sessions: &Sessions,
        session_id: u64,
        calls: &[agents::turn::NativeToolCall],
        reason: &str,
    ) {
        for call in calls {
            let seq = append_event(sessions, session_id, EventKind::ToolCall {
                name: call.name.clone(),
                args_preview: format!("{} {}", call.name, call.arguments),
                expectation: String::new(),
                call_id: Some(call.id.clone()),
                args_json: Some(call.arguments.clone()),
            })
            .await
            .unwrap_or(0);
            append_tool_result(
                sessions, session_id, seq, &call.name, Some(&call.id), false, reason, true,
            )
            .await;
        }
    }

    /// Dispatch a native batch (§6.2): consecutive `Parallel` calls overlap
    /// in a bounded pool (cap 4); everything else runs sequentially in
    /// model order. Returns whether the turn concludes now.
    async fn run_native_batch(
        &self,
        sessions: &Sessions,
        session_id: u64,
        skills: &SkillRegistry,
        calls: &[agents::turn::NativeToolCall],
        over_limit: bool,
        ptc: bool,
        client: &LlmClient,
        cancel: &CancellationToken,
    ) -> BatchEnd {
        let mut i = 0;
        while i < calls.len() {
            if cancel.is_cancelled() {
                break;
            }
            // Open a parallel group: consecutive parallel-eligible calls.
            let mut group: Vec<usize> = Vec::new();
            // Under PTC a batch is one `run-code` call and, at most, some
            // harness controls — nothing that overlaps — and the refusal
            // below has to see every call, so the parallel path is off.
            if !over_limit && !ptc {
                let mut j = i;
                while j < calls.len() && parallel_call(skills, &calls[j]).is_some() {
                    group.push(j);
                    j += 1;
                }
            }
            if group.len() < 2 {
                let end = self
                    .run_native_one(
                        sessions, session_id, skills, &calls[i], over_limit, ptc, client, cancel,
                    )
                    .await;
                if end != BatchEnd::Continue {
                    // The turn ends here, but the remaining ids in this
                    // batch still need results or the next request's
                    // template carries dangling `tool_calls`.
                    self.answer_unrun(
                        sessions,
                        session_id,
                        &calls[i + 1..],
                        if end == BatchEnd::Aborted {
                            "not executed — the session log could not be flushed"
                        } else {
                            "not executed — the turn ended when the plan was approved"
                        },
                    )
                    .await;
                    return end;
                }
                i += 1;
                continue;
            }
            // Parallel chunk: log every call first (in order), run the
            // bodies concurrently, then land the results in model order.
            for chunk in group.chunks(4) {
                if cancel.is_cancelled() {
                    break;
                }
                let mut seqs = Vec::with_capacity(chunk.len());
                for &k in chunk {
                    let call = &calls[k];
                    let seq = append_event(sessions, session_id, EventKind::ToolCall {
                        name: call.name.clone(),
                        args_preview: format!("{} {}", call.name, call.arguments),
                        expectation: String::new(),
                        call_id: Some(call.id.clone()),
                        args_json: Some(call.arguments.clone()),
                    })
                    .await
                    .unwrap_or(0);
                    seqs.push(seq);
                }
                // Durability barrier for the whole chunk (guide §3.2): every
                // recorded call is on disk before any body runs.
                if let Err(e) = checkpoint(sessions, session_id).await {
                    let msg = format!("{ABORTED_BEFORE_DISPATCH}: session log could not be flushed ({e})");
                    for (&k, &seq) in chunk.iter().zip(seqs.iter()) {
                        let call = &calls[k];
                        append_tool_result(sessions, session_id, seq, &call.name, Some(&call.id), false, &msg, true)
                            .await;
                    }
                    let rest = group.iter().position(|&g| g == chunk[chunk.len() - 1]).map(|p| p + 1).unwrap_or(0);
                    let unrun: Vec<agents::turn::NativeToolCall> =
                        group[rest..].iter().map(|&k| calls[k].clone()).chain(calls[i + group.len()..].iter().cloned()).collect();
                    self.answer_unrun(sessions, session_id, &unrun, "not executed — the session log could not be flushed")
                        .await;
                    return BatchEnd::Aborted;
                }
                let mut prepared = Vec::with_capacity(chunk.len());
                for &k in chunk {
                    let (skill, args) =
                        parallel_call(skills, &calls[k]).expect("group checked");
                    let raw_args: Vec<String> = args
                        .as_object()
                        .map(|m| {
                            m.values()
                                .map(|v| match v {
                                    serde_json::Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    prepared.push((skill, args, raw_args));
                }
                // One sub-agent per call. They share the session's policy
                // instances (lock-guarded) and broker, so asks serialize
                // while read-only bodies overlap.
                let mut subs = Vec::with_capacity(chunk.len());
                for &seq in &seqs {
                    subs.push(
                        self.sub_agent(sessions, session_id, client, cancel.clone())
                            .await
                            .with_log_seq(seq),
                    );
                }
                let futs: Vec<_> = prepared
                    .into_iter()
                    .zip(subs)
                    .map(|((skill, args, raw_args), sub)| async move {
                        let report = sub
                            .run_report(agents::ToolInvocation {
                                skill: &*skill,
                                args,
                                raw_args,
                                expectation: String::new(),
                            })
                            .await;
                        (skill, report)
                    })
                    .collect();
                let reports = futures::future::join_all(futs).await;
                for (((skill, report), &k), &seq) in
                    reports.into_iter().zip(chunk.iter()).zip(seqs.iter())
                {
                    let call = &calls[k];
                    self.after_report(
                        sessions,
                        session_id,
                        seq,
                        &call.name,
                        Some(&call.id),
                        skill.trusted(),
                        report,
                    )
                    .await;
                }
            }
            i += group.len();
        }
        BatchEnd::Continue
    }
}

/// How much of a referenced session travels with the message that mentions
/// it. Head and tail, so both what it was about and where it got to
/// survive — the middle of somebody else's conversation is the least
/// useful part of it.
const SESSION_REF_BYTES: usize = 8 * 1024;

/// The session ids `@session:<id>` names in `text`, in order, without
/// repeats.
///
/// Deliberately strict: only a bare decimal id right after the token, so an
/// email address or a `@session` written in prose resolves to nothing
/// rather than to a session the user never meant.
fn parse_session_refs(text: &str) -> Vec<u64> {
    const TOKEN: &str = "@session:";
    let mut out: Vec<u64> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(TOKEN) {
        rest = &rest[at + TOKEN.len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            if let Ok(id) = digits.parse::<u64>() {
                if !out.contains(&id) {
                    out.push(id);
                }
            }
        }
        rest = &rest[digits.len()..];
    }
    out
}

/// Fallback prompt window when neither the user nor the server reports one.
pub const DEFAULT_CONTEXT_WINDOW: u32 = 24_000;

/// Overflow recoveries per step. Each one compacts (and, when the server
/// did not name its real window, shrinks the prompt budget by
/// [`OVERFLOW_SHRINK_STEP_PCT`]) and re-sends; after this many the step
/// fails visibly instead of paying for a fourth refused request.
const MAX_OVERFLOW_RETRIES: u32 = 3;

/// How much of the prompt budget each unexplained overflow gives up. The
/// heuristic tokenizer under-prices some content (dense code, CJK text,
/// long tool schemas) by up to 20 %; three steps of this cover that and
/// more.
const OVERFLOW_SHRINK_STEP_PCT: u32 = 10;

/// Has the prompt reached the hard ceiling (guide: 95 % of the server's
/// window)? Independent of the policy threshold, which is a share of the
/// smaller *budget* — see [`protocol::CONTEXT_CEILING_PCT`].
fn at_ceiling(tokens: u32, window: u32) -> bool {
    u64::from(tokens) * 100 >= u64::from(window) * u64::from(protocol::CONTEXT_CEILING_PCT)
}

/// The prompt budget for one request: the window minus the reply reserve,
/// then minus whatever share overflow recoveries have given up this turn.
/// Never below 1024 so a tiny window still carries a request.
fn prompt_budget(window: u32, reserve: u32, shrink_pct: u32) -> u32 {
    let base = u64::from(window.saturating_sub(reserve));
    let scaled = base * u64::from(100u32.saturating_sub(shrink_pct.min(90))) / 100;
    u32::try_from(scaled).unwrap_or(u32::MAX).max(1024)
}

impl ChatHub {
    pub fn new(
        out_tx: mpsc::UnboundedSender<Frame>,
        skills: Arc<SkillRegistry>,
        failure_sink: Option<Arc<dyn ToolFailureSink>>,
    ) -> Self {
        let sink: Arc<dyn EventSink> = Arc::new(OutSink { tx: out_tx.clone() });
        Self {
            sessions:     Arc::new(Mutex::new(HashMap::new())),
            next_id:      Arc::new(AtomicU64::new(1)),
            next_turn:    Arc::new(AtomicU64::new(1)),
            llm:          Arc::new(Mutex::new(None)),
            llm_state:    Arc::new(Mutex::new(LlmState::Disconnected)),
            out_tx,
            event_sink:   sink,
            skills,
            failure_sink,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            next_marker:  Arc::new(AtomicU64::new(1)),
            llm_opts:     Arc::new(Mutex::new(LlmOptions::default())),
            context_window: Arc::new(AtomicU32::new(DEFAULT_CONTEXT_WINDOW)),
            repeat:       Arc::new(Mutex::new(HashMap::new())),
            read_seen:    Arc::new(Mutex::new(HashMap::new())),
            permissions:  Arc::new(Mutex::new(HashMap::new())),
            plans:        Arc::new(Mutex::new(HashMap::new())),
            presets:      Arc::new(Mutex::new(HashMap::new())),
            brokers:      Arc::new(BrokerSet::new()),
            meters:       Arc::new(Mutex::new(HashMap::new())),
            inbox:        Arc::new(Inbox::new()),
            jobs:         Arc::new(agents::JobRegistry::new()),
            crew:         Arc::default(),
            goals:        Arc::new(Mutex::new(HashMap::new())),
            goal_armed:   Arc::new(Mutex::new(HashSet::new())),
            auto_cont:    Arc::new(Mutex::new(HashMap::new())),
            next_goal_id: Arc::new(AtomicU64::new(1)),
            hooks:        Arc::new(hooks::HookConfig::default()),
            workspaces:   Arc::new(crate::workspaces::Registry::load(
                sica_core::paths::workspaces_file(),
            )),
            schedules:    Arc::new(Mutex::new(HashMap::new())),
            tasks:        Arc::new(agents::tasks::Store::open_default()),
            approval_never: Arc::new(Mutex::new(HashSet::new())),
            memory:       Arc::new(agents::long_term::Store::open_default()),
        }
    }

    /// Point long-term memory at another document — tests, so a run never
    /// touches the real store.
    #[cfg(test)]
    pub fn with_memory_store(mut self, store: Arc<agents::long_term::Store>) -> Self {
        self.memory = store;
        self
    }

    /// Sessions as the workspace registry sees them (guide §3.9): id,
    /// directory, archived. Read from the live map rather than from disk so
    /// a session that has not been flushed yet still groups correctly.
    pub async fn session_facts(&self) -> Vec<crate::workspaces::SessionFacts> {
        let g = self.sessions.lock().await;
        // A delegated child belongs to its parent, not to a workspace.
        let mut out: Vec<crate::workspaces::SessionFacts> = g
            .values()
            .filter(|s| s.delegated_from().is_none())
            .map(|s| crate::workspaces::SessionFacts {
                id:       s.id,
                cwd:      s.cwd(),
                archived: s.archived(),
            })
            .collect();
        out.sort_by_key(|s| s.id);
        out
    }

    /// The projection both `ListWorkspaces` and `Event::WorkspacesChanged`
    /// carry.
    pub async fn workspace_projection(&self) -> (Vec<protocol::WorkspaceDump>, Vec<u64>) {
        let facts = self.session_facts().await;
        self.workspaces.project(&facts)
    }

    /// Push the whole projection to the frontend. Called after every
    /// mutation — the document is one row per registered directory, so
    /// sending all of it costs less than a delta the FE would reconcile.
    pub async fn publish_workspaces(&self) {
        let facts = self.session_facts().await;
        self.workspaces.prune(&facts);
        let (rows, ungrouped) = self.workspaces.project(&facts);
        self.event_sink.emit(Event::WorkspacesChanged { rows, ungrouped });
    }

    /// Build a hub pre-populated with every session it can find on disk
    /// (migrating legacy TOML files on the way). `next_id` is advanced past
    /// the largest existing id so newly minted sessions never collide with
    /// restored ones. Wave-3 control state (permission mode, plan flag) is
    /// restored from each log's latest durable event.
    pub fn new_loaded(
        out_tx: mpsc::UnboundedSender<Frame>,
        skills: Arc<SkillRegistry>,
        failure_sink: Option<Arc<dyn ToolFailureSink>>,
    ) -> Self {
        let hub = Self::new(out_tx, skills, failure_sink);
        let loaded = sessions_store::load_all();
        let max_id = loaded.iter().map(|s| s.id).max().unwrap_or(0);
        {
            let map = hub.sessions.clone();
            let mut g = map.try_lock().expect("fresh ChatHub, no contention");
            let mut perms = hub.permissions.try_lock().expect("fresh ChatHub");
            let mut plans = hub.plans.try_lock().expect("fresh ChatHub");
            let mut presets = hub.presets.try_lock().expect("fresh ChatHub");
            let mut goals = hub.goals.try_lock().expect("fresh ChatHub");
            let mut schedules = hub.schedules.try_lock().expect("fresh ChatHub");
            let mut approval_never = hub.approval_never.try_lock().expect("fresh ChatHub");
            let mut max_goal = 0;
            let mut lost_agents: HashMap<u64, Vec<String>> = HashMap::new();
            for mut s in loaded {
                // A log the last process left mid-turn, or with jobs
                // running, is closed and briefed before anything reads it
                // (port plan 2.5). Nothing resumes: that is the operator's
                // call.
                let r = crate::repair::repair(&mut s);
                if !r.is_empty() {
                    if let Some((parent, name, _)) = s.delegated_from().filter(|_| r.turn.is_some()) {
                        lost_agents.entry(parent).or_default().push(format!("`{name}`"));
                    }
                    if let Err(e) = sessions_store::flush(&mut s) {
                        warn!(error = %e, session = s.id, "flush session (restart repair) failed");
                    }
                    info!(
                        session = s.id,
                        turn = ?r.turn,
                        unknown = r.unknown,
                        not_started = r.not_started,
                        lost_jobs = r.lost_jobs.len(),
                        "restart repair"
                    );
                }
                let (mode, plan, preset, goal) = control_state(&s);
                // Reminders come back exactly as the log says (§12.8): a
                // target that passed while the process was down is simply
                // overdue, and the timer delivers it once the session is
                // idle. Nothing here starts a turn.
                let active = sica_core::project::schedules(&s.events);
                if !active.is_empty() {
                    schedules.insert(s.id, active);
                }
                if approval_never_state(&s) {
                    approval_never.insert(s.id);
                }
                if mode != PermissionMode::default() {
                    perms.insert(s.id, mode);
                }
                if plan {
                    plans.insert(s.id, true);
                }
                if let Some(name) = preset {
                    presets.insert(s.id, name);
                }
                // Restored *disarmed*: `goal_armed` stays empty at startup,
                // so an active goal resumes only when a human says so.
                if let Some(goal) = goal {
                    max_goal = max_goal.max(goal.id);
                    goals.insert(s.id, goal);
                }
                g.insert(s.id, s);
            }
            for (parent, names) in lost_agents {
                let Some(log) = g.get_mut(&parent) else { continue };
                log.append(EventKind::ContextInjected {
                    surface: SurfaceOp::Append,
                    source:  ContextSource::RestartNotice,
                    content: format!(
                        "The app restarted while agent(s) {} were working for this session. They \
                         were cut off and no report is coming; `{}` continues one from where its \
                         conversation stopped.",
                        names.join(", "),
                        agents::delegate::SEND_MESSAGE_NAME,
                    ),
                });
                if let Err(e) = sessions_store::flush(log) {
                    warn!(error = %e, session = parent, "flush session (lost agents) failed");
                }
            }
            hub.next_goal_id.store(max_goal + 1, Ordering::Relaxed);
        }
        hub.next_id.store(max_id + 1, Ordering::Relaxed);
        // Bootstrap the workspace registry (§3.9) from the headers of the
        // sessions just restored — never from their bodies. It is a no-op
        // once the document exists.
        {
            let headers: Vec<crate::workspaces::BootstrapSession> = sessions_store::list_headers()
                .into_iter()
                .map(|h| crate::workspaces::BootstrapSession {
                    id:         h.id,
                    cwd:        h.cwd,
                    created_at: h.created_at,
                })
                .collect();
            let next = hub.next_id.clone();
            hub.workspaces.bootstrap_if_empty(&headers, &move || {
                next.fetch_add(1, Ordering::Relaxed)
            });
        }
        hub
    }

    /// The per-session control plane the turn task and the harness
    /// commands share. One constructor so a new field cannot be wired into
    /// one path and forgotten in the other.
    fn control(&self) -> ControlState {
        ControlState {
            events:       self.event_sink.clone(),
            failure_sink: self.failure_sink.clone(),
            permissions:  self.permissions.clone(),
            plans:        self.plans.clone(),
            repeat:       self.repeat.clone(),
            read_seen:    self.read_seen.clone(),
            brokers:      self.brokers.clone(),
            goals:        self.goals.clone(),
            arm_set:      self.goal_armed.clone(),
            auto_cont:    self.auto_cont.clone(),
            next_goal:    self.next_goal_id.clone(),
            hooks:        self.hooks.clone(),
            runs:         Arc::new(WorkflowBridge::new(
                self.sessions.clone(),
                self.event_sink.clone(),
            )),
            children:     Arc::new(ChildBridge {
                sessions:  self.sessions.clone(),
                events:    self.event_sink.clone(),
                next_id:   self.next_id.clone(),
                next_turn: self.next_turn.clone(),
                crew:      self.crew.clone(),
                hub:       Some(self.clone()),
            }),
            schedules:    self.schedules.clone(),
            tasks:        self.tasks.clone(),
            approval_never: self.approval_never.clone(),
            memory:       self.memory.clone(),
            llm_opts:     self.llm_opts.clone(),
            // Harness commands are the user acting directly; a turn task
            // overrides this with its own source.
            turn_source:  TurnSource::Human,
        }
    }

    /// Adopt the job registry the skills were built with. Without this the
    /// hub would hold an empty registry of its own and never see the jobs
    /// the shell skills actually start.
    /// Adopt the hook configuration `main.rs` loaded and reported.
    pub fn with_hooks(mut self, hooks: Arc<hooks::HookConfig>) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn with_jobs(mut self, jobs: Arc<agents::JobRegistry>) -> Self {
        self.jobs = jobs;
        self
    }

    pub async fn list_sessions(&self) -> Vec<SessionMeta> {
        let g = self.sessions.lock().await;
        let scheduled = self.schedules.lock().await;
        let tasks = self.tasks.list();
        let has_task = |id: u64| {
            tasks.iter().any(|t| {
                t.status == protocol::TaskStatus::Active && t.target.session() == Some(id)
            })
        };
        let mut out: Vec<SessionMeta> = g
            .values()
            // A child leaves the list with its parent.
            .filter(|s| {
                !s.archived()
                    && !s.delegated_from().is_some_and(|(p, ..)| g.get(&p).is_some_and(|p| p.archived()))
            })
            .map(|s| SessionMeta {
                id: s.id,
                title: s.title(),
                created_at: s.created_at(),
                updated_at: s.updated_at(),
                cwd: s.cwd(),
                scheduled: scheduled.get(&s.id).is_some_and(|r| !r.is_empty()) || has_task(s.id),
                child_of: s.delegated_from().map(|(parent, name, call_seq)| protocol::ChildOf {
                    session_id: parent,
                    name: name.to_string(),
                    call_seq,
                }),
            })
            .collect();
        out.sort_by_key(|s| s.created_at);
        out
    }

    /// The wire dump the FE rebuilds a transcript from. Tool-role entries
    /// carry the skill name / outcome recovered from their `ToolCall`
    /// event so chips survive a reload, and their `content` is the raw
    /// outcome text (what the live chip showed), not the fenced block the
    /// model reads. Injected context goes out under the `context` role so
    /// the FE never mistakes it for something the user typed.
    /// One page of a session's **raw** event log — the Trajectory view's
    /// ledger (UI guide §10). Deliberately not part of `dump_session`: the
    /// transcript wants the derived surface, and a long log would otherwise
    /// ride along on every session switch.
    pub async fn dump_events(
        &self,
        id: u64,
        from_seq: u64,
        limit: u32,
    ) -> Option<(
        Vec<protocol::EventDump>,
        Vec<protocol::EnvelopeDump>,
        u32,
        Option<u64>,
    )> {
        let g = self.sessions.lock().await;
        let log = g.get(&id)?;
        Some(crate::trajectory::page(log, from_seq, limit))
    }

    /// Fold this session's log into the projections a client reads (guide
    /// §3.3). Pure over the log — no cache, because at our session sizes
    /// the fold is cheaper than the staleness question a cache would raise.
    pub async fn session_stats(
        &self,
        id: u64,
    ) -> Option<(protocol::StatsDump, Vec<protocol::TurnRowDump>, u64)> {
        use sica_core::project::{Projection, SessionStats, TurnOutline};

        let g = self.sessions.lock().await;
        let log = g.get(&id)?;
        let events = &log.events;
        let s = SessionStats::fold(events);
        let outline = TurnOutline::fold(events);
        let rows = outline
            .turns
            .into_iter()
            .map(|t| protocol::TurnRowDump {
                turn_id:         t.turn_id,
                first_user_line: t.first_user_line,
                source:          t.source,
                hops:            t.hops,
                finish_reason:   t.finish_reason,
                start_seq:       t.start_seq,
                ts_start:        t.ts_start,
                ts_end:          t.ts_end,
                tool_calls:      t.tool_calls,
                perf:            t.perf,
            })
            .collect();
        Some((
            protocol::StatsDump {
                user_msgs:      s.user_msgs,
                assistant_msgs: s.assistant_msgs,
                tool_calls:     s.tool_calls,
                tool_failures:  s.tool_failures,
                retries:        s.retries,
                turns:          s.turns,
                wall_ms:        s.wall_ms,
            },
            rows,
            s.through_seq,
        ))
    }

    pub async fn dump_session(&self, id: u64) -> Option<SessionDump> {
        // Loading a session is the FE switching to it, so push its goal, the
        // jobs it owns and its queue: these are otherwise only emitted on a
        // change, and a session with a build already running — or a message
        // still waiting behind a turn — would show an empty strip.
        // `QueueChanged` alone here: nothing was *accepted*, so pairing it
        // with an `InboxChanged` would put "message loaded" in the log every
        // time the user clicks a session.
        self.event_sink.emit(Event::QueueChanged {
            session_id: id,
            rows:       self.inbox.rows(id).await,
        });
        self.event_sink.emit(Event::JobsChanged {
            session_id: id,
            jobs: self
                .jobs
                .list(id)
                .into_iter()
                .map(|j| protocol::JobDump {
                    id:      j.id,
                    kind:    j.kind,
                    command: j.command,
                    status:  j.status.label(),
                    running: j.status.is_running(),
                    unread:  j.unread,
                    started_at: j.started_at,
                })
                .collect(),
        });
        {
            let goal = self.goals.lock().await.get(&id).cloned();
            let armed = self.goal_armed.lock().await.contains(&id);
            self.event_sink.emit(Event::GoalChanged {
                session_id: id,
                goal: goal.as_ref().map(|g| goal_dump(g, armed)),
            });
        }
        let schedules = self.schedule_rows(id).await;
        self.event_sink.emit(Event::SchedulesChanged { session_id: id, rows: schedules.clone() });
        let g = self.sessions.lock().await;
        let log = g.get(&id)?;
        let feedback = sica_core::project::feedback(&log.events);
        let messages = log
            .derive_surface()
            .into_iter()
            .map(|e| {
                let role = if e.context.is_some() {
                    "context"
                } else {
                    role_to_str(e.message.role)
                };
                let tool = e.tool;
                let content = match &tool {
                    Some(t) => t.summary.clone(),
                    None => e.message.content,
                };
                MessageDump {
                    seq: e.seq,
                    role: role.into(),
                    content,
                    reasoning: e.message.reasoning,
                    images: e.message.images,
                    tool_name: tool.as_ref().map(|t| t.name.clone()),
                    tool_ok: tool.as_ref().map(|t| t.ok),
                    tool_args_preview: tool.as_ref().map(|t| t.args_preview.clone()),
                    tool_expectation: tool.as_ref().map(|t| t.expectation.clone()),
                    // The `ToolCall` seq is the only identity that survives a
                    // restart; nested calls never reach the log, so the
                    // rebuilt rows are flat by construction.
                    tool_call_id: tool.as_ref().map(|t| t.call_seq),
                    tool_parent_id: None,
                    tool_depth: 0,
                    tool_args_json: tool.as_ref().and_then(|t| t.args_json.clone()),
                    context_source: e.context.as_ref().map(|c| c.label()),
                    feedback: feedback.get(&e.seq).map(|(r, _)| *r),
                }
            })
            .collect();
        let permission_mode =
            self.permissions.lock().await.get(&id).copied().unwrap_or_default();
        let plan_active = self.plans.lock().await.get(&id).copied().unwrap_or(false);
        let agent = self.presets.lock().await.get(&id).cloned();
        let todos = log
            .events
            .iter()
            .filter_map(|ev| match &ev.kind {
                EventKind::TodoWrite { items } => Some(items.clone()),
                _ => None,
            })
            .last()
            .unwrap_or_default();
        let runs = sica_core::project::workflow_runs(&log.events)
            .into_iter()
            .map(run_dump)
            .collect();
        let memory = sica_core::project::session_memory(&log.events).map(|m| session_memory_dump(&m));
        Some(SessionDump {
            id: log.id,
            title: log.title(),
            created_at: log.created_at(),
            messages,
            permission_mode,
            plan_active,
            todos,
            agent,
            runs,
            schedules,
            memory,
            inherited_through: log.events.iter().rev().find_map(|e| match e.kind {
                EventKind::Forked { through_seq, .. } => Some(through_seq),
                _ => None,
            }),
        })
    }

    /// Every long-term memory, as Settings › Memory lists them.
    pub fn memory_dumps(&self) -> Vec<protocol::MemoryDump> {
        self.memory.list().iter().map(|m| m.to_dump()).collect()
    }

    /// Push the whole long-term store (`Event::MemoriesChanged`).
    pub fn publish_memories(&self) {
        self.event_sink.emit(Event::MemoriesChanged { memories: self.memory_dumps() });
    }

    /// `SaveMemory`: a person adding a memory (`id: None`) or rewriting one.
    pub fn save_memory(
        &self,
        id: Option<&str>,
        text: &str,
        project: Option<&Path>,
    ) -> Result<(), String> {
        match id {
            Some(id) => self.memory.update(id, text, project).map(|_| ()),
            None => self.memory.add(text, project, "user", None).and_then(|added| match added {
                agents::long_term::Added::New(_) => Ok(()),
                agents::long_term::Added::Duplicate(m) => {
                    Err(format!("already remembered as [{}]: {}", m.id, m.text))
                }
            }),
        }?;
        self.publish_memories();
        Ok(())
    }

    /// `DeleteMemory`.
    pub fn delete_memory(&self, id: &str) -> Result<(), String> {
        self.memory.delete(id)?;
        self.publish_memories();
        Ok(())
    }

    /// `SetSessionMemory`: a person's own version of the session's memory
    /// replaces whatever was there. It counts as having read the whole log
    /// so far — they wrote it looking at the session — so the keeper's next
    /// pass starts after it rather than re-reading everything behind it.
    pub async fn set_session_memory(
        &self,
        session_id: u64,
        summary: &str,
        facts: &[String],
    ) -> Result<(), String> {
        let (summary, facts) = agents::session_memory::clean(summary, facts);
        let memory = {
            let mut g = self.sessions.lock().await;
            let log = g.get_mut(&session_id).ok_or_else(|| format!("session {session_id} not found"))?;
            let through_seq = log.last_seq();
            log.append(EventKind::SessionMemory { summary, facts, through_seq, author: "user".into() });
            sessions_store::flush(log).map_err(|e| format!("session log could not be written: {e}"))?;
            sica_core::project::session_memory(&log.events).map(|m| session_memory_dump(&m))
        };
        self.event_sink.emit(Event::SessionMemoryChanged { session_id, memory });
        Ok(())
    }

    /// Mint a session in memory only. It reaches disk with its first user
    /// message, so an unused "new session" leaves no file behind.
    ///
    /// `workspace_id` decides the directory it works in (guide §3.9): the
    /// workspace's path, else the process default. The order is dsh's —
    /// resolve the directory, stamp it into the header, *then* attach — so
    /// the header is the proof of membership and a failed attach can only
    /// lose an ordering entry, never misfile a session.
    pub async fn create_session(&self, workspace_id: Option<u64>) -> u64 {
        // A session always records where it works, workspace or not:
        // that is what stops it from reopening somewhere else after the
        // user points the app at another folder. Without a workspace the
        // directory is the process default, and the session groups as
        // Ungrouped until that folder is registered.
        let cwd = workspace_id
            .and_then(|w| self.workspaces.path_of(w))
            .unwrap_or_else(sica_core::paths::working_dir);
        self.create_session_in(cwd, workspace_id).await
    }

    /// [`Self::create_session`] in a given directory — a fix session for an
    /// idealist ticket works in the sica-rust checkout, whatever folder the
    /// user's own sessions point at.
    pub async fn create_session_in(&self, cwd: PathBuf, workspace_id: Option<u64>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let s = SessionLog::new_in(id, default_title(id), Some(cwd));
        self.sessions.lock().await.insert(id, s);
        if let Some(w) = workspace_id {
            self.workspaces.attach(w, id);
        }
        // Even without a workspace id the new session may have joined one —
        // membership follows the directory in its header, and the process
        // default is very often a registered folder. Republish either way.
        self.publish_workspaces().await;
        self.run_session_start_hooks(id).await;
        id
    }

    /// `SessionStart` hooks (guide §13.1). Only their `additionalContext`
    /// matters here — there is no call to deny yet, so a hook that returns
    /// a decision at session creation has nothing to decide about, and the
    /// merged rank is deliberately ignored.
    async fn run_session_start_hooks(&self, id: u64) {
        if self.hooks.for_event(hooks::HookEvent::SessionStart).is_empty() {
            return;
        }
        let merged = hooks::run_event(
            &self.hooks,
            &self.sessions,
            &self.event_sink,
            hooks::HookEvent::SessionStart,
            id,
            None,
        )
        .await;
        self.inject_hook_context(id, merged.context).await;
    }

    /// A hook's `additionalContext` becomes a model-visible message. Source
    /// `Injected`: it is the operator's own script handing the model a
    /// fact, which is exactly what that source means.
    async fn inject_hook_context(&self, session_id: u64, context: Vec<String>) {
        for text in context {
            if text.trim().is_empty() {
                continue;
            }
            append_event(&self.sessions, session_id, EventKind::ContextInjected {
                surface: SurfaceOp::Append,
                source:  ContextSource::Injected,
                content: text,
            })
            .await;
        }
    }

    pub async fn delete_session(&self, id: u64) -> bool {
        // A turn still running has no log left to write to, and would go on
        // spending the model on a session nobody can open.
        self.interrupt_session(id).await;
        self.crew.stop_all(id);
        let (removed, children) = {
            let mut g = self.sessions.lock().await;
            let removed = g.remove(&id).is_some();
            // Its delegated agents' conversations are part of it.
            let children: Vec<u64> = g
                .values()
                .filter(|s| s.delegated_from().is_some_and(|(p, ..)| p == id))
                .map(|s| s.id)
                .collect();
            for child in &children {
                g.remove(child);
            }
            (removed, children)
        };
        for child in children {
            sessions_store::delete(child);
        }
        if removed {
            sessions_store::delete(id);
            self.inbox.clear(id).await;
            // Its background jobs go with it, process trees included.
            self.jobs.clear(id);
            self.goals.lock().await.remove(&id);
            self.goal_armed.lock().await.remove(&id);
            self.publish_workspaces().await;
        }
        removed
    }

    /// Give a session a title of the user's own (§4.2). The auto-titler
    /// only writes over the title it wrote itself, so this pins it without a
    /// separate flag.
    /// Move a session to `cwd` (port plan 3.2). Refused while a turn runs:
    /// a tool mid-flight resolved its paths against the old folder. The
    /// runtime context names the new folder at the next turn, appended
    /// because its cwd line changed.
    pub async fn set_session_folder(&self, id: u64, cwd: PathBuf) -> Result<(), String> {
        if !cwd.is_dir() {
            return Err(format!("{} is not a folder", cwd.display()));
        }
        if self.active_turns.lock().await.contains_key(&id) {
            return Err("the session is running a turn; move it once the turn ends".into());
        }
        {
            let mut g = self.sessions.lock().await;
            let Some(log) = g.get_mut(&id) else {
                return Err(format!("session {id} not found"));
            };
            let previous = log.cwd();
            if previous.as_deref() == Some(cwd.as_path()) {
                return Ok(());
            }
            log.append(EventKind::WorkingDirChanged { cwd, previous });
            if let Err(e) = sessions_store::flush(log) {
                warn!(error = %e, session_id = id, "flush session (move) failed");
            }
        }
        self.publish_workspaces().await;
        Ok(())
    }

    /// Why a message may not be sent to this session: a delegated agent's
    /// conversation ran on a system prompt and tools of its own, and the
    /// turn loop here would answer as a different agent. The agent that
    /// started it can continue it (`send-message`); a fork is how a person
    /// picks it up.
    pub async fn read_only_reason(&self, id: u64) -> Option<String> {
        let g = self.sessions.lock().await;
        let (parent, name, _) = g.get(&id)?.delegated_from()?;
        Some(format!(
            "this is the conversation of agent `{name}`, started by session {parent}; it cannot be \
             continued here — fork it to carry on from it yourself"
        ))
    }

    pub async fn rename_session(&self, id: u64, title: &str) -> bool {
        let title = title.trim();
        if title.is_empty() {
            return false;
        }
        let mut g = self.sessions.lock().await;
        let Some(log) = g.get_mut(&id) else { return false };
        log.append(EventKind::SessionTitle { title: title.to_string() });
        if let Err(e) = sessions_store::flush(log) {
            warn!(error = %e, session_id = id, "flush session (after rename) failed");
        }
        drop(g);
        self.event_sink.emit(Event::SessionTitleChanged {
            session_id: id,
            title: title.to_string(),
        });
        true
    }

    /// Copy a session's completed turns into a fresh one. Cut at the last
    /// `TurnEnd`, so a turn still in flight never crosses — its tool results
    /// have not landed, and half a turn is not a conversation to resume.
    /// Fork session `id` into a new, independent session (no parent link:
    /// dsh found that one field serving both copied history and delegation
    /// made forks look like subagents). Without `before_seq` the cut is the
    /// last `TurnEnd`; with it, the cut is just before that user message
    /// (port plan 3.1), which may land inside a turn — a steer — whose open
    /// tail then gets the fork's own closers.
    pub async fn fork_session(&self, id: u64, before_seq: Option<u64>) -> Option<u64> {
        let mut g = self.sessions.lock().await;
        let src = g.get(&id)?;
        let cut = match before_seq {
            None => src
                .events
                .iter()
                .rposition(|e| matches!(e.kind, EventKind::TurnEnd { .. }))?,
            Some(seq) => {
                let at = src.events.iter().position(|e| {
                    e.seq == seq && matches!(e.kind, EventKind::UserMessage { .. })
                })?;
                // Index 0 is the header; a fork before the first message is
                // an empty session in the same folder, which is allowed.
                at.checked_sub(1)?
            }
        };
        let new_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let title = format!("{} (fork)", src.title());
        let through_seq = src.events[cut].seq;
        let mut forked = SessionLog::fork(new_id, title, &src.events, cut);
        if let Some(open) = crate::repair::open_turn_closers(&forked.events, &crate::repair::FORKED) {
            for kind in open.closers {
                forked.append(kind);
            }
        }
        forked.append(EventKind::Forked { from: id, through_seq });
        if let Err(e) = sessions_store::flush(&mut forked) {
            warn!(error = %e, session_id = new_id, "flush session (fork) failed");
        }
        g.insert(new_id, forked);
        drop(g);
        self.publish_workspaces().await;
        Some(new_id)
    }

    /// What a session has running, by kind, as one line — empty when
    /// nothing is (port plan 3.4).
    pub async fn running_work(&self, id: u64) -> Vec<String> {
        let mut out = Vec::new();
        if self.active_turns.lock().await.contains_key(&id) {
            out.push("a turn".to_string());
        }
        let jobs: Vec<String> = self
            .jobs
            .list(id)
            .into_iter()
            .filter(|j| j.status.is_running())
            .map(|j| format!("`{}`", j.id))
            .collect();
        if !jobs.is_empty() {
            out.push(format!("{} background job(s) ({})", jobs.len(), jobs.join(", ")));
        }
        let agents = self.crew.running(id);
        if !agents.is_empty() {
            out.push(format!("{} agent(s) ({})", agents.len(), agents.join(", ")));
        }
        let reminders = self.schedules.lock().await.get(&id).map(|r| r.len()).unwrap_or(0);
        if reminders > 0 {
            out.push(format!("{reminders} reminder(s)"));
        }
        let tasks = self.tasks.bound_to(id).len();
        if tasks > 0 {
            out.push(format!("{tasks} scheduled task(s)"));
        }
        out
    }

    /// Hide a session without losing it. Unlike `delete_session` the log
    /// stays on disk and the session stays loadable by id.
    ///
    /// dsh's rule (port plan 3.4): a session with work running is not
    /// archived behind its back. Without `stop` the archive is refused and
    /// the error names the work; with it, the turn is interrupted, the jobs
    /// are stopped as the person's own stop, and the reminders deleted, each
    /// through its normal path, so the log closes the way it always does.
    pub async fn archive_session(&self, id: u64, stop: bool) -> Result<(), String> {
        let running = self.running_work(id).await;
        if !running.is_empty() {
            if !stop {
                return Err(format!(
                    "session {id} has {} running — archive it with \"Archive and stop\" to end that first",
                    running.join(", ")
                ));
            }
            self.interrupt_session(id).await;
            self.crew.stop_all(id);
            for job in self.jobs.list(id).into_iter().filter(|j| j.status.is_running()) {
                let _ = self.jobs.kill(id, &job.id, true);
            }
            let ids: Vec<String> = self
                .schedules
                .lock()
                .await
                .get(&id)
                .map(|rows| rows.iter().map(|r| r.id.clone()).collect())
                .unwrap_or_default();
            for sid in ids {
                append_event(&self.sessions, id, EventKind::Schedule {
                    id: sid,
                    op: "delete".into(),
                    prompt: None,
                    rule: None,
                    fire_at: None,
                    after_seconds: None,
                    every_seconds: None,
                    accepted_at: None,
                })
                .await;
            }
            self.control().refold_schedules(&self.sessions, id).await;
            // Paused rather than deleted: a task is not the session's own.
            for task in self.tasks.bound_to(id) {
                if let Err(e) = self.tasks.stop_for(task.id, format!("session {id} was archived")) {
                    warn!(error = %e, task = task.id, "pause scheduled task failed");
                }
            }
            self.publish_tasks();
        }
        let mut g = self.sessions.lock().await;
        let Some(log) = g.get_mut(&id) else { return Err(format!("session {id} not found")) };
        if log.archived() {
            return Ok(());
        }
        log.append(EventKind::SessionArchived);
        if let Err(e) = sessions_store::flush(log) {
            warn!(error = %e, session_id = id, "flush session (archive) failed");
        }
        drop(g);
        // An archived session leaves every grouping surface, so the sidebar
        // has to be told even though nothing about the registry changed.
        self.publish_workspaces().await;
        Ok(())
    }

    /// Undo an archive (port plan 3.4).
    pub async fn unarchive_session(&self, id: u64) -> bool {
        {
            let mut g = self.sessions.lock().await;
            let Some(log) = g.get_mut(&id) else { return false };
            if !log.archived() {
                return true;
            }
            log.append(EventKind::SessionUnarchived);
            if let Err(e) = sessions_store::flush(log) {
                warn!(error = %e, session_id = id, "flush session (unarchive) failed");
            }
        }
        self.publish_workspaces().await;
        true
    }

    /// The archived sessions, newest first.
    pub async fn list_archived(&self) -> Vec<SessionMeta> {
        let g = self.sessions.lock().await;
        let mut out: Vec<SessionMeta> = g
            .values()
            .filter(|s| s.archived())
            .map(|s| SessionMeta {
                id: s.id,
                title: s.title(),
                created_at: s.created_at(),
                updated_at: s.updated_at(),
                cwd: s.cwd(),
                scheduled: false,
                child_of: None,
            })
            .collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        out
    }

    /// Case-insensitive substring search over what each session actually
    /// said — the derived surface, so injected snapshots and fenced tool
    /// blocks do not flood the results. Newest first, capped.
    pub async fn search_sessions(&self, query: &str) -> Vec<protocol::SessionHit> {
        const MAX_HITS: usize = 20;
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let g = self.sessions.lock().await;
        let mut hits: Vec<protocol::SessionHit> = g
            .values()
            .filter(|log| !log.archived())
            .filter_map(|log| {
                let title = log.title();
                let snippet = if title.to_lowercase().contains(&needle) {
                    String::new()
                } else {
                    log.derive_surface()
                        .iter()
                        .filter(|e| e.tool.is_none() && e.context.is_none())
                        .flat_map(|e| {
                            e.message
                                .content
                                .lines()
                                .map(str::to_string)
                                .collect::<Vec<_>>()
                        })
                        .find(|line| line.to_lowercase().contains(&needle))?
                };
                Some(protocol::SessionHit {
                    id: log.id,
                    title,
                    snippet: sica_core::retain::utf8_head(snippet.trim(), 160).to_string(),
                    updated_at: log.updated_at(),
                })
            })
            .collect();
        hits.sort_by_key(|h| std::cmp::Reverse(h.updated_at));
        hits.truncate(MAX_HITS);
        hits
    }

    /// Fetch a provider's model list off the dispatcher loop and report it
    /// as an event. A provider that is slow to answer must not stall every
    /// other request behind it.
    pub fn spawn_list_models(&self, base_url: String, api_key: Option<String>) {
        let sink = self.event_sink.clone();
        tokio::spawn(async move {
            let client = LlmClient::new(base_url.clone(), String::new(), api_key);
            let (models, error) = match client.list_models().await {
                Ok(models) => (models, None),
                Err(e) => (Vec::new(), Some(e.to_string())),
            };
            sink.emit(Event::ModelsListed { base_url, models, error });
        });
    }

    pub async fn set_llm_state(&self, st: LlmState) {
        *self.llm_state.lock().await = st.clone();
        let _ = self
            .out_tx
            .send(Frame::event(Event::LlmStateChanged { state: st }));
    }

    pub async fn connect_llm(
        &self,
        base_url: String,
        model: String,
        api_key: Option<String>,
        options: LlmOptions,
    ) {
        self.set_llm_state(LlmState::Connecting).await;
        // Push a visible log line so the FE log panel reflects what's happening
        // — the dot transition can be subtle on first run.
        self.event_sink.emit(Event::LogLine {
            level: "INFO".into(),
            message: format!("LLM: connecting to {base_url} (model={model})"),
        });
        let mut client = LlmClient::new(base_url.clone(), model.clone(), api_key);
        client.temperature = options.temperature;
        client.max_tokens = options.max_tokens;
        client.thinking = options.thinking;
        match client.health().await {
            Ok(()) => {
                // Prompt window: explicit setting wins; otherwise ask the
                // server (llama.cpp `/props` `n_ctx` — the launched
                // `--ctx-size` — then vLLM `max_model_len` / `n_ctx_train`).
                let window = match options.context_window {
                    Some(w) if w > 0 => w,
                    _ => client
                        .detect_context_window()
                        .await
                        .unwrap_or(DEFAULT_CONTEXT_WINDOW),
                };
                self.context_window.store(window, Ordering::Relaxed);
                *self.llm_opts.lock().await = options.clone();
                *self.llm.lock().await = Some(client);
                // A new provider invalidates every usage anchor.
                self.meters.lock().await.clear();
                self.set_llm_state(LlmState::Ready {
                    model: model.clone(),
                    context_window: window,
                })
                .await;
                self.event_sink.emit(Event::LogLine {
                    level: "INFO".into(),
                    message: format!(
                        "LLM: ready ({base_url}, model={model}, ctx={window}, \
                         temp={}, max_tokens={}, tools={}{}, thinking={})",
                        options.temperature,
                        options
                            .max_tokens
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "server-default".into()),
                        options.tool_mode.label(),
                        if options.tool_mode.native() {
                            String::new()
                        } else {
                            format!("/{}", options.tool_dialect.label())
                        },
                        options.thinking,
                    ),
                });
            }
            Err(e) => {
                let msg = format!("{e}");
                self.set_llm_state(LlmState::Error { message: msg.clone() }).await;
                warn!(error = %e, "LLM connect failed");
                self.event_sink.emit(Event::LogLine {
                    level: "ERROR".into(),
                    message: format!("LLM: connect failed — {msg}"),
                });
                crate::incident::outside_turn(
                    idealist::TriggerOrigin::LlmConnect,
                    "llm::connect",
                    format!("LLM connect failed — {msg}"),
                );
            }
        }
    }

    /// Spawn `connect_llm` on the runtime so the dispatcher returns to the
    /// caller immediately instead of stalling for the full HTTP round-trip.
    pub fn spawn_connect_llm(
        &self,
        base_url: String,
        model: String,
        api_key: Option<String>,
        options: LlmOptions,
    ) {
        let this = self.clone();
        tokio::spawn(async move {
            this.connect_llm(base_url, model, api_key, options).await;
        });
    }

    /// Install a keyless replay client (guide §14.1) and report Ready.
    ///
    /// Skips the health check and the context-window probe: there is no
    /// server to ask. The window is passed in so a scenario can force a
    /// small one and make compaction fire without a giant recording.
    pub async fn connect_replay(
        &self,
        script: Arc<llm::replay::ReplayScript>,
        window: u32,
        options: LlmOptions,
    ) {
        let model = "replay".to_string();
        let mut client = LlmClient::new("replay://recorded", &model, None);
        client.temperature = options.temperature;
        client.max_tokens = options.max_tokens;
        client.thinking = options.thinking;
        let calls = script.total();
        let client = client.with_replay(script);
        self.context_window.store(window, Ordering::Relaxed);
        *self.llm_opts.lock().await = options;
        *self.llm.lock().await = Some(client);
        self.meters.lock().await.clear();
        self.set_llm_state(LlmState::Ready {
            model: model.clone(),
            context_window: window,
        })
        .await;
        self.event_sink.emit(Event::LogLine {
            level:   "INFO".into(),
            message: format!("LLM: replay mode — {calls} recorded call(s), ctx={window}"),
        });
    }

    pub async fn disconnect_llm(&self) {
        *self.llm.lock().await = None;
        self.meters.lock().await.clear();
        self.set_llm_state(LlmState::Disconnected).await;
    }

    /// Cancel the in-flight turn (if any) for `session_id`. Idempotent.
    pub async fn interrupt_session(&self, session_id: u64) {
        // An agent's own session: Stop means that agent, wherever its
        // parent is.
        if self.crew.stop(session_id) {
            return;
        }
        if let Some((_, tok)) = self.active_turns.lock().await.get(&session_id) {
            tok.cancel();
        }
        // Stop also stops the goal loop. Anything else makes the button a
        // lie: the round the user just killed would be followed by the next
        // one a moment later.
        self.goal_armed.lock().await.remove(&session_id);
        // Steers and injects aimed at the turn being killed die with it —
        // applying them to some later, unrelated turn would be worse than
        // dropping them. Queued user messages survive: pressing Stop right
        // after sending one is how a user says "do this instead".
        self.inbox.drain_mid_turn(session_id).await;
    }

    async fn session_exists(&self, session_id: u64) -> bool {
        self.sessions.lock().await.contains_key(&session_id)
    }

    /// Switch a session's permission mode. Durable (`PermissionMode` event)
    /// and pushed (`PermissionModeChanged`); the model learns it from the
    /// runtime-context line on the next hop. No-op when unchanged.
    pub async fn set_permission_mode(&self, session_id: u64, mode: PermissionMode) -> bool {
        if !self.session_exists(session_id).await {
            return false;
        }
        let changed = {
            let mut g = self.permissions.lock().await;
            if g.get(&session_id).copied().unwrap_or_default() == mode {
                false
            } else {
                g.insert(session_id, mode);
                true
            }
        };
        if !changed {
            return false;
        }
        append_event(&self.sessions, session_id, EventKind::PermissionMode { mode }).await;
        self.event_sink.emit(Event::PermissionModeChanged { session_id, mode });
        self.event_sink.emit(Event::LogLine {
            level: "INFO".into(),
            message: format!("permission mode → {} — {}", mode.label(), mode.description()),
        });
        true
    }

    /// Enter or leave plan mode. Durable (`PlanMode` event) and pushed
    /// (`PlanModeChanged`); the next request carries the policy (once) and
    /// a status line as context (`reconcile_plan_context`), never a
    /// change to the system prompt. Leaving here is the user's direct action —
    /// no review; the model leaves through `exit-plan-mode` instead.
    pub async fn set_plan_mode(&self, session_id: u64, active: bool) -> bool {
        if !self.session_exists(session_id).await {
            return false;
        }
        let changed = {
            let mut g = self.plans.lock().await;
            if g.get(&session_id).copied().unwrap_or(false) == active {
                false
            } else {
                g.insert(session_id, active);
                true
            }
        };
        if !changed {
            return false;
        }
        append_event(&self.sessions, session_id, EventKind::PlanMode { active }).await;
        self.event_sink.emit(Event::PlanModeChanged { session_id, active });
        self.event_sink.emit(Event::LogLine {
            level: "INFO".into(),
            message: if active {
                "plan mode on — only non-mutating tools run; finish with exit-plan-mode".into()
            } else {
                "plan mode off".into()
            },
        });
        true
    }

    /// Select (`Some`) or clear (`None`) the session's agent preset —
    /// `agents/<name>.md`, guide §5.2. Durable (`AgentPreset` event) and
    /// pushed (`SessionAgentChanged`); the persona section and the
    /// restricted registry view take effect on the next turn.
    ///
    /// Refused once the session has produced a model message, per dsh: the
    /// persona sits in the system-prompt prefix, so swapping it mid-session
    /// both discards the provider's cache and leaves the earlier half of
    /// the transcript answering to rules that are no longer in force.
    /// `Ok(text)` describes what happened; `Err(text)` says why not.
    pub async fn set_session_agent(
        &self,
        session_id: u64,
        name: Option<String>,
    ) -> Result<String, String> {
        self.set_session_agent_in(&sica_core::paths::agents_dir(), session_id, name).await
    }

    /// [`set_session_agent`](Self::set_session_agent) against an explicit
    /// preset directory. The directory is a parameter for the same reason
    /// `catalog::build` takes its three: it makes the rule testable without
    /// a process-global workspace override.
    async fn set_session_agent_in(
        &self,
        dir: &std::path::Path,
        session_id: u64,
        name: Option<String>,
    ) -> Result<String, String> {
        if !self.session_exists(session_id).await {
            return Err(format!("unknown session {session_id}"));
        }
        // Validate before touching any state: an unreadable preset must
        // leave the session exactly as it was.
        let preset = match &name {
            Some(n) => Some(agents::preset::load(dir, n)?),
            None => None,
        };
        let current = self.presets.lock().await.get(&session_id).cloned();
        if current == name {
            return Ok(match &name {
                Some(n) => format!("already running agent `{n}`"),
                None => "no agent selected".into(),
            });
        }
        if self.session_has_run(session_id).await {
            return Err(
                "the agent is fixed once a session has produced a reply — start a new                  session to run a different one"
                    .into(),
            );
        }
        {
            let mut g = self.presets.lock().await;
            match &name {
                Some(n) => g.insert(session_id, n.clone()),
                None => g.remove(&session_id),
            };
        }
        append_event(&self.sessions, session_id, EventKind::AgentPreset { name: name.clone() })
            .await;
        self.event_sink.emit(Event::SessionAgentChanged { session_id, name: name.clone() });
        let message = match (&name, &preset) {
            (Some(n), Some(p)) => {
                // Unknown skill names are the user's typo to fix, not a
                // reason to refuse the preset — say so once, here, rather
                // than silently narrowing the registry on every turn.
                let unknown = agents::preset::unknown_skills(&self.skills, p);
                if !unknown.is_empty() {
                    self.event_sink.emit(Event::LogLine {
                        level:   "WARN".into(),
                        message: format!(
                            "agent `{n}` lists unknown skill(s): {}",
                            unknown.join(", ")
                        ),
                    });
                }
                if p.skills.is_empty() {
                    format!("agent → {n} — every skill stays available")
                } else {
                    format!("agent → {n} — skills: {}", p.skills.join(", "))
                }
            }
            _ => "agent cleared".to_string(),
        };
        self.event_sink.emit(Event::LogLine { level: "INFO".into(), message: message.clone() });
        Ok(message)
    }

    /// Whether the session has produced a model message yet. What fixes the
    /// agent selection: a session that has only been *created*, or that
    /// holds an unsent draft, is still free to choose one.
    async fn session_has_run(&self, session_id: u64) -> bool {
        let g = self.sessions.lock().await;
        let Some(log) = g.get(&session_id) else { return false };
        log.events
            .iter()
            .any(|ev| matches!(ev.kind, EventKind::AssistantMessage { .. }))
    }

    /// The skill registry and persona a turn on `session_id` runs with.
    /// Resolved once per turn: both halves come from the same preset, so
    /// the prompt can never advertise a skill the dispatcher would refuse.
    ///
    /// A preset that has since been deleted or broken degrades to the
    /// unrestricted default with a loud `LogLine` — failing every turn of
    /// an existing session because a file was renamed would be worse.
    async fn effective_agent(
        &self,
        session_id: u64,
    ) -> (Arc<SkillRegistry>, Option<String>, Option<protocol::ToolMode>) {
        self.effective_agent_in(&sica_core::paths::agents_dir(), session_id).await
    }

    /// [`effective_agent`](Self::effective_agent) against an explicit preset
    /// directory — see [`set_session_agent_in`](Self::set_session_agent_in).
    async fn effective_agent_in(
        &self,
        dir: &std::path::Path,
        session_id: u64,
    ) -> (Arc<SkillRegistry>, Option<String>, Option<protocol::ToolMode>) {
        let Some(name) = self.presets.lock().await.get(&session_id).cloned() else {
            return (self.skills.clone(), None, None);
        };
        match agents::preset::load(dir, &name) {
            Ok(p) => {
                let view = agents::preset::view(&self.skills, &p);
                (Arc::new(view), Some(p.persona), p.tool_mode)
            }
            Err(e) => {
                self.event_sink.emit(Event::LogLine {
                    level:   "ERROR".into(),
                    message: format!("agent `{name}` could not be loaded ({e}) — running without it"),
                });
                crate::incident::outside_turn(
                    idealist::TriggerOrigin::Config,
                    "agents::preset",
                    format!("agent `{name}` could not be loaded: {e}"),
                );
                (self.skills.clone(), None, None)
            }
        }
    }

    /// Deliver a pipeline approval verdict. Returns whether the id was
    /// still pending — a late answer reports `false`.
    pub async fn resolve_approval(&self, id: u64, allow: bool) -> bool {
        self.brokers.resolve_approval(id, allow).await
    }

    /// Deliver a human answer to an `ask-user` / plan-review question.
    pub async fn answer_question(&self, id: u64, answer: String) -> bool {
        self.brokers.answer_question(id, answer).await
    }

    /// Run a harness command that never creates a model message. Always
    /// logged as a `Command` event (durable audit, never surfaced) and
    /// answered with text for the log panel.
    pub async fn run_command(&self, session_id: u64, name: &str, input: &str) -> String {
        let (ok, text) = if !self.session_exists(session_id).await {
            (false, format!("unknown session {session_id}"))
        } else {
            match name {
                "compact" => self.command_compact(session_id).await,
                "plan" => self.command_plan(session_id, input).await,
                "permission" => self.command_permission(session_id, input).await,
                "job-kill" => self.command_job_kill(session_id, input).await,
                "job-output" => self.command_job_output(session_id, input).await,
                "goal" => self.command_goal(session_id, input).await,
                "agent" => self.command_agent(session_id, input).await,
                "stats" => self.command_stats(session_id).await,
                "approval" => self.command_approval(session_id, input).await,
                _ => (
                    false,
                    "unknown command — want compact | plan | permission | approval | stats \
                     | job-kill | job-output | goal | agent"
                        .into(),
                ),
            }
        };
        if self.session_exists(session_id).await {
            append_event(
                &self.sessions,
                session_id,
                EventKind::Command { name: name.into(), input: input.into(), ok },
            )
            .await;
        }
        text
    }

    /// `/goal` — read the objective; `/goal continue | pause | complete |
    /// block <note> | edit <text>` — change it, on the user's own authority.
    ///
    /// `continue` is the only way an autonomous loop ever (re)starts:
    /// arming is process-local, so a restored goal, a fork, or a session
    /// the user pressed Stop on all wait here until a person asks.
    async fn command_goal(&self, session_id: u64, input: &str) -> (bool, String) {
        let control = self.control();
        let Some(goal) = control.goal(session_id).await else {
            return (
                false,
                "this session has no goal — the agent sets one with `create-goal`".into(),
            );
        };
        let armed = control.armed(session_id).await;
        let (word, note) = match input.trim().split_once(char::is_whitespace) {
            Some((w, rest)) => (w.trim(), rest.trim()),
            None => (input.trim(), ""),
        };
        if word.is_empty() {
            return (true, format!("{}\nrounds armed: {armed}", goal.summary()));
        }
        // `edit` is not a phase change, so it does not go through `apply`:
        // it rewords the objective and leaves the phase, the rounds spent
        // and the arming exactly as they were.
        if word.eq_ignore_ascii_case("edit") {
            let next = match agents::goal::edit(&goal, goal.revision, note) {
                Ok(g) => g,
                Err(e) => return (false, e),
            };
            let summary = next.summary();
            control.put_goal(&self.sessions, session_id, next).await;
            return (true, summary);
        }
        let action = match agents::goal::GoalAction::parse(word) {
            Ok(a) => a,
            Err(e) => return (false, e),
        };
        // The user always has authority; only the compare-and-set applies,
        // and it cannot fail here because the revision comes from the goal
        // we just read.
        let next = match agents::goal::apply(&goal, goal.revision, action, Some(note)) {
            Ok(g) => g,
            Err(e) => return (false, e),
        };
        let resumed = next.phase == protocol::GoalPhase::Active && next.rounds_left();
        control.set_armed(session_id, resumed).await;
        let summary = next.summary();
        control.put_goal(&self.sessions, session_id, next).await;

        // Resuming while the session is idle starts the next round now —
        // otherwise "continue" would only take effect after the user sent
        // an unrelated message.
        if resumed && !self.active_turns.lock().await.contains_key(&session_id) {
            if let Some(goal) = control.goal(session_id).await {
                let started = agents::goal::start_round(&goal);
                let prompt = agents::goal::round_prompt(&started);
                control.put_goal(&self.sessions, session_id, started).await;
                tokio::spawn(self.start_boxed(
                    session_id,
                    prompt,
                    Vec::new(),
                    TurnSource::GoalRound,
                ));
            }
        }
        (true, summary)
    }

    /// Stop a background job from the UI. Routed through the same registry
    /// the `job-kill` skill uses, so the model is told the job ended by the
    /// usual completion notice rather than finding it gone.
    async fn command_job_kill(&self, session_id: u64, input: &str) -> (bool, String) {
        let id = input.trim();
        if id.is_empty() {
            return (false, "usage: /job-kill <job id>".into());
        }
        match self.jobs.kill(session_id, id, true) {
            Ok(()) => (true, format!("asked job {id} to stop")),
            Err(e) => (false, e),
        }
    }

    /// Manual compaction: fold older history into a summary right now
    /// instead of waiting for the threshold. Force semantics — the
    /// threshold check is skipped; the pruner still runs first and can
    /// clear the pressure on its own.
    async fn command_compact(&self, session_id: u64) -> (bool, String) {
        let Some(client) = self.llm.lock().await.clone() else {
            return (false, "no LLM connected — compaction needs the summariser".into());
        };
        let (tool_mode, tool_dialect, opt_max_tokens, compact_policy) = {
            let opts = self.llm_opts.lock().await;
            (opts.tool_mode, opts.tool_dialect, opts.max_tokens, opts.compact)
        };
        let window = self.context_window.load(Ordering::Relaxed);
        let reserve = opt_max_tokens.unwrap_or(4096).saturating_add(512);
        let budget = window.saturating_sub(reserve).max(1024);
        let model = client.model.clone();
        let plan_active = self.plans.lock().await.get(&session_id).copied().unwrap_or(false);
        let (skills, persona, _) = self.effective_agent(session_id).await;
        let wh = match build_history(
            &self.sessions, session_id, &skills, tool_mode, tool_dialect, &model, plan_active,
            persona.as_deref(),
        ).await {
            Ok(Some(wh)) => wh,
            Ok(None) => return (false, format!("session {session_id} vanished")),
            Err(e) => return (false, format!("prompt assembly failed: {e}")),
        };
        let ok = compact_session(
            &self.sessions,
            session_id,
            &client,
            &self.event_sink,
            budget,
            window,
            &compact_policy,
            &wh,
            tool_mode.native(),
            &CancellationToken::new(),
        )
        .await;
        if ok {
            reattach_after_compaction(&self.sessions, session_id, &self.memory, &self.event_sink).await;
        }
        (
            ok,
            if ok {
                "compaction finished — older history folded into a summary".into()
            } else {
                "compaction made no progress — history left untouched".into()
            },
        )
    }

    /// `/plan [on|off]` — bare `/plan` toggles.
    async fn command_plan(&self, session_id: u64, input: &str) -> (bool, String) {
        let active = match input.trim().to_lowercase().as_str() {
            "on" | "enter" | "start" => true,
            "off" | "leave" | "exit" | "stop" => false,
            _ => !self.plans.lock().await.get(&session_id).copied().unwrap_or(false),
        };
        self.set_plan_mode(session_id, active).await;
        (
            true,
            if active {
                "plan mode on — explore with read-only tools, finish with exit-plan-mode".into()
            } else {
                "plan mode off".into()
            },
        )
    }

    /// `/permission <mode>`.
    async fn command_permission(&self, session_id: u64, input: &str) -> (bool, String) {
        match PermissionMode::parse(input) {
            Some(mode) => {
                self.set_permission_mode(session_id, mode).await;
                (true, format!("permission mode → {} — {}", mode.label(), mode.description()))
            }
            None => (
                false,
                "unknown mode — want read-only | workspace-write | danger-full-access".into(),
            ),
        }
    }

    /// `/agent` — report the selection and what else is on offer;
    /// `/agent <name>` — run that `agents/<name>.md`; `/agent off` — clear
    /// it. The palette's AGENTS rows send `SetSessionAgent` directly; this
    /// is the typed route, and the only way to clear the selection.
    async fn command_agent(&self, session_id: u64, input: &str) -> (bool, String) {
        let dir = sica_core::paths::agents_dir();
        let word = input.trim();
        if word.is_empty() {
            let current = self.presets.lock().await.get(&session_id).cloned();
            let (available, _) = agents::preset::load_dir(&dir);
            let names: Vec<&str> = available.iter().map(|p| p.name.as_str()).collect();
            let line = match current {
                Some(n) => format!("agent: {n}"),
                None => "no agent selected".to_string(),
            };
            return (
                true,
                if names.is_empty() {
                    format!("{line}
none available — write one into {}", dir.display())
                } else {
                    format!("{line}
available: {}  (`/agent off` clears)", names.join(", "))
                },
            );
        }
        let name = (!matches!(word, "off" | "none" | "clear")).then(|| word.to_string());
        match self.set_session_agent(session_id, name).await {
            Ok(text) => (true, text),
            Err(text) => (false, text),
        }
    }

    /// Enqueue one inbox item and tell the FE what it became.
    async fn enqueue(&self, session_id: u64, item: Inbound) -> u32 {
        let accepted = item.accepted().to_string();
        if matches!(item, Inbound::Followup { .. } | Inbound::Steer { .. }) {
            // A `job-output` waiting on a job returns so the model reads it.
            self.jobs.user_spoke(session_id);
        }
        let rows = self.inbox.push(session_id, item).await;
        publish_queue(&self.event_sink, session_id, rows, &accepted)
    }

    /// Rewrite a message still waiting in the queue.
    ///
    /// The id has to still name a waiting row: the loop may have claimed it
    /// between the frontend drawing the dock and the user pressing Enter,
    /// and an edit that quietly landed nowhere is indistinguishable from one
    /// that worked.
    pub async fn edit_queued(&self, session_id: u64, id: u64, text: String) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("a queued message cannot be emptied — remove it instead".into());
        }
        if !self.inbox.edit(session_id, id, text).await {
            return Err("that message already left the queue".into());
        }
        let rows = self.inbox.rows(session_id).await;
        publish_queue(&self.event_sink, session_id, rows, "edited");
        Ok(())
    }

    /// Drop a queued message before it ever runs.
    pub async fn remove_queued(&self, session_id: u64, id: u64) -> Result<(), String> {
        if self.inbox.remove(session_id, id).await.is_none() {
            return Err("that message already left the queue".into());
        }
        let rows = self.inbox.rows(session_id).await;
        publish_queue(&self.event_sink, session_id, rows, "removed");
        Ok(())
    }

    /// Promote a queued message into a steer on the running turn: it leaves
    /// the queue and joins that turn at its next hop instead of waiting for
    /// one of its own.
    pub async fn steer_queued(&self, session_id: u64, id: u64) -> Result<(), String> {
        if !self.active_turns.lock().await.contains_key(&session_id) {
            return Err("nothing is running to steer".into());
        }
        // Checked before the row is taken rather than after: a steer is
        // text, and a message whose images a steer would drop is better left
        // queued, where they still reach the model.
        if self
            .inbox
            .rows(session_id)
            .await
            .iter()
            .any(|r| r.id == id && r.images > 0)
        {
            return Err("a queued message with images cannot be steered".into());
        }
        let Some(Inbound::Followup { text, .. }) = self.inbox.remove(session_id, id).await else {
            return Err("that message already left the queue".into());
        };
        self.inbox.push(session_id, Inbound::Steer { text }).await;
        self.jobs.user_spoke(session_id);
        let rows = self.inbox.rows(session_id).await;
        publish_queue(&self.event_sink, session_id, rows, "steered");
        self.event_sink.emit(Event::LogLine {
            level:   "INFO".into(),
            message: "steering the running turn — the message lands at its next step".into(),
        });
        Ok(())
    }

    /// Splice user text into the running turn at its next hop. With no turn
    /// running there is nothing to steer, so it is an ordinary send.
    pub async fn steer_turn(&self, session_id: u64, text: String) {
        if text.trim().is_empty() {
            return;
        }
        if !self.active_turns.lock().await.contains_key(&session_id) {
            self.start_turn(session_id, text, Vec::new(), TurnSource::Human, None).await;
            return;
        }
        self.enqueue(session_id, Inbound::Steer { text }).await;
        self.event_sink.emit(Event::LogLine {
            level:   "INFO".into(),
            message: "steering the running turn — the message lands at its next step".into(),
        });
    }

    /// Push non-user context into the session. Reaches the model at the
    /// running turn's next hop, or at the start of the next turn when idle.
    pub async fn inject_context(&self, session_id: u64, text: String) {
        if text.trim().is_empty() {
            return;
        }
        self.enqueue(
            session_id,
            Inbound::Inject { content: text, source: ContextSource::Injected, wake: false },
        )
        .await;
    }

    /// [`Self::start_turn`] as a type-erased future.
    ///
    /// A turn that ends with a followup queued starts the next turn itself,
    /// which makes `start_turn` indirectly recursive. Boxing through
    /// `dyn Future` is what keeps that future's type finite.
    fn start_boxed(
        &self,
        session_id: u64,
        text: String,
        images: Vec<UserImage>,
        source: TurnSource,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let hub = self.clone();
        Box::pin(async move { hub.start_turn(session_id, text, images, source, None).await })
    }

    /// What an idle session should do without being asked, if anything.
    ///
    /// An armed goal opens its next round, but only once the agents it has
    /// running are done (dsh port plan 4.5): a round started beside them
    /// would do their work again. Without a goal, a notice that may wake
    /// the session does (D1), while the request it serves has auto-continues
    /// left.
    async fn machine_next(&self, session_id: u64) -> Option<MachineNext> {
        let control = self.control();
        if let Some(goal) = control.goal(session_id).await {
            if goal.rounds_left() && control.armed(session_id).await {
                return self.crew.running(session_id).is_empty().then_some(MachineNext::Round(goal));
            }
        }
        if !self.inbox.has_wake(session_id).await {
            return None;
        }
        if control.auto_continues(session_id).await.budget_left() {
            return Some(MachineNext::Wake);
        }
        self.event_sink.emit(Event::LogLine {
            level:   "WARN".into(),
            message: format!(
                "background work of session {session_id} ended, but the request has no \
                 auto-continues left — the model reads it with your next message"
            ),
        });
        None
    }

    /// Start what [`Self::machine_next`] chose. The session's slot is
    /// already held. Both are paid for *before* they run: a round or a wake
    /// that crashes must still cost one, or it would repeat until the
    /// process died.
    async fn run_machine(&self, session_id: u64, next: MachineNext) {
        let control = self.control();
        let (prompt, source, message) = match next {
            MachineNext::Round(goal) => {
                let goal = agents::goal::start_round(&goal);
                let message = format!("goal round {}/{} starting", goal.rounds_started, goal.max_rounds);
                let prompt = agents::goal::round_prompt(&goal);
                control.put_goal(&self.sessions, session_id, goal).await;
                (prompt, TurnSource::GoalRound, message)
            }
            MachineNext::Wake => {
                let n = control.bump_auto_continue(session_id).await;
                let message = format!(
                    "background work ended — continuing ({n}/{} auto-continues)",
                    verdict::MAX_AUTO_CONTINUES
                );
                (String::new(), TurnSource::Wake, message)
            }
        };
        self.event_sink.emit(Event::LogLine { level: "INFO".into(), message });
        tokio::spawn(self.start_boxed(session_id, prompt, Vec::new(), source));
    }

    /// Work the model left running has ended and its notice is in the
    /// inbox. A running turn reads it there; a session whose last turn
    /// ended by itself starts another. One the person stopped, or archived,
    /// stays as it is.
    pub async fn wake_if_idle(&self, session_id: u64) {
        let ended_itself = {
            let g = self.sessions.lock().await;
            g.get(&session_id).is_some_and(|log| {
                !log.archived()
                    && log.events.iter().rev().find_map(|e| match &e.kind {
                        EventKind::TurnEnd { finish_reason, .. } => Some(finish_reason != "interrupted"),
                        _ => None,
                    }) == Some(true)
            })
        };
        if !ended_itself {
            return;
        }
        // Decided and reserved under one lock, so two notices arriving
        // together start one turn, and a turn just ending sees the notice
        // itself.
        let next = {
            let mut guard = self.active_turns.lock().await;
            if guard.contains_key(&session_id) || !self.inbox.has_wake(session_id).await {
                return;
            }
            let Some(next) = self.machine_next(session_id).await else { return };
            let marker = self.next_marker.fetch_add(1, Ordering::Relaxed);
            guard.insert(session_id, (marker, CancellationToken::new()));
            next
        };
        self.run_machine(session_id, next).await;
    }

    /// Accept a user message: queue it when a turn is already running,
    /// otherwise start a turn for it.
    pub async fn send_user_message(
        &self,
        session_id: u64,
        text: String,
        images: Vec<UserImage>,
    ) {
        // A send that arrives while a turn is running is *queued*, not a
        // cancellation: the running turn keeps its plan and this message
        // runs as the next turn, with no second send needed. The check and
        // the enqueue happen under the `active_turns` lock the turn task
        // also takes when it hands off, so a turn ending right now either
        // sees this followup or leaves its slot standing for us.
        {
            let guard = self.active_turns.lock().await;
            if guard.contains_key(&session_id) {
                let queued = self
                    .enqueue(session_id, Inbound::Followup { text, images })
                    .await;
                drop(guard);
                self.event_sink.emit(Event::LogLine {
                    level:   "INFO".into(),
                    message: format!("a turn is running — message queued ({queued} waiting)"),
                });
                return;
            }
        }
        self.start_turn(session_id, text, images, TurnSource::Human, None).await;
    }

    /// Capture the transcripts named by `@session:<id>` in `text`.
    ///
    /// The reference is resolved to **content**, not kept as a pointer: the
    /// referenced session goes on changing, and a prompt that meant one
    /// thing when it was sent must not mean something else when the log is
    /// replayed. Each capture is bounded by `retain` (head + tail) — a
    /// long session must not be able to blow up the turn that mentions it —
    /// and framed with [`UNTRUSTED_NOTICE`], because another session's
    /// transcript is text this conversation did not write.
    ///
    /// A session that mentions itself is skipped: its own history is
    /// already the conversation. An unknown id is reported and skipped
    /// rather than failing the turn, which would cost the user their
    /// message over a typo.
    async fn resolve_session_refs(&self, current: u64, text: &str) -> Vec<(u64, String)> {
        let wanted = parse_session_refs(text);
        if wanted.is_empty() {
            return Vec::new();
        }
        let sessions = self.sessions.lock().await;
        let mut out = Vec::new();
        for id in wanted {
            if id == current {
                continue;
            }
            let Some(log) = sessions.get(&id) else {
                self.event_sink.emit(Event::LogLine {
                    level:   "WARN".into(),
                    message: format!("@session:{id} names no session — reference skipped"),
                });
                continue;
            };
            let title = log.title();
            let body: String = log
                .derive_surface()
                .iter()
                .map(|e| format!("{:?}: {}", e.message.role, e.message.content))
                .collect::<Vec<_>>()
                .join("\n");
            let bounded = sica_core::retain::head_tail(
                &body,
                SESSION_REF_BYTES * 3 / 4,
                SESSION_REF_BYTES / 4,
            )
            .render("[… middle of the referenced session omitted …]");
            out.push((
                id,
                format!(
                    "{}\nSession {id} — {title}\n\n{bounded}",
                    sica_core::event::UNTRUSTED_NOTICE
                ),
            ));
        }
        out
    }

    /// Rewrite an earlier prompt and re-run the conversation from it.
    ///
    /// The edited message keeps the original's images — this is an edit of
    /// what the user *said*, not of what they attached — and runs as an
    /// ordinary human turn once the span it supersedes has left the model's
    /// view. Errors are returned rather than logged so the dispatcher can
    /// answer the frontend with the reason.
    pub async fn edit_user_message(
        &self,
        session_id: u64,
        seq: u64,
        text: String,
    ) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("an edited prompt cannot be empty".into());
        }
        // A rewind while the loop is appending would race its own history.
        // The FE hides the affordance during a turn; this is the backstop.
        if self.active_turns.lock().await.contains_key(&session_id) {
            return Err("a turn is running — stop it before editing a prompt".into());
        }
        let images = {
            let g = self.sessions.lock().await;
            let log = g.get(&session_id).ok_or("no such session")?;
            // The message has to still be *visible*: one already folded away
            // by a compaction has no span left to rewind to.
            if !log.derive_surface().iter().any(|e| e.seq == seq) {
                return Err(
                    "that message is no longer part of the conversation \
                     (compacted away)"
                        .into(),
                );
            }
            match log.events.iter().find(|e| e.seq == seq).map(|e| &e.kind) {
                Some(EventKind::UserMessage { images, .. }) => images.clone(),
                Some(_) => return Err("only a user message can be edited".into()),
                None => return Err("no such message in this session".into()),
            }
        };
        self.start_turn(session_id, text, images, TurnSource::Human, Some(seq)).await;
        Ok(())
    }

    /// Run one user message as a turn, unconditionally.
    ///
    /// Separate from [`Self::send_user_message`] because the turn loop calls
    /// it to start a queued followup while still *holding* the session's
    /// slot: going back through the queue gate there would see that slot,
    /// re-queue the message it had just claimed, and strand it.
    ///
    /// `rewind` is the seq of a prompt being re-run after an edit: the span
    /// from it to the end of the log leaves the derived history *before*
    /// this turn's own snapshots are appended, so the instructions and
    /// runtime-context entries this turn writes are not swept away with it
    /// and the message order stays exactly what an ordinary send produces.
    async fn start_turn(
        &self,
        session_id: u64,
        text: String,
        images: Vec<UserImage>,
        source: TurnSource,
        rewind: Option<u64>,
    ) {
        // The session is working, not ended, and a running investigation
        // must give the LLM back — as must a memory pass.
        crate::investigate::session_active(session_id);
        crate::memory_keeper::session_active(session_id);
        let Some(client) = self.llm.lock().await.clone() else {
            // A followup handed this call a *reserved* slot. Nothing is
            // going to run now, so release it — otherwise the session reads
            // as busy forever and every later send queues behind a turn
            // that does not exist. A no-op on the ordinary path.
            self.active_turns.lock().await.remove(&session_id);
            // A followup the loop claimed for this turn goes back where it
            // was: no request went out, so dropping it would lose the
            // person's message (port plan 2.8).
            if source == TurnSource::Followup {
                let rows = self.inbox.return_followup(session_id, text.clone(), images.clone()).await;
                publish_queue(&self.event_sink, session_id, rows, "queued");
            }
            let stranded = self.inbox.queued(session_id).await;
            self.event_sink.emit(Event::LogLine {
                level:   "WARN".into(),
                message: if stranded > 0 {
                    format!(
                        "no LLM connected — cannot send ({stranded} queued                          message(s) will not run; send them again once                          connected)"
                    )
                } else {
                    "no LLM connected — cannot send".into()
                },
            });
            return;
        };

        // `UserPromptSubmit` hooks (guide §13.1) run before anything is
        // written: a denied prompt must leave no trace of a turn that never
        // happened. The session's log may not exist yet — the hook's own
        // rows and any injected context land once it does, below.
        let woken = source == TurnSource::Wake;
        let prompt_hooks = if woken || self.hooks.for_event(hooks::HookEvent::UserPromptSubmit).is_empty() {
            hooks::Merged::default()
        } else {
            hooks::run_event(
                &self.hooks,
                &self.sessions,
                &self.event_sink,
                hooks::HookEvent::UserPromptSubmit,
                session_id,
                Some(&text),
            )
            .await
        };
        if prompt_hooks.rank == hooks::Rank::Deny {
            // The slot a followup reserved has to come back, exactly as on
            // the no-LLM path — otherwise the session reads as busy forever.
            self.active_turns.lock().await.remove(&session_id);
            self.event_sink.emit(Event::LogLine {
                level:   "WARN".into(),
                message: format!("a hook refused this prompt: {}", prompt_hooks.reason_text()),
            });
            return;
        }

        // A new user message starts a fresh repeat-tool chain.
        self.repeat.lock().await.remove(&session_id);

        // `/name …` resolves against the three markdown families — a
        // palette pick and a typed token arrive here identically. A command
        // or skill body is injected as instructions *before* the message; an
        // agent name is a selection, the same one the palette's AGENTS row
        // and `/agent <name>` make. Either way the message itself is kept as
        // typed, so the transcript shows what the user sent.
        let mut expansion = None;
        let mut select_agent: Option<String> = None;
        match agents::invoke::resolve(&text, &agents::invoke::Roots::from_workspace()) {
            Some(agents::invoke::Invocation::Context(exp)) => {
                self.event_sink.emit(Event::LogLine {
                    level:   "INFO".into(),
                    message: format!(
                        "loaded /{} ({:?}) as context for this turn",
                        exp.name, exp.family
                    ),
                });
                expansion = Some(exp);
            }
            // Held rather than applied: the session's log may not exist
            // yet, and a pending rewind has to be the first thing appended
            // to it. Applied right after the log block below.
            Some(agents::invoke::Invocation::Agent { name }) => select_agent = Some(name),
            None => {}
        }

        // Images are stored before anything is written: the log records a
        // reference, not megabytes of base64 that would be re-read on every
        // load and re-derived on every turn (§9.6). A store that fails
        // leaves the image inline — the message the user sent matters more
        // than the tidiness of the log.
        let images = store_images(session_id, images);

        // `@session:<id>` mentions are resolved *before* the log block, so
        // the snapshot is taken while nothing of this turn has been written
        // yet — and so an id that names nothing can be reported without
        // half a turn already on disk.
        let session_refs = self.resolve_session_refs(session_id, &text).await;
        // `@path` mentions (guide §9.5): a file under the session's folder
        // travels with the message it was named in, captured now and framed
        // untrusted, so the model reads the file as it was when the person
        // pointed at it rather than whatever it becomes.
        let file_refs = self.resolve_file_refs(session_id, &text).await;

        // The folder must still be there (port plan 3.2). A vanished one
        // falls back to the folder the session was created in, said once to
        // the model; both gone refuses the turn before anything is written,
        // as a denied prompt does.
        let recovered = {
            let mut g = self.sessions.lock().await;
            g.get_mut(&session_id).map(recover_cwd).unwrap_or(Ok(false))
        };
        match recovered {
            Ok(true) => self.publish_workspaces().await,
            Ok(false) => {}
            Err(message) => {
                self.active_turns.lock().await.remove(&session_id);
                self.event_sink.emit(Event::LogLine { level: "ERROR".into(), message: message.clone() });
                crate::incident::outside_turn(idealist::TriggerOrigin::Other, "chat::recover_cwd", message);
                return;
            }
        }

        // Ensure the session exists and record the user message straight
        // away — the log is flushed on every append, so the session is
        // recoverable even if the LLM call dies mid-stream.
        let outer_turn = self.next_turn.fetch_add(1, Ordering::Relaxed);
        // Live policy facts for the runtime-context snapshot.
        let perm_mode = self.permissions.lock().await.get(&session_id).copied().unwrap_or_default();
        let turn_plan_active = self.plans.lock().await.get(&session_id).copied().unwrap_or(false);
        // The long-term memories for this session's folder, read before the
        // log lock is taken: the store is a file.
        let long_term = {
            let cwd = session_cwd(&self.sessions, session_id).await;
            long_term_block(&self.memory, &cwd)
        };
        // The placeholder-or-fallback title this send leaves behind, so the
        // LLM titler later knows the title is still automatic.
        let provisional_title;
        let user_seq;
        {
            let mut sessions = self.sessions.lock().await;
            let log = sessions
                .entry(session_id)
                .or_insert_with(|| SessionLog::new(session_id, default_title(session_id)));
            // The rewind goes first, before this turn's own snapshots exist:
            // it names the whole tail of the log, and anything appended
            // ahead of it would be inside the span it erases.
            if let Some(start_seq) = rewind {
                let end_seq = log.last_seq();
                log.append(EventKind::Rewind { start_seq, end_seq });
            }
            // Durable context snapshots for this turn, each shadowing its
            // predecessor so exactly one copy of each is model-visible:
            // workspace instructions (AGENTS.md chain) first, then the
            // runtime snapshot (time, cwd, os, model).
            if refresh_instructions(log) {
                self.event_sink.emit(Event::LogLine {
                    level: "INFO".into(),
                    message: "workspace instructions snapshot updated".into(),
                });
            }
            // Then what the agent remembers from earlier sessions, on the
            // same terms: a new snapshot only when the store changed.
            if refresh_long_term(log, long_term.as_deref()) {
                self.event_sink.emit(Event::LogLine {
                    level: "INFO".into(),
                    message: "long-term memory snapshot updated".into(),
                });
            }
            append_runtime_context(log, &client.model, perm_mode);
            reconcile_plan_context(log, turn_plan_active);
            if let Some(exp) = expansion {
                log.append(EventKind::ContextInjected {
                    surface: SurfaceOp::Append,
                    source: ContextSource::SkillInvocation { name: exp.name },
                    content: exp.content,
                });
            }
            // `@session:<id>` — another session's transcript, captured now
            // rather than referenced, because "now" is the only moment both
            // sessions are in a known state. It is somebody else's writing
            // as far as this conversation is concerned, so it arrives inside
            // the untrusted frame (§9.4).
            for (id, content) in &session_refs {
                log.append(EventKind::ContextInjected {
                    surface: SurfaceOp::Append,
                    source:  ContextSource::SessionReference { id: *id },
                    content: content.clone(),
                });
            }
            for (path, content) in &file_refs {
                log.append(EventKind::ContextInjected {
                    surface: SurfaceOp::Append,
                    source:  ContextSource::FileReference { path: path.clone() },
                    content: content.clone(),
                });
            }
            // A `UserPromptSubmit` hook's context sits with the turn's other
            // snapshots, ahead of the message it is about.
            for extra in &prompt_hooks.context {
                if !extra.trim().is_empty() {
                    log.append(EventKind::ContextInjected {
                        surface: SurfaceOp::Append,
                        source:  ContextSource::Injected,
                        content: extra.clone(),
                    });
                }
            }
            // A woken turn's input is the notice waiting in the inbox,
            // which the first hop claims.
            user_seq = (!woken).then(|| {
                log.append(EventKind::UserMessage {
                    surface: SurfaceOp::Append,
                    content: text.clone(),
                    images: images.clone(),
                })
            });
            log.append(EventKind::TurnStart { turn_id: outer_turn, source });
            // First message into a still-placeholder session: name it from
            // the message right now, so the sidebar never shows "Session N"
            // for something that has content. The LLM title (below, after
            // the reply) replaces this.
            let mut title = log.title();
            if title == default_title(session_id) {
                let fb = title_gen::fallback(&text);
                if !fb.is_empty() {
                    log.append(EventKind::SessionTitle { title: fb.clone() });
                    self.event_sink.emit(Event::SessionTitleChanged {
                        session_id,
                        title: fb.clone(),
                    });
                    title = fb;
                }
            }
            provisional_title = title;
            if let Err(e) = sessions_store::flush(log) {
                warn!(error = %e, session_id, "flush session (after user msg) failed");
            }
        }
        // A person asking for something is a fresh mandate: the completion
        // check gets its full allowance of continuations again. Reset here
        // rather than at turn end so a human message arriving *between* two
        // continuations also clears what they had spent.
        if source.is_human() {
            self.auto_cont.lock().await.remove(&session_id);
        }
        // The agent a typed `/name` picked, now that the log exists and any
        // rewind has been recorded ahead of it. A refusal never costs the
        // user their message: it is logged, and the turn goes out under
        // whatever agent the session already had.
        if let Some(name) = select_agent {
            if let Err(e) = self.set_session_agent(session_id, Some(name)).await {
                self.event_sink.emit(Event::LogLine {
                    level:   "WARN".into(),
                    message: format!("agent not changed: {e}"),
                });
            }
        }

        // The durable handle for this prompt, so the transcript can offer an
        // edit on it without first reloading the session from disk.
        if let Some(seq) = user_seq {
            self.event_sink.emit(Event::UserMessageStored { session_id, seq });
        }

        // Register a cancellation token for this session. If a previous turn
        // is still in flight (shouldn't normally happen — the FE gates Send
        // while a turn is unfinished), cancel it before installing the new one.
        let cancel = CancellationToken::new();
        let marker = self.next_marker.fetch_add(1, Ordering::Relaxed);
        {
            let mut guard = self.active_turns.lock().await;
            // Any slot found here is either a turn the FE let overlap (a
            // safety net — cancel it) or this session's own reservation
            // from a followup handoff, whose token is already finished, so
            // cancelling is a no-op.
            if let Some((_, prev)) = guard.insert(session_id, (marker, cancel.clone())) {
                prev.cancel();
            }
        }

        let events = self.event_sink.clone();
        let sessions_map = self.sessions.clone();
        let inbox = self.inbox.clone();
        // The turn starts the next one itself when a followup is queued.
        let hub = self.clone();
        let control = ControlState { turn_source: source, ..self.control() };
        let plans = self.plans.clone();
        let active_turns = self.active_turns.clone();
        let next_turn = self.next_turn.clone();
        // Guide §5.2: one resolution per turn covers both halves of the
        // preset — the persona section of the prompt and the registry the
        // dispatcher answers from — so the prompt can never advertise a
        // skill the dispatch would refuse.
        let (skills, persona, preset_mode) = self.effective_agent(session_id).await;
        let title_client = client.clone();
        let event_sink = self.event_sink.clone();
        let meters = self.meters.clone();
        let (tool_mode, opt_max_tokens, compact_policy, retry_always) = {
            let opts = self.llm_opts.lock().await;
            // A preset's `tool_mode:` (guide §2.3) overrides the
            // connection's presentation for the session that runs it.
            (
                preset_mode.unwrap_or(opts.tool_mode),
                opts.max_tokens,
                opts.compact,
                opts.retry_always,
            )
        };
        // Every wire-shaping site below asks the same yes/no question — PTC
        // rides the native transport, it is not a third one — so the mode
        // itself only reaches the two places that narrow the catalogue.
        let native_tools = tool_mode.native();
        let model_name = client.model.clone();
        let mut window = self.context_window.load(Ordering::Relaxed);
        // The options half of the request envelope. Snapshotted per turn
        // like the rest: a mid-turn settings change reaches the next turn,
        // and the envelope must describe the request that was sent. Only
        // an overflow recovery that learns a smaller window rewrites it —
        // and a `set-dialect` call, which changes the very next request.
        let (mut envelope_options, mut envelope_dialect) = {
            let opts = self.llm_opts.lock().await;
            (envelope_options_json(&model_name, &opts, window), opts.tool_dialect)
        };
        tokio::spawn(async move {
            let mut hops: u8 = 0;
            // A reply shaped like a tool call that the parser rejects buys one
            // `syntax_correction` round, as in the subagent runner; a second
            // miscall straight after it ends the turn as `bad-call`, which
            // the completion check then reads. A call that does parse renews
            // the round: `sessions/137` spent it on hop 2, made five good
            // calls, and was ended by one more slip on hop 7 (ticket
            // b0bac7de2ac0).
            let mut syntax_nudged = false;
            // Before that correction, one silent resample (port plan 2.7,
            // dsh's `INVALID_TOOL_ARGUMENTS` retry): the malformed reply is
            // shadowed and the same request goes out again, so the model
            // never reads its own bad call — a weak model copies what it
            // sees. Only when the resample miscalls too does the model get
            // the correction. Like it, a call that parses renews this one.
            let mut resampled = false;
            // Nudges spent on the reasoning-only stall in progress, and
            // whether the next request goes out with thinking off (the retry
            // after one — see `EmptyReplyBudget`).
            let mut empty_nudges = EmptyReplyBudget::default();
            let mut think_off = false;
            // Retry budget for the *current* step; reset once a step lands.
            let mut retries: u32 = 0;
            // Overflow recoveries for the current step (see
            // `MAX_OVERFLOW_RETRIES`), and the budget share given up by
            // the ones the server did not explain. The shrink outlives
            // the step: a tokenizer that under-priced once will again.
            let mut overflow_retries: u32 = 0;
            let mut budget_shrink_pct: u32 = 0;
            // Why the loop ended, for the durable `TurnEnd`. An interrupt is
            // detected from the token after the loop.
            let mut finish = "done";
            // Always overwritten on the first iteration before the post-loop
            // read; the initial value is just to satisfy definite assignment.
            #[allow(unused_assignments)]
            let mut last_assistant = String::new();
            // Seq of the newest assistant message, for the tail's thumbs.
            let mut last_assistant_seq: u64 = 0;
            // Turn-level accounting for `Event::TurnUsage` (§3.5). The live
            // `TokenUsage` meter is per-session and cumulative; the tail
            // pills need this turn's own numbers, summed over its hops.
            let turn_clock = std::time::Instant::now();
            let mut turn_prompt: u32 = 0;
            let mut turn_completion: u32 = 0;
            let mut turn_reasoning: u32 = 0;
            let mut turn_ttft_ms: u64 = 0;
            loop {
                // Interrupts land between hops as often as mid-stream. Bailing
                // here keeps a cancelled turn from opening another request —
                // which would emit a fresh `TurnStarted` the FE renders as a
                // new (empty) turn, and burn a tokenize round-trip first.
                if cancel.is_cancelled() {
                    break;
                }

                // Claim whatever arrived since the last hop. This has to
                // happen before `build_history` or the request about to go
                // out would not contain it — that is the whole point of the
                // inbox: input reaches the model at the next step instead
                // of after the turn.
                for item in inbox.drain_mid_turn(session_id).await {
                    match item {
                        Inbound::Steer { text } => {
                            event_sink.emit(Event::LogLine {
                                level:   "INFO".into(),
                                message: format!("steer applied: {}", one_line(&text, 120)),
                            });
                            append_event(&sessions_map, session_id, EventKind::UserMessage {
                                surface: SurfaceOp::Append,
                                content: text,
                                images:  Vec::new(),
                            })
                            .await;
                        }
                        Inbound::Inject { content, source, .. } => {
                            event_sink.emit(Event::LogLine {
                                level:   "INFO".into(),
                                message: format!("context injected ({})", source.label()),
                            });
                            append_event(&sessions_map, session_id, EventKind::ContextInjected {
                                surface: SurfaceOp::Append,
                                source,
                                content,
                            })
                            .await;
                        }
                        // Followups wait for their own turn; `drain_mid_turn`
                        // leaves them queued.
                        Inbound::Followup { .. } => {}
                    }
                }

                // Durability barrier before the request (guide §3.2):
                // everything the previous step committed — its reply and
                // its tool results — is on disk before the next request is
                // derived from it. A flush that cannot be confirmed ends
                // the turn rather than sending a request the log would not
                // remember.
                if let Err(e) = checkpoint(&sessions_map, session_id).await {
                    event_sink.emit(Event::LogLine {
                        level:   "ERROR".into(),
                        message: format!("session log could not be flushed — turn ended: {e}"),
                    });
                    crate::incident::turn_error(
                        session_id, outer_turn, "checkpoint",
                        format!("session log could not be flushed before a request: {e}"),
                    ).await;
                    finish = "error";
                    break;
                }

                // Derive the history fresh from the event log each iteration:
                // the previous hop appended both the assistant message and
                // the tool result, so this picks them up uniformly.
                let plan_active = plans.lock().await.get(&session_id).copied().unwrap_or(false);
                // Read per hop, not per turn: `set-dialect` changes it between
                // two hops of the same turn, and the prompt has to follow.
                let tool_dialect = {
                    let opts = hub.llm_opts.lock().await;
                    if opts.tool_dialect != envelope_dialect {
                        // The envelope describes the request that is sent.
                        envelope_dialect = opts.tool_dialect;
                        envelope_options = envelope_options_json(&model_name, &opts, window);
                    }
                    opts.tool_dialect
                };
                let mut wh = match build_history(
                    &sessions_map, session_id, &skills, tool_mode, tool_dialect, &model_name, plan_active,
                    persona.as_deref(),
                ).await {
                    Ok(Some(wh)) => wh,
                    Ok(None) => break, // session vanished mid-turn
                    Err(e) => {
                        // A malformed prompt fails loud rather than going out
                        // half-interpolated (dsh's stance).
                        warn!(session_id, error = %e, "prompt assembly failed");
                        event_sink.emit(Event::LogLine {
                            level: "ERROR".into(),
                            message: format!("prompt assembly failed: {e}"),
                        });
                        crate::incident::turn_error(
                            session_id, outer_turn, "prompt", format!("prompt assembly failed: {e}"),
                        ).await;
                        finish = "error";
                        break;
                    }
                };

                // Prompt budget: window minus room for the response (and a
                // small safety margin for template overhead), less any
                // share an unexplained overflow gave up this turn.
                let reserve = opt_max_tokens.unwrap_or(4096).saturating_add(512);
                let budget = prompt_budget(window, reserve, budget_shrink_pct);

                // Auto-compaction. Once the assembled prompt fills the
                // policy's threshold share of that budget, fold the older
                // part of the history into an LLM-written summary. This runs
                // *before* the trim so compaction is the primary mechanism
                // and the trimmer stays a backstop — otherwise the trimmer
                // would silently amputate history long before the meter ever
                // read the trigger, because the budget is already well under
                // the window. The usage-anchored meter prices the prompt
                // when it has an anchor for this exact envelope.
                // Usage-anchored pricing: the meter prices only what was
                // added since the last provider-reported envelope; the
                // heuristic covers the rest.
                let heuristic = agents::compact::approx_total_wire(&wh.messages);
                let mut anchored = meters
                    .lock()
                    .await
                    .get(&session_id)
                    .and_then(|m| m.estimate(wh.envelope, &wh.entries));
                let prompt_tokens = anchored.unwrap_or(heuristic);
                // Two triggers: the policy's share of the budget, and the
                // hard ceiling on the window itself, which no policy
                // setting can push the prompt past.
                let over = u64::from(prompt_tokens) * 100
                    >= u64::from(budget) * u64::from(compact_policy.threshold_pct)
                    || at_ceiling(prompt_tokens, window);
                if over
                    && compact_session(
                        &sessions_map, session_id, &client, &event_sink, budget, window,
                        &compact_policy, &wh, native_tools, &cancel,
                    )
                    .await
                {
                    // The fold took the memory snapshots with it; put them
                    // back before the history is rebuilt.
                    reattach_after_compaction(&sessions_map, session_id, &hub.memory, &event_sink).await;
                    wh = match build_history(
                        &sessions_map, session_id, &skills, tool_mode, tool_dialect, &model_name,
                        plans.lock().await.get(&session_id).copied().unwrap_or(false),
                        persona.as_deref(),
                    ).await {
                        Ok(Some(wh)) => wh,
                        Ok(None) => break,
                        Err(e) => {
                            warn!(session_id, error = %e, "prompt assembly failed");
                            event_sink.emit(Event::LogLine {
                                level: "ERROR".into(),
                                message: format!("prompt assembly failed: {e}"),
                            });
                            crate::incident::turn_error(
                                session_id, outer_turn, "prompt", format!("prompt assembly failed: {e}"),
                            ).await;
                            finish = "error";
                            break;
                        }
                    };
                    // Re-price the rebuilt history — the pre-compaction
                    // estimate no longer describes what is about to be sent.
                    anchored = meters
                        .lock()
                        .await
                        .get(&session_id)
                        .and_then(|m| m.estimate(wh.envelope, &wh.entries));
                }

                // The envelope this request goes out with, recorded before
                // it does — and before the trimmer consumes `wh.messages`.
                // It is appended only when it differs from the last one in
                // the log, so a session whose prompt never changes stores
                // one copy, and one whose `memory.md` changed mid-session
                // stores the before and the after, which is the only way the
                // ledger can say which rows read which. The trimmer never
                // touches the system prompt or the tools array, so recording
                // ahead of it describes exactly what goes on the wire.
                record_envelope(&sessions_map, session_id, &wh, &envelope_options).await;

                // The trimmer's "context notice" marker is wire-only: it is
                // inserted here and never enters the log. The messages are
                // taken, not moved, so `wh` stays whole for an overflow
                // recovery below (which reads its envelope, not its wire).
                let trimmed =
                    agents::context::trim_to_budget(std::mem::take(&mut wh.messages), budget);
                if trimmed.dropped > 0 {
                    event_sink.emit(Event::LogLine {
                        level: "WARN".into(),
                        message: format!(
                            "context: dropped {} oldest message(s) to fit the \
                             {window}-token window",
                            trimmed.dropped
                        ),
                    });
                }

                // Seq of the newest surface entry actually sent — the meter
                // anchor records it. When the trimmer amputated anything the
                // envelope no longer matches what the anchor priced, so the
                // anchor is dropped instead.
                let anchor_seq = wh.entries.last().map(|e| e.seq);

                // Invariant companions (§14.3), only under `--invariants`.
                // The derivation here is deliberately *second*: the request
                // was built from one pass over the log, this is another, and
                // the whole point is whether two independent observations of
                // the same log agree.
                let seq_before_attempt = if crate::invariants::enabled() {
                    let (events, derived) = {
                        let g = sessions_map.lock().await;
                        match g.get(&session_id) {
                            Some(log) => (
                                log.events.clone(),
                                sica_core::event::derive_messages(&log.events),
                            ),
                            None => (Vec::new(), Vec::new()),
                        }
                    };
                    crate::invariants::report(
                        event_sink.as_ref(),
                        crate::invariants::check_request_matches_log(
                            &trimmed.messages,
                            &wire_messages(&derived, native_tools),
                        ),
                    );
                    crate::invariants::report(
                        event_sink.as_ref(),
                        crate::invariants::check_compaction_span_balanced(&events),
                    );
                    events.last().map(|e| e.seq).unwrap_or(0)
                } else {
                    0
                };

                let turn_id = next_turn.fetch_add(1, Ordering::Relaxed);
                // The step after a reasoning-only reply goes out with
                // thinking off: the plan exists, what was missing is the
                // action — and a model that thought itself out of a reply
                // once will, left to think again, often do it again. The
                // completion check turns thinking off the same way.
                let step_client = if think_off {
                    let mut c = client.clone();
                    c.thinking = false;
                    c
                } else {
                    client.clone()
                };
                let out = agents::turn::run_turn(
                    step_client,
                    events.clone(),
                    agents::turn::TurnInput {
                        session_id,
                        turn_id,
                        messages: trimmed.messages,
                        tools: tools_for(&skills, tool_mode),
                        limit: window,
                        budget,
                        cancel: Some(cancel.clone()),
                        estimate: anchored,
                        breakdown: Some(wh.breakdown),
                    },
                )
                .await;

                // A transport/server failure — or a clean stream that carried
                // nothing at all — is not an assistant reply. Nothing from the
                // attempt is persisted, so looping back rebuilds the identical
                // request over the same history: a retry the model cannot
                // tell from the first attempt. Fatal errors (4xx) and an
                // exhausted budget end the turn visibly instead of leaving a
                // blank bubble that looks like the model chose silence.
                let failure = match &out.error {
                    Some(e) => Some(llm::retry::classify(e)),
                    None if out.content.is_empty()
                        && out.reasoning.is_empty()
                        && out.tool_calls.is_empty()
                        && !cancel.is_cancelled() =>
                    {
                        Some(llm::retry::empty_response())
                    }
                    None => None,
                };
                if let Some(failure) = failure {
                    // The server refused the prompt as too long. The
                    // request that failed persisted nothing, so the loop
                    // can shrink the history and rebuild: learn the real
                    // window when the refusal names it (or the server
                    // reports one now), force a compaction against the
                    // corrected budget, and re-enter the step. dsh's
                    // `context-overflow` trigger (guide §9.1, §4.2).
                    if failure.is_context_overflow() && overflow_retries < MAX_OVERFLOW_RETRIES {
                        overflow_retries += 1;
                        let named = failure.context_limit();
                        let probed = if named.is_some() || client.replay().is_some() {
                            None
                        } else {
                            client.detect_context_window().await
                        };
                        // Only a *smaller* window explains the refusal; a
                        // larger report means the prompt was under-priced,
                        // which the shrink below covers.
                        let learned = named.or(probed).filter(|&n| n > 0 && n < window);
                        let how = match learned {
                            Some(n) => {
                                let was = window;
                                window = n;
                                hub.context_window.store(n, Ordering::Relaxed);
                                hub.set_llm_state(LlmState::Ready {
                                    model: model_name.clone(),
                                    context_window: n,
                                })
                                .await;
                                envelope_options = {
                                    let opts = hub.llm_opts.lock().await;
                                    envelope_options_json(&model_name, &opts, n)
                                };
                                format!("the server's window is {n} tokens (was {was}) — adopting it")
                            }
                            None => {
                                budget_shrink_pct = budget_shrink_pct
                                    .saturating_add(OVERFLOW_SHRINK_STEP_PCT)
                                    .min(90);
                                format!(
                                    "the server did not name its limit — prompt budget \
                                     reduced by {budget_shrink_pct}% for this turn"
                                )
                            }
                        };
                        let budget = prompt_budget(window, reserve, budget_shrink_pct);
                        // The newest results sit in the tail compaction keeps
                        // verbatim, so an oversized one there survives every
                        // fold: `sessions/95` sent the same 80 K-token request
                        // three times over one 325 KB `read-file`, and the
                        // turn died. Cut every oversized result down, newest
                        // included, before folding.
                        let pruned = prune_oversized_results(&sessions_map, session_id).await;
                        let compacted = compact_session(
                            &sessions_map, session_id, &client, &event_sink, budget, window,
                            &compact_policy, &wh, native_tools, &cancel,
                        )
                        .await;
                        if compacted {
                            reattach_after_compaction(&sessions_map, session_id, &hub.memory, &event_sink)
                                .await;
                        }
                        let msg = format!(
                            "context: the server rejected the prompt as too long — {how}; {}{} \
                             and retrying ({overflow_retries}/{MAX_OVERFLOW_RETRIES})",
                            if pruned > 0 {
                                format!("{pruned} oversized tool result(s) pruned, ")
                            } else {
                                String::new()
                            },
                            if compacted { "history compacted" } else { "nothing left to fold, trimming" },
                        );
                        warn!(session_id, turn_id, "{msg}");
                        event_sink.emit(Event::LogLine { level: "WARN".into(), message: msg });
                        let reason = format!("context overflow — {}", one_line(failure.reason(), 160));
                        event_sink.emit(Event::LlmRetry {
                            session_id,
                            attempt:  overflow_retries,
                            max:      MAX_OVERFLOW_RETRIES,
                            delay_ms: 0,
                            reason:   reason.clone(),
                        });
                        append_event(&sessions_map, session_id, EventKind::LlmRetry {
                            attempt: overflow_retries,
                            max: MAX_OVERFLOW_RETRIES,
                            delay_ms: 0,
                            reason,
                        })
                        .await;
                        continue;
                    }
                    if failure.is_context_overflow() {
                        let msg = format!(
                            "LLM request failed ({}) — the prompt still does not fit the \
                             {window}-token window after {overflow_retries} compaction(s)",
                            one_line(failure.reason(), 200)
                        );
                        warn!(session_id, turn_id, "{msg}");
                        crate::incident::turn_error(session_id, outer_turn, "context_overflow", msg.clone()).await;
                        event_sink.emit(Event::LogLine { level: "ERROR".into(), message: msg });
                        finish = "error";
                        break;
                    }
                    if (failure.is_retryable() || retry_always) && retries < llm::retry::RETRY_MAX {
                        retries += 1;
                        // A `Retry-After` the server sent wins over the
                        // backoff table (guide §4.2).
                        let delay = out
                            .error
                            .as_ref()
                            .and_then(llm::retry::retry_after)
                            .unwrap_or_else(|| llm::retry::backoff(retries));
                        let msg = format!(
                            "LLM request failed ({}) — retry {retries}/{} in {} ms",
                            failure.reason(),
                            llm::retry::RETRY_MAX,
                            delay.as_millis()
                        );
                        warn!(session_id, turn_id, "{msg}");
                        event_sink.emit(Event::LogLine { level: "WARN".into(), message: msg });
                        event_sink.emit(Event::LlmRetry {
                            session_id,
                            attempt:  retries,
                            max:      llm::retry::RETRY_MAX,
                            delay_ms: delay.as_millis() as u64,
                            reason:   failure.reason().to_string(),
                        });
                        if crate::invariants::enabled() {
                            let events = {
                                let g = sessions_map.lock().await;
                                g.get(&session_id).map(|l| l.events.clone()).unwrap_or_default()
                            };
                            crate::invariants::report(
                                event_sink.as_ref(),
                                crate::invariants::check_retry_appended_nothing(
                                    &events,
                                    seq_before_attempt,
                                ),
                            );
                        }
                        append_event(&sessions_map, session_id, EventKind::LlmRetry {
                            attempt: retries,
                            max: llm::retry::RETRY_MAX,
                            delay_ms: delay.as_millis() as u64,
                            reason: failure.reason().to_string(),
                        })
                        .await;
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                        continue;
                    }
                    let msg = if failure.is_retryable() {
                        format!(
                            "LLM request failed ({}) — giving up after {retries} retries",
                            failure.reason()
                        )
                    } else {
                        format!("LLM request failed ({}) — not retryable", failure.reason())
                    };
                    warn!(session_id, turn_id, "{msg}");
                    crate::incident::turn_error(session_id, outer_turn, "llm_request", msg.clone()).await;
                    event_sink.emit(Event::LogLine { level: "ERROR".into(), message: msg });
                    finish = "error";
                    break;
                }
                retries = 0;
                overflow_retries = 0;
                think_off = false;

                // Anchor the usage meter on the provider's own count for
                // this exact envelope — the next request prices only what
                // was added since. Skipped when the trimmer amputated
                // anything (the request no longer matches the envelope the
                // anchor would price).
                if trimmed.dropped == 0 {
                    if let (Some(seq), Some(u)) = (anchor_seq, out.usage.as_ref()) {
                        if u.prompt_tokens > 0 {
                            meters
                                .lock()
                                .await
                                .entry(session_id)
                                .or_default()
                                .record(wh.envelope, seq, u.prompt_tokens);
                        }
                    }
                } else {
                    meters.lock().await.remove(&session_id);
                }

                if let Some(u) = out.usage.as_ref() {
                    turn_prompt = turn_prompt.saturating_add(u.prompt_tokens);
                    turn_completion = turn_completion.saturating_add(u.completion_tokens);
                    // The provider's own count of what this exchange
                    // occupies. Past the ceiling, the next hop's meter
                    // (anchored on exactly this number) trips the
                    // compaction before anything else is sent; say so now
                    // so the operator is not surprised by it.
                    let used = u.prompt_tokens.saturating_add(u.completion_tokens);
                    if at_ceiling(used, window) {
                        let pct = u64::from(used) * 100 / u64::from(window.max(1));
                        event_sink.emit(Event::LogLine {
                            level: "WARN".into(),
                            message: format!(
                                "context: {used} of the {window}-token window in use ({pct}%) — \
                                 older history will be compacted before the next request"
                            ),
                        });
                    }
                }
                turn_reasoning = turn_reasoning.saturating_add(out.reasoning.len() as u32);
                if turn_ttft_ms == 0 {
                    turn_ttft_ms = out.ttft_ms.unwrap_or(0);
                }

                last_assistant = out.content.clone();

                // Persist the assistant message (it includes the tool_call
                // block if one was emitted — kept verbatim so re-loading the
                // session shows what the model actually said), then the
                // durable token reading for this hop.
                {
                    let reasoning = if out.reasoning.is_empty() {
                        None
                    } else {
                        Some(out.reasoning.clone())
                    };
                    // Native tool calls are persisted on the assistant
                    // message so history replay matches what the server saw.
                    // Skipped on interrupt: a dangling `tool_calls` with no
                    // tool responses would poison the next request's
                    // template.
                    let tool_calls = if out.tool_calls.is_empty() || cancel.is_cancelled() {
                        None
                    } else {
                        Some(native_calls_to_json(&out.tool_calls))
                    };
                    let mut g = sessions_map.lock().await;
                    let Some(log) = g.get_mut(&session_id) else {
                        debug!(session_id, "session vanished mid-turn, skipping persist");
                        return;
                    };
                    last_assistant_seq = log.append(EventKind::AssistantMessage {
                        surface: SurfaceOp::Append,
                        content: out.content.clone(),
                        reasoning,
                        tool_calls,
                    });
                    log.append(EventKind::TokenUsage {
                        used: out.used_tokens,
                        limit: window,
                        budget,
                        prompt_tokens: out.usage.map(|u| u.prompt_tokens),
                        completion_tokens: out.usage.map(|u| u.completion_tokens),
                        cached_tokens: out.usage.map(|u| u.cached_tokens).filter(|&c| c > 0),
                        ttft_ms: out.ttft_ms,
                        model_ms: Some(out.model_ms),
                    });
                    if let Err(e) = sessions_store::flush(log) {
                        warn!(error = %e, session_id, "flush session (after assistant msg) failed");
                    }
                }

                // If the user hit Esc, drop out before we go shopping for a
                // tool call on a half-completed assistant reply.
                if cancel.is_cancelled() {
                    break;
                }

                // The provider stopped at `max_tokens`. A truncated reply is
                // not a place to go looking for a tool call, and looping would
                // ask the model to continue from a sentence it never finished.
                // End the turn under a reason the FE renders as its own row
                // (§3.5); the partial output is already persisted.
                if out.finish_reason == "max_tokens" {
                    // The cut reply stays in the log, but not at full size in
                    // the model's view (`compact::truncated_reply`): the
                    // shadowing row keeps its head, so the model still sees
                    // where it was when the continuation picks it up.
                    if let Some(stub) = agents::compact::truncated_reply(&out.content) {
                        append_event(&sessions_map, session_id, EventKind::AssistantMessage {
                            surface: SurfaceOp::Replace {
                                start_seq: last_assistant_seq,
                                end_seq:   last_assistant_seq,
                            },
                            content: stub,
                            reasoning: None,
                            tool_calls: None,
                        })
                        .await;
                    }
                    finish = "max_tokens";
                    break;
                }

                // A reply with nothing in it but reasoning is not an answer:
                // the model stopped mid-thought. Sessions 92, 93 and 95 each
                // ended a turn on 10-24 K tokens of thinking cut off
                // mid-sentence, and the loop read the silence as `done`, so
                // the session went idle with the work undone. Its reasoning
                // never reaches the next request, so hand back the call it
                // drafted (or the end of its thinking) and take the next
                // step with thinking off; past `MAX_EMPTY_NUDGES` of them in
                // a row the turn ends as `empty` and the completion check
                // decides.
                if out.content.trim().is_empty() && out.tool_calls.is_empty() {
                    if let Some(nth) = empty_nudges.nudge() {
                        think_off = true;
                        let drafted = agents::parse_tool_call::last_drafted_call(
                            &out.reasoning,
                            |name| skills.by_name.contains_key(name),
                        );
                        let tail = if drafted.is_some() {
                            ""
                        } else {
                            sica_core::retain::utf8_tail(&out.reasoning, REASONING_TAIL_BYTES)
                        };
                        let msg = format!(
                            "assistant replied with reasoning only ({} bytes, no text, no tool \
                             call) — {}, next step with thinking off ({nth}/{MAX_EMPTY_NUDGES})",
                            out.reasoning.len(),
                            if drafted.is_some() {
                                "handing back the call it drafted"
                            } else {
                                "asking it to act on its plan"
                            },
                        );
                        warn!(session_id, "{msg}");
                        event_sink.emit(Event::LogLine { level: "WARN".into(), message: msg });
                        append_event(&sessions_map, session_id, EventKind::ContextInjected {
                            surface: SurfaceOp::Append,
                            source:  ContextSource::ToolNotice,
                            content: agents::runner::empty_reply_correction(drafted.as_deref(), tail),
                        })
                        .await;
                        continue;
                    }
                    let msg = format!(
                        "the model still replied with reasoning only after {MAX_EMPTY_NUDGES} \
                         request(s) to act — turn ended"
                    );
                    warn!(session_id, "{msg}");
                    event_sink.emit(Event::LogLine { level: "WARN".into(), message: msg.clone() });
                    crate::incident::turn_error(session_id, outer_turn, "empty_reply", msg).await;
                    finish = "empty";
                    break;
                }
                // This reply said or called something, so whatever stall
                // preceded it is over: a later one gets the whole nudge
                // budget rather than what this turn has left of it.
                empty_nudges.recovered();

                // Native tool-calling path: dispatch every call the model
                // emitted, answer each `tool_call_id`, and loop for the
                // model's next turn. Raw outcomes are returned verbatim —
                // no expectation/summarizer indirection in native mode.
                // Consecutive read-only calls overlap (§6.2); the batch
                // runner preserves model order for every append.
                if native_tools && !out.tool_calls.is_empty() {
                    let over_limit = hops >= max_tool_hops();
                    if !over_limit {
                        hops += 1;
                    }
                    let batch_end = control
                        .run_native_batch(
                            &sessions_map,
                            session_id,
                            &skills,
                            &out.tool_calls,
                            over_limit,
                            tool_mode.ptc(),
                            &client,
                            &cancel,
                        )
                        .await;
                    if batch_end == BatchEnd::Aborted {
                        event_sink.emit(Event::LogLine {
                            level:   "ERROR".into(),
                            message: "session log could not be flushed before a tool call — turn ended".into(),
                        });
                        crate::incident::turn_error(
                            session_id, outer_turn, "checkpoint",
                            "session log could not be flushed before a tool call",
                        ).await;
                        finish = "error";
                        break;
                    }
                    let concluded = batch_end == BatchEnd::Concluded;
                    if over_limit {
                        event_sink.emit(Event::LogLine {
                            level: "WARN".into(),
                            message: format!(
                                "tool-hop limit ({}) reached — aborting further skill calls",
                                max_tool_hops()
                            ),
                        });
                        finish = "hop-limit";
                        break;
                    }
                    if concluded {
                        // `exit-plan-mode` approved: the plan review is the
                        // turn's result, no further model request needed.
                        finish = "done";
                        break;
                    }
                    continue;
                }

                // Look for a tool call. If none, we're done — but first
                // check whether the model *tried* to emit one in an
                // unrecognised shape (a `tool_call` JSON fence, etc.). That
                // path used to fail silently and look like "model chose not
                // to call a tool" in the FE; surface it as a WARN so the
                // miscall is visible.
                let Some(call) =
                    agents::parse_tool_call::extract_for(&out.content, |name| skills.arity(name))
                else {
                    if let Some(reason) = agents::parse_tool_call::rejected_attempt(
                        &out.content,
                        |name| skills.by_name.contains_key(name),
                    ) {
                        if !resampled && hops < max_tool_hops() && last_assistant_seq > 0 {
                            resampled = true;
                            let why = format!("malformed tool call ({reason}) — resampled");
                            warn!(session_id, "assistant emitted {reason} — resampling once");
                            event_sink.emit(Event::LlmRetry {
                                session_id,
                                attempt:  1,
                                max:      1,
                                delay_ms: 0,
                                reason:   why.clone(),
                            });
                            {
                                let mut g = sessions_map.lock().await;
                                if let Some(log) = g.get_mut(&session_id) {
                                    // Shadowed, never removed: the reply
                                    // stays in the log for the reader, and
                                    // the next request is the one this
                                    // hop sent.
                                    let end_seq = log.last_seq();
                                    log.append(EventKind::Rewind { start_seq: last_assistant_seq, end_seq });
                                    log.append(EventKind::LlmRetry {
                                        attempt:  1,
                                        max:      1,
                                        delay_ms: 0,
                                        reason:   why,
                                    });
                                }
                            }
                            continue;
                        }
                        let retrying = !syntax_nudged && hops < max_tool_hops();
                        let msg = format!(
                            "assistant emitted {reason} — no skill ran; {}",
                            if retrying {
                                "asking it to retry with the correct syntax"
                            } else {
                                "treat its reply as unverified"
                            }
                        );
                        warn!(session_id, "{msg}");
                        event_sink.emit(Event::LogLine {
                            level:   "WARN".into(),
                            message: msg,
                        });
                        if retrying {
                            // The correction rides the derived history like
                            // a loop-guard notice (guide §3.3): durable, and
                            // a user-role message on the wire.
                            syntax_nudged = true;
                            append_event(&sessions_map, session_id, EventKind::ContextInjected {
                                surface: SurfaceOp::Append,
                                source:  ContextSource::ToolNotice,
                                content: agents::runner::syntax_correction_in(
                                    &reason,
                                    hub.llm_opts.lock().await.tool_dialect,
                                    skills.by_name.contains_key(agents::dialect::SET_DIALECT_NAME),
                                ),
                            })
                            .await;
                            continue;
                        }
                        // A second miscall is not an answer either — the
                        // reply was the model trying to act. Ending it as
                        // `done` left `sessions/94` idle after two
                        // unparsed reads; `bad-call` lets the completion
                        // check reopen the request.
                        finish = "bad-call";
                        crate::incident::turn_error(
                            session_id, outer_turn, "bad_call",
                            format!(
                                "the tool call still could not be read after the syntax \
                                 correction — {reason}"
                            ),
                        ).await;
                    }
                    break;
                };
                syntax_nudged = false;
                resampled = false;
                // Resolve once up front only to record the named arguments —
                // the dispatch below resolves again for the skill handle. A
                // reloaded transcript needs the real args to draw a body
                // (§3.4); `args_preview` truncates and drops the names.
                let call_args_json = skills
                    .resolve(&call)
                    .map(|(_, args)| args.to_string())
                    // A log line is read back in full on every start, so an
                    // outsized `write-file` body does not belong in one.
                    .filter(|json| json.len() <= LOGGED_ARGS_JSON_MAX);
                let call_seq = append_event(&sessions_map, session_id, EventKind::ToolCall {
                    name: call.skill.clone(),
                    args_preview: agents::parse_tool_call::render(&call.skill, &call.raw_args),
                    expectation: call.expectation.clone(),
                    call_id: None,
                    args_json: call_args_json,
                })
                .await
                .unwrap_or(0);
                // The recorded call is durable before its body can have an
                // external effect (guide §3.2). Fail closed: the body does
                // not run, the model reads why, and the turn ends.
                if let Err(e) = checkpoint(&sessions_map, session_id).await {
                    let msg = format!("{ABORTED_BEFORE_DISPATCH}: session log could not be flushed ({e})");
                    event_sink.emit(Event::LogLine { level: "ERROR".into(), message: msg.clone() });
                    crate::incident::turn_error(session_id, outer_turn, "checkpoint", msg.clone()).await;
                    append_tool_result(&sessions_map, session_id, call_seq, &call.skill, None, false, &msg, true)
                        .await;
                    finish = "error";
                    break;
                }
                if hops >= max_tool_hops() {
                    let msg = format!(
                        "tool-hop limit ({}) reached — aborting further skill calls",
                        max_tool_hops()
                    );
                    event_sink.emit(Event::LogLine { level: "WARN".into(), message: msg.clone() });
                    append_tool_result(&sessions_map, session_id, call_seq, &call.skill, None, false, &msg, true)
                        .await;
                    finish = "hop-limit";
                    break;
                }
                hops += 1;

                // Dispatch the skill through the guarded pipeline. Harness
                // controls (`todo-write`, `exit-plan-mode`) run in the hub
                // instead of a sub-agent; unknown skills record an error
                // result and let the model recover on the next hop.
                // Successful outcomes get post-summarised through the same
                // `client` so the main agent receives a focused answer
                // instead of the raw skill output (matches the
                // natural-language contract in memory.md).
                let mut conclude_turn = false;
                let (outcome, trusted) = match skills.resolve(&call) {
                    Some((skill, args)) if agents::control::is_control_skill(skill.name()) => {
                        let preview =
                            agents::parse_tool_call::render(&call.skill, &call.raw_args);
                        let (outcome, conclude) = control
                            .handle_control(
                                &sessions_map,
                                skill.name(),
                                &args,
                                &preview,
                                &call.expectation,
                                session_id,
                                call_seq,
                                &cancel,
                            )
                            .await;
                        conclude_turn = conclude;
                        (outcome, agents::control::control_trusted(skill.name()))
                    }
                    Some((skill, args)) => {
                        let sub = control
                            .sub_agent(&sessions_map, session_id, &client, cancel.clone())
                            .await
                            .with_log_seq(call_seq);
                        let report = sub
                            .run_report(agents::ToolInvocation {
                                skill: &*skill,
                                args,
                                raw_args: call.raw_args.clone(),
                                expectation: call.expectation.clone(),
                            })
                            .await;
                        if let Some(rec) = report.approval {
                            append_event(&sessions_map, session_id, EventKind::Approval {
                                skill: rec.skill,
                                args_preview: rec.args_preview,
                                decision: rec.decision.to_string(),
                            })
                            .await;
                        }
                        control
                            .inject_notices(&sessions_map, session_id, report.notices)
                            .await;
                        (report.outcome, skill.trusted())
                    }
                    None => {
                        let args = serde_json::json!(call.raw_args);
                        // Bypassed the pipeline — count it manually.
                        control.observe(&sessions_map, session_id, &call.skill, &args).await;
                        (
                            agents::SkillOutcome {
                                ok: false,
                                summary: skills.unknown_skill_message(&call.skill),
                            },
                            true,
                        )
                    }
                };

                append_tool_result(
                    &sessions_map,
                    session_id,
                    call_seq,
                    &call.skill,
                    None,
                    outcome.ok,
                    &outcome.summary,
                    trusted,
                )
                .await;
                if outcome.ok && is_fs_skill(&call.skill) {
                    reconcile_instructions_after_fs(&sessions_map, &event_sink, session_id).await;
                }
                // Pipeline dispatches counted their own repeat; control
                // and unknown outcomes were observed inline above.
                if conclude_turn {
                    finish = "done";
                    break;
                }
            }

            let finish = if cancel.is_cancelled() { "interrupted" } else { finish };
            append_event(&sessions_map, session_id, EventKind::TurnEnd {
                turn_id: outer_turn,
                finish_reason: finish.to_string(),
                hops,
            })
            .await;
            crate::incident::turn_ended(session_id, outer_turn).await;
            if crate::invariants::enabled() && crate::incident::installed() {
                let ledger = idealist::Ledger::open_default();
                let has_file = ledger.dir().join(format!("{session_id}.toml")).is_file();
                let loaded = has_file.then(|| ledger.load(session_id));
                crate::invariants::report(
                    event_sink.as_ref(),
                    crate::invariants::check_error_turn_ticketed(finish, outer_turn, loaded.as_ref()),
                );
            }
            event_sink.emit(Event::TurnUsage {
                session_id,
                turn_id:     outer_turn,
                prompt:      turn_prompt,
                completion:  turn_completion,
                reasoning:   turn_reasoning,
                duration_ms: turn_clock.elapsed().as_millis() as u64,
                ttft_ms:     turn_ttft_ms,
                last_seq:    last_assistant_seq,
            });

            // The completion check (`crate::verdict`): a turn the harness
            // cut short says nothing about whether the person got what they
            // asked for, so ask before going idle. `finish` is already
            // "interrupted" when the user pressed Stop, and that is not an
            // abnormal stop — Stop has answered the question. A `done` turn
            // is not checked either, so ordinary conversation costs what it
            // always did — unless it is a continuation, which is where a
            // model most often announces its next step and stops.
            let mut auto_continue: Option<String> = None;
            let continuation = matches!(control.turn_source, TurnSource::AutoContinue);
            let woken = matches!(control.turn_source, TurnSource::Wake);
            // A woken turn that ended itself read what it was woken for:
            // not a stalled one.
            if woken && finish == "done" {
                control.refund_auto_continue(session_id).await;
            }
            // Ended on purpose, with work still out: its end starts the next
            // turn, and continuing now would only make the model poll.
            let waiting = finish == "done"
                && (!hub.crew.running(session_id).is_empty()
                    || hub.jobs.list(session_id).iter().any(|j| j.status.is_running()));
            if verdict::needs_check(finish, continuation) && !waiting {
                let (objective, digest, progressed) = {
                    let g = sessions_map.lock().await;
                    match g.get(&session_id) {
                        Some(log) => (
                            verdict::objective(&log.events, outer_turn),
                            verdict::digest(&log.events, outer_turn),
                            verdict::made_progress(&log.events, outer_turn),
                        ),
                        None => (String::new(), String::new(), false),
                    }
                };
                // A continuation that got work done is not a stalled one
                // (`verdict::Spent`): long jobs keep going while each turn
                // moves them, and still stop when two in a row do not.
                if (continuation || woken) && progressed {
                    control.refund_auto_continue(session_id).await;
                }
                let ended = if finish == "done" {
                    "ended".to_string()
                } else {
                    format!("stopped ({finish})")
                };
                // No human turn behind this one means nothing to check
                // against; the verdict would be auditing the machine's own
                // prompt. A failed check (no connection, timeout, no
                // verdict in the reply) after a harness cut still continues
                // (`verdict::unchecked`): going idle mid-task is the failure
                // this check exists to remove. After a continuation the
                // model ended itself, a failed check ends the turn — but
                // says so.
                let mut judged = true;
                let v = if objective.is_empty() {
                    None
                } else {
                    match verdict::check(&client, &objective, finish, &digest).await {
                        Ok(v) => Some(v),
                        Err(why) if verdict::abnormal(finish) => {
                            judged = false;
                            Some(verdict::unchecked(&why))
                        }
                        Err(why) => {
                            event_sink.emit(Event::LogLine {
                                level:   "WARN".into(),
                                message: format!(
                                    "turn {outer_turn} {ended} and the completion check \
                                     failed: {why} · say `continue` to resume"
                                ),
                            });
                            None
                        }
                    }
                };
                if let Some(v) = v {
                    if judged {
                        append_event(&sessions_map, session_id, EventKind::TurnVerdict {
                            turn_id:   outer_turn,
                            reached:   v.reached,
                            reason:    v.reason.clone(),
                            next_step: v.next_step.clone(),
                        })
                        .await;
                    }
                    let spent = control.auto_continues(session_id).await;
                    let budget_left = spent.budget_left();
                    let (level, message) = if v.reached {
                        ("INFO", format!(
                            "turn {outer_turn} {ended} and the request was met — {}",
                            v.reason
                        ))
                    } else if budget_left {
                        ("WARN", format!(
                            "turn {outer_turn} {ended} with the request unfinished — {} · \
                             continuing automatically",
                            v.reason
                        ))
                    } else {
                        let why = if spent.opened >= verdict::MAX_AUTO_CONTINUES {
                            format!("all {} auto-continues spent", verdict::MAX_AUTO_CONTINUES)
                        } else {
                            format!("{} continuation(s) in a row got nothing done", spent.stalled)
                        };
                        ("WARN", format!(
                            "turn {outer_turn} {ended} with the request unfinished — {} · \
                             {why}, say `continue` to resume",
                            v.reason
                        ))
                    };
                    event_sink.emit(Event::LogLine { level: level.into(), message });
                    if !v.reached && budget_left {
                        // Counted before the turn runs: a continuation that
                        // crashes must still cost an attempt, or a request
                        // that crashes every time would loop.
                        let attempt = control.bump_auto_continue(session_id).await;
                        auto_continue = Some(verdict::continue_prompt(&v, finish, attempt));
                    }
                }
            }

            // What happens next, decided under the session's slot lock so
            // the slot is never released for a turn that is about to start
            // anyway — a send arriving in that gap would otherwise race the
            // continuation instead of queueing behind it.
            //
            // Order matters: a queued human message wins over a goal round.
            // The person is here now; the objective can wait a turn.
            enum Next {
                Followup(String, Vec<UserImage>),
                AutoContinue(String),
                GoalRound(Goal),
                Wake,
                Idle,
            }
            let next = {
                let mut guard = active_turns.lock().await;
                let mine = guard
                    .get(&session_id)
                    .is_some_and(|(slot_marker, _)| *slot_marker == marker);
                let next = if !mine {
                    // A newer send already replaced this slot; it owns what
                    // comes next.
                    Next::Idle
                } else if let Some((text, images)) = inbox.take_followup(session_id).await {
                    Next::Followup(text, images)
                } else if cancel.is_cancelled() {
                    // Stop means stop: a goal round would restart the work
                    // the user just interrupted. Disarming makes that
                    // explicit and durable until they say continue.
                    control.set_armed(session_id, false).await;
                    Next::Idle
                } else if let Some(prompt) = auto_continue.take() {
                    // Above a goal round, below a queued message. The
                    // person waiting wins; the objective can wait a turn,
                    // but finishing the request it interrupted cannot —
                    // a round opened here would leave the cut-short work
                    // unfinished *and* burn a round.
                    Next::AutoContinue(prompt)
                } else {
                    match hub.machine_next(session_id).await {
                        Some(MachineNext::Round(goal)) => Next::GoalRound(goal),
                        Some(MachineNext::Wake) => Next::Wake,
                        None => Next::Idle,
                    }
                };
                if mine && matches!(next, Next::Idle) {
                    guard.remove(&session_id);
                    // Starts the end-of-session clock (idealist tickets),
                    // and the shorter one that brings the session's memory
                    // up to date while nobody needs the model.
                    crate::investigate::session_idle(session_id);
                    crate::memory_keeper::session_idle(session_id);
                }
                next
            };

            match next {
                Next::Followup(next_text, next_images) => {
                    let rows = inbox.rows(session_id).await;
                    let queued = publish_queue(&event_sink, session_id, rows, "running");
                    event_sink.emit(Event::LogLine {
                        level:   "INFO".into(),
                        message: format!("running queued message ({queued} still waiting)"),
                    });
                    // Boxed: this is the turn loop starting the next turn,
                    // and the future's type has to stay finite. A queued
                    // message is still the user's own words, so it carries
                    // human authority.
                    tokio::spawn(hub.start_boxed(
                        session_id,
                        next_text,
                        next_images,
                        TurnSource::Followup,
                    ));
                }
                // Completion check (`crate::verdict`): the previous turn was
                // cut short with the request unfinished, so reopen it with
                // what the check said is missing. Machine authority — the
                // goal skills' check must not read this as the person
                // speaking, which is what `TurnSource::AutoContinue` says.
                Next::AutoContinue(prompt) => {
                    tokio::spawn(hub.start_boxed(
                        session_id,
                        prompt,
                        Vec::new(),
                        TurnSource::AutoContinue,
                    ));
                }
                // Round driver (§12.3): with an active, armed goal and
                // rounds left, going idle opens the next round instead of
                // ending the session's work.
                Next::GoalRound(goal) => {
                    hub.run_machine(session_id, MachineNext::Round(goal)).await;
                }
                // A job or an agent ended between this turn's last request
                // and now (D1): its notice is waiting, so go on reading.
                Next::Wake => hub.run_machine(session_id, MachineNext::Wake).await,
                Next::Idle => {}
            }

            // Skip the auto-title work if the user interrupted — a partial
            // assistant reply isn't a useful title source.
            if cancel.is_cancelled() {
                return;
            }

            // Auto-title only fires once, after the first complete exchange
            // (user → assistant final). Count user messages to decide. The
            // title is "still automatic" when it is the placeholder or the
            // fallback this send wrote.
            let trigger_title = {
                let g = sessions_map.lock().await;
                let Some(log) = g.get(&session_id) else { return };
                let title_is_auto = log.title() == provisional_title;
                !woken && log.user_message_count() == 1 && title_is_auto && !last_assistant.is_empty()
            };

            if trigger_title {
                let sessions_map = sessions_map.clone();
                let event_sink = event_sink.clone();
                let user_text = text.clone();
                let assistant_text = last_assistant.clone();
                tokio::spawn(async move {
                    let Some(title) =
                        title_gen::summarize(&title_client, &user_text, &assistant_text).await
                    else {
                        return;
                    };
                    let mut g = sessions_map.lock().await;
                    let Some(log) = g.get_mut(&session_id) else {
                        return;
                    };
                    // Re-check — the user may have renamed it manually in
                    // the meantime (future feature, harmless now).
                    if log.title() != provisional_title || log.title() == title {
                        return;
                    }
                    log.append(EventKind::SessionTitle { title: title.clone() });
                    if let Err(e) = sessions_store::flush(log) {
                        warn!(error = %e, session_id, "flush session (after title-gen) failed");
                    }
                    event_sink.emit(Event::SessionTitleChanged {
                        session_id,
                        title,
                    });
                });
            }
        });
    }
}

/// The two events a queue change produces, and the depth it settled at.
///
/// `InboxChanged` carries the depth and the word for what the frontend just
/// optimistically rendered; `QueueChanged` carries the rows the composer's
/// queue dock draws. They always go out together and in this order, so the
/// dock and the count can never disagree about the same moment. A free
/// function because the turn task publishes from its own `event_sink`
/// clone, long after it stopped holding a `&ChatHub`.
fn publish_queue(
    sink: &Arc<dyn EventSink>,
    session_id: u64,
    rows: Vec<protocol::QueuedDump>,
    accepted: &str,
) -> u32 {
    let queued = rows.len() as u32;
    sink.emit(Event::InboxChanged {
        session_id,
        queued,
        accepted: accepted.to_string(),
    });
    sink.emit(Event::QueueChanged { session_id, rows });
    queued
}

/// One-line, length-capped preview of user text for a log line.
fn one_line(text: &str, cap: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let head = sica_core::retain::utf8_head(&flat, cap);
    if head.len() < flat.len() { format!("{head}…") } else { head.to_string() }
}

/// Append one event to a session's log and flush it. Returns the seq, or
/// `None` when the session no longer exists. A flush failure is logged and
/// the in-memory log keeps going — the next successful flush writes every
/// line still pending.
/// The sampling and mode facts that shaped a request, as JSON — the
/// inspector's Options tab. Deliberately not the whole `LlmOptions`: the
/// base URL and the API key are provider configuration, not part of what
/// the model was asked, and one of them is a secret.
fn envelope_options_json(model: &str, opts: &protocol::LlmOptions, window: u32) -> String {
    let mut options = serde_json::json!({
        "model":          model,
        "temperature":    opts.temperature,
        "max_tokens":     opts.max_tokens,
        "context_window": window,
        "tool_mode":      opts.tool_mode.label(),
        "thinking":       opts.thinking,
        "compact": {
            "threshold_pct": opts.compact.threshold_pct,
            "retain_pct":    opts.compact.retain_pct,
        },
    });
    // Only when it is not the default: every recorded envelope predates
    // dialects, and a key they lack would read as a change of options.
    if !opts.tool_mode.native() && opts.tool_dialect != protocol::ToolDialect::Line {
        options["tool_dialect"] = opts.tool_dialect.label().into();
    }
    options.to_string()
}

/// Append the request envelope for the hop about to run, unless the log
/// already ends on an identical one.
///
/// The comparison is against the *log* rather than against a cache: a
/// restart, a fork or a session reloaded from disk must not re-record an
/// envelope that is already there, and the log is the only thing that
/// survives all three.
async fn record_envelope(
    sessions: &Sessions,
    session_id: u64,
    wh: &WireHistory,
    options: &str,
) {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&(wh.envelope, options), &mut hasher);
    let fingerprint = std::hash::Hasher::finish(&hasher);
    {
        let g = sessions.lock().await;
        match g.get(&session_id) {
            Some(log) if log.latest_envelope() == Some(fingerprint) => return,
            Some(_) => {}
            None => return,
        }
    }
    append_event(
        sessions,
        session_id,
        EventKind::RequestEnvelope {
            fingerprint,
            system: wh.system_body.clone(),
            tools: wh.tools_body.clone(),
            options: options.to_string(),
        },
    )
    .await;
}

pub(crate) async fn append_event(
    sessions: &Sessions,
    session_id: u64,
    kind: EventKind,
) -> Option<u64> {
    let mut g = sessions.lock().await;
    let log = g.get_mut(&session_id)?;
    let seq = log.append(kind);
    if let Err(e) = sessions_store::flush(log) {
        warn!(error = %e, session_id, seq, "flush session failed");
    }
    Some(seq)
}

/// Put every image in the session's attachment store, and hand back the
/// references that go in the log (§9.6).
///
/// Over the admission cap the extras are dropped with a `WARN`: twenty
/// images is already more than any provider will look at, and silently
/// sending a twenty-first is worse than saying so.
fn store_images(session_id: u64, images: Vec<UserImage>) -> Vec<UserImage> {
    if images.is_empty() {
        return images;
    }
    let dir = sica_core::paths::attachments_dir(session_id);
    let mut out = Vec::with_capacity(images.len());
    for image in images.into_iter().take(sica_core::attachments::limits::IMAGES_PER_MESSAGE) {
        match sica_core::attachments::store(&dir, &image) {
            Ok(stored) => out.push(stored),
            Err(e) => {
                warn!(session_id, error = %e, "could not store an image — kept inline");
                out.push(image);
            }
        }
    }
    out
}

/// Bridge from `agents::workflow` back into the session log (§6.11).
///
/// `agents` knows how to run a workflow and nothing about where its history
/// lives, so it hands edges to this — the same split `JobsBridge` makes for
/// background jobs. Each edge is appended as a durable `WorkflowRun` row and
/// the *whole* run is pushed to the frontend, rebuilt from the log rather
/// than accumulated in memory, so the live tree and the one a reload draws
/// cannot disagree.
pub struct WorkflowBridge {
    sessions: Sessions,
    events:   Arc<dyn EventSink>,
}

impl WorkflowBridge {
    pub fn new(sessions: Sessions, events: Arc<dyn EventSink>) -> Self {
        Self { sessions, events }
    }
}

impl agents::subagent::RunNotifier for WorkflowBridge {
    fn edge(&self, session_id: u64, edge: agents::subagent::RunEdge) {
        let sessions = self.sessions.clone();
        let events = self.events.clone();
        let run_id = edge.run_id;
        // Called from the workflow's own thread, which must not block on the
        // session lock — the same reason `JobsBridge` spawns.
        tokio::spawn(async move {
            append_event(&sessions, session_id, EventKind::WorkflowRun {
                run_id:    edge.run_id,
                call_seq:  edge.call_seq,
                phase:     edge.phase,
                member:    edge.member,
                member_id: edge.member_id,
                state:     edge.state,
            })
            .await;
            let run = {
                let g = sessions.lock().await;
                g.get(&session_id).and_then(|log| {
                    sica_core::project::workflow_runs(&log.events)
                        .into_iter()
                        .find(|r| r.run_id == run_id)
                        .map(run_dump)
                })
            };
            if let Some(run) = run {
                events.emit(Event::WorkflowRunChanged { session_id, run });
            }
        });
    }
}

/// What a session does next on its own. See [`ChatHub::machine_next`].
enum MachineNext {
    Round(Goal),
    Wake,
}

/// `RequestEnvelope.options` of a child running on its parent's prompt.
const SHARED_PROMPT: &str = r#"{"shared_prompt":true}"#;

/// Gives a delegated child a session of its own (dsh port plan 4.1).
pub struct ChildBridge {
    sessions:  Sessions,
    events:    Arc<dyn EventSink>,
    next_id:   Arc<AtomicU64>,
    next_turn: Arc<AtomicU64>,
    crew:      Arc<agents::crew::Crew>,
    /// Who a background child reports to. `None` in tests of the log alone.
    hub:       Option<ChatHub>,
}

#[async_trait::async_trait]
impl agents::subagent::ChildSessions for ChildBridge {
    fn crew(&self) -> Arc<agents::crew::Crew> {
        self.crew.clone()
    }

    async fn board(&self, root: u64) -> Vec<sica_core::project::TeamTask> {
        let g = self.sessions.lock().await;
        g.get(&root).map(|log| sica_core::project::team_tasks(&log.events).0).unwrap_or_default()
    }

    async fn change_board(
        &self,
        root: u64,
        agent: &str,
        about: Option<u32>,
        change: agents::subagent::BoardChange,
    ) -> Result<(sica_core::project::TeamTask, Vec<sica_core::project::TeamTask>), String> {
        let mut g = self.sessions.lock().await;
        let mut members = vec![agents::delegate::LEAD.to_string()];
        let mut own_log = root;
        for s in g.values() {
            if let Some((_, name, _)) = s.delegated_from().filter(|(p, ..)| *p == root) {
                members.push(name.to_string());
                if name == agent {
                    own_log = s.id;
                }
            }
        }
        let Some(log) = g.get(&root) else { return Err(format!("session {root} is gone")) };
        let (tasks, next_id) = sica_core::project::team_tasks(&log.events);
        // What the agent did since it claimed the task, by its own log: the
        // board's own tools are bookkeeping, not evidence.
        let since = about.and_then(|id| tasks.iter().find(|t| t.id == id)?.claimed_at);
        let worked = since.is_some_and(|since| {
            g.get(&own_log).is_some_and(|s| {
                s.events.iter().rev().take_while(|e| e.ts >= since).any(|e| {
                    matches!(&e.kind, EventKind::ToolResult { ok: true, skill, .. }
                        if !skill.starts_with("task-"))
                })
            })
        });
        members.sort();
        let caller = agents::board::Caller {
            name: agent.to_string(),
            members,
            worked,
            now_ms: chrono::Utc::now().timestamp_millis(),
        };
        let task = change(&tasks, next_id, &caller)?;
        let log = g.get_mut(&root).expect("read above");
        log.append(EventKind::TeamTask { task: task.clone(), by: caller.name });
        if let Err(e) = sessions_store::flush(log) {
            warn!(error = %e, session_id = root, "flush session (task board) failed");
        }
        let (tasks, _) = sica_core::project::team_tasks(&log.events);
        Ok((task, tasks))
    }

    async fn list(&self, parent: u64) -> Vec<(String, String)> {
        let g = self.sessions.lock().await;
        let mut rows: Vec<(u64, String, String)> = g
            .values()
            .filter_map(|s| {
                let (p, name, _) = s.delegated_from()?;
                let title = s.title();
                let about = title.strip_prefix(&format!("{name}: ")).unwrap_or(&title).to_string();
                (p == parent).then(|| (s.id, name.to_string(), about))
            })
            .collect();
        rows.sort_by_key(|r| r.0);
        rows.into_iter().map(|(_, name, about)| (name, about)).collect()
    }

    async fn resume(
        &self,
        parent: u64,
        name: &str,
        message: String,
    ) -> Result<agents::subagent::Resumed, String> {
        let mut g = self.sessions.lock().await;
        let log = g
            .values_mut()
            .find(|s| s.delegated_from().is_some_and(|(p, n, _)| p == parent && n == name))
            .ok_or_else(|| format!("the conversation of agent `{name}` is gone"))?;
        let (system, shared) = log
            .events
            .iter()
            .rev()
            .find_map(|e| match &e.kind {
                EventKind::RequestEnvelope { system, options, .. } => {
                    Some((system.clone(), options == SHARED_PROMPT))
                }
                _ => None,
            })
            .ok_or_else(|| format!("agent `{name}` has no recorded prompt to continue on"))?;
        let turn_id = self.next_turn.fetch_add(1, Ordering::Relaxed);
        log.append(EventKind::TurnStart { turn_id, source: TurnSource::Agent });
        log.append(EventKind::ContextInjected {
            surface: SurfaceOp::Append,
            source:  ContextSource::AgentMessage { from: agents::delegate::LEAD.into() },
            content: message,
        });
        let session_id = log.id;
        if let Err(e) = sessions_store::flush(log) {
            warn!(error = %e, session_id, "flush session (continued child) failed");
        }
        let messages = wire_messages(&log.derive_messages(), false);
        drop(g);
        self.events.emit(Event::ChildSessionChanged { session_id, parent, running: true, ok: true });
        Ok(agents::subagent::Resumed { session_id, turn_id, system, messages, shared })
    }

    async fn settled(&self, parent: u64, name: &str, notice: String, wake: bool) {
        let Some(hub) = &self.hub else { return };
        if !hub.session_exists(parent).await {
            return;
        }
        hub.inbox
            .push(parent, Inbound::Inject {
                content: notice,
                source:  ContextSource::AgentMessage { from: name.to_string() },
                wake,
            })
            .await;
        self.events.emit(Event::LogLine {
            level:   "INFO".into(),
            message: format!("agent {name} reported to session {parent}"),
        });
        hub.wake_if_idle(parent).await;
    }

    async fn open(
        &self,
        start: agents::subagent::ChildStart,
    ) -> Result<(u64, u64, String), String> {
        let mut g = self.sessions.lock().await;
        let taken: HashSet<String> = g
            .values()
            .filter_map(|s| s.delegated_from())
            .filter(|(parent, ..)| *parent == start.parent)
            .map(|(_, name, _)| name.to_string())
            .collect();
        let name = match start.name {
            Some(name) if taken.contains(&name) => {
                return Err(format!("an agent named `{name}` already exists here — pick another name"))
            }
            Some(name) => name,
            None => (1u32..)
                .map(|n| format!("agent-{n}"))
                .find(|n| !taken.contains(n))
                .expect("an unbounded range"),
        };
        let Some(parent) = g.get(&start.parent) else {
            return Err(format!("session {} is gone", start.parent));
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let title = format!("{name}: {}", first_line(&start.task, 60));
        let cut = start
            .inherits
            .then(|| parent.events.iter().rposition(|e| matches!(e.kind, EventKind::TurnEnd { .. })))
            .flatten();
        let mut log = match cut {
            Some(cut) => {
                let through_seq = parent.events[cut].seq;
                // The parent's reminders and goal are the parent's: copied,
                // a reload would fire each reminder twice.
                let events: Vec<_> = parent.events[..=cut]
                    .iter()
                    .filter(|e| {
                        !matches!(
                            e.kind,
                            EventKind::Schedule { .. }
                                | EventKind::GoalChange { .. }
                                | EventKind::TeamTask { .. }
                        )
                    })
                    .cloned()
                    .collect();
                let mut log = SessionLog::fork(id, title, &events, events.len() - 1);
                log.append(EventKind::Forked { from: start.parent, through_seq });
                log
            }
            None => SessionLog::new_in(id, title, parent.cwd()),
        };
        let turn_id = self.next_turn.fetch_add(1, Ordering::Relaxed);
        log.append(EventKind::DelegatedFrom {
            parent:   start.parent,
            name:     name.clone(),
            call_seq: start.call_seq,
        });
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&start.system, &mut hasher);
        log.append(EventKind::RequestEnvelope {
            fingerprint: std::hash::Hasher::finish(&hasher),
            system:      start.system,
            tools:       String::new(),
            options:     if start.shared { SHARED_PROMPT.into() } else { String::new() },
        });
        log.append(EventKind::TurnStart { turn_id, source: TurnSource::Agent });
        log.append(EventKind::ContextInjected {
            surface: SurfaceOp::Append,
            source:  ContextSource::AgentMessage { from: agents::delegate::LEAD.into() },
            content: start.message,
        });
        if let Err(e) = sessions_store::flush(&mut log) {
            warn!(error = %e, session_id = id, "flush session (delegated child) failed");
        }
        g.insert(id, log);
        drop(g);
        self.events.emit(Event::ChildSessionChanged {
            session_id: id,
            parent: start.parent,
            running: true,
            ok: true,
        });
        Ok((id, turn_id, name))
    }

    async fn append(&self, session_id: u64, kind: EventKind) -> Option<u64> {
        append_event(&self.sessions, session_id, kind).await
    }

    async fn finish(&self, session_id: u64, turn_id: u64, reason: &str, hops: u8) {
        append_event(&self.sessions, session_id, EventKind::TurnEnd {
            turn_id,
            finish_reason: reason.to_string(),
            hops,
        })
        .await;
        let parent = {
            let g = self.sessions.lock().await;
            g.get(&session_id).and_then(|s| s.delegated_from().map(|(p, ..)| p))
        };
        if let Some(parent) = parent {
            let ok = reason == "stop";
            self.events.emit(Event::ChildSessionChanged { session_id, parent, running: false, ok });
        }
    }
}

/// The first line of `text`, at most `cap` characters.
fn first_line(text: &str, cap: usize) -> String {
    let line = text.trim().lines().next().unwrap_or("").trim();
    if line.chars().count() <= cap {
        return line.to_string();
    }
    format!("{}…", line.chars().take(cap).collect::<String>().trim_end())
}

/// One folded run on the wire.
pub fn run_dump(run: sica_core::project::Run) -> protocol::WorkflowRunDump {
    protocol::WorkflowRunDump {
        run_id:   run.run_id,
        call_seq: run.call_seq,
        state:    run.state.label().to_string(),
        open:     run.open,
        phases:   run
            .phases
            .into_iter()
            .map(|p| protocol::RunPhaseDump {
                title:   p.title,
                members: p
                    .members
                    .into_iter()
                    .map(|m| protocol::RunMemberDump {
                        label: m.label,
                        state: m.state.label().to_string(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

/// The directory a session works in: the one stamped into its header when
/// it was created (guide §3.9), falling back to the process default for a
/// session written before sessions had their own — and for one that is not
/// in the map at all.
pub(crate) async fn session_cwd(sessions: &Sessions, session_id: u64) -> PathBuf {
    sessions
        .lock()
        .await
        .get(&session_id)
        .and_then(|log| log.cwd())
        .unwrap_or_else(sica_core::paths::working_dir)
}

/// Snapshot the volatile runtime facts (time, cwd, os, model, permission
/// mode) as a user-role message. Called once per turn, but appends only when
/// something in it changed; returns whether it did. Earlier snapshots stay
/// where they are, so nothing already sent is ever rewritten.
fn append_runtime_context(
    log: &mut SessionLog,
    model: &str,
    perm_mode: PermissionMode,
) -> bool {
    use agents::prompt::{is_clock_line, CLOCK_REFRESH_MS, RUNTIME_CONTEXT_HEADER, RUNTIME_CONTEXT_LATER};
    // Elapsed since the newest surface event, so the model can tell how
    // stale its own last message is.
    let entries = log.derive_surface();
    let last_ts = entries.last().and_then(|e| {
        log.events
            .iter()
            .find(|ev| ev.seq == e.seq)
            .map(|ev| ev.ts)
    });
    let cwd = log.cwd().unwrap_or_else(sica_core::paths::working_dir);
    let mut vars = agents::prompt::standard_vars_in(model, &cwd);
    vars.insert("permission".into(), perm_mode.context_line().into());
    if let Some(ts) = last_ts {
        let secs = (chrono::Utc::now().timestamp_millis() - ts).max(0) / 1000;
        vars.insert("elapsed".into(), human_elapsed(secs));
    }
    let body = agents::prompt::runtime_context_body(&vars);

    // Append on change, never replace (dsh port plan 2.1). Replacing the
    // previous snapshot changed the request from that snapshot on, so the
    // server had to read the whole previous turn again at every turn
    // (docs/notes/2026-12-18-stable-prefix.md has the trace). A snapshot is appended when a fact other than the
    // clock differs from the newest one still in view, when the clock in
    // that one is more than ten minutes old, or when none is in view (a
    // compaction folded it away).
    let stable = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| l.starts_with("- ") && !is_clock_line(l))
            .map(str::to_string)
            .collect()
    };
    let in_view = entries
        .iter()
        .rev()
        .find(|e| matches!(e.context, Some(ContextSource::RuntimeContext)))
        .and_then(|e| log.events.iter().rev().find(|ev| ev.seq == e.seq));
    if let Some(ev) = in_view {
        if let EventKind::ContextInjected { content, .. } = &ev.kind {
            let fresh = chrono::Utc::now().timestamp_millis() - ev.ts < CLOCK_REFRESH_MS;
            if fresh && stable(content) == stable(&body) {
                return false;
            }
        }
    }
    let earlier = log.events.iter().any(|ev| {
        matches!(&ev.kind, EventKind::ContextInjected { source: ContextSource::RuntimeContext, .. })
    });
    let header = if earlier { RUNTIME_CONTEXT_LATER } else { RUNTIME_CONTEXT_HEADER };
    // A model switch says so in so many words (port plan 2.8): the replies
    // above were another model's, which matters when they disagree.
    let model_of = |text: &str| {
        text.lines().find_map(|l| l.strip_prefix("- Model: ").map(str::to_string))
    };
    let mut content = format!("{header}{body}");
    if let Some(EventKind::ContextInjected { content: prev, .. }) = in_view.map(|ev| &ev.kind) {
        if let (Some(from), Some(to)) = (model_of(prev), model_of(&body)) {
            if from != to {
                content.push_str("\n");
                content.push_str(&agents::prompt::model_changed_line(&from, &to));
            }
        }
    }
    log.append(EventKind::ContextInjected {
        surface: SurfaceOp::Append,
        source: ContextSource::RuntimeContext,
        content,
    });
    true
}

/// Port plan 3.2: when the session's folder is gone, fall back to the one it
/// was created in and tell the model, in dsh's words. `Ok(true)` when it
/// moved, `Ok(false)` when nothing was wrong, `Err` when neither folder
/// exists — the turn cannot run anywhere it was meant to.
fn recover_cwd(log: &mut SessionLog) -> Result<bool, String> {
    let Some(current) = log.cwd() else { return Ok(false) };
    if current.is_dir() {
        return Ok(false);
    }
    match log.original_cwd() {
        Some(original) if original != current && original.is_dir() => {
            log.append(EventKind::WorkingDirChanged { cwd: original.clone(), previous: Some(current.clone()) });
            log.append(EventKind::ContextInjected {
                surface: SurfaceOp::Append,
                source: ContextSource::ToolNotice,
                content: format!(
                    "The working directory {} is unavailable. The working directory is now {}.",
                    current.display(),
                    original.display()
                ),
            });
            if let Err(e) = sessions_store::flush(log) {
                warn!(error = %e, session_id = log.id, "flush session (cwd fallback) failed");
            }
            Ok(true)
        }
        _ => Err(format!(
            "session {}: its working directory {} no longer exists, and neither does the one it was \
             created in — move it to another folder (session menu › Move to folder…) and send again",
            log.id,
            current.display()
        )),
    }
}

/// `sica-settings/prompt.toml`: opt-in prompt sections, re-read per
/// request so a change applies without a restart. Absent or malformed
/// means everything off.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct PromptSettings {
    /// dsh's progress-update section (port plan 2.8).
    progress_updates: bool,
}

fn prompt_settings() -> PromptSettings {
    std::fs::read_to_string(sica_core::paths::settings_dir().join("prompt.toml"))
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or_default()
}

/// Bring the plan-mode context in line with the mode (dsh port plan 2.3).
///
/// The policy is appended the first time plan mode is entered and stays in
/// the history from then on; a switch appends one status line. Nothing in
/// the system prompt changes, so the cached prefix survives a switch. A
/// compaction that folded the policy away while plan mode is on gets the
/// policy and the current status back together. A session that was never
/// in plan mode carries neither. Returns `true` when anything landed.
fn reconcile_plan_context(log: &mut SessionLog, active: bool) -> bool {
    use agents::prompt::{PLAN_ACTIVE, PLAN_INACTIVE, PLAN_POLICY_INTRO};
    let entries = log.derive_surface();
    let policy_in_view = entries.iter().any(|e| matches!(e.context, Some(ContextSource::PlanPolicy)));
    let status_in_view = entries
        .iter()
        .rev()
        .find(|e| matches!(e.context, Some(ContextSource::PlanStatus)))
        .map(|e| e.message.content.contains(PLAN_ACTIVE));
    let mut landed = false;
    if active && !policy_in_view {
        log.append(EventKind::ContextInjected {
            surface: SurfaceOp::Append,
            source: ContextSource::PlanPolicy,
            content: format!("{PLAN_POLICY_INTRO}\n\n{}", plan_policy_text().trim()),
        });
        landed = true;
    }
    // With the policy out of view and the mode off, a status line would
    // talk about instructions the model cannot see.
    if !active && !policy_in_view {
        return landed;
    }
    if landed || status_in_view != Some(active) {
        log.append(EventKind::ContextInjected {
            surface: SurfaceOp::Append,
            source: ContextSource::PlanStatus,
            content: if active { PLAN_ACTIVE } else { PLAN_INACTIVE }.into(),
        });
        landed = true;
    }
    landed
}

/// The permission mode the log last recorded, for the paths that rebuild
/// the runtime context without the hub's map at hand.
fn logged_permission(log: &SessionLog) -> PermissionMode {
    log.events
        .iter()
        .rev()
        .find_map(|ev| match &ev.kind {
            EventKind::PermissionMode { mode } => Some(*mode),
            _ => None,
        })
        .unwrap_or_default()
}

fn human_elapsed(secs: i64) -> String {
    if secs < 60 {
        "less than a minute".into()
    } else if secs < 3600 {
        format!("{} minute(s)", secs / 60)
    } else if secs < 86_400 {
        format!("{} hour(s)", secs / 3600)
    } else {
        format!("{} day(s)", secs / 86_400)
    }
}

/// Reconcile the workspace-instruction snapshot with disk (`agents::
/// instructions`): reload the AGENTS.md/CLAUDE.md chain and, when it differs
/// from what the session last saw, append a replacement that shadows the
/// previous snapshot. Returns `true` when a new snapshot landed. No file
/// watcher — this runs at turn start and after successful filesystem tool
/// calls, which is when edits matter.
fn refresh_instructions(log: &mut SessionLog) -> bool {
    // The session's folder is both the ceiling of the chain walk and the
    // directory it walks up from: two sessions in two projects each read
    // their own AGENTS.md.
    let root = log.cwd().unwrap_or_else(sica_core::paths::working_dir);
    let baseline = agents::instructions::load(&root, &root, agents::instructions::MAX_BYTES);

    // Look at the surface, not the raw log: a predecessor shadowed by a
    // compaction is gone from the model's view and must not be "replaced"
    // (the replacement would land at a dead position).
    let entries = log.derive_surface();
    let prev = entries
        .iter()
        .rev()
        .find(|e| matches!(e.context, Some(ContextSource::Instructions)))
        .map(|e| e.seq);
    let prev_content = prev.and_then(|seq| {
        log.events.iter().find_map(|ev| match &ev.kind {
            EventKind::ContextInjected {
                source: ContextSource::Instructions, content, ..
            } if ev.seq == seq => Some(content.clone()),
            _ => None,
        })
    });

    let content = if baseline.is_empty() {
        // Only supersede when there is a previous snapshot to supersede.
        if prev.is_none() {
            return false;
        }
        "<system-reminder>\nWorkspace instruction files previously loaded \
         are no longer present.\n</system-reminder>"
            .to_string()
    } else {
        agents::instructions::render(&baseline)
    };

    if prev_content.as_deref() == Some(content.as_str()) {
        return false;
    }
    let surface = match prev {
        Some(seq) => SurfaceOp::Replace { start_seq: seq, end_seq: seq },
        None      => SurfaceOp::Append,
    };
    log.append(EventKind::ContextInjected {
        surface,
        source: ContextSource::Instructions,
        content,
    });
    true
}

/// After a successful filesystem-touching skill (`read-file`, `write-file`,
/// `edit-file`), give instruction-file edits a chance to reach the model:
/// reload the chain and replace the snapshot when it changed. This is the
/// reconciliation step — no file watcher, changes surface on the next
/// successful filesystem touch.
async fn reconcile_instructions_after_fs(
    sessions: &Sessions,
    events: &Arc<dyn EventSink>,
    session_id: u64,
) {
    let changed = {
        let mut g = sessions.lock().await;
        let Some(log) = g.get_mut(&session_id) else { return };
        if !refresh_instructions(log) {
            return;
        }
        if let Err(e) = sessions_store::flush(log) {
            warn!(error = %e, session_id, "flush session (after instructions refresh) failed");
        }
        true
    };
    if changed {
        events.emit(Event::LogLine {
            level: "INFO".into(),
            message: "workspace instructions changed on disk — snapshot updated".into(),
        });
    }
}

/// Plan-policy section body for a session in plan mode: the user-editable
/// `skills/plan-mode.md`, falling back to the built-in seed when the file
/// is absent. Loaded per hop so edits apply without a restart.
fn plan_policy_text() -> String {
    std::fs::read_to_string(
        sica_core::paths::skills_dir().join(agents::control::PLAN_MODE_DOC),
    )
    .unwrap_or_else(|_| agents::control::PLAN_MODE_SEED.to_string())
}

/// The parent session's *completed* turns as wire messages — the seed
/// `subagent-fork` hands its child (Wave 4, §12.1).
///
/// Cut at the last `TurnEnd`, so the in-flight turn never crosses: forking
/// mid-turn would hand the child an assistant message whose tool results
/// have not landed yet. The child converses in the text protocol whatever
/// the parent uses, so tool roles are downgraded here too.
///
/// With it, the system prompt of the parent's newest request when that
/// request spoke the text protocol too: a fork that sends the same bytes
/// reuses what the server has just read (port plan 4.3).
async fn fork_seed(
    sessions: &Sessions,
    session_id: u64,
) -> Option<(Arc<Vec<ChatMessage>>, Option<Arc<str>>)> {
    let g = sessions.lock().await;
    let log = g.get(&session_id)?;
    let cut = log
        .events
        .iter()
        .rposition(|e| matches!(e.kind, EventKind::TurnEnd { .. }))?;
    let messages = sica_core::event::derive_messages(&log.events[..=cut]);
    if messages.is_empty() {
        return None;
    }
    let system = log.events.iter().rev().find_map(|e| match &e.kind {
        EventKind::RequestEnvelope { system, tools, .. } => {
            Some((tools.is_empty() && !system.is_empty()).then(|| Arc::from(system.as_str())))
        }
        _ => None,
    });
    Some((Arc::new(wire_messages(&messages, false)), system.flatten()))
}

/// Whether a skill touches the filesystem in a way that could change the
/// workspace-instruction files.
fn is_fs_skill(name: &str) -> bool {
    matches!(
        name,
        agents::builtins::READ_FILE_NAME
            | agents::builtins::WRITE_FILE_NAME
            | agents::builtins::EDIT_FILE_NAME
    )
}

/// Classify one native call for parallel scheduling (§6.2): known skill,
/// valid JSON args, `Parallel` class, and never a harness-control skill
/// (those mutate the log and run sequentially). Returns the resolved
/// skill + args for the group runner.
fn parallel_call(
    skills: &SkillRegistry,
    call: &agents::turn::NativeToolCall,
) -> Option<(Arc<dyn agents::Skill>, serde_json::Value)> {
    let skill = skills.get(&call.name)?;
    if agents::control::is_control_skill(skill.name()) {
        return None;
    }
    let args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    if !matches!(skill.concurrency(&args), agents::Concurrency::Parallel) {
        return None;
    }
    Some((skill, args))
}

/// Latest durable Wave-3 control state from a session's log: the newest
/// `PermissionMode` event wins, the newest `PlanMode` event wins.
fn control_state(log: &SessionLog) -> (PermissionMode, bool, Option<String>, Option<Goal>) {
    let mut mode = PermissionMode::default();
    let mut plan = false;
    let mut preset = None;
    let mut goal = None;
    for ev in &log.events {
        match &ev.kind {
            EventKind::PermissionMode { mode: m } => mode = *m,
            EventKind::PlanMode { active } => plan = *active,
            // Latest wins, and a `None` name is the cleared state — which is
            // why this assigns rather than only overwriting on `Some`.
            EventKind::AgentPreset { name } => preset = name.clone(),
            // Latest wins, exactly like the two above: `GoalChange` is a
            // full snapshot, so the last one is the goal.
            EventKind::GoalChange {
                goal_id, revision, objective, phase, rounds_started, max_rounds, blocker,
            } => {
                goal = Some(Goal {
                    id:             *goal_id,
                    revision:       *revision,
                    objective:      objective.clone(),
                    phase:          *phase,
                    rounds_started: *rounds_started,
                    max_rounds:     *max_rounds,
                    blocker:        blocker.clone(),
                });
            }
            _ => {}
        }
    }
    (mode, plan, preset, goal)
}

/// A goal on the wire. `armed` is process state, not part of the goal, so
/// it is passed in rather than read off it.
fn goal_dump(goal: &Goal, armed: bool) -> protocol::GoalDump {
    protocol::GoalDump {
        id:             goal.id,
        revision:       goal.revision,
        objective:      goal.objective.clone(),
        phase:          goal.phase,
        rounds_started: goal.rounds_started,
        max_rounds:     goal.max_rounds,
        blocker:        goal.blocker.clone(),
        armed,
    }
}

/// Fold the older part of `session_id`'s history into an LLM-written summary
/// and record it as a `CompactionSummary` event that shadows the folded
/// span. Returns `true` when that happened, in which case the caller must
/// rebuild its wire history. The shadowed events stay in the log.
///
/// The summarizer round-trip happens without the sessions lock held, so the
/// log is re-checked before the append: if anything was appended in the
/// meantime the compaction is discarded rather than shadowing a span the
/// summary never saw.
///
/// Emits `ContextCompacting` / `ContextCompacted` so the FE can show the
/// transcript notice, plus a log line either way. On failure the history is
/// left untouched and `trim_to_budget` takes over.
///
/// Before paying for the summariser, the *pruner* runs: every tool result
/// older than the tail and over `compact::PRUNE_THRESHOLD` is replaced (a
/// `Replace { seq, seq }` on its own seq) by its head/tail window — no
/// model call, and often enough on its own, in which case the summary is
/// skipped entirely.
async fn compact_session(
    sessions: &Sessions,
    session_id: u64,
    client: &LlmClient,
    events: &Arc<dyn EventSink>,
    budget: u32,
    window: u32,
    policy: &protocol::CompactPolicy,
    wh: &WireHistory,
    native_tools: bool,
    cancel: &CancellationToken,
) -> bool {
    let (entries, last_seq) = {
        let g = sessions.lock().await;
        let Some(log) = g.get(&session_id) else { return false };
        (log.derive_surface(), log.last_seq())
    };
    let snapshot: Vec<Message> = entries.iter().map(|e| e.message.clone()).collect();
    // Everything in the request that is not surface history — the meter's
    // envelope — added back when judging whether pruning alone sufficed.
    let overhead = wh.breakdown.system.saturating_add(wh.breakdown.tools);

    let split = agents::compact::split_index(&snapshot, budget, policy.retain_pct);
    let pruned = prune_tool_results(sessions, session_id, &entries, split, last_seq).await;
    if pruned > 0 {
        events.emit(Event::LogLine {
            level: "INFO".into(),
            message: format!("context: pruned {pruned} oversized older tool result(s) to head/tail windows"),
        });
    }
    let (entries, last_seq, snapshot) = if pruned > 0 {
        let g = sessions.lock().await;
        let Some(log) = g.get(&session_id) else { return false };
        let entries = log.derive_surface();
        let snapshot: Vec<Message> = entries.iter().map(|e| e.message.clone()).collect();
        // Enough on its own? Then the summariser round-trip is not needed.
        // Both triggers have to be clear — the policy's share of the
        // budget and the hard ceiling on the window.
        let tokens = agents::compact::approx_total(&snapshot).saturating_add(overhead);
        if u64::from(tokens) * 100 < u64::from(budget) * u64::from(policy.threshold_pct)
            && !at_ceiling(tokens, window)
        {
            events.emit(Event::ContextCompacted {
                session_id,
                ok: true,
                folded: 0,
                before_tokens: 0,
                after_tokens: tokens,
                summary: String::new(),
                pruned: pruned as u32,
            });
            return true;
        }
        (entries, log.last_seq(), snapshot)
    } else {
        (entries, last_seq, snapshot)
    };

    // Cheap pre-check: if there is nothing foldable, don't announce a
    // compaction that isn't going to happen (a single enormous message, say —
    // that's the trimmer's problem, not ours).
    let Some(split) = agents::compact::split_index(&snapshot, budget, policy.retain_pct) else {
        debug!(session_id, "context over threshold but nothing foldable");
        return pruned > 0;
    };

    let before_tokens = agents::compact::approx_total(&snapshot);
    events.emit(Event::ContextCompacting { session_id });
    events.emit(Event::LogLine {
        level: "INFO".into(),
        message: format!(
            "context: prompt reached {}% of the {budget}-token budget — \
             compressing {before_tokens} tokens of history",
            policy.threshold_pct,
        ),
    });

    let failed = |events: &Arc<dyn EventSink>| {
        events.emit(Event::ContextCompacted {
            session_id,
            ok: false,
            folded: 0,
            before_tokens,
            after_tokens: before_tokens,
            summary: String::new(),
            pruned: pruned as u32,
        });
    };

    // Prefix-preserving summarisation: the conversation's own system prompt
    // (same bytes as the real request) + the folded messages verbatim + the
    // directive as the final user message, so the provider's cache of the
    // last real request is reused.
    let system_wire: Vec<ChatMessage> = if wh.system_body.is_empty() {
        Vec::new()
    } else {
        vec![ChatMessage::text("system", wh.system_body.clone())]
    };
    let folded_wire = wire_messages(&snapshot[..split], native_tools);
    let summary = agents::compact::summarize_fold(
        client,
        policy,
        &system_wire,
        folded_wire,
        Some(cancel.clone()),
    )
    .await;
    let Some(summary) = summary else {
        warn!(session_id, "context compaction produced no summary");
        events.emit(Event::LogLine {
            level: "WARN".into(),
            message: "context: compression failed (summarizer returned nothing usable) \
                      — falling back to trimming the oldest messages"
                .into(),
        });
        failed(events);
        return false;
    };

    let content = agents::compact::summary_message(&summary);
    let after_tokens = {
        let mut after = vec![Message::system(content.clone())];
        after.extend_from_slice(&snapshot[split..]);
        agents::compact::approx_total(&after)
    };
    // The shrink check (port plan 2.6): a checkpoint that is not smaller
    // than the span it replaces frees nothing, and keeping it would only
    // trade the model's own words for a paraphrase.
    let folded_tokens = agents::compact::approx_total(&snapshot[..split]);
    let summary_tokens = agents::compact::approx_total(&[Message::system(content.clone())]);
    if !agents::compact::shrinks(summary_tokens, folded_tokens) {
        warn!(session_id, summary_tokens, folded_tokens, "compaction summary is not smaller than its span");
        events.emit(Event::LogLine {
            level: "WARN".into(),
            message: format!(
                "context: compression failed — the summary ({summary_tokens} tokens) is not \
                 smaller than the {folded_tokens} tokens it would replace; falling back to \
                 trimming the oldest messages"
            ),
        });
        crate::incident::outside_turn(
            idealist::TriggerOrigin::Other,
            "compact::shrink_check",
            format!(
                "session {session_id}: compaction summary of {summary_tokens} tokens did not \
                 shrink the {folded_tokens}-token span it would replace"
            ),
        );
        failed(events);
        return false;
    }
    {
        let mut g = sessions.lock().await;
        let Some(log) = g.get_mut(&session_id) else {
            debug!(session_id, "session vanished during compaction");
            return false;
        };
        if log.last_seq() != last_seq {
            debug!(session_id, "history changed during compaction — discarding it");
            failed(events);
            return false;
        }
        log.append(EventKind::CompactionSummary {
            surface: SurfaceOp::Replace {
                start_seq: entries[0].seq,
                end_seq: entries[split - 1].seq,
            },
            content,
            summary: summary.clone(),
            folded: split as u32,
            before_tokens,
            after_tokens,
        });
        if let Err(e) = sessions_store::flush(log) {
            warn!(error = %e, session_id, "flush session (after compaction) failed");
        }
    }

    events.emit(Event::LogLine {
        level: "INFO".into(),
        message: format!(
            "context: compressed {split} message(s) into a summary — history {before_tokens} \
             → {after_tokens} tokens"
        ),
    });
    events.emit(Event::ContextCompacted {
        session_id,
        ok: true,
        folded: split as u32,
        before_tokens,
        after_tokens,
        summary,
        pruned: pruned as u32,
    });
    true
}

/// Replace every oversized tool result older than the tail with its pruned
/// window. `split` is where the verbatim tail begins (from `split_index`);
/// with no foldable split the last `compact::MIN_TAIL` entries are kept.
/// Returns the number of results pruned. Discarded wholesale if the log
/// moved under us (`last_seq` changed) — the next hop tries again.
async fn prune_tool_results(
    sessions: &Sessions,
    session_id: u64,
    entries: &[sica_core::event::SurfaceEntry],
    split: Option<usize>,
    last_seq: u64,
) -> usize {
    let keep_from = split.unwrap_or_else(|| entries.len().saturating_sub(agents::compact::MIN_TAIL));
    let candidates: Vec<EventKind> = entries[..keep_from]
        .iter()
        .filter_map(|e| {
            let t = e.tool.as_ref()?;
            let pruned = agents::compact::prune_summary(&t.summary)?;
            Some(EventKind::ToolResult {
                surface: SurfaceOp::Replace { start_seq: e.seq, end_seq: e.seq },
                call_seq: t.call_seq,
                skill: t.name.clone(),
                tool_call_id: e.message.tool_call_id.clone(),
                ok: t.ok,
                summary: pruned,
                trusted: t.trusted,
                pruned: true,
            })
        })
        .collect();
    if candidates.is_empty() {
        return 0;
    }
    let mut g = sessions.lock().await;
    let Some(log) = g.get_mut(&session_id) else { return 0 };
    if log.last_seq() != last_seq {
        debug!(session_id, "history changed before pruning — skipping");
        return 0;
    }
    let n = candidates.len();
    for kind in candidates {
        log.append(kind);
    }
    if let Err(e) = sessions_store::flush(log) {
        warn!(error = %e, session_id, "flush session (after pruning) failed");
    }
    n
}

/// Prune every oversized tool result to its head/tail window, the newest
/// included — the overflow path's form of [`prune_tool_results`], which
/// otherwise spares the tail a compaction keeps verbatim. Returns how many
/// were pruned.
async fn prune_oversized_results(sessions: &Sessions, session_id: u64) -> usize {
    let (entries, last_seq) = {
        let g = sessions.lock().await;
        let Some(log) = g.get(&session_id) else { return 0 };
        (log.derive_surface(), log.last_seq())
    };
    prune_tool_results(sessions, session_id, &entries, Some(entries.len()), last_seq).await
}

/// Whether a native batch ended the turn, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchEnd {
    /// Loop for the model's next request.
    Continue,
    /// `exit-plan-mode` was approved: the turn's result is the review.
    Concluded,
    /// The durability barrier failed (guide §3.2): the turn ends in error.
    Aborted,
}

/// dsh's cancellation vocabulary for a call whose body never ran.
const ABORTED_BEFORE_DISPATCH: &str = "ABORTED_BEFORE_DISPATCH";

/// The durability barrier (guide §3.2): every appended row is on disk, or
/// the caller learns why not. `append_event` already flushes and logs a
/// failure; this is the *fail-closed* form the loop uses at the moments
/// that matter — before a request, before a tool body.
pub(crate) async fn checkpoint(sessions: &Sessions, session_id: u64) -> Result<(), String> {
    let mut g = sessions.lock().await;
    let Some(log) = g.get_mut(&session_id) else {
        return Err(format!("session {session_id} vanished"));
    };
    sessions_store::flush(log).map_err(|e| e.to_string())
}

/// Whether the session's approval policy is `never` (guide §10.2): the
/// latest `/approval` command decides, so a restart keeps it.
fn approval_never_state(log: &SessionLog) -> bool {
    let mut never = false;
    for ev in &log.events {
        if let EventKind::Command { name, input, ok: true } = &ev.kind {
            if name == "approval" {
                never = input.trim().eq_ignore_ascii_case("never");
            }
        }
    }
    never
}

/// Bytes of a referenced file that travel with the message naming it
/// (guide §9.5). Head + tail through `retain`, like a session reference.
const FILE_REF_BYTES: usize = 32 * 1024;

/// The `@path` tokens in `text`, in order, without repeats: a token that
/// starts at a word boundary, is not `@session:…`, and has at least one
/// character after the `@`. Trailing sentence punctuation is dropped so
/// "see @src/main.rs." names the file, not the file with a dot.
pub(crate) fn parse_file_refs(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut prev_boundary = true;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '@' && prev_boundary {
            let start = i + 1;
            let mut end = start;
            for (j, d) in text[start..].char_indices() {
                if d.is_whitespace() {
                    break;
                }
                end = start + j + d.len_utf8();
            }
            let mut token = &text[start..end];
            while let Some(stripped) = token.strip_suffix(|ch: char| matches!(ch, '.' | ',' | ';' | ':' | ')' | '"' | '\'')) {
                token = stripped;
            }
            if !token.is_empty() && !token.starts_with("session:") && !out.iter().any(|t| t == token) {
                out.push(token.to_string());
            }
            // Skip what was consumed.
            while let Some(&(j, _)) = chars.peek() {
                if j < end {
                    chars.next();
                } else {
                    break;
                }
            }
            prev_boundary = false;
            continue;
        }
        prev_boundary = c.is_whitespace() || matches!(c, '(' | '[' | '"' | '\'');
    }
    out
}

/// One line of the `/stats` answer per counter (guide §3.3).
fn render_stats(s: &protocol::StatsDump) -> String {
    format!(
        "turns: {} · messages: {} user / {} assistant · tool calls: {} ({} failed) · \
         retries: {} · wall: {}s",
        s.turns,
        s.user_msgs,
        s.assistant_msgs,
        s.tool_calls,
        s.tool_failures,
        s.retries,
        s.wall_ms / 1000
    )
}

/// The unix-seconds clock the reminder logic runs on.
fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

impl ControlState {
    /// The bodies of the three reminder tools (guide §12.8). Every read and
    /// every decision goes through the log: a create appends its row and
    /// re-folds, so the tool's answer is what a restart would also see.
    async fn schedule_control(
        &self,
        sessions: &Sessions,
        name: &str,
        args: &serde_json::Value,
        session_id: u64,
    ) -> agents::SkillOutcome {
        let fail = |summary: String| agents::SkillOutcome { ok: false, summary };
        let now = now_secs();
        if name == agents::schedule::SCHEDULE_LIST_NAME {
            let rows = self.schedules.lock().await.get(&session_id).cloned().unwrap_or_default();
            if rows.is_empty() {
                return agents::SkillOutcome { ok: true, summary: "no active reminders".into() };
            }
            let lines: Vec<String> = rows
                .iter()
                .map(|r| agents::schedule::view_line(&r.id, &r.rule, r.fire_at, r.every_seconds, &r.prompt, now))
                .collect();
            return agents::SkillOutcome { ok: true, summary: lines.join("\n") };
        }
        if name == agents::schedule::SCHEDULE_DELETE_NAME {
            let id = args.get("id").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
            let known = self
                .schedules
                .lock()
                .await
                .get(&session_id)
                .is_some_and(|rows| rows.iter().any(|r| r.id == id));
            if id.is_empty() || !known {
                return fail(format!("schedule_not_found: no active reminder `{id}` (deleted: false)"));
            }
            append_event(sessions, session_id, EventKind::Schedule {
                id: id.to_string(),
                op: "delete".into(),
                prompt: None,
                rule: None,
                fire_at: None,
                after_seconds: None,
                every_seconds: None,
                accepted_at: None,
            })
            .await;
            if let Err(e) = checkpoint(sessions, session_id).await {
                return fail(format!("persistence_uncertain: {e} — list again before trusting this"));
            }
            self.refold_schedules(sessions, session_id).await;
            return agents::SkillOutcome { ok: true, summary: format!("deleted reminder `{id}` (deleted: true)") };
        }
        // create
        let new = match agents::schedule::parse_create(args, now) {
            Ok(n) => n,
            Err(e) => return fail(e),
        };
        let id = {
            let g = sessions.lock().await;
            let Some(log) = g.get(&session_id) else {
                return fail(format!("internal_error: session {session_id} vanished"));
            };
            // Never reused: the seq the row will take is unique for the
            // life of the log, so an id derived from it is too.
            format!("sched-{}", log.last_seq() + 1)
        };
        append_event(sessions, session_id, EventKind::Schedule {
            id: id.clone(),
            op: "create".into(),
            prompt: Some(new.prompt.clone()),
            rule: Some(new.rule.to_string()),
            fire_at: Some(new.fire_at),
            after_seconds: new.after_seconds,
            every_seconds: new.every_seconds,
            accepted_at: None,
        })
        .await;
        if let Err(e) = checkpoint(sessions, session_id).await {
            return fail(format!("persistence_uncertain: {e} — schedule-list before trusting this"));
        }
        self.refold_schedules(sessions, session_id).await;
        agents::SkillOutcome {
            ok: true,
            summary: format!(
                "created reminder:\n{}",
                agents::schedule::view_line(&id, new.rule, new.fire_at, new.every_seconds, &new.prompt, now)
            ),
        }
    }

    /// Re-fold one session's reminders from its log, store them, and push
    /// the new list to the frontend.
    async fn refold_schedules(&self, sessions: &Sessions, session_id: u64) {
        let active = {
            let g = sessions.lock().await;
            g.get(&session_id).map(|log| sica_core::project::schedules(&log.events)).unwrap_or_default()
        };
        let rows: Vec<protocol::ScheduleDump> = active.iter().map(schedule_dump).collect();
        {
            let mut m = self.schedules.lock().await;
            if active.is_empty() {
                m.remove(&session_id);
            } else {
                m.insert(session_id, active);
            }
        }
        self.events.emit(Event::SchedulesChanged { session_id, rows });
    }
}

impl ControlState {
    /// The bodies of the three memory tools (`agents::remember`).
    ///
    /// `remember … session` is a key fact for this session's own memory: it
    /// lands as a new `SessionMemory` row carrying the whole memory, like
    /// every other write, so the background keeper reads it as part of the
    /// memory it is updating rather than as a competing copy. Every other
    /// scope — and `forget` — goes to the long-term store.
    async fn memory_control(
        &self,
        sessions: &Sessions,
        name: &str,
        args: &serde_json::Value,
        session_id: u64,
    ) -> agents::SkillOutcome {
        use agents::long_term::Added;
        use agents::remember::{RememberScope, FORGET_NAME, RECALL_NAME};

        let fail = |summary: String| agents::SkillOutcome { ok: false, summary };
        let cwd = session_cwd(sessions, session_id).await;
        if name == RECALL_NAME {
            let query = ["query", "q", "text"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            let memories = self.memory.list();
            // Every other session's memory, archived ones included — an
            // archived session's decisions are still decisions. Collected
            // owned under the lock, ranked after it is released.
            let others: Vec<(u64, String, Option<PathBuf>, sica_core::project::SessionMemory)> = {
                let g = sessions.lock().await;
                g.values()
                    .filter(|log| log.id != session_id)
                    .filter_map(|log| {
                        sica_core::project::session_memory(&log.events)
                            .map(|m| (log.id, log.title(), log.cwd(), m))
                    })
                    .collect()
            };
            let candidates: Vec<agents::remember::SessionCandidate<'_>> = others
                .iter()
                .map(|(id, title, cwd, m)| agents::remember::SessionCandidate {
                    id:     *id,
                    title:  title.as_str(),
                    cwd:    cwd.as_deref(),
                    memory: m,
                })
                .collect();
            let text = agents::remember::recall_text(
                &query,
                &memories,
                &candidates,
                &cwd,
                chrono::Utc::now().timestamp_millis(),
            );
            return agents::SkillOutcome { ok: true, summary: text };
        }
        if name == FORGET_NAME {
            let arg = ["id", "memory", "text", "fact"]
                .iter()
                .find_map(|k| args.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("");
            // Only what this session can see: forgetting another project's
            // fact from here would be reaching into a folder it is not in.
            let visible = self.memory.for_folder(&cwd);
            let target = match agents::remember::resolve_forget(arg, &visible) {
                Ok(m) => m.id.clone(),
                Err(e) => return fail(e),
            };
            return match self.memory.delete(&target) {
                Ok(m) => {
                    self.publish_memories();
                    self.events.emit(Event::LogLine {
                        level:   "INFO".into(),
                        message: format!("memory: the model forgot [{}]: {}", m.id, m.text),
                    });
                    agents::SkillOutcome { ok: true, summary: format!("forgot [{}]: {}", m.id, m.text) }
                }
                Err(e) => fail(e),
            };
        }
        // remember
        let fact = match agents::remember::fact_arg(args) {
            Ok(f) => f,
            Err(e) => return fail(e),
        };
        let scope = match agents::remember::parse_scope(args.get("scope")) {
            Ok(s) => s,
            Err(e) => return fail(e),
        };
        if scope == RememberScope::Session {
            let memory = {
                let mut g = sessions.lock().await;
                let Some(log) = g.get_mut(&session_id) else {
                    return fail(format!("session {session_id} vanished"));
                };
                let prev = sica_core::project::latest_session_memory(&log.events);
                let (summary, mut facts, through_seq) = match prev {
                    Some(p) => (p.summary, p.facts, p.through_seq),
                    None => (String::new(), Vec::new(), 0),
                };
                match agents::session_memory::add_fact(&mut facts, &fact) {
                    Err(e) => return fail(e),
                    Ok(false) => {
                        return agents::SkillOutcome {
                            ok: true,
                            summary: "already in this session's memory".into(),
                        }
                    }
                    Ok(true) => {}
                }
                log.append(EventKind::SessionMemory {
                    summary,
                    facts,
                    through_seq,
                    author: "model".into(),
                });
                if let Err(e) = sessions_store::flush(log) {
                    warn!(error = %e, session_id, "flush session (after remember) failed");
                }
                sica_core::project::session_memory(&log.events).map(|m| session_memory_dump(&m))
            };
            self.events.emit(Event::SessionMemoryChanged { session_id, memory });
            return agents::SkillOutcome {
                ok: true,
                summary: format!("remembered for this session: {fact}"),
            };
        }
        let project = (scope == RememberScope::Project).then_some(cwd.as_path());
        match self.memory.add(&fact, project, "model", Some(session_id)) {
            Ok(Added::New(m)) => {
                self.publish_memories();
                // Every later session will read this, so the operator gets
                // to see it land — not only as a row in this transcript.
                self.events.emit(Event::LogLine {
                    level:   "INFO".into(),
                    message: format!("memory: the model remembered ({}) [{}]: {}", scope.label(), m.id, m.text),
                });
                agents::SkillOutcome {
                    ok: true,
                    summary: format!("remembered ({}) as [{}]: {}", scope.label(), m.id, m.text),
                }
            }
            Ok(Added::Duplicate(m)) => agents::SkillOutcome {
                ok: true,
                summary: format!("already remembered as [{}]: {}", m.id, m.text),
            },
            Err(e) => fail(e),
        }
    }

    /// Push the whole long-term store to the frontend.
    fn publish_memories(&self) {
        let memories = self.memory.list().iter().map(|m| m.to_dump()).collect();
        self.events.emit(Event::MemoriesChanged { memories });
    }
}

/// A session memory on the wire.
pub(crate) fn session_memory_dump(m: &sica_core::project::SessionMemory) -> protocol::SessionMemoryDump {
    protocol::SessionMemoryDump {
        summary:     m.summary.clone(),
        facts:       m.facts.clone(),
        author:      m.author.clone(),
        updated_at:  m.ts,
        through_seq: m.through_seq,
    }
}

/// The long-term snapshot a session in `cwd` should see, or `None` when
/// nothing applies — or when `memory.toml` turned injection off.
pub(crate) fn long_term_block(store: &agents::long_term::Store, cwd: &Path) -> Option<String> {
    let cfg = agents::long_term::MemoryConfig::current();
    if !cfg.inject {
        return None;
    }
    agents::long_term::render_block(&store.for_folder(cwd), cfg.prompt_items, cfg.prompt_chars)
}

/// Reconcile the long-term snapshot with the store, the way
/// [`refresh_instructions`] reconciles workspace instructions: append a
/// replacement only when the content changed, shadowing the predecessor
/// if it is still on the surface. Returns `true` when a snapshot landed.
///
/// Changes are rare — a `remember`, a promotion, an edit in Settings — so
/// most turns append nothing and the prefix before the tail stays put.
fn refresh_long_term(log: &mut SessionLog, block: Option<&str>) -> bool {
    let entries = log.derive_surface();
    let prev = entries
        .iter()
        .rev()
        .find(|e| matches!(e.context, Some(ContextSource::LongTermMemory)))
        .map(|e| e.seq);
    let content = match block {
        Some(b) => b.to_string(),
        None => {
            // Only supersede when there is something to supersede.
            if prev.is_none() {
                return false;
            }
            "<long-term-memory>\nNo long-term memories apply to this session any more — \
             disregard the ones listed earlier.\n</long-term-memory>"
                .to_string()
        }
    };
    if prev.and_then(|seq| context_content(log, seq)).as_deref() == Some(content.as_str()) {
        return false;
    }
    log.append(EventKind::ContextInjected {
        surface: match prev {
            Some(seq) => SurfaceOp::Replace { start_seq: seq, end_seq: seq },
            None => SurfaceOp::Append,
        },
        source: ContextSource::LongTermMemory,
        content,
    });
    true
}

/// The content of the `ContextInjected` row at `seq`.
fn context_content(log: &SessionLog, seq: u64) -> Option<String> {
    log.events.iter().find_map(|ev| match &ev.kind {
        EventKind::ContextInjected { content, .. } if ev.seq == seq => Some(content.clone()),
        _ => None,
    })
}

/// Put both memories back in front of the model after a compaction folded
/// them away with the rest of the older history.
///
/// The session memory is attached only once something has actually been
/// folded — until then the conversation it summarises is still on the
/// surface verbatim — and only when there is one. It lands at the tail,
/// like every other mid-turn context, which keeps the prefix the summary
/// just established intact. Returns whether anything was appended.
fn reattach_memory(log: &mut SessionLog, long_term: Option<&str>) -> bool {
    let mut changed = false;
    let entries = log.derive_surface();
    let folded = entries.iter().any(|e| {
        e.message.role == Role::System
            && e.message.content.starts_with(protocol::CONTEXT_SUMMARY_PREFIX)
    });
    if folded {
        if let Some(m) = sica_core::project::session_memory(&log.events) {
            let content = agents::session_memory::snapshot(&m.summary, &m.facts);
            let prev = entries
                .iter()
                .rev()
                .find(|e| matches!(e.context, Some(ContextSource::SessionMemory)))
                .map(|e| e.seq);
            if prev.and_then(|seq| context_content(log, seq)).as_deref() != Some(content.as_str()) {
                log.append(EventKind::ContextInjected {
                    surface: match prev {
                        Some(seq) => SurfaceOp::Replace { start_seq: seq, end_seq: seq },
                        None => SurfaceOp::Append,
                    },
                    source: ContextSource::SessionMemory,
                    content,
                });
                changed = true;
            }
        }
    }
    changed | refresh_long_term(log, long_term)
}

/// [`reattach_memory`] for a live session, after `compact_session`
/// reported progress.
async fn reattach_after_compaction(
    sessions: &Sessions,
    session_id: u64,
    store: &agents::long_term::Store,
    events: &Arc<dyn EventSink>,
) {
    let cwd = session_cwd(sessions, session_id).await;
    let block = long_term_block(store, &cwd);
    let mut g = sessions.lock().await;
    let Some(log) = g.get_mut(&session_id) else { return };
    let memory = reattach_memory(log, block.as_deref());
    let todos = reattach_todos(log);
    if !memory && !todos {
        return;
    }
    if let Err(e) = sessions_store::flush(log) {
        warn!(error = %e, session_id, "flush session (after memory re-attach) failed");
    }
    drop(g);
    let what = match (memory, todos) {
        (true, true) => "memory and the todo list",
        (true, false) => "memory",
        _ => "the todo list",
    };
    events.emit(Event::LogLine {
        level:   "INFO".into(),
        message: format!("context: {what} re-attached after compaction"),
    });
}

/// After a compaction, the open todo list goes back in front of the model
/// (long-session plan A3): the call that wrote it was folded into the
/// summary, and the directive tells the summariser not to restate it.
/// Only a list with something still open; a finished one has done its job.
fn reattach_todos(log: &mut SessionLog) -> bool {
    use sica_core::project::{Projection, TodoProgress};
    let st = TodoProgress::fold(&log.events);
    if !st.open() {
        return false;
    }
    log.append(EventKind::ContextInjected {
        surface: SurfaceOp::Append,
        source: ContextSource::TodoReminder,
        content: format!(
            "{}\n{}",
            agents::control::TODO_REATTACH_HEADER,
            agents::control::render_todo_lines(&st.items)
        ),
    });
    true
}

/// The stale-todo reminder (dsh port plan 2.4): an open list that has gone
/// [`agents::control::TODO_REMINDER_AFTER`] assistant messages without a
/// `todo-write` is put back in front of the model with dsh's guidance.
/// Checked at the pre-hop boundary, so it lands right before a request.
fn remind_stale_todos(log: &mut SessionLog) -> bool {
    use sica_core::project::{Projection, TodoProgress};
    let st = TodoProgress::fold(&log.events);
    if !st.open() || st.since < agents::control::TODO_REMINDER_AFTER {
        return false;
    }
    log.append(EventKind::ContextInjected {
        surface: SurfaceOp::Append,
        source: ContextSource::TodoReminder,
        content: agents::control::todo_reminder(&st.items),
    });
    true
}

fn schedule_dump(r: &sica_core::project::ScheduleRecord) -> protocol::ScheduleDump {
    protocol::ScheduleDump {
        id: r.id.clone(),
        prompt: r.prompt.clone(),
        rule: r.rule.clone(),
        fire_at: r.fire_at,
        every_seconds: r.every_seconds,
    }
}

impl ChatHub {
    /// The popover's rows for one session.
    async fn schedule_rows(&self, session_id: u64) -> Vec<protocol::ScheduleDump> {
        self.schedules
            .lock()
            .await
            .get(&session_id)
            .map(|rows| rows.iter().map(schedule_dump).collect())
            .unwrap_or_default()
    }

    /// `/stats` — the session's projection line as text (guide §8.4).
    async fn command_stats(&self, session_id: u64) -> (bool, String) {
        match self.session_stats(session_id).await {
            Some((stats, _, through)) => (true, format!("{} (through seq {through})", render_stats(&stats))),
            None => (false, format!("session {session_id} not found")),
        }
    }

    /// `/approval ask | never` (guide §10.2). `never` short-circuits every
    /// `Ask` to a denial for this session; `ask` restores the broker. The
    /// `Command` row `run_command` writes is what restores it on load.
    async fn command_approval(&self, session_id: u64, input: &str) -> (bool, String) {
        match input.trim().to_ascii_lowercase().as_str() {
            "" => {
                let never = self.approval_never.lock().await.contains(&session_id);
                (true, format!("approval policy: {}", if never { "never" } else { "ask" }))
            }
            "never" => {
                self.approval_never.lock().await.insert(session_id);
                (true, "approval policy: never — asked-for calls are refused without prompting".into())
            }
            "ask" => {
                self.approval_never.lock().await.remove(&session_id);
                (true, "approval policy: ask".into())
            }
            other => (false, format!("unknown approval policy `{other}` — want ask | never")),
        }
    }

    /// `/job-output <id>` — the same read the model's `job-output` skill
    /// does, so the popover's "Show output" lands in the transcript.
    async fn command_job_output(&self, session_id: u64, input: &str) -> (bool, String) {
        let id = input.trim();
        if id.is_empty() {
            return (false, "which job? pass an id like `cli-3`".into());
        }
        let Some((text, lost, status, spill)) = self.jobs.read(session_id, id) else {
            return (false, format!("no job `{id}` in this session"));
        };
        let mut out = String::new();
        if lost > 0 {
            out.push_str(&match spill {
                Some(path) => format!("[{lost} byte(s) scrolled out of the window — saved in {}]\n", path.display()),
                None => format!("[{lost} byte(s) of earlier output were dropped]\n"),
            });
        }
        let window = sica_core::retain::head_tail(&text, agents::jobs::READ_CAP * 3 / 4, agents::jobs::READ_CAP / 4);
        out.push_str(&window.render("output"));
        if text.is_empty() {
            out.push_str("(no new output)");
        }
        out.push_str(&format!("\n[status: {}]", status.label()));
        (true, out)
    }

    /// Record the user's rating of an assistant message (guide §3.7).
    pub async fn rate_message(
        &self,
        session_id: u64,
        seq: u64,
        rating: i8,
        category: Option<String>,
        note: Option<String>,
    ) -> Result<(), String> {
        if !(-1..=1).contains(&rating) {
            return Err(format!("rating must be -1, 0 or 1, got {rating}"));
        }
        if let Some(c) = &category {
            if !protocol::FEEDBACK_CATEGORIES.iter().any(|(id, _)| id == c) {
                return Err(format!("unknown feedback category `{c}`"));
            }
        }
        let note = note.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        let reply = {
            let g = self.sessions.lock().await;
            let log = g.get(&session_id).ok_or_else(|| format!("session {session_id} not found"))?;
            log.events
                .iter()
                .find_map(|e| match &e.kind {
                    EventKind::AssistantMessage { content, .. } if e.seq == seq => {
                        Some(sica_core::retain::utf8_head(content, 400).to_string())
                    }
                    _ => None,
                })
                .ok_or_else(|| format!("seq {seq} is not an assistant message"))?
        };
        append_event(
            &self.sessions,
            session_id,
            EventKind::MessageFeedback {
                seq_ref: seq,
                rating,
                category: category.clone(),
                note: note.clone(),
            },
        )
        .await;
        // A bare thumbs-down says nothing anyone could act on.
        if rating < 0 && (category.is_some() || note.is_some()) {
            let category = category.as_deref().unwrap_or("other");
            crate::incident::report(idealist::Trigger {
                kind: "feedback".into(),
                module: format!("feedback::{category}"),
                message: format!(
                    "{}\n\nThe rated reply (seq {seq}) began:\n{reply}",
                    note.as_deref().unwrap_or("(no note)")
                ),
                origin: idealist::TriggerOrigin::Feedback,
                session_id: Some(session_id),
                ..Default::default()
            });
        }
        Ok(())
    }

    /// Capture the files named by `@path` in `text` (guide §9.5), relative
    /// to the session's folder. Content, not a pointer, for the same reason
    /// a session reference is; bounded by `retain`; framed untrusted.
    async fn resolve_file_refs(&self, session_id: u64, text: &str) -> Vec<(String, String)> {
        let wanted = parse_file_refs(text);
        if wanted.is_empty() {
            return Vec::new();
        }
        let root = session_cwd(&self.sessions, session_id).await;
        let mut out = Vec::new();
        for token in wanted {
            let path = if Path::new(&token).is_absolute() {
                PathBuf::from(&token)
            } else {
                root.join(&token)
            };
            if !path.is_file() {
                // Not every `@word` is a file — a handle in prose is not
                // an error, it is just not a reference.
                continue;
            }
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    self.event_sink.emit(Event::LogLine {
                        level:   "WARN".into(),
                        message: format!("@{token}: could not be read ({e}) — reference skipped"),
                    });
                    continue;
                }
            };
            let body = String::from_utf8_lossy(&bytes);
            let bounded = sica_core::retain::head_tail(&body, FILE_REF_BYTES * 3 / 4, FILE_REF_BYTES / 4)
                .render(&format!("[… middle of {token} omitted — {} bytes in all; read-file it for the rest …]", bytes.len()));
            out.push((
                token.clone(),
                format!("{}\nFile {token}\n\n{bounded}", sica_core::event::UNTRUSTED_NOTICE),
            ));
        }
        out
    }

    /// Start the reminder timer (guide §12.8): every few seconds, deliver
    /// what is due to sessions that are idle. Bounded segments and a fresh
    /// wall-clock read each wake, as dsh does, so a laptop that slept
    /// through a target wakes up overdue rather than confused.
    pub fn spawn_schedule_timer(&self) {
        let hub = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
            tick.tick().await;
            loop {
                tick.tick().await;
                hub.deliver_due_schedules().await;
                hub.deliver_due_tasks().await;
            }
        });
    }

    /// Push the scheduled tasks to the frontend.
    pub fn publish_tasks(&self) {
        self.event_sink.emit(Event::ScheduledTasksChanged { tasks: self.tasks.list() });
    }

    /// A button of Settings › Scheduled tasks.
    pub async fn task_action(
        &self,
        id: u64,
        rev: u64,
        action: protocol::TaskAction,
    ) -> Result<(), String> {
        let done = self.tasks.act(id, Some(rev), action, now_secs());
        // A refusal means the list on screen is old.
        self.publish_tasks();
        done?;
        if action == protocol::TaskAction::RunNow {
            let hub = self.clone();
            tokio::spawn(async move { hub.deliver_due_tasks().await });
        }
        Ok(())
    }

    /// One pass over the scheduled tasks (port plan Wave 5). Whatever has to
    /// wait is still due at the next one.
    pub async fn deliver_due_tasks(&self) {
        let _pass = self.tasks.pass.lock().await;
        let now = now_secs();
        let due = self.tasks.due(now);
        if due.is_empty() || self.llm.lock().await.is_none() {
            return;
        }
        let mut changed = false;
        for task in due {
            match self.deliver_task(&task, now).await {
                Ok(sent) => changed |= sent,
                Err(problem) => {
                    changed = true;
                    self.event_sink.emit(Event::LogLine {
                        level:   "WARN".into(),
                        message: format!("scheduled task \"{}\" was paused: {problem}", task.title),
                    });
                    if let Err(e) = self.tasks.stop_for(task.id, problem) {
                        warn!(error = %e, task = task.id, "pause scheduled task failed");
                    }
                }
            }
        }
        if changed {
            self.publish_tasks();
        }
    }

    /// Send one due task: `false` when it has to wait, an error when it
    /// never can as it stands.
    ///
    /// A session that has a turn running is waited for, as for a reminder. A
    /// new session is opened only when no session is working: they share one
    /// model server, so a second conversation would slow both down.
    async fn deliver_task(&self, task: &protocol::ScheduledTask, now: i64) -> Result<bool, String> {
        let home = match task.target.session() {
            None => None,
            Some(id) => match self.sessions.lock().await.get(&id).map(|s| s.archived()) {
                Some(false) => Some(id),
                Some(true) => return Err(format!("session {id} is archived")),
                // Its own session was deleted: it opens another.
                None if matches!(task.target, protocol::TaskTarget::NewOnce { .. }) => None,
                None => return Err(format!("session {id} no longer exists")),
            },
        };
        if home.is_none() && !task.cwd.is_dir() {
            return Err(format!("the folder {} is not there", task.cwd.display()));
        }
        // Claim the slot under the lock a send takes, as the reminders do.
        let slot = (self.next_marker.fetch_add(1, Ordering::Relaxed), CancellationToken::new());
        {
            let mut turns = self.active_turns.lock().await;
            match home {
                Some(id) if turns.contains_key(&id) => return Ok(false),
                Some(id) => {
                    turns.insert(id, slot.clone());
                }
                None if !turns.is_empty() => return Ok(false),
                None => {}
            }
        }
        let claim = match self.tasks.claim(task.id, now) {
            Ok(Some(c)) => c,
            other => {
                if let Some(id) = home {
                    self.active_turns.lock().await.remove(&id);
                }
                return other.map(|_| false);
            }
        };
        let session_id = match home {
            Some(id) => id,
            None => {
                let id = self.create_session_in(claim.task.cwd.clone(), None).await;
                self.active_turns.lock().await.insert(id, slot);
                self.rename_session(id, &agents::tasks::session_title(&claim)).await;
                id
            }
        };
        let delivery = protocol::TaskDelivery {
            occurrence_at: claim.occurrence_at,
            delivered_at: now,
            session_id,
        };
        if let Err(e) = self.tasks.delivered(task.id, delivery) {
            warn!(error = %e, task = task.id, "record scheduled delivery failed");
        }
        self.event_sink.emit(Event::LogLine {
            level:   "INFO".into(),
            message: format!("scheduled task \"{}\" sent to session {session_id}", claim.task.title),
        });
        let text = agents::tasks::framing(&claim);
        tokio::spawn(self.start_boxed(session_id, text, Vec::new(), TurnSource::Schedule));
        Ok(true)
    }

    /// One pass of the reminder owner. For every session with something
    /// due: skip it unless an LLM is connected and no turn is running
    /// (never interrupt); otherwise reserve the session's slot, record the
    /// dispatch, and start one follow-up turn — the earliest one-shot on
    /// its own, else every overdue `every` record's latest occurrence in
    /// one batch.
    pub async fn deliver_due_schedules(&self) {
        let now = now_secs();
        let due_sessions: Vec<u64> = self
            .schedules
            .lock()
            .await
            .iter()
            .filter(|(_, rows)| rows.iter().any(|r| r.fire_at <= now))
            .map(|(id, _)| *id)
            .collect();
        if due_sessions.is_empty() {
            return;
        }
        if self.llm.lock().await.is_none() {
            // Cold: the records stay active and overdue until a connection
            // makes a live root agent possible.
            return;
        }
        for session_id in due_sessions {
            // Claim the slot under the same lock a send takes, so a message
            // arriving right now queues behind the reminder rather than
            // racing it.
            let marker = self.next_marker.fetch_add(1, Ordering::Relaxed);
            {
                let mut guard = self.active_turns.lock().await;
                if guard.contains_key(&session_id) {
                    continue;
                }
                guard.insert(session_id, (marker, CancellationToken::new()));
            }
            let rows = self.schedules.lock().await.get(&session_id).cloned().unwrap_or_default();
            let mut one_shots: Vec<&sica_core::project::ScheduleRecord> =
                rows.iter().filter(|r| r.every_seconds.is_none() && r.fire_at <= now).collect();
            one_shots.sort_by_key(|r| r.fire_at);
            let (text, dispatched): (String, Vec<(String, Option<i64>)>) = if let Some(r) = one_shots.first() {
                (
                    agents::schedule::reminder_framing(&r.id, r.fire_at, &r.prompt),
                    vec![(r.id.clone(), None)],
                )
            } else {
                let mut batch: Vec<(String, i64, String)> = rows
                    .iter()
                    .filter(|r| r.every_seconds.is_some() && r.fire_at <= now)
                    .map(|r| {
                        let every = r.every_seconds.unwrap_or(1).max(1) as i64;
                        // The latest occurrence that is already due — never
                        // the backlog behind it.
                        let latest = r.fire_at + ((now - r.fire_at) / every) * every;
                        (r.id.clone(), latest, r.prompt.clone())
                    })
                    .collect();
                batch.sort_by_key(|(_, at, _)| *at);
                let ids = batch.iter().map(|(id, _, _)| (id.clone(), Some(now))).collect();
                (agents::schedule::batch_framing(&batch), ids)
            };
            if dispatched.is_empty() {
                self.active_turns.lock().await.remove(&session_id);
                continue;
            }
            for (id, accepted_at) in &dispatched {
                append_event(&self.sessions, session_id, EventKind::Schedule {
                    id: id.clone(),
                    op: "dispatch".into(),
                    prompt: None,
                    rule: None,
                    fire_at: None,
                    after_seconds: None,
                    every_seconds: None,
                    accepted_at: *accepted_at,
                })
                .await;
            }
            self.control().refold_schedules(&self.sessions, session_id).await;
            self.event_sink.emit(Event::LogLine {
                level:   "INFO".into(),
                message: format!(
                    "reminder due — starting a follow-up turn ({} record(s))",
                    dispatched.len()
                ),
            });
            tokio::spawn(self.start_boxed(session_id, text, Vec::new(), TurnSource::Schedule));
        }
    }
}

/// Derive `session_id`'s history from its log and assemble the wire form.
/// Returns `None` when the session vanished; `Err` when the prompt failed to
/// assemble (a bad `{{variable}}` reference in `memory.md`), which the
/// caller must surface loudly instead of sending a malformed prompt.
async fn build_history(
    sessions: &Sessions,
    session_id: u64,
    skills: &SkillRegistry,
    mode: protocol::ToolMode,
    dialect: protocol::ToolDialect,
    model: &str,
    plan_active: bool,
    persona: Option<&str>,
) -> Result<Option<WireHistory>, agents::prompt::PromptError> {
    let (entries, cwd) = {
        let mut g = sessions.lock().await;
        let Some(log) = g.get_mut(&session_id) else { return Ok(None) };
        // The context the request must carry, put back if it is not in
        // view: after a compaction folded it, or a plan-mode switch since
        // the last hop (`exit-plan-mode` lands mid-turn). Both append, so
        // nothing already sent changes.
        let mut landed = reconcile_plan_context(log, plan_active);
        landed |= remind_stale_todos(log);
        if !log
            .derive_surface()
            .iter()
            .any(|e| matches!(e.context, Some(ContextSource::RuntimeContext)))
        {
            let perm = logged_permission(log);
            landed |= append_runtime_context(log, model, perm);
        }
        if landed {
            if let Err(e) = sessions_store::flush(log) {
                warn!(error = %e, session_id, "flush session (context re-attach) failed");
            }
        }
        (log.derive_surface(), log.cwd())
    };
    let cwd = cwd.unwrap_or_else(sica_core::paths::working_dir);
    let messages: Vec<Message> = entries.iter().map(|e| e.message.clone()).collect();
    let mut wh = build_wire_history_in(
        &messages,
        skills,
        mode,
        dialect,
        model,
        persona,
        &cwd,
    )?;
    wh.entries = entries;
    Ok(Some(wh))
}

/// Everything one hop needs from the assembled prompt: the wire messages,
/// the derived surface they came from (seqs for the meter anchor), and the
/// envelope facts the usage-anchored meter keys on.
pub struct WireHistory {
    pub messages:    Vec<ChatMessage>,
    pub entries:     Vec<SurfaceEntry>,
    /// The composed system-prompt body (empty when nothing was composed).
    pub system_body: String,
    /// The `tools` array as it goes on the wire, pretty-printed. Empty in
    /// text-protocol mode, where the catalogue is inside `system_body`.
    pub tools_body:  String,
    /// Fingerprint of system body + tools array — the meter's anchor key.
    pub envelope:    u64,
    /// Approximate per-part token counts for the status bar.
    pub breakdown:   protocol::TokenBreakdown,
}

/// The `tools` array for one mode. `Text` sends none — the catalogue is in
/// the system prompt. `Native` sends the whole registry. `Ptc` sends only
/// what the model may call directly (guide §7): `run-code`, plus the
/// harness controls whose bodies run in this dispatcher and so cannot run
/// inside a program. Shared by the request builder and the envelope
/// fingerprint so the two can never disagree about what was offered.
fn tools_for(skills: &SkillRegistry, mode: protocol::ToolMode) -> Option<serde_json::Value> {
    match mode {
        protocol::ToolMode::Text => None,
        // `run-code` is only offered where it is the point: under `Native`
        // the model already has every tool directly, and a second way to
        // reach them is pure confusion on the wire.
        protocol::ToolMode::Native => {
            Some(skills.excluding(&[agents::ptc::RUN_CODE_NAME]).tools_json())
        }
        protocol::ToolMode::Ptc => Some(agents::ptc::direct_view(skills).tools_json()),
    }
}

/// Assemble the LLM wire history: compose the system prompt through
/// `agents::prompt` (ordered sections, strict interpolation), then map
/// every derived message to its wire form. Tool-role messages are surfaced
/// to the local server as `user` content so even llama.cpp builds without
/// OpenAI tool-call awareness can read the result.
#[cfg(test)]
fn build_wire_history(
    messages: &[Message],
    skills: &SkillRegistry,
    mode: protocol::ToolMode,
    model: &str,
    persona: Option<&str>,
    cwd: &Path,
) -> Result<WireHistory, agents::prompt::PromptError> {
    build_wire_history_in(
        messages, skills, mode, protocol::ToolDialect::Line, model, persona, cwd,
    )
}

/// [`build_wire_history`] with the connection's call syntax
/// (`agents::dialect`), which only the system prompt reads.
#[allow(clippy::too_many_arguments)]
fn build_wire_history_in(
    messages: &[Message],
    skills: &SkillRegistry,
    mode: protocol::ToolMode,
    dialect: protocol::ToolDialect,
    model: &str,
    persona: Option<&str>,
    cwd: &Path,
) -> Result<WireHistory, agents::prompt::PromptError> {
    let mut mem = agents::memory::load(&sica_core::paths::memory_file()).unwrap_or_default();
    // Opt-in (`lessons_in_prompt` in idealist.toml): what investigations of
    // earlier failures taught, riding along with the memory brief.
    if let Some(lessons) = crate::investigate::lessons_section() {
        mem.push_str("\n\n");
        mem.push_str(&lessons);
    }
    if prompt_settings().progress_updates {
        mem.push_str("\n\n");
        mem.push_str(agents::prompt::PROGRESS_UPDATES);
    }
    let vars = agents::prompt::standard_vars_in(model, cwd);
    let rendered =
        agents::prompt::for_main_agent_in(&mem, skills, mode, dialect, &vars, persona)?;
    let tools_json = tools_for(skills, mode);

    let mut out: Vec<ChatMessage> = Vec::with_capacity(messages.len() + 1);
    if !rendered.system.is_empty() {
        out.push(ChatMessage::text("system", rendered.system.clone()));
    }
    out.extend(wire_messages(messages, mode.native()));

    let breakdown = protocol::TokenBreakdown {
        system:  llm::tokenize::approx_tokens(&rendered.system),
        tools:   tools_json
            .as_ref()
            .map(|t| llm::tokenize::approx_tokens(&t.to_string()))
            .unwrap_or(0),
        history: messages
            .iter()
            .map(|m| llm::tokenize::approx_tokens(&m.content) + 4)
            .sum(),
    };

    let envelope = agents::meter::envelope_hash(&rendered.system, tools_json.as_ref());
    let tools_body = tools_json
        .as_ref()
        .and_then(|t| serde_json::to_string_pretty(t).ok())
        .unwrap_or_default();
    Ok(WireHistory {
        messages: out,
        entries: Vec::new(), // filled by build_history
        system_body: rendered.system,
        tools_body,
        envelope,
        breakdown,
    })
}

/// Wire form of derived messages (no system prompt): role mapping for the
/// text protocol, native `tool_calls` replay in native mode. Shared by the
/// live request builder and the prefix-preserving compaction call so the
/// two always agree on what the server sees.
fn wire_messages(messages: &[Message], native_tools: bool) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(messages.len());
    for m in messages {
        // Text-protocol servers may lack a `tool` role in their template, so
        // tool results are surfaced as `user` there. Native mode keeps the
        // real `tool` role + correlation id the template expects.
        //
        // A derived `system` message — today only a `CompactionSummary` —
        // is downgraded to `user` unconditionally. Every caller splices this
        // output *after* the composed system prompt, so such a message can
        // never be the first on the wire, and several chat templates
        // (Qwen/GLM-family among them) hard-raise "System message must be at
        // the beginning" rather than tolerating a second one. The summary is
        // still recognisable by its `CONTEXT_SUMMARY_PREFIX` marker, and it
        // is stored as `system` in the log either way.
        let role = match m.role {
            Role::Tool if !native_tools => "user",
            Role::System => "user",
            other => role_to_str(other),
        };
        let tool_calls = if native_tools {
            m.tool_calls
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
        } else {
            None
        };
        let tool_call_id = if native_tools {
            m.tool_call_id.clone()
        } else {
            None
        };
        out.push(ChatMessage {
            role: role.into(),
            content: build_chat_content(&m.content, &m.images),
            tool_calls,
            tool_call_id,
        });
    }
    out
}

/// Serialize accumulated native calls into the OpenAI `tool_calls` array
/// shape, stored as a JSON string on the persisted assistant message.
fn native_calls_to_json(calls: &[agents::turn::NativeToolCall]) -> String {
    let arr: Vec<serde_json::Value> = calls
        .iter()
        .map(|c| {
            serde_json::json!({
                "id": c.id,
                "type": "function",
                "function": { "name": c.name, "arguments": c.arguments },
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

/// Build the content payload for one persisted `Message`. When no images are
/// attached we send the plain string (max compatibility with text-only
/// servers); otherwise we send the OpenAI-vision `Parts` array with each
/// image inlined as a `data:` URL. Caller should only pass images on user
/// messages — other roles get empty `Vec`.
/// The base64 bytes of an image, read back from the store when the message
/// carries only a reference (§9.6).
fn image_data(image: &UserImage) -> Option<String> {
    if !image.is_reference() {
        return Some(image.data_base64.clone());
    }
    // The session id is not in scope here, so the file is found by hash
    // across the store — which is what content addressing is *for*: the
    // name is the content, and the same bytes are the same file wherever
    // they were first seen.
    let sessions = sica_core::paths::sessions_dir();
    let name = format!("{}.{}", image.sha, image.extension());
    let dirs = std::fs::read_dir(&sessions).ok()?;
    for entry in dirs.flatten() {
        let candidate = entry.path().join("attachments").join(&name);
        if candidate.is_file() {
            if let Ok(bytes) = std::fs::read(&candidate) {
                return Some(base64::engine::general_purpose::STANDARD.encode(bytes));
            }
        }
    }
    warn!(sha = %image.sha, "image bytes are not in the attachment store — skipped");
    None
}

fn build_chat_content(text: &str, images: &[UserImage]) -> ChatContent {
    if images.is_empty() {
        return ChatContent::Text(text.to_string());
    }
    let mut parts: Vec<ContentPart> = Vec::with_capacity(images.len() + 1);
    if !text.is_empty() {
        parts.push(ContentPart::Text { text: text.to_string() });
    }
    for img in images {
        // A stored image is a reference; the model needs the bytes. An
        // image whose file has gone is skipped rather than sent as an empty
        // data URI, which providers reject and which would cost the whole
        // turn.
        let Some(data) = image_data(img) else { continue };
        parts.push(ContentPart::ImageUrl {
            image_url: ImageUrl { url: format!("data:{};base64,{}", img.mime, data) },
        });
    }
    ChatContent::Parts(parts)
}

/// Record the result of the skill invocation logged at `call_seq`. The
/// derived history renders it as a `Tool`-role `tool_result` fenced block
/// (see `sica_core::event::tool_result_message`), framed as untrusted data
/// unless `trusted`.
#[allow(clippy::too_many_arguments)]
async fn append_tool_result(
    sessions: &Sessions,
    session_id: u64,
    call_seq: u64,
    skill: &str,
    tool_call_id: Option<&str>,
    ok: bool,
    summary: &str,
    trusted: bool,
) {
    append_event(sessions, session_id, EventKind::ToolResult {
        surface: SurfaceOp::Append,
        call_seq,
        skill: skill.to_string(),
        tool_call_id: tool_call_id.map(str::to_string),
        ok,
        summary: summary.to_string(),
        trusted,
        pruned: false,
    })
    .await;
}

fn role_to_str(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::System => "system",
        Role::Tool => "tool",
    }
}

struct OutSink {
    tx: mpsc::UnboundedSender<Frame>,
}

impl EventSink for OutSink {
    fn emit(&self, ev: Event) {
        let _ = self.tx.send(Frame::event(ev));
    }
}

impl idealist::IdealistEventSink for OutSink {
    fn emit(&self, ev: Event) {
        let _ = self.tx.send(Frame::event(ev));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sica_core::event::{derive_messages, SessionEvent};

    fn registry() -> SkillRegistry {
        SkillRegistry::new()
    }

    /// The hard ceiling is a share of the window and nothing else: 95 %
    /// exactly is over, one token under is not, and a zero window never
    /// divides.
    #[test]
    fn ceiling_is_ninety_five_percent_of_the_window() {
        assert!(at_ceiling(950, 1000));
        assert!(at_ceiling(1000, 1000));
        assert!(!at_ceiling(949, 1000));
        assert!(!at_ceiling(0, 1000));
        assert!(at_ceiling(0, 0));
        // Large windows do not overflow the arithmetic.
        assert!(at_ceiling(u32::MAX - 1, u32::MAX));
        assert!(!at_ceiling(1_000_000, 1_048_576 * 4));
    }

    #[test]
    fn the_nudge_budget_counts_one_stall_not_a_whole_turn() {
        // Consecutive reasoning-only replies: two are answered, the third
        // ends the turn.
        let mut budget = EmptyReplyBudget::default();
        assert_eq!(budget.nudge(), Some(1));
        assert_eq!(budget.nudge(), Some(2));
        assert_eq!(budget.nudge(), None);

        // A stall the model recovered from must not count against a later
        // one. `sessions/112` stalled three times in one turn with a real
        // tool call after each of the first two, and the cumulative counter
        // ended the turn on the third without sending a single nudge for it.
        let mut budget = EmptyReplyBudget::default();
        for _ in 0..3 {
            assert_eq!(budget.nudge(), Some(1));
            budget.recovered();
        }
        // Recovery restores the whole budget, not just one nudge.
        assert_eq!(budget.nudge(), Some(1));
        assert_eq!(budget.nudge(), Some(2));
        assert_eq!(budget.nudge(), None);
    }

    /// The budget is the window minus the reply reserve, scaled down by
    /// whatever share overflow recoveries gave up, never below the floor.
    #[test]
    fn prompt_budget_reserves_then_shrinks_then_floors() {
        assert_eq!(prompt_budget(24_000, 4_608, 0), 19_392);
        assert_eq!(prompt_budget(24_000, 4_608, 10), 17_452);
        assert_eq!(prompt_budget(24_000, 4_608, 30), 13_574);
        // The shrink is capped so a runaway never empties the budget.
        assert_eq!(prompt_budget(24_000, 4_608, 100), prompt_budget(24_000, 4_608, 90));
        // A reserve larger than the window floors instead of underflowing.
        assert_eq!(prompt_budget(2_000, 4_608, 0), 1024);
        assert_eq!(prompt_budget(4_000, 100, 90), 1024);
    }

    /// The policy trigger and the ceiling are independent: a 99 % policy
    /// on a big window with a small reserve would otherwise let the
    /// prompt past 95 % of the window before compacting.
    #[test]
    fn the_ceiling_fires_where_a_lax_policy_would_not() {
        let window = 131_072;
        let reserve = 1_024 + 512;
        let budget = prompt_budget(window, reserve, 0);
        let policy_pct = 99u64;
        let prompt = 125_000; // 95.4 % of the window
        let policy_over = u64::from(prompt) * 100 >= u64::from(budget) * policy_pct;
        assert!(!policy_over, "the policy alone lets this through");
        assert!(at_ceiling(prompt, window), "the ceiling catches it");
    }

    /// The ordering rule `start_turn` depends on when re-running an edited
    /// prompt: the rewind is appended *before* the turn's own snapshots, so
    /// the fresh runtime context is not swept away with the span — and it
    /// still lands ahead of the edited message, exactly where an ordinary
    /// send would put it.
    /// The token is read strictly: a bare decimal id and nothing else, so
    /// prose that happens to contain "@session" resolves to nothing rather
    /// than to a session the user never meant.
    #[test]
    fn session_references_are_read_strictly_and_deduplicated() {
        assert_eq!(parse_session_refs("compare @session:7 with @session:12"), vec![7, 12]);
        // The same session twice is one capture, not two.
        assert_eq!(parse_session_refs("@session:7 and @session:7"), vec![7]);
        // Nothing to resolve.
        for text in [
            "no references here",
            "@session: with no id",
            "@sessions:4 is not the token",
            "mail me at bob@session.com",
        ] {
            assert!(parse_session_refs(text).is_empty(), "{text} resolved");
        }
        // Punctuation ends the id, which is how it survives a sentence.
        assert_eq!(parse_session_refs("see @session:3, then stop"), vec![3]);
    }
    #[test]
    fn a_rewind_keeps_this_turn_s_runtime_context_ahead_of_the_prompt() {
        let mut log = SessionLog::new(1, "t");
        append_runtime_context(&mut log, "m1", PermissionMode::default());
        let edited = log.append(EventKind::UserMessage {
            surface: SurfaceOp::Append,
            content: "first draft".into(),
            images: Vec::new(),
        });
        log.append(EventKind::AssistantMessage {
            surface: SurfaceOp::Append,
            content: "a reply".into(),
            reasoning: None,
            tool_calls: None,
        });

        // What `start_turn` does for `rewind: Some(edited)`.
        log.append(EventKind::Rewind { start_seq: edited, end_seq: log.last_seq() });
        append_runtime_context(&mut log, "m1", PermissionMode::default());
        log.append(EventKind::UserMessage {
            surface: SurfaceOp::Append,
            content: "second draft".into(),
            images: Vec::new(),
        });

        let surface = log.derive_surface();
        assert_eq!(surface.len(), 2, "the first draft and its reply are gone");
        assert!(matches!(
            surface[0].context,
            Some(ContextSource::RuntimeContext)
        ));
        assert_eq!(surface[1].message.content, "second draft");
    }

    #[test]
    fn wire_history_downgrades_tool_role_in_text_mode() {
        let msgs = vec![
            Message::user("hi"),
            Message {
                role: Role::Tool,
                content: "```tool_result\n{}\n```".into(),
                reasoning: None,
                images: Vec::new(),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
            },
        ];
        let wire = build_wire_history(&msgs, &registry(), protocol::ToolMode::Text, "test", None, &sica_core::paths::working_dir()).unwrap().messages;
        // memory.md may or may not exist on this machine; look at the tail.
        let n = wire.len();
        assert_eq!(wire[n - 2].role, "user");
        assert_eq!(wire[n - 1].role, "user");
        assert!(wire[n - 1].tool_call_id.is_none());
        assert!(wire[n - 1].tool_calls.is_none());
    }

    /// A compaction summary derives as a `system` message and is always
    /// spliced after the composed system prompt, so it must not go out as a
    /// second `system` — templates that require the system message to lead
    /// reject the whole request with a 400.
    #[test]
    fn wire_history_never_emits_a_second_system_message() {
        let msgs = vec![
            Message::system(agents::compact::summary_message("folded")),
            Message::user("continue"),
        ];
        for native in [protocol::ToolMode::Text, protocol::ToolMode::Native] {
            let wire = build_wire_history(&msgs, &registry(), native, "test", None, &sica_core::paths::working_dir())
                .unwrap()
                .messages;
            assert!(
                wire.iter().skip(1).all(|m| m.role != "system"),
                "{}: a non-leading system message reached the wire",
                native.label()
            );
            let n = wire.len();
            assert_eq!(wire[n - 2].role, "user");
            assert!(wire[n - 2]
                .content
                .text()
                .starts_with(protocol::CONTEXT_SUMMARY_PREFIX));
        }
    }

    #[test]
    fn wire_history_replays_native_tool_calls() {
        let msgs = vec![
            Message {
                role: Role::Assistant,
                content: String::new(),
                reasoning: None,
                images: Vec::new(),
                tool_calls: Some(r#"[{"id":"c1","type":"function","function":{"name":"run-cli","arguments":"{}"}}]"#.into()),
                tool_call_id: None,
            },
            Message {
                role: Role::Tool,
                content: "out".into(),
                reasoning: None,
                images: Vec::new(),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
            },
        ];
        let wire = build_wire_history(&msgs, &registry(), protocol::ToolMode::Native, "test", None, &sica_core::paths::working_dir()).unwrap().messages;
        let n = wire.len();
        assert_eq!(wire[n - 2].role, "assistant");
        assert!(wire[n - 2].tool_calls.is_some());
        assert_eq!(wire[n - 1].role, "tool");
        assert_eq!(wire[n - 1].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn wire_history_inlines_images_as_parts() {
        let msgs = vec![Message::user_with_images(
            "look",
            vec![UserImage { mime: "image/png".into(), data_base64: "AAAA".into(), ..Default::default() }],
        )];
        let wire = build_wire_history(&msgs, &registry(), protocol::ToolMode::Text, "test", None, &sica_core::paths::working_dir()).unwrap().messages;
        let last = wire.last().unwrap();
        match &last.content {
            ChatContent::Parts(parts) => {
                assert_eq!(parts.len(), 2);
                assert!(matches!(&parts[1], ContentPart::ImageUrl { image_url } if image_url.url.starts_with("data:image/png;base64,")));
            }
            other => panic!("expected parts, got {other:?}"),
        }
    }

    #[test]
    fn wire_history_native_keeps_memory_and_drops_catalogue() {
        let wire_text = build_wire_history(&[Message::user("hi")], &registry(), protocol::ToolMode::Text, "test", None, &sica_core::paths::working_dir()).unwrap();
        let wire_native = build_wire_history(&[Message::user("hi")], &registry(), protocol::ToolMode::Native, "test", None, &sica_core::paths::working_dir()).unwrap();
        let sys_native = &wire_native.system_body;
        assert!(sys_native.contains(agents::prompt::NATIVE_IDENTITY), "{sys_native}");
        assert!(!sys_native.contains("## Loaded skills"), "tools array carries the catalogue");
        assert!(!wire_text.system_body.contains(agents::prompt::NATIVE_IDENTITY));
        // The runtime snapshot never leaks into the system body.
        assert!(!sys_native.contains(agents::prompt::RUNTIME_CONTEXT_HEADER));
    }

    #[test]
    fn wire_history_breakdown_covers_all_three_parts() {
        let wh = build_wire_history(&[Message::user("hi")], &registry(), protocol::ToolMode::Text, "test", None, &sica_core::paths::working_dir()).unwrap();
        assert!(wh.breakdown.history >= 5, "user message priced");
        assert_eq!(wh.breakdown.tools, 0, "text protocol sends no tools array");
        assert!(wh.envelope != 0);
    }

    /// The point of port plan 2.1–2.3: what a turn sent is a prefix of what
    /// the next turn sends, plan-mode switch included, so the server's
    /// prompt cache covers everything already sent.
    /// Port plan 3.2: a vanished folder falls back to the original, once,
    /// with dsh's notice; with both gone the turn is refused.
    #[test]
    fn a_vanished_folder_falls_back_to_the_original() {
        let root = std::env::temp_dir().join(format!("sica-cwd-{}", std::process::id()));
        let original = root.join("original");
        let moved = root.join("moved");
        std::fs::create_dir_all(&original).unwrap();
        let mut log = SessionLog::new_in(1, "t", Some(original.clone()));
        log.append(EventKind::WorkingDirChanged { cwd: moved.clone(), previous: Some(original.clone()) });
        assert_eq!(log.cwd(), Some(moved.clone()));

        assert_eq!(recover_cwd(&mut log), Ok(true));
        assert_eq!(log.cwd(), Some(original.clone()));
        let notice = log.events.iter().rev().find_map(|e| match &e.kind {
            EventKind::ContextInjected { source: ContextSource::ToolNotice, content, .. } => Some(content.clone()),
            _ => None,
        });
        assert_eq!(
            notice.unwrap(),
            format!(
                "The working directory {} is unavailable. The working directory is now {}.",
                moved.display(),
                original.display()
            )
        );
        assert_eq!(recover_cwd(&mut log), Ok(false), "said once");

        std::fs::remove_dir_all(&root).unwrap();
        assert!(recover_cwd(&mut log).is_err(), "both gone");
    }

    #[test]
    fn each_request_begins_with_the_previous_one() {
        let mut log = SessionLog::new(1, "t");
        let mut sent: Vec<Vec<ChatMessage>> = Vec::new();
        for (turn, plan) in [(1, false), (2, true), (3, false), (4, false)] {
            // What `start_turn` does, then the reply.
            append_runtime_context(&mut log, "m", PermissionMode::WorkspaceWrite);
            reconcile_plan_context(&mut log, plan);
            log.append(EventKind::UserMessage {
                surface: SurfaceOp::Append,
                content: format!("question {turn}"),
                images: Vec::new(),
            });
            let messages: Vec<Message> = log.derive_surface().into_iter().map(|e| e.message).collect();
            let wh = build_wire_history(
                &messages, &registry(), protocol::ToolMode::Text, "m", None, &sica_core::paths::working_dir(),
            )
            .unwrap();
            sent.push(wh.messages);
            log.append(EventKind::AssistantMessage {
                surface: SurfaceOp::Append,
                content: format!("answer {turn}"),
                reasoning: None,
                tool_calls: None,
            });
        }
        let text = |m: &ChatMessage| (m.role.clone(), m.content.text());
        for pair in sent.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            assert!(after.len() > before.len());
            for (i, m) in before.iter().enumerate() {
                assert_eq!(text(m), text(&after[i]), "message {i} changed between turns");
            }
        }
    }

    /// Port plan 2.4: an open list unchanged for the interval is put back
    /// once; the reminder restarts the count, and so does a write.
    #[test]
    fn a_stale_open_todo_list_is_reminded_once_per_interval() {
        use protocol::{TodoItem, TodoStatus};
        let mut log = SessionLog::new(1, "t");
        let reply = |log: &mut SessionLog| {
            log.append(EventKind::AssistantMessage {
                surface: SurfaceOp::Append,
                content: "working".into(),
                reasoning: None,
                tool_calls: None,
            });
        };
        let item = |c: &str, s: TodoStatus| TodoItem { content: c.into(), status: s };
        log.append(EventKind::TodoWrite {
            items: vec![item("read", TodoStatus::Completed), item("fix", TodoStatus::InProgress)],
        });
        for _ in 0..agents::control::TODO_REMINDER_AFTER - 1 {
            reply(&mut log);
        }
        assert!(!remind_stale_todos(&mut log), "one message short");
        reply(&mut log);
        assert!(remind_stale_todos(&mut log));
        assert!(!remind_stale_todos(&mut log), "the reminder restarts the count");
        let text = log.derive_surface().last().unwrap().message.content.clone();
        assert!(text.starts_with(agents::control::TODO_REMINDER_GUIDANCE));
        assert!(text.contains("2. [in_progress] \"fix\""), "{text}");

        // A finished list is never reminded, however long it sat.
        log.append(EventKind::TodoWrite { items: vec![item("fix", TodoStatus::Completed)] });
        for _ in 0..agents::control::TODO_REMINDER_AFTER * 2 {
            reply(&mut log);
        }
        assert!(!remind_stale_todos(&mut log));
        assert!(!reattach_todos(&mut log), "nothing open to re-attach");

        // Long-session plan A3: an open list comes back after a compaction.
        log.append(EventKind::TodoWrite { items: vec![item("ship", TodoStatus::Pending)] });
        assert!(reattach_todos(&mut log));
        let text = log.derive_surface().last().unwrap().message.content.clone();
        assert!(text.starts_with(agents::control::TODO_REATTACH_HEADER), "{text}");
    }

    /// Port plan 2.1: unchanged facts append nothing; a change appends,
    /// with the later header, and never rewrites the earlier snapshot.
    #[test]
    fn runtime_snapshot_appends_only_on_change() {
        let mut log = SessionLog::new(1, "t");
        assert!(append_runtime_context(&mut log, "test-model", PermissionMode::WorkspaceWrite));
        let first = log.last_seq();
        log.append(EventKind::UserMessage {
            surface: SurfaceOp::Append,
            content: "hi".into(),
            images: Vec::new(),
        });
        assert!(
            !append_runtime_context(&mut log, "test-model", PermissionMode::WorkspaceWrite),
            "nothing changed and the clock is fresh"
        );
        assert!(append_runtime_context(&mut log, "other-model", PermissionMode::WorkspaceWrite));
        let entries = log.derive_surface();
        let snaps: Vec<_> = entries
            .iter()
            .filter(|e| matches!(e.context, Some(ContextSource::RuntimeContext)))
            .collect();
        assert_eq!(snaps.len(), 2, "the earlier snapshot stays where it was");
        assert_eq!(snaps[0].seq, first);
        assert!(snaps[0].message.content.starts_with(agents::prompt::RUNTIME_CONTEXT_HEADER));
        assert!(snaps[1].message.content.starts_with(agents::prompt::RUNTIME_CONTEXT_LATER));
        assert!(snaps[1].message.content.contains("Model: other-model"));
        assert!(
            snaps[1].message.content.contains(
                "[model changed: assistant turns above this point were generated by test-model; \
                 the session continues with other-model]"
            ),
            "{}",
            snaps[1].message.content
        );
        assert!(snaps[1].message.content.contains("Current working directory: \""));
        assert_eq!(entries.last().unwrap().seq, snaps[1].seq, "appended at the tail");
    }

    /// The clock alone appends a snapshot once it is ten minutes old.
    #[test]
    fn a_stale_clock_appends_a_fresh_snapshot() {
        let mut log = SessionLog::new(1, "t");
        append_runtime_context(&mut log, "m", PermissionMode::WorkspaceWrite);
        let last = log.events.len() - 1;
        log.events[last].ts -= agents::prompt::CLOCK_REFRESH_MS + 1;
        assert!(append_runtime_context(&mut log, "m", PermissionMode::WorkspaceWrite));
    }

    /// Port plan 2.3: the policy lands once, a switch appends a status
    /// line, and the system prompt is never involved.
    #[test]
    fn plan_mode_appends_its_policy_once_and_a_status_per_switch() {
        use agents::prompt::{PLAN_ACTIVE, PLAN_INACTIVE};
        let mut log = SessionLog::new(1, "t");
        assert!(!reconcile_plan_context(&mut log, false), "never in plan mode: nothing");
        assert!(reconcile_plan_context(&mut log, true));
        assert!(!reconcile_plan_context(&mut log, true), "no change, no row");
        assert!(reconcile_plan_context(&mut log, false));
        assert!(reconcile_plan_context(&mut log, true));
        let rows: Vec<(ContextSource, String)> = log
            .derive_surface()
            .iter()
            .filter_map(|e| e.context.clone().map(|c| (c, e.message.content.clone())))
            .collect();
        let kinds: Vec<&ContextSource> = rows.iter().map(|(c, _)| c).collect();
        assert_eq!(
            kinds,
            vec![
                &ContextSource::PlanPolicy,
                &ContextSource::PlanStatus,
                &ContextSource::PlanStatus,
                &ContextSource::PlanStatus,
            ]
        );
        assert!(rows[0].1.starts_with(agents::prompt::PLAN_POLICY_INTRO));
        assert!(rows[1].1.contains(PLAN_ACTIVE));
        assert!(rows[2].1.contains(PLAN_INACTIVE));
        assert!(rows[3].1.contains(PLAN_ACTIVE));
    }

    #[test]
    fn runtime_snapshot_after_compaction_appends_fresh() {
        let mut log = SessionLog::new(1, "t");
        append_runtime_context(&mut log, "m", PermissionMode::WorkspaceWrite); // seq 2
        log.append(EventKind::UserMessage { surface: SurfaceOp::Append, content: "u1".into(), images: Vec::new() });
        log.append(EventKind::AssistantMessage { surface: SurfaceOp::Append, content: "a1".into(), reasoning: None, tool_calls: None });
        // Compaction shadows the snapshot along with the early messages.
        let entries = log.derive_surface();
        log.append(EventKind::CompactionSummary {
            surface: SurfaceOp::Replace { start_seq: entries[0].seq, end_seq: entries.last().unwrap().seq },
            content: agents::compact::summary_message("S"),
            summary: "S".into(),
            folded: 3,
            before_tokens: 0,
            after_tokens: 0,
        });
        append_runtime_context(&mut log, "m", PermissionMode::WorkspaceWrite);
        let after = log.derive_surface();
        let snaps: Vec<_> = after
            .iter()
            .filter(|e| matches!(e.context, Some(ContextSource::RuntimeContext)))
            .collect();
        assert_eq!(snaps.len(), 1);
        // Appended fresh (newest entry), not resurrected at the dead span.
        assert_eq!(after.last().unwrap().seq, snaps[0].seq);
    }

    /// The Replace fold must produce exactly what the old in-place splice
    /// (`summary + messages[split..]`) produced.
    #[test]
    fn compaction_replace_matches_legacy_splice() {
        let mut log = SessionLog::new(1, "t");
        let texts = ["a", "b", "c", "d", "e", "f"];
        for (i, t) in texts.iter().enumerate() {
            if i % 2 == 0 {
                log.append(EventKind::UserMessage {
                    surface: SurfaceOp::Append,
                    content: (*t).into(),
                    images: Vec::new(),
                });
            } else {
                log.append(EventKind::AssistantMessage {
                    surface: SurfaceOp::Append,
                    content: (*t).into(),
                    reasoning: None,
                    tool_calls: None,
                });
            }
        }
        let entries = log.derive_surface();
        let snapshot: Vec<Message> = entries.iter().map(|e| e.message.clone()).collect();
        let split = 4;
        let content = agents::compact::summary_message("S");
        let mut legacy = vec![Message::system(content.clone())];
        legacy.extend_from_slice(&snapshot[split..]);

        log.append(EventKind::CompactionSummary {
            surface: SurfaceOp::Replace { start_seq: entries[0].seq, end_seq: entries[split - 1].seq },
            content,
            summary: "S".into(),
            folded: split as u32,
            before_tokens: 0,
            after_tokens: 0,
        });
        let events: &[SessionEvent] = &log.events;
        assert_eq!(derive_messages(events), legacy);
    }

    fn tool_pair(log: &mut SessionLog, skill: &str, summary: &str) {
        let call_seq = log.append(EventKind::ToolCall {
            name: skill.into(),
            args_preview: format!("{skill} 'x'"),
            expectation: String::new(),
            call_id: None,
            args_json: None,
        });
        log.append(EventKind::ToolResult {
            surface: SurfaceOp::Append,
            call_seq,
            skill: skill.into(),
            tool_call_id: None,
            ok: true,
            summary: summary.into(),
            trusted: false,
            pruned: false,
        });
    }

    #[tokio::test]
    async fn pruner_replaces_old_big_results_and_leaves_the_tail() {
        let mut log = SessionLog::new(1, "t");
        let big = "b".repeat(agents::compact::PRUNE_THRESHOLD + 100);
        log.append(EventKind::UserMessage { surface: SurfaceOp::Append, content: "u1".into(), images: Vec::new() });
        log.append(EventKind::AssistantMessage { surface: SurfaceOp::Append, content: "a1".into(), reasoning: None, tool_calls: None });
        tool_pair(&mut log, "run-cli", &big);
        tool_pair(&mut log, "read-file", "small");
        log.append(EventKind::AssistantMessage { surface: SurfaceOp::Append, content: "a2".into(), reasoning: None, tool_calls: None });
        log.append(EventKind::UserMessage { surface: SurfaceOp::Append, content: "u2".into(), images: Vec::new() });
        log.append(EventKind::AssistantMessage { surface: SurfaceOp::Append, content: "a3".into(), reasoning: None, tool_calls: None });
        tool_pair(&mut log, "run-cli", &big); // in the tail: must survive
        let entries = log.derive_surface();
        let last_seq = log.last_seq();
        let n = entries.len();

        let sessions: Sessions = Arc::new(Mutex::new(HashMap::from([(1u64, log)])));
        // Tail = the last two entries (a3 + the recent big result).
        let pruned = prune_tool_results(&sessions, 1, &entries, Some(n - 2), last_seq).await;
        assert_eq!(pruned, 1);

        let g = sessions.lock().await;
        let after = g[&1].derive_surface();
        assert_eq!(after.len(), n, "pruning replaces, never removes");
        let old = after.iter().find(|e| e.tool.as_ref().is_some_and(|t| t.pruned)).unwrap();
        assert!(old.tool.as_ref().unwrap().summary.len() <= agents::compact::PRUNE_THRESHOLD);
        assert_eq!(old.tool.as_ref().unwrap().name, "run-cli");
        assert!(!old.tool.as_ref().unwrap().trusted, "trust flag carries over");
        let recent = after.last().unwrap().tool.as_ref().unwrap();
        assert!(!recent.pruned);
        assert_eq!(recent.summary.len(), big.len());
        // Idempotent: a second pass finds nothing.
        drop(g);
        let entries = sessions.lock().await[&1].derive_surface();
        let last_seq = sessions.lock().await[&1].last_seq();
        assert_eq!(prune_tool_results(&sessions, 1, &entries, Some(n - 2), last_seq).await, 0);
    }

    #[tokio::test]
    async fn pruner_backs_off_when_the_log_moved() {
        let mut log = SessionLog::new(1, "t");
        let big = "b".repeat(agents::compact::PRUNE_THRESHOLD + 1);
        tool_pair(&mut log, "run-cli", &big);
        log.append(EventKind::UserMessage { surface: SurfaceOp::Append, content: "u".into(), images: Vec::new() });
        log.append(EventKind::AssistantMessage { surface: SurfaceOp::Append, content: "a".into(), reasoning: None, tool_calls: None });
        let entries = log.derive_surface();
        let stale_seq = log.last_seq() - 1;
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::from([(1u64, log)])));
        assert_eq!(prune_tool_results(&sessions, 1, &entries, Some(1), stale_seq).await, 0);
    }

    // ---- Wave 3 control plane ----

    struct Capture(std::sync::Mutex<Vec<Event>>);
    impl EventSink for Capture {
        fn emit(&self, ev: Event) {
            self.0.lock().unwrap().push(ev);
        }
    }

    fn control() -> (ControlState, Sessions, Arc<Capture>) {
        control_as(TurnSource::Human)
    }

    /// A control plane whose turn was opened by `source` — the goal skills'
    /// authority check reads exactly that.
    fn control_as(source: TurnSource) -> (ControlState, Sessions, Arc<Capture>) {
        let cap = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        let cs = ControlState {
            events: cap.clone(),
            failure_sink: None,
            permissions: Arc::new(Mutex::new(HashMap::new())),
            plans: Arc::new(Mutex::new(HashMap::new())),
            repeat: Arc::new(Mutex::new(HashMap::new())),
            read_seen: Arc::new(Mutex::new(HashMap::new())),
            brokers: Arc::new(BrokerSet::new()),
            goals: Arc::new(Mutex::new(HashMap::new())),
            arm_set: Arc::new(Mutex::new(HashSet::new())),
            auto_cont: Arc::new(Mutex::new(HashMap::new())),
            next_goal: Arc::new(AtomicU64::new(1)),
            turn_source: source,
            hooks: Arc::new(crate::hooks::HookConfig::default()),
            runs: Arc::new(NoRuns),
            children: Arc::new(child_bridge(sessions.clone(), cap.clone())),
            schedules: Arc::new(Mutex::new(HashMap::new())),
            tasks: Arc::new(agents::tasks::Store::at(scratch_store("control-tasks"))),
            approval_never: Arc::new(Mutex::new(HashSet::new())),
            memory: Arc::new(agents::long_term::Store::at(scratch_store("control"))),
            llm_opts: Arc::new(Mutex::new(LlmOptions::default())),
        };
        (cs, sessions, cap)
    }

    fn child_bridge(sessions: Sessions, events: Arc<dyn EventSink>) -> ChildBridge {
        ChildBridge {
            sessions,
            events,
            next_id: Arc::new(AtomicU64::new(900)),
            next_turn: Arc::new(AtomicU64::new(1)),
            crew: Arc::default(),
            hub: None,
        }
    }

    fn child_start(parent: u64, name: Option<&str>, inherits: bool) -> agents::subagent::ChildStart {
        agents::subagent::ChildStart {
            parent,
            call_seq: 7,
            name: name.map(str::to_string),
            task: "Count the crates\nand say how".into(),
            message: "Agent lead sent a message: count".into(),
            system: "You are a delegated agent".into(),
            inherits,
            shared: false,
        }
    }

    /// Port plan 4.1: a child is a session with a name of its own under its
    /// parent, its task is an agent's message rather than a person's, and
    /// its turn closes.
    #[tokio::test]
    async fn a_child_gets_its_own_session_under_a_unique_name() {
        use agents::subagent::ChildSessions as _;
        // Ids far from any real session: deleting one removes its file.
        const PARENT: u64 = 990_301;
        let (hub, _rx) = hub();
        let cap = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let mut bridge = child_bridge(hub.sessions.clone(), cap.clone());
        bridge.next_id = Arc::new(AtomicU64::new(990_310));
        hub.sessions.lock().await.insert(PARENT, SessionLog::new(PARENT, "Parent"));

        let (a, turn, name) = bridge.open(child_start(PARENT, None, false)).await.unwrap();
        assert_eq!(name, "agent-1");
        let (b, _, name) = bridge.open(child_start(PARENT, None, false)).await.unwrap();
        assert_eq!(name, "agent-2");
        let refused = bridge.open(child_start(PARENT, Some("agent-1"), false)).await.unwrap_err();
        assert!(refused.contains("already exists"), "{refused}");
        bridge.finish(a, turn, "stop", 2).await;
        assert!(cap.0.lock().unwrap().iter().any(|e| matches!(
            e,
            Event::ChildSessionChanged { session_id, parent: PARENT, running: false, ok: true } if *session_id == a
        )));

        {
            let g = hub.sessions.lock().await;
            let log = &g[&a];
            assert_eq!(log.title(), "agent-1: Count the crates");
            assert_eq!(log.delegated_from(), Some((PARENT, "agent-1", 7)));
            assert_eq!(log.user_message_count(), 0, "no person wrote the task");
            assert!(log.derive_messages().iter().any(|m| m.content.contains("Agent lead sent")));
            assert!(matches!(log.events.last().unwrap().kind, EventKind::TurnEnd { .. }));
        }
        let list = hub.list_sessions().await;
        let row = list.iter().find(|s| s.id == a).unwrap();
        assert_eq!(row.child_of.as_ref().map(|c| (c.session_id, c.call_seq)), Some((PARENT, 7)));
        assert!(hub.session_facts().await.iter().all(|f| f.id == PARENT), "a child joins no workspace");
        assert!(hub.read_only_reason(a).await.unwrap().contains("agent-1"));
        assert!(hub.read_only_reason(PARENT).await.is_none());

        // Children leave with their parent, both ways a parent can leave.
        hub.archive_session(PARENT, false).await.unwrap();
        assert!(hub.list_sessions().await.is_empty());
        hub.delete_session(PARENT).await;
        let g = hub.sessions.lock().await;
        assert!(!g.contains_key(&a) && !g.contains_key(&b));
    }

    /// Port plan 4.2: a finished agent is continued on its own prompt and
    /// its own conversation, under the same name.
    #[tokio::test]
    async fn a_finished_child_is_continued_from_its_log() {
        use agents::subagent::ChildSessions as _;
        const PARENT: u64 = 990_303;
        let (hub, _rx) = hub();
        let cap = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let mut bridge = child_bridge(hub.sessions.clone(), cap);
        bridge.next_id = Arc::new(AtomicU64::new(990_330));
        hub.sessions.lock().await.insert(PARENT, SessionLog::new(PARENT, "Parent"));
        let (id, turn, _) = bridge.open(child_start(PARENT, Some("scout"), false)).await.unwrap();
        bridge
            .append(id, EventKind::AssistantMessage {
                surface: SurfaceOp::Append,
                content: "eleven crates".into(),
                reasoning: None,
                tool_calls: None,
            })
            .await;
        bridge.finish(id, turn, "stop", 0).await;

        assert_eq!(bridge.list(PARENT).await, [("scout".into(), "Count the crates".to_string())]);
        let past = bridge.resume(PARENT, "scout", "And the tests?".into()).await.unwrap();
        assert_eq!((past.session_id, past.system.as_str()), (id, "You are a delegated agent"));
        assert!(past.turn_id > turn && !past.shared);
        let last = past.messages.last().unwrap();
        assert!(serde_json::to_string(last).unwrap().contains("And the tests?"));
        assert!(serde_json::to_string(&past.messages).unwrap().contains("eleven crates"));
        assert!(bridge.resume(PARENT, "nobody", "hi".into()).await.is_err());
        hub.delete_session(PARENT).await;
    }

    /// Port plan 4.4: the board lives in the root's log, an agent is judged
    /// by its own, and a deleted task's id is not given again.
    #[tokio::test]
    async fn the_board_is_the_roots_and_evidence_is_the_agents() {
        use agents::board::{create, update, Fields};
        use agents::subagent::ChildSessions as _;
        const PARENT: u64 = 990_304;
        let (hub, _rx) = hub();
        let cap = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let mut bridge = child_bridge(hub.sessions.clone(), cap);
        bridge.next_id = Arc::new(AtomicU64::new(990_340));
        hub.sessions.lock().await.insert(PARENT, SessionLog::new(PARENT, "Parent"));
        let (child, ..) = bridge.open(child_start(PARENT, Some("scout"), false)).await.unwrap();
        let named = |subject: &str| Fields {
            subject: Some(subject.into()),
            description: Some("d".into()),
            ..Default::default()
        };
        for subject in ["a", "b"] {
            let fields = named(subject);
            bridge
                .change_board(PARENT, "lead", None, Box::new(move |t, id, _| create(t, id, fields)))
                .await
                .unwrap();
        }
        let act = |id: u32, rev: u32, action: &'static str| -> agents::subagent::BoardChange {
            Box::new(move |t, _, who| update(t, id, rev, action, Fields::default(), who))
        };
        bridge.change_board(PARENT, "scout", Some(1), act(1, 1, "claim")).await.unwrap();
        bridge
            .append(child, EventKind::ToolResult {
                surface: SurfaceOp::Append,
                call_seq: 0,
                skill: "grep".into(),
                tool_call_id: None,
                ok: true,
                summary: "found".into(),
                trusted: true,
                pruned: false,
            })
            .await;
        let (done, _) =
            bridge.change_board(PARENT, "scout", Some(1), act(1, 2, "complete")).await.unwrap();
        assert!(!done.unverified, "its own log shows the work");
        bridge.change_board(PARENT, "lead", Some(2), act(2, 1, "claim")).await.unwrap();
        let (done, _) =
            bridge.change_board(PARENT, "lead", Some(2), act(2, 2, "complete")).await.unwrap();
        assert!(done.unverified, "the lead did nothing for this one");

        let (_, left) =
            bridge.change_board(PARENT, "lead", Some(2), act(2, 3, "delete")).await.unwrap();
        assert_eq!(left.iter().map(|t| t.id).collect::<Vec<_>>(), [1]);
        let fields = named("c");
        let (c, _) = bridge
            .change_board(PARENT, "lead", None, Box::new(move |t, id, _| create(t, id, fields)))
            .await
            .unwrap();
        assert_eq!(c.id, 3);
        hub.delete_session(PARENT).await;
    }

    /// D1: a notice starts a turn only in a session that ended its own turn
    /// and has auto-continues left; a busy, stopped or spent one keeps it
    /// waiting. Two notices at once start one turn.
    #[tokio::test]
    async fn a_notice_wakes_only_a_session_that_ended_its_own_turn() {
        async fn wakes(finish: &str, prepare: impl AsyncFnOnce(&ChatHub)) -> bool {
            let (hub, _rx) = hub();
            let mut log = SessionLog::new(5, "s");
            log.append(EventKind::TurnEnd { turn_id: 1, finish_reason: finish.into(), hops: 1 });
            hub.sessions.lock().await.insert(5, log);
            prepare(&hub).await;
            let notice = Inbound::Inject {
                content: "done".into(),
                source: ContextSource::JobNotice,
                wake: true,
            };
            hub.inbox.push(5, notice).await;
            tokio::join!(hub.wake_if_idle(5), hub.wake_if_idle(5));
            // Charged means started; with no model connected the turn
            // itself gives its slot back at once.
            let opened = hub.auto_cont.lock().await.get(&5).map(|s| s.opened).unwrap_or(0);
            assert!(hub.inbox.has_wake(5).await, "the notice waits for the turn to read it");
            opened == 1
        }
        assert!(wakes("done", async |_| {}).await);
        assert!(!wakes("interrupted", async |_| {}).await);
        assert!(
            !wakes("done", async |hub| {
                hub.active_turns.lock().await.insert(5, (1, CancellationToken::new()));
            })
            .await,
            "a running turn reads it at its next step"
        );
        assert!(
            !wakes("done", async |hub| {
                let spent = verdict::Spent { opened: 0, stalled: verdict::MAX_STALLED_CONTINUES };
                hub.auto_cont.lock().await.insert(5, spent);
            })
            .await
        );
        assert!(
            !wakes("done", async |hub| {
                hub.sessions.lock().await.get_mut(&5).unwrap().append(EventKind::SessionArchived);
            })
            .await
        );
    }

    /// A forked child starts from the parent's completed turns, but not
    /// from its reminders: a reload would fire each of them twice.
    #[tokio::test]
    async fn a_forked_child_inherits_the_turns_but_not_the_reminders() {
        use agents::subagent::ChildSessions as _;
        const PARENT: u64 = 990_302;
        let (hub, _rx) = hub();
        let cap = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let mut bridge = child_bridge(hub.sessions.clone(), cap);
        bridge.next_id = Arc::new(AtomicU64::new(990_320));
        let mut parent = SessionLog::new(PARENT, "Parent");
        let user = |text: &str| EventKind::UserMessage {
            surface: SurfaceOp::Append,
            content: text.into(),
            images: Vec::new(),
        };
        parent.append(user("the earlier question"));
        parent.append(EventKind::Schedule {
            id: "r-1".into(),
            op: "create".into(),
            prompt: Some("remind me".into()),
            rule: Some("at".into()),
            fire_at: Some(4_000_000_000),
            after_seconds: None,
            every_seconds: None,
            accepted_at: None,
        });
        parent.append(EventKind::TurnEnd { turn_id: 1, finish_reason: "stop".into(), hops: 1 });
        parent.append(user("the turn still running"));
        assert_eq!(sica_core::project::schedules(&parent.events).len(), 1);
        hub.sessions.lock().await.insert(PARENT, parent);

        let (id, ..) = bridge.open(child_start(PARENT, Some("scout"), true)).await.unwrap();
        {
            let g = hub.sessions.lock().await;
            let text: String = g[&id].derive_messages().iter().map(|m| m.content.clone()).collect();
            assert!(text.contains("the earlier question"));
            assert!(!text.contains("still running"), "the in-flight turn does not cross");
            assert!(sica_core::project::schedules(&g[&id].events).is_empty());
        }
        hub.delete_session(PARENT).await;
    }

    /// A long-term store of the test's own, so no run touches the real one.
    fn scratch_store(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sica-chat-memory-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("long-term.json")
    }

    /// A notifier that drops every edge — these tests drive the control
    /// state directly and have no session log behind them.
    struct NoRuns;
    impl agents::subagent::RunNotifier for NoRuns {
        fn edge(&self, _session_id: u64, _edge: agents::subagent::RunEdge) {}
    }

    /// The four rows, and the tree they fold back into. This is the whole
    /// contract between `agents::workflow` and the log: the run's shape
    /// survives a reload because it was written down as it happened.
    #[tokio::test]
    async fn a_run_becomes_four_durable_rows_and_folds_back() {
        use agents::subagent::{RunEdge, RunNotifier};
        use sica_core::event::RunState;

        let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
        with_log(&sessions, 1).await;
        let cap = Arc::new(Capture(std::sync::Mutex::new(Vec::new())));
        let bridge = WorkflowBridge::new(sessions.clone(), cap.clone());

        let edge = |member: Option<(u64, &str)>, state| RunEdge {
            run_id: 9,
            call_seq: 5,
            phase: member.map(|_| "Review".to_string()),
            member: member.map(|(_, l)| l.to_string()),
            member_id: member.map(|(id, _)| id),
            state,
        };
        bridge.edge(1, edge(None, RunState::Started));
        bridge.edge(1, edge(Some((1, "review:bugs")), RunState::Started));
        bridge.edge(1, edge(Some((1, "review:bugs")), RunState::Done));
        bridge.edge(1, edge(None, RunState::Done));
        // Each edge is appended from its own task; let them land.
        for _ in 0..40 {
            tokio::task::yield_now().await;
            if sessions.lock().await[&1]
                .events
                .iter()
                .filter(|e| matches!(e.kind, EventKind::WorkflowRun { .. }))
                .count()
                == 4
            {
                break;
            }
        }

        let log = sessions.lock().await;
        let rows: Vec<&sica_core::event::SessionEvent> = log[&1]
            .events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::WorkflowRun { .. }))
            .collect();
        assert_eq!(rows.len(), 4, "run start, member start, member end, run end");
        // None of them is a surface event: a workflow's children are
        // deliberately absent from the model's history.
        assert!(rows.iter().all(|e| e.kind.surface().is_none()));

        let runs = sica_core::project::workflow_runs(&log[&1].events);
        assert_eq!(runs.len(), 1);
        let dump = run_dump(runs.into_iter().next().unwrap());
        assert_eq!(dump.call_seq, 5, "the row it belongs to");
        assert_eq!(dump.state, "done");
        assert!(!dump.open);
        assert_eq!(dump.phases.len(), 1);
        assert_eq!(dump.phases[0].title, "Review");
        assert_eq!(dump.phases[0].members[0].state, "done");
    }
    async fn with_log(sessions: &Sessions, id: u64) {
        sessions.lock().await.insert(id, SessionLog::new(id, default_title(id)));
    }

    #[test]
    fn control_state_restores_latest_events() {
        let mut log = SessionLog::new(1, "t");
        log.append(EventKind::PermissionMode { mode: PermissionMode::ReadOnly });
        log.append(EventKind::PlanMode { active: true });
        log.append(EventKind::PermissionMode { mode: PermissionMode::DangerFullAccess });
        log.append(EventKind::PlanMode { active: false });
        log.append(EventKind::PlanMode { active: true });
        let (mode, plan, agent, goal) = control_state(&log);
        assert!(agent.is_none());
        assert_eq!(mode, PermissionMode::DangerFullAccess);
        assert!(plan);
        assert!(goal.is_none());
    }

    #[test]
    fn control_state_restores_the_latest_goal_snapshot() {
        let mut log = SessionLog::new(1, "t");
        let snapshot = |rev: u32, rounds: u32, phase| EventKind::GoalChange {
            goal_id: 7,
            revision: rev,
            objective: "ship it".into(),
            phase,
            rounds_started: rounds,
            max_rounds: 8,
            blocker: None,
        };
        log.append(snapshot(1, 0, protocol::GoalPhase::Active));
        log.append(snapshot(2, 1, protocol::GoalPhase::Active));
        log.append(snapshot(3, 1, protocol::GoalPhase::Paused));
        let (_, _, _, goal) = control_state(&log).clone();
        let goal = goal.expect("goal restored");
        assert_eq!((goal.id, goal.revision, goal.rounds_started), (7, 3, 1));
        assert_eq!(goal.phase, protocol::GoalPhase::Paused);
    }

    #[tokio::test]
    async fn todo_write_control_validates_and_emits() {
        let (cs, sessions, cap) = control();
        with_log(&sessions, 1).await;
        let cancel = CancellationToken::new();
        let args = serde_json::json!({"items": "[{\"content\": \"a\", \"status\": \"pending\"}]"});
        let (out, conclude) = cs
            .handle_control(&sessions, "todo-write", &args, "todo-write", "", 1, 0, &cancel)
            .await;
        assert!(out.ok, "{}", out.summary);
        assert!(!conclude);
        assert!(out.summary.contains("1 items"));
        let evs = cap.0.lock().unwrap();
        assert!(evs.iter().any(|e| matches!(e, Event::TodosChanged { session_id: 1, .. })));
        assert!(evs.iter().any(|e| matches!(e, Event::ToolCallFinished { ok: true, .. })));
        drop(evs);
        let bad = serde_json::json!({"items": "[{\"content\": \"\", \"status\": \"pending\"}]"});
        let (out, _) = cs.handle_control(&sessions, "todo-write", &bad, "", "", 1, 0, &cancel).await;
        assert!(!out.ok);
        // An empty list clears it (port plan 2.4).
        let clear = serde_json::json!({"items": "[]"});
        let (out, _) = cs.handle_control(&sessions, "todo-write", &clear, "", "", 1, 0, &cancel).await;
        assert!(out.ok, "{}", out.summary);
        let g = sessions.lock().await;
        let todos = g[&1].events.iter().filter(|e| matches!(e.kind, EventKind::TodoWrite { .. })).count();
        assert_eq!(todos, 2);
    }

    /// `set-dialect` (v34): the model's switch changes the live options the
    /// next hop builds its prompt from, and tells the frontend so the
    /// provider file can keep it.
    #[tokio::test]
    async fn set_dialect_changes_the_live_options_and_reports_it() {
        let (cs, sessions, cap) = control();
        with_log(&sessions, 1).await;
        let cancel = CancellationToken::new();
        let name = agents::dialect::SET_DIALECT_NAME;

        let bad = serde_json::json!({"dialect": "yaml"});
        let (out, conclude) = cs.handle_control(&sessions, name, &bad, "", "", 1, 0, &cancel).await;
        assert!(!out.ok && !conclude, "{}", out.summary);
        assert!(out.summary.contains("`hermes`"), "{}", out.summary);
        assert_eq!(cs.llm_opts.lock().await.tool_dialect, protocol::ToolDialect::Line);

        let args = serde_json::json!({"dialect": "hermes"});
        let (out, _) = cs.handle_control(&sessions, name, &args, "", "", 1, 0, &cancel).await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("<tool_call>"), "{}", out.summary);
        assert_eq!(cs.llm_opts.lock().await.tool_dialect, protocol::ToolDialect::Hermes);
        let changed = |cap: &Capture| {
            cap.0
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, Event::ToolDialectChanged { .. }))
                .count()
        };
        assert_eq!(changed(&cap), 1);

        // Asking for the format already in force succeeds and reports nothing.
        let (out, _) = cs.handle_control(&sessions, name, &args, "", "", 1, 0, &cancel).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(changed(&cap), 1);

        // Native function calling has no text format to change.
        cs.llm_opts.lock().await.tool_mode = protocol::ToolMode::Native;
        let xml = serde_json::json!({"dialect": "xml"});
        let (out, _) = cs.handle_control(&sessions, name, &xml, "", "", 1, 0, &cancel).await;
        assert!(!out.ok, "{}", out.summary);
        assert_eq!(cs.llm_opts.lock().await.tool_dialect, protocol::ToolDialect::Hermes);
    }

    /// The dialect reaches the system prompt, and the default leaves the
    /// recorded envelope options exactly as they were.
    #[test]
    fn the_dialect_shapes_the_prompt_and_only_a_non_default_one_is_in_the_envelope() {
        let cwd = sica_core::paths::working_dir();
        let build = |dialect| {
            build_wire_history_in(
                &[Message::user("hi")], &registry(), protocol::ToolMode::Text, dialect,
                "test", None, &cwd,
            )
            .unwrap()
        };
        let line = build(protocol::ToolDialect::Line);
        let xml = build(protocol::ToolDialect::Xml);
        assert!(line.system_body.contains("## Tool-call format: line"), "{}", line.system_body);
        assert!(xml.system_body.contains("## Tool-call format: xml"), "{}", xml.system_body);
        assert_ne!(line.envelope, xml.envelope, "a switch re-anchors the meter");

        let mut opts = LlmOptions::default();
        assert!(!envelope_options_json("m", &opts, 8192).contains("tool_dialect"));
        opts.tool_dialect = protocol::ToolDialect::Xml;
        assert!(envelope_options_json("m", &opts, 8192).contains("\"tool_dialect\":\"xml\""));
        opts.tool_mode = protocol::ToolMode::Native;
        assert!(!envelope_options_json("m", &opts, 8192).contains("tool_dialect"));
    }

    // ---- Memory (v32) ----

    async fn memory_call(
        cs: &ControlState,
        sessions: &Sessions,
        name: &str,
        args: serde_json::Value,
        session_id: u64,
    ) -> agents::SkillOutcome {
        let cancel = CancellationToken::new();
        cs.handle_control(sessions, name, &args, name, "", session_id, 0, &cancel).await.0
    }

    #[tokio::test]
    async fn remember_saves_long_term_by_scope_and_refuses_repeats() {
        let (cs, sessions, cap) = control();
        with_log(&sessions, 1).await;
        let global = serde_json::json!({"fact": "The user prefers PowerShell", "scope": "global"});
        let out = memory_call(&cs, &sessions, "remember", global, 1).await;
        assert!(out.ok && out.summary.contains("remembered (global)"), "{}", out.summary);
        // No scope is this project — the session's own folder.
        let out = memory_call(&cs, &sessions, "remember", serde_json::json!({"fact": "Build with run.ps1"}), 1).await;
        assert!(out.ok && out.summary.contains("remembered (project)"), "{}", out.summary);
        let again = serde_json::json!({"fact": "the user prefers powershell!", "scope": "user"});
        let out = memory_call(&cs, &sessions, "remember", again, 1).await;
        assert!(out.ok && out.summary.starts_with("already remembered as [m-"), "{}", out.summary);

        let all = cs.memory.list();
        assert_eq!(all.len(), 2);
        let project = all.iter().find(|m| !m.is_global()).expect("the project fact");
        assert!(project.applies_to(&session_cwd(&sessions, 1).await));
        assert_eq!((project.source.as_str(), project.session), ("model", Some(1)));
        assert!(cap.0.lock().unwrap().iter().any(|e| matches!(
            e,
            Event::MemoriesChanged { memories } if memories.len() == 2
        )));

        let out = memory_call(&cs, &sessions, "remember", serde_json::json!({"fact": " "}), 1).await;
        assert!(!out.ok);
        let bad = serde_json::json!({"fact": "x", "scope": "forever"});
        assert!(!memory_call(&cs, &sessions, "remember", bad, 1).await.ok);
    }

    #[tokio::test]
    async fn remember_for_the_session_adds_a_fact_and_keeps_the_summary() {
        let (cs, sessions, cap) = control();
        with_log(&sessions, 1).await;
        append_event(&sessions, 1, EventKind::SessionMemory {
            summary: "Porting the parser".into(),
            facts: vec!["a".into()],
            through_seq: 1,
            author: "auto".into(),
        })
        .await;
        let args = serde_json::json!({"fact": "the tests live in tests/", "scope": "session"});
        let out = memory_call(&cs, &sessions, "remember", args.clone(), 1).await;
        assert!(out.ok && out.summary.contains("for this session"), "{}", out.summary);
        let dup = memory_call(&cs, &sessions, "remember", args, 1).await;
        assert!(dup.ok && dup.summary.contains("already"), "{}", dup.summary);

        let g = sessions.lock().await;
        let m = sica_core::project::session_memory(&g[&1].events).expect("a memory");
        assert_eq!(m.summary, "Porting the parser", "a note never rewrites the summary");
        assert_eq!(m.facts, vec!["a".to_string(), "the tests live in tests/".to_string()]);
        assert_eq!((m.author.as_str(), m.through_seq), ("model", 1));
        drop(g);
        assert!(cs.memory.list().is_empty(), "a session note is not a long-term memory");
        assert!(cap.0.lock().unwrap().iter().any(|e| matches!(
            e,
            Event::SessionMemoryChanged { session_id: 1, memory: Some(_) }
        )));
    }

    #[tokio::test]
    async fn recall_searches_the_other_sessions_and_is_framed_as_data() {
        let (cs, sessions, _) = control();
        with_log(&sessions, 1).await;
        with_log(&sessions, 2).await;
        for (id, summary) in [(2, "Fixed the flaky websocket reconnect."), (1, "More websocket work.")] {
            append_event(&sessions, id, EventKind::SessionMemory {
                summary: summary.into(),
                facts: vec!["backoff is 250ms".into()],
                through_seq: 1,
                author: "auto".into(),
            })
            .await;
        }
        cs.memory.add("The user deploys on Fridays", None, "user", None).unwrap();
        let out = memory_call(&cs, &sessions, "recall", serde_json::json!({"query": "websocket backoff"}), 1).await;
        assert!(out.ok);
        assert!(out.summary.contains("session 2"), "{}", out.summary);
        assert!(out.summary.contains("· backoff is 250ms"), "{}", out.summary);
        assert!(!out.summary.contains("session 1 "), "a session is never its own result: {}", out.summary);
        let out = memory_call(&cs, &sessions, "recall", serde_json::json!({"query": "deploys"}), 1).await;
        assert!(out.summary.contains("deploys on Fridays"), "{}", out.summary);
        // What earlier sessions wrote is data, like a file the model read.
        assert!(!agents::control::control_trusted("recall"));
        assert!(agents::control::control_trusted("remember"));
    }

    #[tokio::test]
    async fn forget_takes_an_id_or_a_phrase_but_only_from_this_folder() {
        let (cs, sessions, cap) = control();
        with_log(&sessions, 1).await;
        let m = cs.memory.add("The user prefers tabs", None, "user", None).unwrap().memory().clone();
        let out = memory_call(&cs, &sessions, "forget", serde_json::json!({"id": m.id}), 1).await;
        assert!(out.ok && out.summary.contains(&m.id), "{}", out.summary);
        assert!(cs.memory.list().is_empty());
        assert!(cap.0.lock().unwrap().iter().any(|e| matches!(e, Event::MemoriesChanged { memories } if memories.is_empty())));
        assert!(!memory_call(&cs, &sessions, "forget", serde_json::json!({"id": "m-nope"}), 1).await.ok);

        let elsewhere = scratch_store("elsewhere");
        let elsewhere = elsewhere.parent().unwrap();
        cs.memory.add("A fact about another project", Some(elsewhere), "user", None).unwrap();
        let out = memory_call(&cs, &sessions, "forget", serde_json::json!({"id": "another project"}), 1).await;
        assert!(!out.ok, "{}", out.summary);
        assert_eq!(cs.memory.list().len(), 1);
    }

    #[test]
    fn the_long_term_snapshot_lands_once_and_is_replaced_only_on_change() {
        let mut log = SessionLog::new(1, "t");
        assert!(!refresh_long_term(&mut log, None), "nothing to say and nothing to supersede");
        assert!(refresh_long_term(&mut log, Some("A")));
        assert!(!refresh_long_term(&mut log, Some("A")), "unchanged: no new row");
        assert!(refresh_long_term(&mut log, Some("B")));
        let snaps = |log: &SessionLog| -> Vec<String> {
            log.derive_surface()
                .into_iter()
                .filter(|e| matches!(e.context, Some(ContextSource::LongTermMemory)))
                .map(|e| e.message.content)
                .collect()
        };
        assert_eq!(snaps(&log), vec!["B".to_string()], "the new snapshot shadows the old one");
        assert!(refresh_long_term(&mut log, None), "an emptied store supersedes what was shown");
        let now = snaps(&log);
        assert_eq!(now.len(), 1);
        assert!(now[0].contains("No long-term memories apply"), "{}", now[0]);
    }

    #[test]
    fn memory_is_reattached_after_a_fold_and_only_then() {
        let mut log = SessionLog::new(1, "t");
        let u = log.append(EventKind::UserMessage {
            surface: SurfaceOp::Append,
            content: "hi".into(),
            images: Vec::new(),
        });
        log.append(EventKind::SessionMemory {
            summary: "S".into(),
            facts: vec!["F".into()],
            through_seq: u,
            author: "auto".into(),
        });
        assert!(!reattach_memory(&mut log, None), "nothing folded: the conversation is still there");

        log.append(EventKind::CompactionSummary {
            surface: SurfaceOp::Replace { start_seq: u, end_seq: u },
            content: agents::compact::summary_message("sum"),
            summary: "sum".into(),
            folded: 1,
            before_tokens: 10,
            after_tokens: 5,
        });
        assert!(reattach_memory(&mut log, Some("LT")));
        let entries = log.derive_surface();
        assert!(entries.iter().any(|e| {
            matches!(e.context, Some(ContextSource::SessionMemory)) && e.message.content.contains("Summary:\nS")
        }));
        assert!(entries.iter().any(|e| matches!(e.context, Some(ContextSource::LongTermMemory))));
        assert!(!reattach_memory(&mut log, Some("LT")), "already attached and unchanged");
    }

    #[tokio::test]
    async fn a_person_s_edit_replaces_the_memory_and_reaches_the_dump() {
        let (hub, _rx) = hub();
        let hub = hub.with_memory_store(Arc::new(agents::long_term::Store::at(scratch_store("hub"))));
        let id = hub.create_session(None).await;
        hub.set_session_memory(id, " What we did ", &["- one".into(), "one".into(), "two".into()])
            .await
            .unwrap();
        let dump = hub.dump_session(id).await.unwrap().memory.expect("the memory rides the dump");
        assert_eq!(dump.summary, "What we did");
        assert_eq!(dump.facts, vec!["one".to_string(), "two".to_string()]);
        assert_eq!(dump.author, "user");
        // Clearing it reads as no memory at all.
        hub.set_session_memory(id, "", &[]).await.unwrap();
        assert!(hub.dump_session(id).await.unwrap().memory.is_none());
        assert!(hub.set_session_memory(987_654, "x", &[]).await.is_err());

        hub.save_memory(None, "A person's fact", None).unwrap();
        assert!(hub.save_memory(None, "a person's fact", None).is_err(), "a repeat is refused");
        let id = hub.memory_dumps()[0].id.clone();
        hub.save_memory(Some(&id), "A corrected fact", None).unwrap();
        assert_eq!(hub.memory_dumps()[0].text, "A corrected fact");
        hub.delete_memory(&id).unwrap();
        assert!(hub.memory_dumps().is_empty());
    }

    #[tokio::test]
    async fn unrun_native_calls_still_get_a_result_each() {
        // `exit-plan-mode` ends the turn mid-batch. Every id the assistant
        // message carried must still be answered, or the next request
        // replays `tool_calls` with no matching `tool` messages.
        let (cs, sessions, _) = control();
        with_log(&sessions, 1).await;
        let calls = vec![
            agents::turn::NativeToolCall {
                id: "c1".into(),
                name: "read-file".into(),
                arguments: r#"{"path":"a"}"#.into(),
            },
            agents::turn::NativeToolCall {
                id: "c2".into(),
                name: "glob".into(),
                arguments: "{}".into(),
            },
        ];
        cs.answer_unrun(&sessions, 1, &calls, "not executed").await;
        let g = sessions.lock().await;
        let answered: Vec<String> = g[&1]
            .events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ToolResult { tool_call_id: Some(id), ok: false, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(answered, vec!["c1".to_string(), "c2".to_string()]);
    }

    #[tokio::test]
    async fn exit_plan_mode_rejects_outside_plan_mode() {
        let (cs, sessions, _) = control();
        with_log(&sessions, 1).await;
        let cancel = CancellationToken::new();
        let args = serde_json::json!({"plan": "# P"});
        let (out, conclude) = cs
            .handle_control(&sessions, "exit-plan-mode", &args, "", "", 1, 0, &cancel)
            .await;
        assert!(!out.ok);
        assert!(!conclude);
        assert!(out.summary.contains("outside plan mode"));
    }

    #[tokio::test]
    async fn exit_plan_mode_approve_leaves_plan_mode_and_concludes() {
        let (cs, sessions, cap) = control();
        with_log(&sessions, 1).await;
        cs.plans.lock().await.insert(1, true);
        let cancel = CancellationToken::new();
        let args = serde_json::json!({"plan": "# P"});
        let (res, _) = tokio::join!(
            cs.handle_control(&sessions, "exit-plan-mode", &args, "", "", 1, 0, &cancel),
            async {
                for _ in 0..200 {
                    if cs.brokers.answer_question(1, "Approve".into()).await {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        );
        let (out, conclude) = res;
        assert!(out.ok, "{}", out.summary);
        assert!(conclude);
        assert!(!cs.plans.lock().await.get(&1).copied().unwrap_or(true));
        let g = sessions.lock().await;
        assert!(g[&1].events.iter().any(|e| matches!(e.kind, EventKind::PlanMode { active: false })));
        let evs = cap.0.lock().unwrap();
        assert!(evs.iter().any(|e| matches!(e, Event::PlanModeChanged { session_id: 1, active: false })));
    }

    #[tokio::test]
    async fn exit_plan_mode_keep_planning_stays() {
        let (cs, sessions, _) = control();
        with_log(&sessions, 1).await;
        cs.plans.lock().await.insert(1, true);
        let cancel = CancellationToken::new();
        let args = serde_json::json!({"plan": "# P"});
        let (res, _) = tokio::join!(
            cs.handle_control(&sessions, "exit-plan-mode", &args, "", "", 1, 0, &cancel),
            async {
                for _ in 0..200 {
                    if cs.brokers.answer_question(1, "needs more detail".into()).await {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        );
        let (out, conclude) = res;
        assert!(!out.ok);
        assert!(!conclude);
        assert!(cs.plans.lock().await.get(&1).copied().unwrap_or(false));
    }

    /// A preset directory for one test, gone when it ends.
    fn preset_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sica-chat-agents-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("reviewer.md"),
            "---
name: reviewer
description: d
skills: [read-file, grep]
---
BE A REVIEWER
",
        )
        .unwrap();
        dir
    }

    /// Selecting a preset is durable, restricts the registry the turn
    /// dispatches against, and supplies the persona section — all from the
    /// one selection, so the prompt cannot advertise a hidden skill.
    #[tokio::test]
    async fn selecting_an_agent_sets_persona_and_narrows_the_registry() {
        let dir = preset_dir("select");
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut reg = SkillRegistry::new();
        reg.register(Arc::new(agents::RunCli(None)));
        reg.register(Arc::new(agents::ReadFile::new(std::path::PathBuf::from("."))));
        reg.register(Arc::new(agents::Grep::new(std::path::PathBuf::from("."))));
        let hub = ChatHub::new(tx, Arc::new(reg), None);
        let id = hub.create_session(None).await;

        let msg = hub
            .set_session_agent_in(&dir, id, Some("reviewer".into()))
            .await
            .expect("preset accepted");
        assert!(msg.contains("reviewer"), "{msg}");
        assert_eq!(hub.presets.lock().await.get(&id).cloned(), Some("reviewer".into()));

        let (skills, persona, _) = hub.effective_agent_in(&dir, id).await;
        assert_eq!(persona.as_deref(), Some("BE A REVIEWER"));
        assert!(skills.by_name.contains_key("read-file"));
        assert!(skills.by_name.contains_key("grep"));
        assert!(!skills.by_name.contains_key("run-cli"), "unlisted skills are hidden");

        // Durable, and the dump carries it to the frontend.
        let g = hub.sessions.lock().await;
        let log = g.get(&id).unwrap();
        assert!(log.events.iter().any(|e| matches!(
            &e.kind,
            EventKind::AgentPreset { name } if name.as_deref() == Some("reviewer")
        )));
        assert_eq!(control_state(log).2.as_deref(), Some("reviewer"));
        drop(g);
        assert_eq!(hub.dump_session(id).await.unwrap().agent.as_deref(), Some("reviewer"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The selection is fixed once the session has produced a reply: the
    /// persona lives in the system-prompt prefix, and swapping it would
    /// leave the earlier half of the transcript answering to rules that no
    /// longer apply.
    #[tokio::test]
    async fn the_agent_is_fixed_after_the_first_reply() {
        let dir = preset_dir("fixed");
        let (hub, _rx) = hub();
        let id = hub.create_session(None).await;
        hub.set_session_agent_in(&dir, id, Some("reviewer".into())).await.unwrap();
        {
            let mut g = hub.sessions.lock().await;
            g.get_mut(&id).unwrap().append(EventKind::AssistantMessage {
                surface:    SurfaceOp::Append,
                content:    "answered".into(),
                reasoning:  None,
                tool_calls: None,
            });
        }
        let err = hub.set_session_agent_in(&dir, id, None).await.unwrap_err();
        assert!(err.contains("fixed once"), "{err}");
        assert_eq!(hub.presets.lock().await.get(&id).cloned(), Some("reviewer".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A name with nothing behind it leaves the session exactly as it was —
    /// validation happens before any state moves.
    #[tokio::test]
    async fn an_unknown_or_unsafe_agent_is_refused_without_side_effects() {
        let dir = preset_dir("refuse");
        let (hub, _rx) = hub();
        let id = hub.create_session(None).await;
        for bad in ["ghost", "../secrets"] {
            let err = hub
                .set_session_agent_in(&dir, id, Some(bad.into()))
                .await
                .unwrap_err();
            assert!(!err.is_empty(), "{bad}");
        }
        assert!(hub.presets.lock().await.get(&id).is_none());
        let g = hub.sessions.lock().await;
        assert!(!g
            .get(&id)
            .unwrap()
            .events
            .iter()
            .any(|e| matches!(e.kind, EventKind::AgentPreset { .. })));
        drop(g);
        // A preset that vanishes under a live session degrades to the
        // default rather than failing the turn.
        hub.set_session_agent_in(&dir, id, Some("reviewer".into())).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let (skills, persona, _) = hub.effective_agent_in(&dir, id).await;
        assert!(persona.is_none());
        assert_eq!(skills.by_name.len(), hub.skills.by_name.len());
    }

    /// `/agent off` clears the selection; `/agent` with no argument reports.
    #[tokio::test]
    async fn the_agent_command_reports_and_clears() {
        let dir = preset_dir("command");
        let (hub, _rx) = hub();
        let id = hub.create_session(None).await;
        hub.set_session_agent_in(&dir, id, Some("reviewer".into())).await.unwrap();
        let (ok, text) = hub.command_agent(id, "off").await;
        assert!(ok, "{text}");
        assert!(hub.presets.lock().await.get(&id).is_none());
        let (ok, text) = hub.command_agent(id, "").await;
        assert!(ok);
        assert!(text.contains("no agent selected"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hub() -> (ChatHub, mpsc::UnboundedReceiver<Frame>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let hub = ChatHub::new(tx, Arc::new(SkillRegistry::new()), None);
        (hub, rx)
    }

    /// Port plan Wave 5: who a scheduled task waits for, what it opens, and
    /// when it is paused instead.
    #[tokio::test]
    async fn a_scheduled_task_waits_its_turn_and_opens_its_session() {
        use protocol::{TaskStatus, TaskTarget};
        let (mut hub, _rx) = hub();
        hub.tasks = Arc::new(agents::tasks::Store::at(scratch_store("deliver-tasks")));
        let make = |target| agents::tasks::NewTask {
            title: "Tickets".into(),
            prompt: "Summarise them.".into(),
            rrule: "DTSTART:20260105T090000Z\nRRULE:FREQ=DAILY".into(),
            target,
            cwd: std::env::temp_dir(),
        };
        let now = now_secs();
        let later = now + 2 * 86_400;
        let token = || (1, tokio_util::sync::CancellationToken::new());
        let free = |hub: ChatHub| async move {
            for _ in 0..200 {
                if hub.active_turns.lock().await.is_empty() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the slot was never given back");
        };

        // A new session waits for every other one.
        let t = hub.tasks.create(make(TaskTarget::NewOnce { session_id: None }), now).unwrap();
        hub.active_turns.lock().await.insert(55, token());
        assert_eq!(hub.deliver_task(&t, later).await, Ok(false));
        assert!(hub.tasks.get(t.id).unwrap().last.is_none(), "still due");
        hub.active_turns.lock().await.clear();
        assert_eq!(hub.deliver_task(&t, later).await, Ok(true));
        // With no model connected the turn gives its slot straight back.
        free(hub.clone()).await;
        let t = hub.tasks.get(t.id).unwrap();
        let own = t.target.session().expect("it keeps the session it opened");
        assert_eq!(t.last.as_ref().unwrap().session_id, own);
        assert_eq!(hub.sessions.lock().await[&own].title(), "Tickets");
        assert!(t.next_at.unwrap() > later);
        assert_eq!(hub.deliver_task(&t, later).await, Ok(false), "nothing is due any more");
        assert!(hub.active_turns.lock().await.is_empty());

        // The next one goes to the same session, and waits only for it.
        let after = later + 86_400;
        hub.active_turns.lock().await.insert(own, token());
        assert_eq!(hub.deliver_task(&t, after).await, Ok(false));
        hub.active_turns.lock().await.clear();
        hub.active_turns.lock().await.insert(55, token());
        assert_eq!(hub.deliver_task(&t, after).await, Ok(true));
        hub.active_turns.lock().await.remove(&55);
        free(hub.clone()).await;
        assert_eq!(hub.tasks.get(t.id).unwrap().target.session(), Some(own));

        // Archiving that session has to say so, and pauses the task.
        let refused = hub.archive_session(own, false).await.unwrap_err();
        assert!(refused.contains("1 scheduled task(s)"), "{refused}");
        hub.archive_session(own, true).await.unwrap();
        let t = hub.tasks.get(t.id).unwrap();
        assert_eq!((t.status, t.next_at), (TaskStatus::Paused, None));
        assert!(hub.deliver_task(&t, after).await.unwrap_err().contains("archived"));

        // A session that is gone cannot be delivered to.
        let t = hub.tasks.create(make(TaskTarget::ThisSession { session_id: 9999 }), now).unwrap();
        assert!(hub.deliver_task(&t, later).await.unwrap_err().contains("no longer exists"));
    }

    /// Port plan 3.4: a session with a turn running is not archived behind
    /// its back; asked to stop, it is; and an archive can be undone.
    #[tokio::test]
    async fn archive_refuses_running_work_unless_asked_to_stop_it() {
        let (hub, _) = hub();
        hub.sessions.lock().await.insert(201, SessionLog::new(201, "Busy"));
        let token = tokio_util::sync::CancellationToken::new();
        hub.active_turns.lock().await.insert(201, (1, token.clone()));

        let refused = hub.archive_session(201, false).await.unwrap_err();
        assert!(refused.contains("a turn"), "{refused}");
        assert!(hub.list_archived().await.is_empty());

        hub.archive_session(201, true).await.unwrap();
        assert!(token.is_cancelled(), "the turn was stopped through its normal path");
        assert_eq!(hub.list_archived().await.len(), 1);

        assert!(hub.unarchive_session(201).await);
        assert!(hub.list_archived().await.is_empty());
        assert!(hub.list_sessions().await.iter().any(|s| s.id == 201));
    }

    /// Search reads the derived surface, so it finds what was said and
    /// skips the fenced tool blocks and injected snapshots around it.
    /// Archived sessions are out of both the list and the results.
    #[tokio::test]
    async fn search_matches_messages_and_skips_archived() {
        let (hub, _) = hub();
        {
            let mut g = hub.sessions.lock().await;
            let mut a = SessionLog::new(101, "Renderer work");
            a.append(EventKind::UserMessage {
                surface: SurfaceOp::Append,
                content: "the frobnicator is misaligned".into(),
                images: Vec::new(),
            });
            let mut b = SessionLog::new(102, "Archived one");
            b.append(EventKind::UserMessage {
                surface: SurfaceOp::Append,
                content: "the frobnicator again".into(),
                images: Vec::new(),
            });
            b.append(EventKind::SessionArchived);
            let mut c = SessionLog::new(103, "Frobnicator by title");
            c.append(EventKind::UserMessage {
                surface: SurfaceOp::Append,
                content: "nothing to see".into(),
                images: Vec::new(),
            });
            g.insert(101, a);
            g.insert(102, b);
            g.insert(103, c);
        }

        let hits = hub.search_sessions("frobnicator").await;
        let ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
        assert!(ids.contains(&101), "content match missing: {ids:?}");
        assert!(ids.contains(&103), "title match missing: {ids:?}");
        assert!(!ids.contains(&102), "archived session must not be searchable");
        // A content hit explains itself; a title hit needs no snippet.
        let content_hit = hits.iter().find(|h| h.id == 101).unwrap();
        assert!(content_hit.snippet.contains("frobnicator"), "{:?}", content_hit.snippet);
        assert!(hits.iter().find(|h| h.id == 103).unwrap().snippet.is_empty());
        // An empty query is not "match everything".
        assert!(hub.search_sessions("   ").await.is_empty());

        let listed: Vec<u64> = hub.list_sessions().await.iter().map(|s| s.id).collect();
        assert!(listed.contains(&101));
        assert!(!listed.contains(&102), "archived session must leave the list");
    }

    /// A deleted session's running turn stops: it has no log left to write
    /// to, and nobody can open the session to see it.
    #[tokio::test]
    async fn deleting_a_session_cancels_its_running_turn() {
        let (hub, _) = hub();
        let id = hub.create_session(None).await;
        let token = CancellationToken::new();
        hub.active_turns.lock().await.insert(id, (1, token.clone()));
        assert!(hub.delete_session(id).await);
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn permission_mode_sets_once_and_reports() {
        let (hub, _) = hub();
        assert!(!hub.set_permission_mode(99, PermissionMode::ReadOnly).await, "unknown session");
        let id = hub.create_session(None).await;
        assert!(hub.set_permission_mode(id, PermissionMode::ReadOnly).await);
        assert!(!hub.set_permission_mode(id, PermissionMode::ReadOnly).await, "unchanged: no-op");
        assert!(hub.set_permission_mode(id, PermissionMode::DangerFullAccess).await);
        let g = hub.sessions.lock().await;
        let modes = g[&id]
            .events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::PermissionMode { mode } => Some(*mode),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(modes, vec![PermissionMode::ReadOnly, PermissionMode::DangerFullAccess]);
    }

    #[tokio::test]
    async fn run_command_plan_and_permission() {
        let (hub, _) = hub();
        let id = hub.create_session(None).await;
        let text = hub.run_command(id, "plan", "on").await;
        assert!(text.contains("plan mode on"), "{text}");
        assert!(hub.plans.lock().await.get(&id).copied().unwrap_or(false));
        let text = hub.run_command(id, "plan", "").await;
        assert!(text.contains("plan mode off"), "{text}");
        let text = hub.run_command(id, "permission", "read-only").await;
        assert!(text.contains("read-only"), "{text}");
        let text = hub.run_command(id, "permission", "nuke").await;
        assert!(text.contains("unknown mode"), "{text}");
        let text = hub.run_command(id, "frobnicate", "").await;
        assert!(text.contains("unknown command"), "{text}");
        let text = hub.run_command(4242, "plan", "on").await;
        assert!(text.contains("unknown session"), "{text}");
        let g = hub.sessions.lock().await;
        let cmds = g[&id].events.iter().filter(|e| matches!(e.kind, EventKind::Command { .. })).count();
        assert_eq!(cmds, 5);
    }

    #[test]
    fn parallel_grouping_classifies_by_skill_and_args() {
        let mut reg = SkillRegistry::new();
        reg.register(Arc::new(agents::ReadFile::new(std::env::temp_dir())));
        reg.register(Arc::new(agents::RunCli(None)));
        let call = |name: &str, args: &str| agents::turn::NativeToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: args.into(),
        };
        assert!(parallel_call(&reg, &call("read-file", "{\"path\": \"a\"}")).is_some());
        assert!(parallel_call(&reg, &call("run-cli", "{\"command\": \"git status\"}")).is_some());
        assert!(parallel_call(&reg, &call("run-cli", "{\"command\": \"cargo build\"}")).is_none());
        assert!(parallel_call(&reg, &call("nope", "{}")).is_none());
        assert!(parallel_call(&reg, &call("read-file", "not json")).is_none());
    }

    /// Run one control skill through the harness path the dispatcher uses.
    async fn control_call(
        cs: &ControlState,
        sessions: &Sessions,
        name: &str,
        args: serde_json::Value,
    ) -> agents::SkillOutcome {
        let cancel = CancellationToken::new();
        cs.handle_control_body(sessions, name, &args, 1, &cancel).await.0
    }

    #[tokio::test]
    async fn creating_a_goal_persists_it_arms_it_and_pushes_it() {
        let (cs, sessions, cap) = control();
        with_log(&sessions, 1).await;
        let out = control_call(
            &cs,
            &sessions,
            agents::goal::CREATE_GOAL_NAME,
            serde_json::json!({ "objective": "make the tests pass", "max_rounds": "3" }),
        )
        .await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("make the tests pass"));

        let goal = cs.goal(1).await.expect("goal stored");
        assert_eq!(goal.max_rounds, 3);
        assert!(cs.armed(1).await, "a goal set by a human is armed by that instruction");

        // Durable, and visible to the FE.
        let g = sessions.lock().await;
        assert!(g[&1]
            .events
            .iter()
            .any(|e| matches!(e.kind, EventKind::GoalChange { .. })));
        drop(g);
        let events = cap.0.lock().unwrap();
        assert!(events.iter().any(|e| matches!(e, Event::GoalChanged { .. })));
    }

    #[tokio::test]
    async fn an_automatic_round_cannot_set_a_goal() {
        let (cs, sessions, _) = control_as(TurnSource::GoalRound);
        with_log(&sessions, 1).await;
        let out = control_call(
            &cs,
            &sessions,
            agents::goal::CREATE_GOAL_NAME,
            serde_json::json!({ "objective": "something else entirely" }),
        )
        .await;
        assert!(!out.ok);
        assert!(out.summary.contains("only the user"), "{}", out.summary);
        assert!(cs.goal(1).await.is_none());
    }

    #[tokio::test]
    async fn a_second_goal_is_refused_while_the_first_is_live() {
        let (cs, sessions, _) = control();
        with_log(&sessions, 1).await;
        let mk = |o: &str| serde_json::json!({ "objective": o });
        assert!(control_call(&cs, &sessions, agents::goal::CREATE_GOAL_NAME, mk("first")).await.ok);
        let out = control_call(&cs, &sessions, agents::goal::CREATE_GOAL_NAME, mk("second")).await;
        assert!(!out.ok);
        assert!(out.summary.contains("already has a goal"), "{}", out.summary);
    }

    #[tokio::test]
    async fn update_goal_enforces_the_revision_and_disarms_on_completion() {
        let (cs, sessions, _) = control();
        with_log(&sessions, 1).await;
        control_call(
            &cs,
            &sessions,
            agents::goal::CREATE_GOAL_NAME,
            serde_json::json!({ "objective": "ship it" }),
        )
        .await;

        // A stale revision is refused rather than applied.
        let stale = control_call(
            &cs,
            &sessions,
            agents::goal::UPDATE_GOAL_NAME,
            serde_json::json!({ "revision": "99", "action": "complete", "note": "done" }),
        )
        .await;
        assert!(!stale.ok);
        assert!(stale.summary.contains("revision mismatch"), "{}", stale.summary);
        assert!(cs.armed(1).await, "a refused update changes nothing");

        let ok = control_call(
            &cs,
            &sessions,
            agents::goal::UPDATE_GOAL_NAME,
            serde_json::json!({ "revision": "1", "action": "complete", "note": "tests green" }),
        )
        .await;
        assert!(ok.ok, "{}", ok.summary);
        assert_eq!(cs.goal(1).await.unwrap().phase, protocol::GoalPhase::Completed);
        assert!(!cs.armed(1).await, "a completed goal opens no more rounds");
    }

    #[tokio::test]
    async fn get_goal_reports_the_revision_update_goal_needs() {
        let (cs, sessions, _) = control();
        with_log(&sessions, 1).await;
        assert!(!control_call(&cs, &sessions, agents::goal::GET_GOAL_NAME, serde_json::json!({}))
            .await
            .ok, "no goal yet");
        control_call(
            &cs,
            &sessions,
            agents::goal::CREATE_GOAL_NAME,
            serde_json::json!({ "objective": "x" }),
        )
        .await;
        let out =
            control_call(&cs, &sessions, agents::goal::GET_GOAL_NAME, serde_json::json!({})).await;
        assert!(out.ok);
        assert!(out.summary.contains("rev 1"), "{}", out.summary);
        assert!(out.summary.contains("rounds armed: true"), "{}", out.summary);
    }
}

#[cfg(test)]
mod file_ref_tests {
    use super::parse_file_refs;

    #[test]
    fn file_refs_are_word_bounded_and_skip_sessions_and_emails() {
        let t = "look at @src/main.rs, then @docs/a.md. mail me@example.com and @session:4 (@Cargo.toml)";
        assert_eq!(
            parse_file_refs(t),
            vec!["src/main.rs".to_string(), "docs/a.md".into(), "Cargo.toml".into()]
        );
        assert!(parse_file_refs("no refs here").is_empty());
        assert!(parse_file_refs("@").is_empty());
    }
}
