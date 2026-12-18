//! Wire protocol shared by backend and frontend.
//!
//! A single duplex stream carries every message. Each `Frame` carries a
//! correlation `id` (0 for unsolicited events) and a tagged `Payload`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u32 = 35;

/// Default prompt-budget occupancy (percent) at which the backend folds older
/// history into an LLM-written summary instead of letting the trimmer amputate
/// it. The actual trigger is per-connection [`CompactPolicy::threshold_pct`];
/// this constant is the default and what the frontend's status-bar meter tints
/// against when it has not been told otherwise.
pub const COMPACT_TRIGGER_PCT: u32 = 80;

/// Hard ceiling, as a percent of the server's *context window*, that the
/// assembled prompt is never allowed to reach: at this occupancy the backend
/// compacts before sending, whatever [`CompactPolicy::threshold_pct`] says.
/// The policy threshold is a share of the prompt *budget* (window minus the
/// reply reserve) and is tunable; this one is the safety line above it and
/// is not. The window itself is what the server reported at connect time
/// (llama.cpp `/props`, then `/v1/models`) unless the provider TOML pins one,
/// and it is corrected downwards when the server refuses a prompt as too
/// long and names its real limit.
pub const CONTEXT_CEILING_PCT: u32 = 95;

/// Compaction policy knobs sent with `ConnectLlm`. Mirrors dsh's per-routed-
/// model compaction config: trigger early enough to leave room for the reply,
/// keep a verbatim tail, cap the summary, and retry once on a bad summary.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactPolicy {
    /// Fold when the prompt reaches this percent of the budget.
    pub threshold_pct: u32,
    /// Share of the budget (percent) kept verbatim as the tail.
    pub retain_pct: u32,
    /// Completion cap for the summarisation call.
    pub max_tokens: u32,
    /// Extra attempts when the summariser returns nothing usable or is cut
    /// off by `max_tokens` (a truncated summary is discarded, never kept).
    pub retries: u32,
    /// Ask for dsh's short handoff summary instead of the eight headed
    /// sections (dsh port plan 2.6, decision R3) — the second arm of the
    /// A/B that decides which one a local model keeps facts with.
    #[serde(default)]
    pub handoff: bool,
}

impl Default for CompactPolicy {
    fn default() -> Self {
        Self { threshold_pct: COMPACT_TRIGGER_PCT, retain_pct: 16, max_tokens: 8192, retries: 1, handoff: false }
    }
}

/// Prefix the backend stamps on the system message that replaces compacted
/// history. Shared so the frontend can recognise it when rebuilding a
/// transcript from disk and render it as a marker rather than dropping it.
pub const CONTEXT_SUMMARY_PREFIX: &str = "[context summary";

/// Harness permission modes (Wave 3, guide §10.3). Policy level first:
/// the mode decides which tools the pipeline allows, denies, or asks
/// about. OS-level enforcement (restricted tokens, ACLs) is future work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PermissionMode {
    /// No mutations: `write-file`, `edit-file`, `skill-creator` and every
    /// non-read-only shell command are denied.
    ReadOnly,
    /// Writes stay inside the workspace; destructive-looking shell
    /// commands ask first.
    #[default]
    WorkspaceWrite,
    /// Everything allowed, approval policy `never`.
    DangerFullAccess,
}

impl PermissionMode {
    pub fn label(&self) -> &'static str {
        match self {
            PermissionMode::ReadOnly => "read-only",
            PermissionMode::WorkspaceWrite => "workspace-write",
            PermissionMode::DangerFullAccess => "danger-full-access",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            PermissionMode::ReadOnly =>
                "No mutations. Writes and non-read-only shell commands are denied.",
            PermissionMode::WorkspaceWrite =>
                "Writes stay inside the workspace. Destructive shell commands ask first.",
            PermissionMode::DangerFullAccess =>
                "Everything allowed, nothing asks. Only for sandboxes you can throw away.",
        }
    }

    /// Parse the `/permission` command input or a settings string.
    /// Accepts the canonical labels plus short aliases.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "read-only" | "readonly" | "read" | "ro" => Some(PermissionMode::ReadOnly),
            "workspace-write" | "workspace" | "write" | "ww" => {
                Some(PermissionMode::WorkspaceWrite)
            }
            "danger-full-access" | "danger" | "full" | "full-access" => {
                Some(PermissionMode::DangerFullAccess)
            }
            _ => None,
        }
    }

    /// One-line policy summary for the runtime-context snapshot, so the
    /// model always knows the policy it runs under.
    pub fn context_line(&self) -> &'static str {
        match self {
            PermissionMode::ReadOnly =>
                "read-only (no writes; only read-only shell commands run)",
            PermissionMode::WorkspaceWrite =>
                "workspace-write (writes outside the workspace are denied; \
                 destructive shell commands ask first)",
            PermissionMode::DangerFullAccess =>
                "danger-full-access (everything allowed; nothing asks)",
        }
    }
}

/// One row of the durable `todo-write` list (Wave 3, guide §11.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status:  TodoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    pub fn label(&self) -> &'static str {
        match self {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Completed => "completed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().replace('-', "_").as_str() {
            "pending" => Some(TodoStatus::Pending),
            "in_progress" | "inprogress" | "active" => Some(TodoStatus::InProgress),
            "completed" | "complete" | "done" => Some(TodoStatus::Completed),
            _ => None,
        }
    }
}

/// How the model is offered its tools (guide §2.3, §7).
///
/// - `Text` — the text protocol: the catalogue lives in the system prompt
///   and a call is a fenced block the backend parses out of the reply.
/// - `Native` — the OpenAI `tools` / `tool_calls` API. Requires a server +
///   template with tool support (vLLM `--enable-auto-tool-choice`, etc.).
/// - `Ptc` — programmatic tool calling: the model is offered `run-code`
///   (plus the harness controls, whose bodies live in the dispatcher and so
///   cannot run inside a program) and calls every other tool from inside a
///   script. Rides the native wire, so it implies [`ToolMode::native`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ToolMode {
    #[default]
    Text,
    Native,
    Ptc,
}

impl ToolMode {
    /// Whether requests use the OpenAI-native `tools` array. `Ptc` does —
    /// it is a narrower catalogue on the same wire, not a third transport.
    pub fn native(self) -> bool {
        matches!(self, ToolMode::Native | ToolMode::Ptc)
    }

    /// Whether the model reaches its tools through `run-code`.
    pub fn ptc(self) -> bool {
        matches!(self, ToolMode::Ptc)
    }

    pub fn label(self) -> &'static str {
        match self {
            ToolMode::Text => "text",
            ToolMode::Native => "native",
            ToolMode::Ptc => "ptc",
        }
    }
}

/// How a text-protocol model is asked to *write* a tool call (v34). The
/// parser reads every one of these whatever the setting; the dialect only
/// decides which form the prompt teaches, so a model can be asked for the
/// shape its chat template trained it on instead of mixing that shape with
/// the contract's line. Meaningless under [`ToolMode::native`], where the
/// provider's own `tool_calls` carry the call.
///
/// - `Line` — `skill 'arg' > expectation`, the contract in `memory.md`.
/// - `Json` — a ```` ```tool_call ```` fence around
///   `{"skill", "args", "expectation"}`.
/// - `Hermes` — `<tool_call>{"name", "arguments"}</tool_call>`.
/// - `Xml` — `<function=name><parameter=key>value</parameter></function>`
///   inside `<tool_call>` (Qwen-coder's template).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ToolDialect {
    #[default]
    Line,
    Json,
    Hermes,
    Xml,
}

impl ToolDialect {
    pub const ALL: [ToolDialect; 4] =
        [ToolDialect::Line, ToolDialect::Json, ToolDialect::Hermes, ToolDialect::Xml];

    /// The word a provider file, the `set-dialect` tool and the logs use.
    pub fn label(self) -> &'static str {
        match self {
            ToolDialect::Line => "line",
            ToolDialect::Json => "json",
            ToolDialect::Hermes => "hermes",
            ToolDialect::Xml => "xml",
        }
    }

    /// What the setting is called where a person picks it.
    pub fn title(self) -> &'static str {
        match self {
            ToolDialect::Line => "Line — skill 'arg' > expectation",
            ToolDialect::Json => "JSON fence — ```tool_call {…}```",
            ToolDialect::Hermes => "Hermes — <tool_call>{\"name\", \"arguments\"}",
            ToolDialect::Xml => "XML — <function=name><parameter=…>",
        }
    }

    /// Read a dialect word, forgiving case, quotes and the names a model
    /// reaches for (`qwen`, `fence`). `None` for anything else — the caller
    /// decides whether that is an error or the default.
    pub fn parse(s: &str) -> Option<Self> {
        let word = s.trim().trim_matches(|c| c == '\'' || c == '"' || c == '`');
        match word.to_ascii_lowercase().as_str() {
            "line" | "text" | "default" => Some(ToolDialect::Line),
            "json" | "fence" | "json-fence" | "tool_call" => Some(ToolDialect::Json),
            "hermes" | "tool-call" | "chatml" => Some(ToolDialect::Hermes),
            "xml" | "qwen" | "function" => Some(ToolDialect::Xml),
            _ => None,
        }
    }
}

