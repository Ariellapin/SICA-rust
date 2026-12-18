//! The supervisor task. Owns the BE child, the IPC client, the file watcher,
//! and the cargo-build subprocess. Receives `UiCommand`s and emits `UiEvent`s.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use protocol::{
    CatalogEntry, Event, Frame, LlmState, Request, SessionDump, SessionMeta, Severity, TicketKind,
};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::builder;
use crate::child::{self, BeChild};
use crate::ipc_client;
use crate::watcher;

#[derive(Debug, Clone)]
pub enum UiCommand {
    StartBe,
    StopBe,
    /// Build without respawning — the watcher's own path, and the Diagnostics
    /// "Rebuild only" button.
    #[allow(dead_code)]
    Rebuild { release: bool },
    RebuildAndRestart { release: bool },
    SendRequest(Request),
    SetAutoWatch(bool),
    /// Start an MCP server, list its tools and stop it (Settings' "Test").
    ProbeMcp { name: String, config: agents::mcp::ServerConfig },
    Quit,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum UiEvent {
    Log(String),
    /// A backend log line *with its level intact*. `Event::LogLine.level` used
    /// to be dropped here, which made every BE line render as INF — including
    /// the WARN a rejected tool call raises.
    LogLine { level: String, message: String },
    BeStarted { pid: u32 },
    BeStopped { code: Option<i32> },
    BuildStarted,
    BuildLine(String),
    BuildFinished { ok: bool, duration_ms: u128 },
    /// The tools of a tested MCP server, or why it has none to show.
    McpProbed { name: String, result: Result<Vec<String>, String> },
    IpcConnected,
    IpcDisconnected { error: Option<String> },
    IpcFrame(Frame),
    /// Fired every time the BE heartbeats; the FE uses this for the IPC
    /// dot-watchdog instead of writing the heartbeat into the user log.
    Heartbeat,
    FsEvent(Vec<PathBuf>),

    /// Carries the protocol version the BE announced in its ServerHello so
    /// the FE can detect a stale BE binary.
    ServerHello { protocol_version: u32, pid: u32, version: String },

    // LLM lifecycle.
    LlmStateChanged(LlmState),

    // Streaming chat events.
    TurnStarted { session_id: u64, turn_id: u64 },
    /// A prompt landed in the session log at `seq` — the durable handle the
    /// transcript needs to offer `Request::EditUserMessage` on it.
    UserMessageStored { session_id: u64, seq: u64 },
    /// The backend refused a request (`Response::Error`).
    RequestFailed { message: String },
    AssistantDelta { session_id: u64, turn_id: u64, content: String, reasoning: String },
    TurnFinished { session_id: u64, turn_id: u64, finish_reason: String },
    TokenUsage {
        session_id: u64,
        used: u32,
        limit: u32,
        budget: u32,
        /// What the prompt is made of (system / tools / history) when the
        /// BE could compute it.
        breakdown: Option<protocol::TokenBreakdown>,
    },

    // Auto-compaction lifecycle.
    ContextCompacting { session_id: u64 },
    ContextCompacted {
        session_id:    u64,
        ok:            bool,
        folded:        u32,
        before_tokens: u32,
        after_tokens:  u32,
        summary:       String,
        /// Oversized older tool results replaced by head/tail windows
        /// during this pass (the pruner; may clear pressure on its own).
        pruned:        u32,
    },

    /// A provider's model list came back (or failed to).
    ModelsListed { base_url: String, models: Vec<String>, error: Option<String> },
    /// A step-level LLM retry is in flight — drawn as a retry-chain row on
    /// the turn (§3.5) rather than left to the log panel.
    LlmRetry { session_id: u64, attempt: u32, max: u32, delay_ms: u64, reason: String },
    /// One completed turn's own accounting — the tail's usage and time pills.
    TurnUsage {
        session_id:  u64,
        turn_id:     u64,
        prompt:      u32,
        completion:  u32,
        reasoning:   u32,
        duration_ms: u64,
        ttft_ms:     u64,
        last_seq:    u64,
    },

    // Tool chips.
    ToolCallStarted {
        id: u64,
        parent_id: Option<u64>,
        depth: u8,
        name: String,
        args_preview: String,
        expectation: String,
        args_json: String,
        /// The durable `ToolCall` seq — the identity the Trajectory view's
        /// Inspect pill jumps to. `0` for a nested call, which is a live
        /// event only and never reaches the log.
        call_seq: u64,
    },
    ToolCallFinished { id: u64, ok: bool, summary: String, output: String, duration_ms: u64 },
    /// Every scheduled task (port plan Wave 5).
    ScheduledTasks { tasks: Vec<protocol::ScheduledTask> },
    /// `Response::JobTail` — what a watched job last printed.
    JobTail { session_id: u64, id: String, status: String, running: bool, text: String },

    // Session list (forwarded from typed Responses).
    SessionList { sessions: Vec<SessionMeta> },
    /// Content-search hits for the sidebar's search field.
    SessionSearch { hits: Vec<protocol::SessionHit> },
    ArchivedSessions { sessions: Vec<SessionMeta> },
    /// Folded session projections (§3.3) — the header's stats line and
    /// the sidebar's turn outline.
    SessionStats {
        session_id:  u64,
        stats:       protocol::StatsDump,
        outline:     Vec<protocol::TurnRowDump>,
        through_seq: u64,
    },
    /// One page of a session's raw event log — the Trajectory ledger (§10).
    SessionEvents {
        session_id: u64,
        events:     Vec<protocol::EventDump>,
        /// The request envelopes those rows point at, each sent once.
        envelopes:  Vec<protocol::EnvelopeDump>,
        total:      u32,
        next_seq:   Option<u64>,
    },
    SessionCreated { id: u64 },
    /// One orchestrated run changed (§6.11) — the whole run, not the edge.
    WorkflowRunChanged {
        session_id: u64,
        run:        protocol::WorkflowRunDump,
    },
    /// The whole workspace projection (§4.3) — from `Response::Workspaces`
    /// or the event the backend pushes after every mutation. Both carry the
    /// same shape, so the sidebar has one place to reconcile.
    WorkspacesChanged {
        rows:      Vec<protocol::WorkspaceDump>,
        ungrouped: Vec<u64>,
    },
    ChildSessionChanged { session_id: u64, running: bool, ok: bool },
    SessionLoaded { session: SessionDump },
    SessionTitleChanged { session_id: u64, title: String },
    /// Outcome text of a harness `RunCommand` (`/compact` …).
    CommandResult { text: String },

    /// Skills / agents / commands the BE can see — feeds the "/" palette.
    Catalog { entries: Vec<CatalogEntry> },

    // Wave 3 control plane.
    ApprovalRequested { id: u64, session_id: u64, skill: String, args_preview: String, reason: String },
    QuestionAsked {
        id: u64,
        session_id: u64,
        question: String,
        detail: Option<String>,
        options: Vec<String>,
        multi: bool,
    },
    TodosChanged { session_id: u64, items: Vec<protocol::TodoItem> },
    /// The model switched the text protocol's call syntax (`set-dialect`).
    ToolDialectChanged { dialect: protocol::ToolDialect },
    PlanModeChanged { session_id: u64, active: bool },
    PermissionModeChanged { session_id: u64, mode: protocol::PermissionMode },
    /// The session's agent preset (`agents/*.md`) changed, or was pushed
    /// when the session loaded. `None` is no preset.
    SessionAgentChanged { session_id: u64, name: Option<String> },

    // Wave 4 inbox: a message sent while a turn was running was queued
    // rather than cancelling it (`accepted` is "queued" | "steered" |
    // "injected" | "running").
    InboxChanged { session_id: u64, queued: u32, accepted: String },
    /// The queued messages themselves, in run order — what the composer's
    /// queue dock draws. Always arrives right after the `InboxChanged` for
    /// the same moment, and is pushed on session load too.
    QueueChanged { session_id: u64, rows: Vec<protocol::QueuedDump> },
    /// A session's background jobs changed (started, finished, killed).
    JobsChanged { session_id: u64, jobs: Vec<protocol::JobDump> },
    /// The session's durable objective changed (`None` = no goal).
    GoalChanged { session_id: u64, goal: Option<protocol::GoalDump> },
    /// The session's active reminders (harness §12.8), whole list.
    SchedulesChanged { session_id: u64, rows: Vec<protocol::ScheduleDump> },
    /// A session's memory changed (v32); `None` is no memory.
    SessionMemoryChanged { session_id: u64, memory: Option<protocol::SessionMemoryDump> },
    /// The background keeper started or stopped a pass on a session.
    SessionMemoryUpdate { session_id: u64, running: bool, error: Option<String> },
    /// The whole long-term store — `Response::Memories` or the push.
    MemoriesChanged { memories: Vec<protocol::MemoryDump> },

    // Idealist signals.
    IdealistStatus { activity: String, severity: Severity, last_ticket: Option<String> },
    IdealistTicketWritten {
        path:        String,
        kind:        TicketKind,
        ticket_id:   String,
        occurrences: u32,
        reopened:    bool,
    },
    /// The end-of-session investigator finished one ticket.
    IdealistInvestigated { ticket_id: String, ok: bool, summary: String },
    /// `Response::Tickets` — the whole ticket list.
    Tickets { tickets: Vec<protocol::TicketSummary> },
    /// `Response::FixSession` — switch there, draft in the composer.
    FixSession { session_id: u64, ticket_id: String, draft: String },
    /// `Response::TicketDetail` — one ticket's whole body (v33).
    TicketDetail { ticket: protocol::TicketSummary, body: String },
    /// `auto_fix_session` opened one; its draft waits until it is opened.
    FixSessionReady { session_id: u64, ticket_id: String, draft: String },
}

pub struct UiBridge {
    tx: std::sync::mpsc::Sender<UiEvent>,
    repaint: egui::Context,
}

impl UiBridge {
    pub fn send(&self, ev: UiEvent) {
        let _ = self.tx.send(ev);
        self.repaint.request_repaint();
    }
}

/// Spawn the supervisor on the runtime. Returns the command sender.
pub fn spawn(
    rt: &tokio::runtime::Runtime,
    egui_ctx: egui::Context,
    ui_tx: std::sync::mpsc::Sender<UiEvent>,
) -> mpsc::UnboundedSender<UiCommand> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let bridge = Arc::new(UiBridge { tx: ui_tx, repaint: egui_ctx });
    rt.spawn(run(cmd_rx, bridge));
    cmd_tx
}