/// Tunables the frontend passes along with `ConnectLlm`. Kept as a struct so
/// adding a knob later is one field, not a new request variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmOptions {
    /// Sampling temperature for every chat request.
    pub temperature: f32,
    /// Per-response completion cap. `None` = let the server decide.
    pub max_tokens: Option<u32>,
    /// Prompt-window budget used for history trimming and the token meter.
    /// `None` = auto-detect from the server (llama.cpp `/props` `n_ctx`,
    /// i.e. the launched `--ctx-size`, then vLLM `max_model_len` /
    /// llama.cpp `n_ctx_train`), falling back to 24k.
    pub context_window: Option<u32>,
    /// How the model is offered its tools: the text protocol, the
    /// OpenAI-native `tools` array, or programmatic tool calling.
    #[serde(default)]
    pub tool_mode: ToolMode,
    /// Which call syntax the text protocol teaches (v34). Ignored when
    /// `tool_mode` is native. The model can change it for itself with the
    /// `set-dialect` tool, which is reported as `ToolDialectChanged`.
    #[serde(default)]
    pub tool_dialect: ToolDialect,
    /// Let the model emit reasoning (`<think>` blocks). When off, requests
    /// carry `chat_template_kwargs: {"enable_thinking": false}` so servers
    /// that template the toggle (llama.cpp, vLLM/Qwen) skip reasoning
    /// entirely — faster replies at some quality cost.
    pub thinking: bool,
    /// How and when history is folded into an LLM-written summary. Defaults
    /// to dsh's 80/16 policy; the frontend can override per provider.
    #[serde(default)]
    pub compact: CompactPolicy,
    /// dsh's `retry: { mode: always }` (harness §4.2): retry *every*
    /// request failure up to the budget, fatal ones included. Off by
    /// default — a 4xx normally reproduces — and worth turning on for an
    /// unattended run against a flaky local server.
    #[serde(default)]
    pub retry_always: bool,
}

impl Default for LlmOptions {
    fn default() -> Self {
        Self {
            temperature: 0.2,
            max_tokens: None,
            context_window: None,
            tool_mode: ToolMode::Text,
            tool_dialect: ToolDialect::Line,
            thinking: true,
            compact: CompactPolicy::default(),
            retry_always: false,
        }
    }
}

/// One image attached to a user message. `data_base64` is the raw image bytes
/// base64-encoded (no `data:` URL prefix). `mime` is the MIME type, e.g.
/// `image/png`, `image/jpeg`. Used both on the wire (`SendUserMessage`) and
/// in persisted session storage (via `sica_core::message::Message`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct UserImage {
    pub mime: String,
    /// The bytes, base64. Present on the way **in** — the frontend sends an
    /// image once — and empty everywhere after: the backend stores it and
    /// the log keeps `sha` instead, so a session that pasted twenty
    /// screenshots is a log of references rather than megabytes of base64
    /// re-read on every load (§9.6).
    #[serde(default)]
    pub data_base64: String,
    /// `<64 hex>` — the SHA-256 of the bytes, and the file's name under
    /// `sessions/<id>/attachments/`. Empty for a message logged before the
    /// store existed, which still carries its bytes inline.
    #[serde(default)]
    pub sha: String,
    /// Size of the stored bytes. Shown by the UI and used by nothing else.
    #[serde(default)]
    pub bytes: u64,
}

impl UserImage {
    /// The bytes are somewhere else — `sha` names the file that holds them.
    pub fn is_reference(&self) -> bool {
        self.data_base64.is_empty() && !self.sha.is_empty()
    }

    /// Extension for the stored file. The mime is what the sender declared,
    /// so an unknown one keeps its bytes under `.bin` rather than being
    /// refused: the image is already in the conversation either way.
    pub fn extension(&self) -> &'static str {
        match self.mime.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/bmp" => "bmp",
            _ => "bin",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame {
    pub id: u64,
    pub payload: Payload,
}

// Note: externally-tagged enums are used so bincode (v1) can deserialize.
// bincode doesn't support `#[serde(tag, content)]`-style internal tags because
// it doesn't preserve field names on the wire.

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Payload {
    ClientHello { protocol_version: u32 },
    ServerHello { protocol_version: u32, pid: u32, version: String },
    Request(Request),
    Response(Response),
    Event(Event),
    Ping,
    Pong,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    // Legacy demo requests (still used in the Communication tab).
    GetCounter,
    IncrementCounter { by: i64 },
    ResetCounter,
    ComputeFib { n: u32 },
    EchoText { text: String },
    Shutdown,

    // Chat / LLM control.
    SendUserMessage { session_id: u64, text: String, images: Vec<UserImage> },
    /// Rewrite an earlier prompt and re-run the conversation from it. `seq`
    /// is the [`MessageDump::seq`] of the user message being edited (also
    /// pushed live by [`Event::UserMessageStored`]); everything from it
    /// onwards leaves the model's view — durably, by a shadowing record, so
    /// the superseded turns stay in the log — and the edited text runs as a
    /// fresh turn carrying the original message's images.
    ///
    /// Refused while a turn is running: the rewind would race the loop's own
    /// appends. Answers `Ok`, or `Error` with the reason.
    EditUserMessage { session_id: u64, seq: u64, text: String },
    InterruptTurn   { session_id: u64 },
    /// Mint a session. `workspace_id` names the workspace whose directory
    /// the session works in (§3.9); `None` puts it in the process default
    /// folder and leaves it **Ungrouped**. The backend resolves the
    /// directory, stamps it into the session header, *then* attaches the
    /// session to the workspace — so the header is the proof of membership
    /// and an interrupted attach can only lose the account entry, never
    /// misfile a session.
    NewSession { workspace_id: Option<u64> },
    ListSessions,
    LoadSession   { session_id: u64 },
    DeleteSession { session_id: u64 },
    /// Give a session a title of the user's own. The auto-titler only fires
    /// while the title is still the one it wrote, so this pins it.
    RenameSession { session_id: u64, title: String },
    /// Move a session to another working directory (v35, port plan 3.2).
    /// Refused while it runs a turn or when the folder does not exist.
    SetSessionFolder { session_id: u64, cwd: std::path::PathBuf },
    /// Copy a session's *completed* turns into a fresh session — the same cut
    /// `subagent-fork` uses, so an in-flight turn never crosses. Answers
    /// `SessionCreated` with the new id.
    /// Fork at the last completed turn, or — with `before_seq` — just
    /// before that user message (dsh port plan 3.1, v35).
    ForkSession   { session_id: u64, before_seq: Option<u64> },
    /// Hide a session from the list. The log stays on disk; unlike
    /// `DeleteSession` nothing is lost.
    /// Archive a session. Refused while it has work running — a turn,
    /// background jobs, reminders — unless `stop`, which ends that work
    /// through its normal paths first (v35, port plan 3.4).
    ArchiveSession { session_id: u64, stop: bool },
    /// Undo an archive (v35, port plan 3.4).
    UnarchiveSession { session_id: u64 },
    /// The archived sessions, for the sidebar's archived view. Answered by
    /// `ArchivedSessions`.
    ListArchivedSessions,
    /// Substring search over every session's stored messages. Answers
    /// `SearchSessions`.
    SearchSessions { query: String },

    // Workspaces (§3.9). A workspace is the durable record of a directory
    // the user works in. The subsystem is invisible to models: no tool, no
    // prompt text, no session event — only these requests and the
    // `WorkspacesChanged` event.
    /// Answers `Workspaces`.
    ListWorkspaces,
    /// Register a directory. Idempotent per canonical path: registering one
    /// that is already known answers with the existing row rather than a
    /// duplicate. Answers `Workspaces`, or `Error` with the OS reason when
    /// the path is relative, missing or not a directory.
    CreateWorkspace { path: String, title: Option<String> },
    RenameWorkspace { id: u64, title: String },
    /// Drop the **registration only**. The directory, its files, the
    /// sessions and their logs are untouched; those sessions become
    /// Ungrouped.
    DeleteWorkspace { id: u64 },
    /// Reorder: place `id` before `before`, or last when it is `None`.
    MoveWorkspace { id: u64, before: Option<u64> },
    /// Reorder a session within its workspace's manual order. Membership
    /// itself follows the session's directory, so this never moves a session
    /// between workspaces.
    MoveSession { workspace_id: u64, session_id: u64, before: Option<u64> },
    /// Page through a session's **raw event log** — the ledger the Trajectory
    /// view draws (UI guide §10). Unlike `LoadSession`, which answers with the
    /// *derived* surface the model sees, this returns every line the log
    /// holds, shadowed ones included, so the view can show what the fold threw
    /// away. Rows come back in seq order from `from_seq` (inclusive), capped
    /// at `limit` (0, or more than the backend's own cap, takes the cap).
    /// Answers `SessionEvents`.
    LoadSessionEvents { session_id: u64, from_seq: u64, limit: u32 },
    ConnectLlm    { base_url: String, model: String, api_key: Option<String>, options: LlmOptions },
    /// Ask a provider what models it serves (`GET /v1/models`). Answered
    /// `Ok` immediately and reported by `ModelsListed` — the guide sketches a
    /// `Response::Models`, but a provider that is slow to answer would then
    /// stall the whole dispatcher loop, which the codebase forbids.
    ///
    /// The guide names the field `provider`; provider configs live on the
    /// frontend side here, so the frontend sends what the backend actually
    /// needs to make the call.
    ListModels    { base_url: String, api_key: Option<String> },
    DisconnectLlm,

    /// Everything the workspace can offer the "/" palette: the live skill
    /// registry plus the markdown-defined agents and commands on disk.
    ListCatalog,

    /// Run a harness command that never creates a model message (`compact`,
    /// `plan`, `permission`). Logged as `Command`, answered with
    /// `CommandResult`.
    RunCommand { session_id: u64, name: String, input: String },
    /// Switch a session's permission mode (`read-only | workspace-write |
    /// danger-full-access`). Durable; the model is told via runtime context.
    SetPermissionMode { session_id: u64, mode: PermissionMode },
    /// Enter (`active: true`) or leave plan mode. Leaving is normally done
    /// through the `exit-plan-mode` tool so the plan gets reviewed first.
    SetPlanMode { session_id: u64, active: bool },
    /// Select the session's agent preset (`agents/<name>.md`, guide §5.2):
    /// its body becomes the persona section of the system prompt and its
    /// `skills:` list restricts the registry the session dispatches
    /// against. `None` clears the selection. Refused once the session has
    /// produced a model message — a prompt prefix that changes mid-session
    /// discards the provider's cache and leaves half the transcript
    /// answering to rules no longer in force.
    SetSessionAgent { session_id: u64, name: Option<String> },
    /// Answer a pipeline approval request (`ApprovalRequested`).
    ResolveApproval { id: u64, allow: bool },
    /// Answer an `ask-user` / plan-review question (`QuestionAsked`).
    AnswerQuestion { id: u64, answer: String },

    /// Splice `text` into the *running* turn as a user message at its next
    /// hop, instead of queueing it as a separate turn. This is the user
    /// redirecting an agent mid-flight; with no turn running it is an
    /// ordinary send.
    SteerTurn { session_id: u64, text: String },
    /// Put non-user context into the session at the next hop (or at the
    /// start of the next turn when idle). Injected content is model-visible
    /// but never attributed to the user.
    InjectContext { session_id: u64, text: String },

    /// Rewrite a message still waiting in the queue. Addressed by the
    /// [`QueuedDump::id`] the last `QueueChanged` carried; a row already
    /// claimed by the loop is gone and the edit is answered with an error,
    /// because silently editing nothing looks identical to success.
    EditQueued { session_id: u64, id: u64, text: String },
    /// Drop a message from the queue before it ever runs.
    RemoveQueued { session_id: u64, id: u64 },
    /// Promote a queued message into a steer: it leaves the queue and joins
    /// the *running* turn at its next hop instead of waiting for one of its
    /// own. Meaningless with nothing running, and answered with an error
    /// then — the FE disables the action rather than sending it.
    SteerQueued { session_id: u64, id: u64 },

    /// Fold a session's log into the finished projections a client reads
    /// (guide §3.3): the counters under the title and the turn outline the
    /// sidebar jumps with. Pure over the log, so it is safe to ask for at
    /// any time — including while a turn is running, when it answers with
    /// what is durable so far.
    SessionStats { session_id: u64 },

    /// The end of a background job's output, for its open row in the
    /// transcript. Unlike the model's `job-output` it reads without
    /// consuming: the model still gets everything.
    JobTail { session_id: u64, id: String },

    /// Point the backend's *default* working directory — the folder an
    /// Ungrouped session is created in — at `path` without a restart
    /// (harness §3.9, UI §7.2). `None` resets it to the app's own root.
    /// Existing sessions keep the directory stamped in their header; only
    /// sessions created after this call read the new default.
    SetWorkingDir { path: Option<String> },

    /// Rate one assistant message (harness §3.7): `rating` is `1`, `-1` or
    /// `0` to clear. Log-only — the model never sees it — and useful as a
    /// label for `model-eval` later.
    /// `category` (one of [`FEEDBACK_CATEGORIES`]) or `note` on a poor
    /// rating also files a ticket.
    RateMessage {
        session_id: u64,
        seq:        u64,
        rating:     i8,
        category:   Option<String>,
        note:       Option<String>,
    },

    // Frontend telemetry — feeds the idealist's classifier.
    ReportFrontendError { module: String, message: String, traceback: Option<String> },

    // Idealist tickets (v30).
    /// Run the end-of-session investigator for this session now, instead
    /// of waiting for it to go idle. Answers `Ok`; the outcome arrives as
    /// `IdealistInvestigated` events.
    InvestigateSession { session_id: u64 },
    /// Answers `Tickets`.
    ListTickets,
    /// `status` is one of `open`, `resolved`, `wontfix`, `noise`. Answers
    /// `Tickets` with the updated list.
    SetTicketStatus { ticket_id: String, status: String },
    /// Open (or reopen) a session in the sica-rust checkout for fixing this
    /// ticket (v31). Answers `FixSession`; the draft is *not* sent — the
    /// FE puts it in the composer for a person to review.
    StartFixSession { ticket_id: String },
    /// One ticket with its whole markdown body (v33), for reading it in the
    /// app. Answers `TicketDetail`, or `Error` for an unknown id.
    GetTicket { ticket_id: String },

    // Memory (v32). Two memories: a session's own (a running summary and
    // the important things, in its log) and long-term memory (facts that
    // outlive a session, in `memories/long-term.json`).
    /// Every long-term memory, all scopes. Answers `Memories`.
    ListMemories,
    /// Add a long-term memory (`id: None`) or rewrite one. `project` is the
    /// folder it belongs to; `None` makes it global, so every session sees
    /// it. Answers `Memories`, or `Error` for empty text or an unknown id.
    SaveMemory { id: Option<String>, text: String, project: Option<PathBuf> },
    /// Answers `Memories`, or `Error` for an unknown id.
    DeleteMemory { id: String },
    /// Replace a session's memory with what a person wrote; an empty
    /// summary with no facts clears it. Answers `Ok`, and
    /// `SessionMemoryChanged` follows.
    SetSessionMemory { session_id: u64, summary: String, facts: Vec<String> },
    /// Bring a session's memory up to date now rather than when it next
    /// goes idle. Answers `Ok` — the work waits for any running turn and
    /// reports through `SessionMemoryUpdate` — or `Error` saying why
    /// nothing will run.
    RefreshSessionMemory { session_id: u64 },
    /// Ask for the scheduled tasks (v35, port plan Wave 5). Answers `Ok`;
    /// the list comes as `ScheduledTasksChanged`, like every later change.
    ListScheduledTasks,
    /// Pause, resume, run or delete a task. `rev` is the revision the person
    /// was looking at: a task that changed since is refused.
    ScheduledTaskAction { id: u64, rev: u64, action: TaskAction },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    CounterValue { value: i64 },
    FibResult    { n: u32, value: u128 },
    Echoed       { text: String },
    Ok,
    Error        { message: String },
    SessionList    { sessions: Vec<SessionMeta> },
    /// Content-search hits, newest first, capped by the backend.
    SessionSearch  { hits: Vec<SessionHit> },
    ArchivedSessions { sessions: Vec<SessionMeta> },
    SessionCreated { id: u64 },
    SessionLoaded  { session: SessionDump },
    /// The whole workspace projection. It is small — one row per registered
    /// directory — so every mutation answers with all of it rather than a
    /// delta the frontend would have to reconcile.
    Workspaces     { rows: Vec<WorkspaceDump>, ungrouped: Vec<u64> },
    Catalog        { entries: Vec<CatalogEntry> },
    /// Outcome text of a `RunCommand` (shown in the log panel; never model
    /// history).
    CommandResult  { text: String },
    /// One page of a session's raw event log (`LoadSessionEvents`).
    SessionEvents  {
        session_id: u64,
        events:     Vec<EventDump>,
        /// Every request envelope the rows in this page point at, sent once
        /// each rather than copied onto every row — a system prompt is
        /// kilobytes and a page is hundreds of rows. Includes the envelope
        /// in force when the page opens, whose own row may be pages back.
        envelopes:  Vec<EnvelopeDump>,
        /// How many events the log holds, so the view can say "200 of 1204"
        /// without loading the rest.
        total:      u32,
        /// Seq to ask for next, or `None` when this page reached the end.
        next_seq:   Option<u64>,
    },
    /// Session projections (`SessionStats`). `through_seq` says how much of
    /// the log the numbers cover, so a client can tell a stale answer from
    /// a current one instead of guessing.
    SessionStats {
        session_id:  u64,
        stats:       StatsDump,
        /// One row per turn, oldest first.
        outline:     Vec<TurnRowDump>,
        through_seq: u64,
    },
    /// Answer to `JobTail`. `status` is `gone` for a job this backend does
    /// not know, which is every job of an earlier run of the app.
    JobTail {
        session_id: u64,
        id:         String,
        status:     String,
        running:    bool,
        text:       String,
    },
    /// Every improvement ticket, newest `last_seen` first.
    Tickets { tickets: Vec<TicketSummary> },
    /// `StartFixSession`: the session to switch to and the prompt to put in
    /// its composer.
    FixSession { session_id: u64, ticket_id: String, draft: String },
    /// `GetTicket` (v33): the summary again (it may have moved on since the
    /// list) and the ticket file's markdown body, front-matter stripped.
    TicketDetail { ticket: TicketSummary, body: String },
    /// Every long-term memory (v32), global ones first, then by folder,
    /// oldest first within each.
    Memories { memories: Vec<MemoryDump> },
}

/// One long-term memory (v32): a single fact that outlives the session it
/// was learned in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryDump {
    pub id:         String,
    pub text:       String,
    /// The folder it belongs to. `None` is global: every session sees it.
    pub project:    Option<PathBuf>,
    /// Unix seconds.
    pub created_at: i64,
    pub updated_at: i64,
    /// `model` (the `remember` tool), `user` (Settings › Memory) or `auto`
    /// (promoted from a session's memory by the background keeper).
    pub source:     String,
    /// The session it came from, when one did.
    pub session:    Option<u64>,
}