/// Whether the BE child is currently running (and its IPC handle if so).
struct Running {
    child: BeChild,
    ipc_kill: tokio::sync::oneshot::Sender<()>,
    request_tx: mpsc::UnboundedSender<Frame>,
    next_req_id: u64,
    #[allow(dead_code)]
    started_at: Instant,
    #[allow(dead_code)]
    consecutive_crashes: u32,
}

async fn run(mut cmd_rx: mpsc::UnboundedReceiver<UiCommand>, bridge: Arc<UiBridge>) {
    let mut running: Option<Running> = None;
    let mut auto_watch = false;

    let (fs_tx, mut fs_rx) = mpsc::unbounded_channel::<Vec<PathBuf>>();
    let _watcher_handle = match watcher::start(fs_tx) {
        Ok(h) => Some(h),
        Err(e) => {
            bridge.send(UiEvent::Log(format!("watcher init failed: {e}")));
            None
        }
    };

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    UiCommand::StartBe => {
                        if running.is_some() {
                            bridge.send(UiEvent::Log("BE already running".into()));
                        } else {
                            match start_be(&bridge).await {
                                Ok(r) => running = Some(r),
                                Err(e) => {
                                    bridge.send(UiEvent::Log(format!("start BE failed: {e}")));
                                    crate::fe_incident::queue(
                                        "frontend::supervisor::start_be",
                                        format!("start BE failed: {e:#}"),
                                        None,
                                    );
                                }
                            }
                        }
                    }
                    UiCommand::StopBe => {
                        if let Some(r) = running.take() {
                            stop_be(r, &bridge).await;
                        }
                    }
                    UiCommand::Rebuild { release } => {
                        if let Some(r) = running.take() {
                            stop_be(r, &bridge).await;
                        }
                        if !do_build(release, &bridge).await {
                            bridge.send(UiEvent::Log("build failed".into()));
                        }
                    }
                    UiCommand::RebuildAndRestart { release } => {
                        if let Some(r) = running.take() {
                            stop_be(r, &bridge).await;
                        }
                        if do_build(release, &bridge).await {
                            match start_be_with_profile(&bridge, release).await {
                                Ok(r) => running = Some(r),
                                Err(e) => {
                                    bridge.send(UiEvent::Log(format!("respawn failed: {e}")));
                                    crate::fe_incident::queue(
                                        "frontend::supervisor::respawn",
                                        format!("respawn failed: {e:#}"),
                                        None,
                                    );
                                }
                            }
                        }
                        while fs_rx.try_recv().is_ok() {}
                    }
                    UiCommand::SendRequest(req) => {
                        if let Some(r) = running.as_mut() {
                            r.next_req_id += 1;
                            let id = r.next_req_id;
                            bridge.send(UiEvent::Log(format!("REQ#{id} {req:?}")));
                            let _ = r.request_tx.send(Frame::request(id, req));
                        } else {
                            bridge.send(UiEvent::Log("no BE connection".into()));
                        }
                    }
                    UiCommand::SetAutoWatch(on) => {
                        auto_watch = on;
                        bridge.send(UiEvent::Log(format!("auto-watch = {on}")));
                    }
                    UiCommand::ProbeMcp { name, config } => {
                        let bridge = bridge.clone();
                        tokio::spawn(async move {
                            let result = agents::mcp::probe(&name, &config).await;
                            bridge.send(UiEvent::McpProbed { name, result });
                        });
                    }
                    UiCommand::Quit => {
                        if let Some(r) = running.take() {
                            stop_be(r, &bridge).await;
                        }
                        break;
                    }
                }
            }
            // The backend ended by itself: a crash its panic hook could not
            // record (an abort, a stack overflow), or a kill from outside.
            // Before this branch the dead child stayed `running` and the
            // window only saw the pipe go quiet; now it is stopped, logged,
            // and — unless it exited cleanly — reported at the next connect.
            code = backend_exit(&mut running) => {
                if let Some(r) = running.take() {
                    let _ = r.ipc_kill.send(());
                }
                bridge.send(UiEvent::BeStopped { code });
                let shown = code.map_or_else(|| "unknown".to_string(), |c| c.to_string());
                bridge.send(UiEvent::Log(format!("backend exited by itself (exit code {shown})")));
                if code != Some(0) {
                    crate::fe_incident::queue(
                        "frontend::supervisor::be_exit",
                        format!(
                            "the backend exited by itself with exit code {shown}; a panic \
                             also leaves idealist_workspace/crash-<time>.md"
                        ),
                        None,
                    );
                }
            }
            Some(paths) = fs_rx.recv() => {
                bridge.send(UiEvent::FsEvent(paths.clone()));
                if auto_watch {
                    bridge.send(UiEvent::Log(format!("fs change: {} path(s), auto rebuild+restart", paths.len())));
                    if let Some(r) = running.take() {
                        stop_be(r, &bridge).await;
                    }
                    if do_build(false, &bridge).await {
                        match start_be_with_profile(&bridge, false).await {
                            Ok(r) => running = Some(r),
                            Err(e) => {
                                bridge.send(UiEvent::Log(format!("respawn failed: {e}")));
                                crate::fe_incident::queue(
                                    "frontend::supervisor::respawn",
                                    format!("respawn failed: {e:#}"),
                                    None,
                                );
                            }
                        }
                    }
                    while fs_rx.try_recv().is_ok() {}
                }
            }
        }
    }

    info!("supervisor exiting");
}

/// Forward a protocol `Event` from the BE to the FE's UI event channel. Splits
/// the typed event into the matching `UiEvent` so the app can render it without
/// peeking inside the bincode frame.
pub fn forward_event(bridge: &Arc<UiBridge>, ev: Event) {
    let ui_ev = match ev {
        Event::Heartbeat { .. } => UiEvent::Heartbeat,
        Event::Progress { .. } => return,
        Event::WorkspacesChanged { rows, ungrouped } => {
            UiEvent::WorkspacesChanged { rows, ungrouped }
        }
        Event::ChildSessionChanged { session_id, running, ok, .. } => {
            UiEvent::ChildSessionChanged { session_id, running, ok }
        }
        Event::ScheduledTasksChanged { tasks } => UiEvent::ScheduledTasks { tasks },
        Event::WorkflowRunChanged { session_id, run } => {
            UiEvent::WorkflowRunChanged { session_id, run }
        }
        Event::LogLine { level, message } => UiEvent::LogLine { level, message },
        Event::LlmStateChanged { state } => UiEvent::LlmStateChanged(state),
        Event::TurnStarted { session_id, turn_id } => {
            UiEvent::TurnStarted { session_id, turn_id }
        }
        Event::UserMessageStored { session_id, seq } => {
            UiEvent::UserMessageStored { session_id, seq }
        }
        Event::AssistantDelta { session_id, turn_id, content, reasoning } => {
            UiEvent::AssistantDelta { session_id, turn_id, content, reasoning }
        }
        Event::TurnFinished { session_id, turn_id, finish_reason } => {
            UiEvent::TurnFinished { session_id, turn_id, finish_reason }
        }
        Event::SessionTitleChanged { session_id, title } => {
            UiEvent::SessionTitleChanged { session_id, title }
        }
        Event::TokenUsage { session_id, used, limit, budget, breakdown } => {
            UiEvent::TokenUsage { session_id, used, limit, budget, breakdown }
        }
        Event::ContextCompacting { session_id } => UiEvent::ContextCompacting { session_id },
        Event::ContextCompacted {
            session_id, ok, folded, before_tokens, after_tokens, summary, pruned,
        } => UiEvent::ContextCompacted {
            session_id, ok, folded, before_tokens, after_tokens, summary, pruned,
        },
        Event::ToolCallStarted {
            id, parent_id, depth, name, args_preview, expectation, args_json, call_seq,
        } => UiEvent::ToolCallStarted {
            id, parent_id, depth, name, args_preview, expectation, args_json, call_seq,
        },
        Event::ToolCallFinished { id, ok, summary, output, duration_ms } => {
            UiEvent::ToolCallFinished { id, ok, summary, output, duration_ms }
        }
        Event::ModelsListed { base_url, models, error } => {
            UiEvent::ModelsListed { base_url, models, error }
        }
        Event::LlmRetry { session_id, attempt, max, delay_ms, reason } => {
            UiEvent::LlmRetry { session_id, attempt, max, delay_ms, reason }
        }
        Event::TurnUsage {
            session_id, turn_id, prompt, completion, reasoning, duration_ms, ttft_ms, last_seq,
        } => UiEvent::TurnUsage {
            session_id, turn_id, prompt, completion, reasoning, duration_ms, ttft_ms, last_seq,
        },
        Event::ApprovalRequested { id, session_id, skill, args_preview, reason } => {
            UiEvent::ApprovalRequested { id, session_id, skill, args_preview, reason }
        }
        Event::QuestionAsked { id, session_id, question, detail, options, multi } => {
            UiEvent::QuestionAsked { id, session_id, question, detail, options, multi }
        }
        Event::TodosChanged { session_id, items } => {
            UiEvent::TodosChanged { session_id, items }
        }
        Event::ToolDialectChanged { dialect } => UiEvent::ToolDialectChanged { dialect },
        Event::PlanModeChanged { session_id, active } => {
            UiEvent::PlanModeChanged { session_id, active }
        }
        Event::PermissionModeChanged { session_id, mode } => {
            UiEvent::PermissionModeChanged { session_id, mode }
        }
        Event::SessionAgentChanged { session_id, name } => {
            UiEvent::SessionAgentChanged { session_id, name }
        }
        Event::InboxChanged { session_id, queued, accepted } => {
            UiEvent::InboxChanged { session_id, queued, accepted }
        }
        Event::QueueChanged { session_id, rows } => {
            UiEvent::QueueChanged { session_id, rows }
        }
        Event::JobsChanged { session_id, jobs } => {
            UiEvent::JobsChanged { session_id, jobs }
        }
        Event::GoalChanged { session_id, goal } => {
            UiEvent::GoalChanged { session_id, goal }
        }
        Event::SchedulesChanged { session_id, rows } => {
            UiEvent::SchedulesChanged { session_id, rows }
        }
        Event::SessionMemoryChanged { session_id, memory } => {
            UiEvent::SessionMemoryChanged { session_id, memory }
        }
        Event::SessionMemoryUpdate { session_id, running, error } => {
            UiEvent::SessionMemoryUpdate { session_id, running, error }
        }
        Event::MemoriesChanged { memories } => UiEvent::MemoriesChanged { memories },
        Event::IdealistStatus { activity, severity, last_ticket } => {
            UiEvent::IdealistStatus { activity, severity, last_ticket }
        }
        Event::IdealistTicketWritten { path, kind, ticket_id, occurrences, reopened } => {
            UiEvent::IdealistTicketWritten { path, kind, ticket_id, occurrences, reopened }
        }
        Event::IdealistInvestigated { ticket_id, ok, summary, .. } => {
            UiEvent::IdealistInvestigated { ticket_id, ok, summary }
        }
        Event::FixSessionReady { session_id, ticket_id, draft } => {
            UiEvent::FixSessionReady { session_id, ticket_id, draft }
        }
    };
    bridge.send(ui_ev);
}