/// A session's short-term memory (v32): what it is about, what has been
/// done, and the important things worth keeping verbatim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionMemoryDump {
    pub summary:     String,
    pub facts:       Vec<String>,
    /// `auto` (the background keeper), `model` or `user`.
    pub author:      String,
    /// Unix milliseconds of the write.
    pub updated_at:  i64,
    /// The newest log seq the writer had read.
    pub through_seq: u64,
}

/// One improvement ticket as the FE lists it (`idealist_workspace/tickets`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TicketSummary {
    pub id:           String,
    /// The ticket's heading: what failed, in one line (v33).
    pub title:        String,
    /// The heuristic analysis written when the ticket was opened — what to
    /// try before anyone has investigated (v33). May be empty.
    pub hint:         String,
    /// The latest investigation's root cause and proposed fix, and the files
    /// it names (v33). Capped; the ticket file has the full text.
    pub root_cause:   Option<String>,
    pub fix:          Option<String>,
    pub files:        Vec<String>,
    /// `open` · `investigating` · `diagnosed` · `investigation_failed` ·
    /// `resolved` · `wontfix` · `noise`.
    pub status:       String,
    /// `tool_call` · `turn_error` · `llm_connect` · `panic` · … .
    pub origin:       String,
    pub module:       String,
    pub severity:     String,
    pub occurrences:  u32,
    pub regressions:  u32,
    pub first_seen:   String,
    pub last_seen:    String,
    pub sessions:     Vec<u64>,
    pub last_message: String,
    /// The investigator's verdict, once there is one.
    pub category:     Option<String>,
    pub confidence:   Option<String>,
    pub lesson:       Option<String>,
    /// The session opened to fix it, once there is one (v31).
    pub fix_session:  Option<u64>,
    /// The ticket file, for "open in editor".
    pub path:         String,
}

/// Which family an [`EventDump`] belongs to — the ledger's tinted kind tag
/// (UI guide §10). Deliberately coarser than `sica_core::event::EventKind`:
/// the view groups rows by what they *mean* to a reader, and a kind written
/// by a newer backend lands in `Other` rather than breaking the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventTag {
    /// Session lifecycle: created, retitled, archived.
    System,
    /// `TurnStart` / `TurnEnd` — the ledger's turn headers.
    Turn,
    User,
    Assistant,
    /// Harness-injected context (`/name` bodies, instructions, notices).
    Context,
    /// A dispatched tool call.
    Tool,
    /// Its outcome.
    ToolResult,
    /// A compaction summary or a rewind: the two shadowing mechanisms.
    Compacted,
    /// A failed LLM attempt that was retried — a *failed* request boundary.
    Retry,
    /// Prompt size after a completed hop — the request boundary.
    Usage,
    /// The system prompt / tools / options a request went out with.
    Prompt,
    /// A harness command that never made a model message.
    Command,
    Approval,
    /// A user hook ran (guide §13.1).
    Hook,
    Goal,
    Job,
    Other,
}

impl EventTag {
    /// Short uppercase label for the ledger's tag column.
    pub fn label(self) -> &'static str {
        match self {
            EventTag::System => "SYSTEM",
            EventTag::Turn => "TURN",
            EventTag::User => "USER",
            EventTag::Assistant => "ASSISTANT",
            EventTag::Context => "CONTEXT",
            EventTag::Tool => "TOOL",
            EventTag::ToolResult => "RESULT",
            EventTag::Compacted => "COMPACTED",
            EventTag::Retry => "RETRY",
            EventTag::Usage => "USAGE",
            EventTag::Prompt => "PROMPT",
            EventTag::Command => "COMMAND",
            EventTag::Approval => "APPROVAL",
            EventTag::Hook => "HOOK",
            EventTag::Goal => "GOAL",
            EventTag::Job => "JOB",
            EventTag::Other => "OTHER",
        }
    }
}

/// One line of a session's event log, flattened for the wire.
///
/// A protocol-safe mirror of `sica_core::event::SessionEvent`: the `protocol`
/// crate stays leaf-level (no dep on `sica-core`), and the fold's own types
/// never have to become bincode-safe. Every field is something a ledger row
/// or the inspector reads — nothing here is re-parsed from prose on the
/// frontend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDump {
    /// The durable seq — the ledger's `#` column, and the handle the Inspect
    /// pill on a tool row jumps to.
    pub seq:        u64,
    /// Unix time in **milliseconds** (the log's own resolution).
    pub ts:         i64,
    pub tag:        EventTag,
    /// One-line ledger text.
    pub text:       String,
    /// The request side, for the inspector: a tool call's resolved arguments,
    /// a message's full body, a command's input.
    pub payload:    String,
    /// The response side: a tool result's summary, a compaction's summary, an
    /// assistant message's reasoning.
    pub result:     String,
    /// The provider's own `usage`, on the events that carry it (`TokenUsage`).
    pub tokens_in:  u32,
    pub tokens_out: u32,
    /// Outcome, where the event has one (tool results, commands, turn ends).
    pub ok:         Option<bool>,
    /// `true` when a later `Replace` or `Rewind` shadows this event: it is
    /// still in the log but the model no longer sees it. Showing these is the
    /// whole point of the view.
    pub shadowed:   bool,
    /// The span a shadowing event covers (`Replace` / `Rewind`), so the row
    /// can say what it erased.
    pub shadows:    Option<(u64, u64)>,
    /// The `ToolCall` seq this row joins to: its own seq on a call, the call
    /// it answers on a result.
    pub call_seq:   Option<u64>,
    /// Turn this row belongs to, from the enclosing `TurnStart`.
    pub turn_id:    Option<u64>,
    /// The event as the log stores it — the inspector's Raw tab.
    pub raw:        String,
    /// Seq of the [`EnvelopeDump`] in force at this row: the newest request
    /// envelope at or before it. `None` for rows written before the first
    /// request of the session — and for every row of a log written by a
    /// backend that did not record envelopes.
    pub envelope:   Option<u64>,
}

/// One request envelope, as the inspector's System Prompt / Tools / Options
/// / Schema tabs read it. Sent alongside a page of [`EventDump`]s and joined
/// by [`EventDump::envelope`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvelopeDump {
    /// Seq of the envelope's own log event — the join key.
    pub seq:         u64,
    pub ts:          i64,
    /// Hash of the three bodies together; two rows carrying the same
    /// fingerprint went out with the same prompt.
    pub fingerprint: u64,
    /// The composed system prompt, verbatim.
    pub system:      String,
    /// The `tools` array, pretty-printed. Empty in text-protocol mode, where
    /// the catalogue lives inside `system`.
    pub tools:       String,
    /// Sampling and mode options, as JSON.
    pub options:     String,
}

/// Counters folded from a session's log (`sica_core::project::SessionStats`).
///
/// Counts *events*, not the derived surface: a turn compaction later shadowed
/// still happened, and a stats line that shrank when the context was
/// compacted would be lying about the session's history.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatsDump {
    pub user_msgs:      u32,
    pub assistant_msgs: u32,
    pub tool_calls:     u32,
    /// Tool results that came back `ok: false`. Policy denials count — a
    /// refused call is a call that did not do its work.
    pub tool_failures:  u32,
    /// Failed LLM attempts that were re-run.
    pub retries:        u32,
    pub turns:          u32,
    /// First event to last, in milliseconds.
    pub wall_ms:        i64,
}

/// One turn of the outline (`sica_core::project::TurnOutline`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnRowDump {
    pub turn_id:         u64,
    /// First non-empty line of the opening user message, capped for a row.
    /// Empty for a turn no user message opened (a goal round).
    pub first_user_line: String,
    /// `human` / `goal round` / `followup`.
    pub source:          String,
    /// Hops the turn took. `0` while it is still running.
    pub hops:            u8,
    /// Empty while the turn is still running.
    pub finish_reason:   String,
    /// Seq of the `TurnStart` — what a "jump to turn" click carries into the
    /// Trajectory view.
    pub start_seq:       u64,
    pub ts_start:        i64,
    pub ts_end:          i64,
    pub tool_calls:      u32,
    /// The turn's statistics row (v35).
    #[serde(default)]
    pub perf:            TurnPerf,
}

/// One turn's cost and timing, summed over its hops from the log's
/// `TokenUsage` and tool rows (dsh port plan 6.7). Zero where the log does
/// not say: a provider that sends no usage, a log older than the fields.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnPerf {
    /// Prompt tokens of the turn's last hop: how full the context was.
    pub context:  u32,
    /// Prompt tokens summed over the hops (the cache-hit denominator).
    pub prompt:   u32,
    /// Completion tokens summed over the hops.
    pub output:   u32,
    /// Prompt tokens the server took from its cache, summed.
    pub cached:   u32,
    /// Whether any hop reported a cache reading. A server that never does
    /// has no hit rate, which is not the same as a rate of 0%.
    pub cache_reported: bool,
    /// First hop's request to first token.
    pub ttft_ms:  u64,
    /// The model's time over all hops, request out to stream end.
    pub model_ms: u64,
    /// The generating part of `model_ms` (each hop's time after its first
    /// token): the denominator of output speed.
    pub gen_ms:   u64,
    /// Tool time: each call's dispatch to its result, summed.
    pub tool_ms:  u64,
}

impl TurnPerf {
    /// Token-weighted cache hit, percent: cached over prompt across hops.
    pub fn cache_hit_pct(&self) -> Option<u32> {
        (self.cache_reported && self.prompt > 0)
            .then(|| (u64::from(self.cached) * 100 / u64::from(self.prompt)) as u32)
    }

    /// Output tokens per second of generation.
    pub fn output_speed(&self) -> Option<f32> {
        (self.gen_ms > 0 && self.output > 0).then(|| self.output as f32 * 1000.0 / self.gen_ms as f32)
    }
}

/// Which family a [`CatalogEntry`] belongs to. Drives the group headings in
/// the frontend's "/" palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogKind {
    /// A callable skill from the live `SkillRegistry` — the Rust built-ins
    /// plus every `skills/*.md`.
    Skill,
    /// A markdown persona from `agents/*.md`.
    Agent,
    /// A markdown prompt from `commands/*.md`. The frontend's own app actions
    /// (`/new`, `/stop`, …) share this kind but never travel over the wire.
    Command,
}

/// One selectable row in the "/" palette.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub kind:        CatalogKind,
    pub name:        String,
    pub description: String,
    /// Ordered positional argument names, as declared by the skill or by the
    /// file's `positional:` frontmatter. Empty when the entry takes none.
    pub args:        Vec<String>,
    /// Display path of the file backing this entry, when there is one. Shown
    /// as the row's hover text so the user can find the file to edit.
    pub source:      Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: u64,
    pub title: String,
    pub created_at: i64,
    /// Timestamp of the session's newest event (falls back to `created_at`
    /// for a session that has none yet). The sidebar orders on this and
    /// renders it as a relative bucket (§4.2).
    #[serde(default)]
    pub updated_at: i64,
    /// The directory this session works in (§3.9). `None` for a session
    /// created before sessions had their own — it runs in the process
    /// default and groups as Ungrouped.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// The session holds at least one active reminder (harness §12.8) —
    /// the sidebar's non-interactive alarm glyph. Best-effort: it says the
    /// list is non-empty, not that a live runtime will deliver it.
    #[serde(default)]
    pub scheduled: bool,
    /// Set on a delegated agent's session (v35, port plan 4.1): the
    /// sidebar nests it under its parent.
    #[serde(default)]
    pub child_of: Option<ChildOf>,
}

/// Which session delegated another, from which call, and under what name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChildOf {
    pub session_id: u64,
    pub name:       String,
    /// Seq of the parent's `ToolCall`.
    pub call_seq:   u64,
}

/// One orchestrated run as the transcript draws it (UI guide §6.11):
/// `workflow` or `agent-team`, rebuilt from the four durable rows the
/// backend writes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunDump {
    pub run_id: u64,
    /// The `ToolCall` seq this run belongs to — how the frontend finds the
    /// row to draw it under.
    pub call_seq: u64,
    /// `running | done | failed`.
    pub state: String,
    /// The run started and never ended. Live that means running; once the
    /// turn is over it means **interrupted**, which is the case the four
    /// rows exist to make visible.
    pub open: bool,
    pub phases: Vec<RunPhaseDump>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunPhaseDump {
    /// Empty for a script that never called `phase()`.
    pub title: String,
    pub members: Vec<RunMemberDump>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMemberDump {
    pub label: String,
    /// `running | done | failed`.
    pub state: String,
}

/// One registered workspace (§3.9).
///
/// `sessions` is a **manual** order — a new session is prepended, activity
/// never reorders it — and holds only sessions whose own header agrees with
/// this workspace's path, so a stale account entry is filtered out here
/// rather than shown as a session that is not there.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceDump {
    pub id: u64,
    pub path: PathBuf,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub sessions: Vec<u64>,
    /// The directory is not there *right now*. Answered live and never
    /// stored: an unmounted drive is a status, not a deletion.
    pub missing: bool,
}

/// One content-search hit: the session that matched plus the line it matched
/// on, so the result row can show why it is there (§4.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHit {
    pub id: u64,
    pub title: String,
    pub snippet: String,
    pub updated_at: i64,
}

/// Wire-format dump of a full session's history. Kept separate from
/// `sica_core::session::Session` so the `protocol` crate stays leaf-level
/// (no dep on `sica-core`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionDump {
    pub id: u64,
    pub title: String,
    pub created_at: i64,
    pub messages: Vec<MessageDump>,
    /// Current permission mode — drives the FE status-bar pill without a
    /// second round-trip.
    #[serde(default)]
    pub permission_mode: PermissionMode,
    /// Whether plan mode is active — drives the FE composer toggle.
    #[serde(default)]
    pub plan_active: bool,
    /// Latest durable todo list — drives the FE checklist on reload.
    #[serde(default)]
    pub todos: Vec<TodoItem>,
    /// Selected agent preset (`agents/<name>.md`), when the session runs
    /// one — drives the FE composer chip without a second round-trip.
    #[serde(default)]
    pub agent: Option<String>,
    /// Orchestrated runs this session holds (§6.11), rebuilt from the log
    /// so a reload draws the same tree the live events drew.
    #[serde(default)]
    pub runs: Vec<WorkflowRunDump>,
    /// Active reminders (harness §12.8), the header popover's rows.
    #[serde(default)]
    pub schedules: Vec<ScheduleDump>,
    /// The session's own memory (v32), when it has one.
    #[serde(default)]
    pub memory: Option<SessionMemoryDump>,
    /// For a fork, the last seq it inherited: the transcript draws
    /// "Inherited history above" after the last message at or before it
    /// (v35, port plan 3.1).
    #[serde(default)]
    pub inherited_through: Option<u64>,
}

/// One active reminder as the frontend draws it (UI guide §6.10). Only
/// durable facts cross the wire: whether it is overdue is derived from the
/// viewer's clock, as dsh does, so the row never disagrees with the time
/// the user is looking at.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleDump {
    pub id: String,
    pub prompt: String,
    /// `after` | `at` | `every`.
    pub rule: String,
    /// Next target, unix seconds UTC.
    pub fire_at: i64,
    /// Interval for an `every` record; `None` for a one-shot.
    pub every_seconds: Option<u64>,
}