async fn start_be(bridge: &Arc<UiBridge>) -> anyhow::Result<Running> {
    start_be_with_profile(bridge, false).await
}

async fn start_be_with_profile(bridge: &Arc<UiBridge>, release: bool) -> anyhow::Result<Running> {
    let exe = child::backend_exe_path(release)?;
    if !exe.exists() {
        bridge.send(UiEvent::Log(format!(
            "backend binary not found at {} — run a build first",
            exe.display()
        )));
        anyhow::bail!("backend binary missing: {}", exe.display());
    }
    let pipe_name = format!(r"\\.\pipe\sica-rust-{}", std::process::id());

    bridge.send(UiEvent::Log(format!("starting BE: {}", exe.display())));
    let child = child::spawn(&exe, &pipe_name, std::process::id(), bridge.clone()).await?;
    let pid = child.pid;
    bridge.send(UiEvent::BeStarted { pid });

    let (request_tx, request_rx) = mpsc::unbounded_channel::<Frame>();
    let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();
    ipc_client::spawn(pipe_name.clone(), bridge.clone(), request_rx, kill_rx);

    Ok(Running {
        child,
        ipc_kill: kill_tx,
        request_tx,
        next_req_id: 0,
        started_at: Instant::now(),
        consecutive_crashes: 0,
    })
}