/// A task that sends its prompt on a schedule (v35, port plan Wave 5). The
/// store on disk holds the same type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub id: u64,
    /// Goes up with every edit; an edit names the one it read.
    pub rev: u64,
    pub title: String,
    pub prompt: String,
    /// `DTSTART…` and `RRULE:…`, a line each.
    pub rrule: String,
    pub target: TaskTarget,
    /// Where a session this task opens works.
    pub cwd: std::path::PathBuf,
    pub status: TaskStatus,
    /// The next occurrence, unix seconds UTC. In the past: it is waiting
    /// for its session, for the model, or for the app to be open.
    pub next_at: Option<i64>,
    /// "Run now" was asked for and has not happened yet.
    #[serde(default)]
    pub run_now: bool,
    #[serde(default)]
    pub last: Option<TaskDelivery>,
    /// Why the app paused it.
    #[serde(default)]
    pub problem: Option<String>,
}

impl ScheduledTask {
    /// Whether this task goes on delivering to `session_id`.
    pub fn delivers_to(&self, session_id: u64) -> bool {
        self.status == TaskStatus::Active && self.target.session() == Some(session_id)
    }
}

/// The order is the one a list is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Active,
    Paused,
    /// Its rule has no further occurrence.
    Ended,
}

/// Which session gets a task's message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskTarget {
    ThisSession { session_id: u64 },
    /// One new session, opened at the first delivery and used again.
    NewOnce { session_id: Option<u64> },
    /// A new session for every delivery.
    New,
}

impl TaskTarget {
    /// The session every further delivery goes to, when there is one.
    pub fn session(&self) -> Option<u64> {
        match self {
            TaskTarget::ThisSession { session_id } => Some(*session_id),
            TaskTarget::NewOnce { session_id } => *session_id,
            TaskTarget::New => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDelivery {
    pub occurrence_at: i64,
    pub delivered_at: i64,
    pub session_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskAction {
    Pause,
    Resume,
    RunNow,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDump {
    /// Seq of the log event that produced this entry — the durable handle a
    /// message keeps across restarts. [`Request::EditUserMessage`] addresses
    /// a prompt by it. `0` in dumps written before the field existed.
    #[serde(default)]
    pub seq: u64,
    pub role: String,
    pub content: String,
    pub reasoning: Option<String>,
    #[serde(default)]
    pub images: Vec<UserImage>,
    /// On `tool`-role messages: the skill that ran, recovered from the
    /// session's event log so a reloaded transcript can rebuild its tool
    /// chips. `None` for messages migrated from the pre-event-log format.
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_ok: Option<bool>,
    #[serde(default)]
    pub tool_args_preview: Option<String>,
    #[serde(default)]
    pub tool_expectation: Option<String>,
    /// Identity of the call within its session, so a reloaded transcript can
    /// rebuild the same rows a live `ToolCallStarted` would. This is the seq
    /// of the durable `ToolCall` event, not the process-local tool id — the
    /// latter does not survive a restart.
    #[serde(default)]
    pub tool_call_id: Option<u64>,
    /// Parent call, when the log recorded one. Only top-level calls reach the
    /// session log today (nested `SkillContext::sub` calls are live events
    /// only), so this is `None` on reload and the rows render flat.
    #[serde(default)]
    pub tool_parent_id: Option<u64>,
    #[serde(default)]
    pub tool_depth: u8,
    /// Resolved arguments as JSON text — the expanded row's body (§3.4).
    #[serde(default)]
    pub tool_args_json: Option<String>,
    /// On `context`-role messages: why the harness injected them — the
    /// `ContextSource` label (`/name`, `instructions`, `runtime context`,
    /// `tool notice`…). Lets the FE present each kind without re-parsing
    /// prose.
    #[serde(default)]
    pub context_source: Option<String>,
    /// The user's rating of an assistant message (`1` / `-1`), when they
    /// gave one (harness §3.7). Log-only bookkeeping the transcript shows
    /// as a lit thumb.
    #[serde(default)]
    pub feedback: Option<i8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LlmState {
    Disconnected,
    Connecting,
    Ready { model: String, context_window: u32 },
    Error { message: String },
}

/// What the prompt is made of, per [`Event::TokenUsage`]. All counts are
/// approximate (heuristic or usage-anchored, never both mixed within one
/// field).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenBreakdown {
    /// The system prompt (composed sections).
    pub system: u32,
    /// The native `tools` array (0 in text-protocol mode).
    pub tools: u32,
    /// The derived conversation history.
    pub history: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TicketKind {
    BeFix,
    FeBug,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    Heartbeat { uptime_secs: u64, counter: i64 },
    Progress  { request_id: u64, percent: u8 },
    LogLine   { level: String, message: String },

    // LLM connection state.
    LlmStateChanged { state: LlmState },

    // Streaming turn lifecycle.
    TurnStarted   { session_id: u64, turn_id: u64 },
    /// A user message reached the session log, with the seq it landed at.
    /// Emitted once per turn-opening message (never for a steer), so the
    /// frontend can offer [`Request::EditUserMessage`] on a prompt it has
    /// only ever seen live — without it, editing would work solely on a
    /// transcript reloaded from disk.
    UserMessageStored { session_id: u64, seq: u64 },
    AssistantDelta {
        session_id: u64,
        turn_id: u64,
        content: String,
        reasoning: String,
    },
    TurnFinished {
        session_id: u64,
        turn_id: u64,
        finish_reason: String,
    },

    /// A delegated agent's session started or ended (v35, port plan 4.1).
    /// Not `TurnStarted` / `TurnFinished`: those drive the request the
    /// person is waiting on, and a child runs inside its parent's.
    ChildSessionChanged { session_id: u64, parent: u64, running: bool, ok: bool },

    /// Emitted after the auto-title agent renames a session. Lets the FE
    /// sidebar update without polling `ListSessions`.
    SessionTitleChanged { session_id: u64, title: String },

    /// Pushed after every workspace mutation, carrying the whole projection
    /// (§3.9). Same shape as `Response::Workspaces`.
    WorkspacesChanged { rows: Vec<WorkspaceDump>, ungrouped: Vec<u64> },

    /// One orchestrated run changed (§6.11), carrying the whole run rather
    /// than the edge that moved it: a run is a handful of rows, and a
    /// frontend that reconciled edges could drift from the log the same
    /// tree is rebuilt from on reload.
    WorkflowRunChanged { session_id: u64, run: WorkflowRunDump },

    // Live token meter (fixes the stale-meter bug from Python).
    //
    // `used` is prompt + generated-so-far, `limit` is the model's full context
    // window, and `budget` is the slice of that window available to the prompt
    // (window minus the reply reserve) — the denominator auto-compaction
    // measures against, and the one the status-bar percentage uses.
    // `breakdown` says what the prompt is made of (system / tools / history)
    // when the backend could compute it.
    TokenUsage {
        session_id: u64,
        used: u32,
        limit: u32,
        budget: u32,
        breakdown: Option<TokenBreakdown>,
    },

    /// Answer to [`Request::ListModels`]. `models` is empty when the fetch
    /// failed; `error` then says why.
    ModelsListed {
        base_url: String,
        models:   Vec<String>,
        error:    Option<String>,
    },

    /// A step-level LLM retry is under way (`chat.rs` classified the failure
    /// as retryable and is sleeping out the backoff). The durable `LlmRetry`
    /// log event is the record; this is the live push that lets the FE draw
    /// the retry chain on the turn instead of leaving it to the log panel.
    LlmRetry {
        session_id: u64,
        attempt:    u32,
        max:        u32,
        delay_ms:   u64,
        reason:     String,
    },

    /// One completed turn's accounting, emitted once at `TurnEnd`. Unlike
    /// [`Event::TokenUsage`] — which is the live per-session meter — these are
    /// the totals for this turn alone, summed over its hops, and they feed the
    /// turn tail's usage and time pills.
    TurnUsage {
        session_id:  u64,
        turn_id:     u64,
        /// Prompt tokens, summed over the turn's hops (provider `usage` when
        /// the provider sent one; 0 when it never did).
        prompt:      u32,
        /// Completion tokens, summed the same way.
        completion:  u32,
        /// Characters of reasoning the turn produced — a proxy the FE renders
        /// as a "(+reasoning)" note; providers do not break it out.
        reasoning:   u32,
        /// Wall-clock time of the whole turn, hops and tool calls included.
        duration_ms: u64,
        /// Time to the first streamed token of the turn's first hop.
        ttft_ms:     u64,
        /// Seq of the turn's final `AssistantMessage` — the handle the
        /// tail's thumbs rate (`Request::RateMessage`, harness §3.7). `0`
        /// when the turn produced no assistant message.
        #[serde(default)]
        last_seq:    u64,
    },

    /// Auto-compaction started: the assembled prompt crossed
    /// [`COMPACT_TRIGGER_PCT`] of the prompt budget and the older half of the
    /// history is being summarised.
    ContextCompacting { session_id: u64 },

    /// Auto-compaction finished. On success `folded` messages were replaced by
    /// a single summary message and the history shrank from `before_tokens` to
    /// `after_tokens` (approximate counts, history only — the system preamble
    /// is not included). On failure (`ok == false`) history was left untouched
    /// and the trimmer takes over as the backstop.
    ContextCompacted {
        session_id:    u64,
        ok:            bool,
        folded:        u32,
        before_tokens: u32,
        after_tokens:  u32,
        /// The summary the compactor wrote; empty when `ok == false`.
        summary:       String,
        /// Oversized older tool results replaced by head/tail windows during
        /// this pass (the pruner). `folded == 0` with `pruned > 0` means the
        /// pruner alone cleared the pressure and no summary was written.
        pruned:        u32,
    },

    // Tool-call / sub-agent UI events. Nested calls inherit parent_id.
    //
    // `args_preview` carries the natural-language rendering of the call as
    // emitted by the model (e.g. `read-file 'skills/run-cli.md'`), and
    // `expectation` carries the text after the `>` separator — what the main
    // agent wants the sub-agent to focus its summary on.
    ToolCallStarted {
        id: u64,
        parent_id: Option<u64>,
        depth: u8,
        name: String,
        args_preview: String,
        expectation: String,
        /// The resolved arguments as JSON text — what the expanded row needs
        /// to render a real body (the command for a terminal block, the
        /// `old`/`new` pair for a diff, the path for a read). `args_preview`
        /// is a one-line rendering and is truncated; this is not.
        #[serde(default)]
        args_json: String,
        /// Seq of the durable `EventKind::ToolCall` this dispatch logged —
        /// the handle the Inspect pill (UI guide §3.4) jumps to in the
        /// Trajectory view, and the same identity a reloaded transcript
        /// rebuilds its rows from (`MessageDump::tool_call_id`). Without it
        /// a live row and a reloaded one would carry different ids for the
        /// same call. `0` when the call was never logged — a nested
        /// `SkillContext::sub` call, or a standalone sub-agent outside a
        /// session (teammates, evals).
        #[serde(default)]
        call_seq: u64,
    },
    ToolCallFinished {
        id: u64,
        ok: bool,
        /// The model-visible outcome: the expectation summariser's paraphrase
        /// when one ran, else the same text as `output`.
        summary: String,
        /// The tool's own output as the model received it — spill-aware (the
        /// head/tail digest when the raw text went to disk) but *before* the
        /// expectation summariser paraphrased it. This is what the expanded
        /// row shows.
        #[serde(default)]
        output: String,
        /// Wall-clock time of the whole dispatch, pipeline included.
        #[serde(default)]
        duration_ms: u64,
    },

    // Idealist daemon signals.
    IdealistStatus {
        activity: String,
        severity: Severity,
        last_ticket: Option<String>,
    },
    IdealistTicketWritten {
        path: String,
        kind: TicketKind,
        /// Fingerprint-derived id; the same failure always files here.
        ticket_id:   String,
        occurrences: u32,
        /// A `resolved` ticket fired again.
        reopened:    bool,
    },
    /// The end-of-session investigator finished one ticket. `ok = false`
    /// means it ran but produced nothing usable (see the ticket body).
    /// `auto_fix_session` opened a fix session for a sure harness bug
    /// (v31). The FE keeps `draft` for when the person opens that session;
    /// nothing has been sent.
    FixSessionReady {
        session_id: u64,
        ticket_id:  String,
        draft:      String,
    },
    IdealistInvestigated {
        ticket_id:  String,
        session_id: u64,
        ok:         bool,
        category:   Option<String>,
        confidence: Option<String>,
        summary:    String,
    },

    // Wave 3 control plane (guide §10–§11).
    /// A pipeline policy returned `Ask`: the FE shows an Allow-once / Deny
    /// strip and answers with `ResolveApproval`. Times out to deny.
    ApprovalRequested {
        id: u64,
        session_id: u64,
        skill: String,
        args_preview: String,
        reason: String,
    },
    /// The `ask-user` skill (or plan review) needs a human answer. The FE
    /// shows a modal and answers with `AnswerQuestion`. Times out to none.
    QuestionAsked {
        id: u64,
        session_id: u64,
        question: String,
        /// The longer body under the headline: what the asker wants the
        /// person to read before choosing. Kept apart from `question` so the
        /// takeover can render the two at their own weights instead of the
        /// asker packing both into one string.
        detail: Option<String>,
        options: Vec<String>,
        /// Options are checkboxes rather than one-of: several may be picked,
        /// and the answer is the picked labels joined. Meaningless with no
        /// options.
        multi: bool,
    },
    /// The durable `todo-write` list changed. The FE renders a checklist;
    /// it clears on the next `TurnStarted`.
    TodosChanged {
        session_id: u64,
        items: Vec<TodoItem>,
    },
    /// Plan mode flipped (via `/plan`, `SetPlanMode`, or `exit-plan-mode`).
    PlanModeChanged {
        session_id: u64,
        active: bool,
    },
    /// Permission mode flipped (via `/permission` or `SetPermissionMode`).
    PermissionModeChanged {
        session_id: u64,
        mode: PermissionMode,
    },
    /// The session's agent preset changed (via `/agent` or
    /// `SetSessionAgent`), or was pushed on load. `None` is no preset —
    /// the default persona-less prompt.
    SessionAgentChanged {
        session_id: u64,
        name: Option<String>,
    },
    /// The session's inbox changed: `queued` user messages are waiting to
    /// run as their own turns once the current one ends. `accepted` says
    /// what the arriving item became — `"queued"`, `"steered"` or
    /// `"injected"` — so the FE can label the message it just optimistically
    /// rendered instead of leaving it looking stalled.
    InboxChanged {
        session_id: u64,
        queued: u32,
        accepted: String,
    },
    /// The queued user messages themselves, in the order they will run.
    /// `InboxChanged` says *how many* are waiting; this says *what* they
    /// are, which is what the composer's queue dock renders. Carries the
    /// whole list so the frontend never reconciles deltas, and is pushed on
    /// session load as well as on every change.
    QueueChanged {
        session_id: u64,
        rows: Vec<QueuedDump>,
    },
    /// A session's background jobs changed — one started, finished or was
    /// killed. Carries the whole list so the FE never has to reconcile
    /// deltas.
    JobsChanged {
        session_id: u64,
        jobs: Vec<JobDump>,
    },
    /// A session's durable goal changed — created, edited, a round started,
    /// paused, completed or blocked. `None` means the session has no goal.
    GoalChanged {
        session_id: u64,
        goal: Option<GoalDump>,
    },
    /// A session's active reminders changed (harness §12.8): one was
    /// created, deleted or delivered. The whole list, like every other
    /// pushed projection, so the FE never reconciles deltas.
    SchedulesChanged {
        session_id: u64,
        rows: Vec<ScheduleDump>,
    },
    /// Every scheduled task, after any of them changed (v35).
    ScheduledTasksChanged { tasks: Vec<ScheduledTask> },
    /// A session's memory changed (v32) — the keeper updated it, the model
    /// remembered something for this session, or a person edited it — or
    /// was pushed on session load. `None` means it has none.
    SessionMemoryChanged {
        session_id: u64,
        memory: Option<SessionMemoryDump>,
    },
    /// The background keeper started (`running: true`) or stopped working
    /// on a session's memory. `error` says why a pass produced nothing;
    /// `None` with `running: false` is a pass that finished, whether or not
    /// it found anything to change.
    SessionMemoryUpdate {
        session_id: u64,
        running: bool,
        error: Option<String>,
    },
    /// The long-term store changed (v32): the whole list, like every other
    /// pushed projection, so the frontend never reconciles deltas.
    MemoriesChanged {
        memories: Vec<MemoryDump>,
    },
    /// The model changed the text protocol's call syntax with `set-dialect`
    /// (v34). The backend already applies it to the live connection; the
    /// frontend writes it to the active provider's file, so the choice the
    /// model made for itself is still there on the next connect.
    ToolDialectChanged {
        dialect: ToolDialect,
    },
}

/// Where a session's durable objective stands (guide §12.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GoalPhase {
    /// Rounds may run.
    Active,
    /// Held by a human; rounds do not run until resumed.
    Paused,
    /// Reached. Terminal.
    Completed,
    /// Stopped on something the agent cannot resolve. Terminal until a
    /// human edits the goal.
    Blocked,
}

impl GoalPhase {
    pub fn label(&self) -> &'static str {
        match self {
            GoalPhase::Active => "active",
            GoalPhase::Paused => "paused",
            GoalPhase::Completed => "completed",
            GoalPhase::Blocked => "blocked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" => Some(GoalPhase::Active),
            "paused" => Some(GoalPhase::Paused),
            "completed" => Some(GoalPhase::Completed),
            "blocked" => Some(GoalPhase::Blocked),
            _ => None,
        }
    }

    /// Terminal phases never run another round, whatever the round budget
    /// says.
    pub fn is_terminal(&self) -> bool {
        matches!(self, GoalPhase::Completed | GoalPhase::Blocked)
    }
}

/// A session's goal as the FE sees it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalDump {
    pub id:             u64,
    pub revision:       u32,
    pub objective:      String,
    pub phase:          GoalPhase,
    pub rounds_started: u32,
    pub max_rounds:     u32,
    pub blocker:        Option<String>,
    /// Whether the round driver will actually start rounds. Process-local
    /// and never persisted: after a backend restart an active goal comes
    /// back disarmed, so a reboot can never resume an autonomous loop the
    /// user has not asked for again.
    pub armed:          bool,
}

/// One user message waiting in a session's inbox (`Event::QueueChanged`).
///
/// `id` is stable for as long as the row waits, which is what makes
/// [`Request::EditQueued`] and its siblings addressable; it is *not* a log
/// seq, because a queued message has not been logged yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedDump {
    pub id:     u64,
    pub text:   String,
    /// How many images ride with it. The bytes stay in the backend — the
    /// dock only needs to say the row carries some, and a row that does
    /// cannot be steered (a steer is text).
    pub images: u32,
}

/// One background job as the FE sees it (`agents::jobs::JobSummary` over
/// the wire; `status` is the rendered label, since the FE only displays it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobDump {
    pub id:      String,
    pub kind:    String,
    pub command: String,
    pub status:  String,
    pub running: bool,
    pub unread:  u64,
    /// When the job started, unix milliseconds — the popover's duration
    /// column (UI guide §6.9) is derived from it and the viewer's clock.
    #[serde(default)]
    pub started_at: i64,
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("encode: {0}")]
    Encode(#[from] bincode::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl Frame {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        Ok(bincode::serialize(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        Ok(bincode::deserialize(bytes)?)
    }