/// Resolves with the exit code when the running backend's process ends;
/// never while there is none. Every path that stops the backend on purpose
/// takes it out of `running` first, so this only fires for an exit nobody
/// asked for.
async fn backend_exit(running: &mut Option<Running>) -> Option<i32> {
    match running.as_mut() {
        Some(r) => r.child.wait().await.ok().and_then(|s| s.code()),
        None => std::future::pending().await,
    }
}

async fn stop_be(running: Running, bridge: &Arc<UiBridge>) {
    let Running { mut child, ipc_kill, request_tx, .. } = running;

    let _ = request_tx.send(Frame::request(u64::MAX, Request::Shutdown));
    let waited = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    match waited {
        Ok(Ok(status)) => {
            bridge.send(UiEvent::BeStopped { code: status.code() });
            let _ = ipc_kill.send(());
            return;
        }
        Ok(Err(e)) => warn!(error = %e, "child.wait failed"),
        Err(_) => {}
    }

    let _ = child.kill().await;
    match child.wait().await {
        Ok(s) => bridge.send(UiEvent::BeStopped { code: s.code() }),
        Err(e) => bridge.send(UiEvent::Log(format!("kill+reap failed: {e}"))),
    }
    let _ = ipc_kill.send(());
}

async fn do_build(release: bool, bridge: &Arc<UiBridge>) -> bool {
    bridge.send(UiEvent::BuildStarted);
    let start = Instant::now();
    let result = builder::run_cargo_build(release, bridge.clone()).await;
    let ok = result.unwrap_or_else(|e| {
        bridge.send(UiEvent::Log(format!("build error: {e}")));
        false
    });
    bridge.send(UiEvent::BuildFinished {
        ok,
        duration_ms: start.elapsed().as_millis(),
    });
    ok
}