    pub fn event(event: Event) -> Self {
        Self { id: 0, payload: Payload::Event(event) }
    }

    pub fn response(id: u64, response: Response) -> Self {
        Self { id, payload: Payload::Response(response) }
    }

    pub fn request(id: u64, request: Request) -> Self {
        Self { id, payload: Payload::Request(request) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_request() {
        let f = Frame::request(7, Request::IncrementCounter { by: 3 });
        let bytes = f.encode().unwrap();
        let back = Frame::decode(&bytes).unwrap();
        assert_eq!(back.id, 7);
        matches!(back.payload, Payload::Request(Request::IncrementCounter { by: 3 }));
    }

    #[test]
    fn roundtrip_event() {
        let f = Frame::event(Event::Heartbeat { uptime_secs: 12, counter: 3 });
        let bytes = f.encode().unwrap();
        let back = Frame::decode(&bytes).unwrap();
        assert_eq!(back.id, 0);
        matches!(back.payload, Payload::Event(Event::Heartbeat { .. }));
    }

    #[test]
    fn roundtrip_token_usage() {
        let f = Frame::event(Event::TokenUsage {
            session_id: 1,
            used: 1234,
            limit: 24000,
            budget: 19392,
            breakdown: Some(TokenBreakdown { system: 100, tools: 50, history: 1084 }),
        });
        let bytes = f.encode().unwrap();
        let back = Frame::decode(&bytes).unwrap();
        matches!(back.payload, Payload::Event(Event::TokenUsage { .. }));
    }

    #[test]
    fn compact_policy_defaults_match_dsh() {
        let p = CompactPolicy::default();
        assert_eq!(p.threshold_pct, 80);
        assert_eq!(p.retain_pct, 16);
        assert_eq!(p.max_tokens, 8192);
        assert_eq!(p.retries, 1);
        // Old provider TOMLs / FE builds without the field must still work.
        let opts: LlmOptions = serde_json::from_str(
            r#"{"temperature":0.2,"max_tokens":null,"context_window":null,"native_tools":false,"thinking":true}"#,
        ).unwrap();
        assert_eq!(opts.compact, CompactPolicy::default());
    }

    #[test]
    fn roundtrip_tool_call() {
        let f = Frame::event(Event::ToolCallStarted {
            id: 1,
            parent_id: None,
            depth: 0,
            name: "cmd".into(),
            args_preview: "cmd 'echo hi'".into(),
            expectation: "confirm it ran".into(),
            args_json: r#"{"command":"echo hi"}"#.into(),
            call_seq: 7,
        });
        let bytes = f.encode().unwrap();
        let back = Frame::decode(&bytes).unwrap();
        matches!(back.payload, Payload::Event(Event::ToolCallStarted { .. }));
    }

    #[test]
    fn roundtrip_catalog() {
        let f = Frame::response(
            11,
            Response::Catalog {
                entries: vec![CatalogEntry {
                    kind:        CatalogKind::Skill,
                    name:        "read-file".into(),
                    description: "read a UTF-8 file".into(),
                    args:        vec!["path".into()],
                    source:      Some("skills/read-file.md".into()),
                }],
            },
        );
        let bytes = f.encode().unwrap();
        let back = Frame::decode(&bytes).unwrap();
        let Payload::Response(Response::Catalog { entries }) = back.payload else {
            panic!("expected Catalog response");
        };
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, CatalogKind::Skill);
        assert_eq!(entries[0].args, vec!["path".to_string()]);
    }

    #[test]
    fn permission_mode_labels_parse_back() {
        for m in [
            PermissionMode::ReadOnly,
            PermissionMode::WorkspaceWrite,
            PermissionMode::DangerFullAccess,
        ] {
            assert_eq!(PermissionMode::parse(m.label()), Some(m), "{}", m.label());
        }
        assert_eq!(PermissionMode::parse("ro"), Some(PermissionMode::ReadOnly));
        assert_eq!(PermissionMode::parse("DANGER"), Some(PermissionMode::DangerFullAccess));
        assert_eq!(PermissionMode::default(), PermissionMode::WorkspaceWrite);
        assert_eq!(PermissionMode::parse("nuke"), None);
    }

    #[test]
    fn todo_status_parses_aliases() {
        assert_eq!(TodoStatus::parse("pending"), Some(TodoStatus::Pending));
        assert_eq!(TodoStatus::parse("in-progress"), Some(TodoStatus::InProgress));
        assert_eq!(TodoStatus::parse("done"), Some(TodoStatus::Completed));
        assert_eq!(TodoStatus::parse("later"), None);
    }

    #[test]
    fn roundtrip_wave3_events() {
        let events = vec![
            Event::ApprovalRequested {
                id: 1, session_id: 2, skill: "run-cli".into(),
                args_preview: "run-cli 'rm -rf x'".into(), reason: "destructive".into(),
            },
            Event::QuestionAsked {
                id: 3, session_id: 2, question: "which?".into(),
                detail: Some("because of x".into()),
                options: vec!["a".into()], multi: true,
            },
            Event::TodosChanged {
                session_id: 2,
                items: vec![TodoItem { content: "x".into(), status: TodoStatus::InProgress }],
            },
            Event::PlanModeChanged { session_id: 2, active: true },
            Event::PermissionModeChanged { session_id: 2, mode: PermissionMode::ReadOnly },
            Event::SessionAgentChanged { session_id: 2, name: Some("reviewer".into()) },
            Event::SessionAgentChanged { session_id: 2, name: None },
        ];
        for ev in events {
            let back = Frame::decode(&Frame::event(ev).encode().unwrap()).unwrap();
            assert_eq!(back.id, 0);
            assert!(matches!(back.payload, Payload::Event(_)));
        }
        let req = Request::RunCommand { session_id: 1, name: "compact".into(), input: String::new() };
        let back = Frame::decode(&Frame::request(9, req).encode().unwrap()).unwrap();
        assert!(matches!(back.payload, Payload::Request(Request::RunCommand { .. })));
    }

    #[test]
    fn roundtrip_llm_state() {
        let f = Frame::event(Event::LlmStateChanged {
            state: LlmState::Ready { model: "qwen".into(), context_window: 24000 },
        });
        let bytes = f.encode().unwrap();
        let back = Frame::decode(&bytes).unwrap();
        matches!(back.payload, Payload::Event(Event::LlmStateChanged { .. }));
    }
}

/// What a poor rating can be about (dsh port plan 7.4): id and label.
pub const FEEDBACK_CATEGORIES: [(&str, &str); 7] = [
    ("task-result", "Wrong or incomplete result"),
    ("instruction-following", "Ignored instructions"),
    ("product-interaction", "Confusing to use"),
    ("service-stability", "Errors or hangs"),
    ("resource-cost", "Too slow or costly"),
    ("security-privacy-permission", "Safety or privacy"),
    ("other", "Something else"),
];
