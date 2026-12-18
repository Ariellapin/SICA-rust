# Architecture reference

Detail split out of [CLAUDE.md](../CLAUDE.md). Covers the crate graph, the wire
protocol, the on-disk surfaces, and the conventions to respect when editing.
The agent loop itself is in [docs/agent-loop.md](agent-loop.md).

## What this is

A two-binary Rust desktop app that hosts a local-LLM chat agent:

- **`backend`** — long-lived daemon (`crates/backend`). Holds chat sessions, the LLM connection, the skill (tool) registry, and the idealist daemon.
- **`frontend`** — egui/eframe GUI (`crates/frontend`) that spawns the backend as a child process, talks to it over a Windows named pipe, and offers rebuild/restart controls.

The split exists so the GUI can hot-reload backend logic: edit code, rebuild backend, supervisor respawns the child, IPC reconnects. The FE's watcher observes **all** of `crates/` (1 s debounce) but only ever runs `cargo build -p backend`, so a change to `protocol`/`llm`/`agents`/`sica-core` needs the FE restarted too. `sica_core::build_id::source_version()` (latest mtime under `crates/*/src` + `crates/*/Cargo.toml`) is computed by both sides; when the BE's `ServerHello.version` diverges from the FE's freshly-computed value the footer shows a pulsing RESTART button.

## Workspace layout

Seven crates, dependency direction strictly downward:

| Crate | Role |
| --- | --- |
| `protocol` | Wire types only (`Frame`, `Request`, `Response`, `Event`) + `PROTOCOL_VERSION`. No I/O, no dep on `sica-core`. Shared by both binaries — changes here force rebuilding both. |
| `sica-core` | Shared utilities: `paths` (every on-disk surface), `event` (the append-only session log + `derive_surface` fold), `project` (pure folds over that log — session stats, the turn outline, the last token reading), `snapshot` (tokenising a log so two runs of it can be diffed), `retain` (UTF-8-safe head/tail windows + the one omission sentence every cut uses), `message`/`session` (chat message types; `Session` survives only for legacy TOML migration), `build_id`, `theme`. |
| `llm` | HTTP client for OpenAI-compatible `/v1/chat/completions` (llama.cpp, vLLM, OpenAI, Anthropic-compat), SSE streaming + `<think>` splitting, connection state machine, token counting, `replay` (serve completions from a recorded log instead of a socket) and `mock` (a scripted fault server, test-only). |
| `agents` | Agent runtime: `turn` (one streaming request), `ToolSubAgent` (one tool call), `SkillRegistry`, built-in skills, markdown skills, `memory.md`, `prompt` (composed ordered system prompt + runtime-context snapshot + strict `{{var}}` interpolation), `instructions` (`AGENTS.md`/`CLAUDE.md` loader with a 64 KiB budget), `meter` (usage-anchored token meter), context `trim`/`compact` (prefix-preserving 8-section compaction + the tool-result pruner), tool-call parser, `guard` (repeat-tool reminder), `invoke` (`/name` expansion), `proc` (Windows Job Objects for shells), `spill`, `runner` (one delegated LLM conversation + structured output), `delegate` (`subagent`/`subagent-fork`), `ralph` (fresh-agent rounds), `web` (`web-fetch`/`web-search`), `mcp` (MCP servers bridged as skills), `script` (the shared Rhai sandbox: limits, output capture, abort wording, Rhai↔JSON), `ptc` (the `run-code` runtime behind programmatic tool calling), `workflow` (model-written orchestration scripts, opt-in on `skills/workflow.md`), `long_term` (the long-term memory store and `memory.toml`), `session_memory` (the session memory's caps, snapshot, and the keeper's prompt and parser), `remember` (the `remember` / `recall` / `forget` tools). |
| `idealist` | Files every reported failure as an improvement ticket in `idealist_workspace/tickets/` — one ticket per fingerprint (origin, module, normalised message), so repeats bump a count and a resolved ticket that fires again reopens. Keeps the per-session ledger the end-of-session investigator reads, and `lessons.md`. Never calls an LLM and never edits source. |
| `backend` | Long-lived binary. `main.rs` parses `--ipc/--parent-pid/--log-level` and wires registry → idealist → `ChatHub`; `dispatcher.rs` routes requests; `chat.rs` owns the agent loop; `hooks.rs` runs the user's own shell hooks around it; `incident.rs` is the one path every failure takes to the idealist (session log `TicketOpened`, ledger, bus) plus the panic hook; `investigate.rs` is the end-of-session investigator; `memory_keeper.rs` keeps each session's memory up to date while the model is idle; `invariants.rs` holds the runtime invariant companions (`--invariants`); `be_core/` holds the legacy demo state. |
| `frontend` | egui GUI. `supervisor.rs` owns the BE child + IPC + watcher + cargo build; `app.rs` holds all UI state and drains `UiEvent`s; `ui/` holds the surfaces — `kit` (the design-system primitives), `icons`, `sidebar`, `chat/` (transcript, tool rows, composer, dock, control takeovers, `trajectory` (the event-log ledger), `details` (the tool / event inspector)), `settings/` (a modal). Styling is the dsh port described in [docs/harness-ui-guide.md](harness-ui-guide.md); waves UI-1…UI-5 are in. |

## Wire protocol

- Transport: Windows named pipe `\\.\pipe\sica-rust-<fe-pid>` via the `interprocess` crate's tokio API.
- Framing: length-delimited (`tokio_util::codec::LengthDelimitedCodec`).
- Payload: `bincode`-encoded `protocol::Frame`.
- Full duplex over one connection: requests, responses, and pushed events all multiplex. Each `Frame` carries a correlation ID; unsolicited events use ID 0.
- `PROTOCOL_VERSION` (currently 35) is exchanged via `ClientHello`/`ServerHello`; a mismatch raises a rebuild banner in the FE. **Bump it whenever `Request`/`Response`/`Event` change shape.**

Requests are split between the legacy demo set (`GetCounter`/`IncrementCounter`/`ResetCounter`/`ComputeFib`/`EchoText`, still exercised by `smoke` and the Settings → Communication tab) and the real surface (`SendUserMessage`, `InterruptTurn`, session CRUD, `ConnectLlm`/`DisconnectLlm`, `ReportFrontendError`, plus the Wave-3 control set: `RunCommand` (`compact`/`plan`/`permission`/`job-kill`/`goal`), `SetPermissionMode`, `SetPlanMode`, `ResolveApproval`, `AnswerQuestion`, the Wave-4 inbox pair `SteerTurn`/`InjectContext` plus the queue verbs `EditQueued`/`RemoveQueued`/`SteerQueued` the dock addresses rows with, and the UI-4 session verbs `RenameSession`/`ForkSession`/`ArchiveSession`/`SearchSessions` plus `ListModels`, and the UI-5 ledger request `LoadSessionEvents`, and the v23 projection request `SessionStats`, and the v24 agent-preset
  request `SetSessionAgent`).

Two v17 events exist purely so the transcript can show what the log already
records: `LlmRetry` (the retry chain row — the durable `EventKind::LlmRetry`
was previously only a `LogLine`) and `TurnUsage` (one turn's own token and
time totals, emitted at `TurnEnd`, distinct from the cumulative per-session
`TokenUsage` meter). `ListModels` answers `Ok` and reports through
`ModelsListed`, because the dispatcher loop is serial and a slow provider
must not stall it.

v18 adds prompt editing. `EditUserMessage { session_id, seq, text }` re-runs
the conversation from an earlier prompt: the backend appends
`EventKind::Rewind { start_seq, end_seq }` — the log's second shadowing
mechanism, and the only one that contributes no message of its own, so it
cannot be a `SurfaceOp::Replace` — and then runs an ordinary human turn
carrying the original message's images. The superseded turns stay in the log.
The rewind is appended *before* the turn's own instruction and
runtime-context snapshots, since it names the whole tail and anything written
ahead of it would fall inside the span it erases. It is refused while a turn
is running. Two additions carry the handle it addresses: `MessageDump.seq`
(every dumped message's durable id) and `Event::UserMessageStored`, pushed
once per turn-opening message so the transcript can offer the edit on a
prompt it has only seen live. The FE truncates optimistically and resyncs
from `Response::Error`, which now reaches the user as a toast rather than
only a raw line in the log panel.

v24 adds **agent presets** (harness guide §5.2). An `agents/*.md` file stops
being display-only: `Request::SetSessionAgent { session_id, name }` selects
one for a session, its body becomes the `PERSONA` section of the composed
system prompt (order -500, ahead of `memory.md`) and its frontmatter
`skills: [a, b]` restricts the registry the session's turns dispatch against.
Both halves are resolved once per turn from the one selection, so the prompt
can never advertise a skill the dispatcher would refuse. The selection is
durable (`EventKind::AgentPreset { name }`, latest wins, `None` = cleared),
pushed as `Event::SessionAgentChanged`, carried on `SessionDump.agent`, and
**fixed once the session has produced an assistant message** — the persona
sits in the system-prompt prefix, so a mid-session swap would both discard
the provider's cache and leave the earlier half of the transcript answering
to rules no longer in force. The control skills (`ask-user`, `todo-write`,
`exit-plan-mode`, the goal skills) survive every restriction: they are the
harness's own plane, not capabilities a persona chooses between. Three routes
reach it and all mean the same thing: the palette's AGENTS rows send the
request, a typed `/reviewer` resolves to `invoke::Invocation::Agent` and
selects rather than injecting a one-shot persona, and `/agent [<name>|off]`
does both plus clearing.

v25 adds **programmatic tool calling** (harness guide §7).
`LlmOptions.native_tools: bool` becomes `LlmOptions.tool_mode: ToolMode
{ Text, Native, Ptc }` — the only shape change in the bump, and no new
`Request` or `Event`. `Ptc` is the native wire with a narrowed catalogue,
not a third transport (`ToolMode::native()` is true for it), so the
`tools` array carries only `run-code` plus the harness controls, and every
other skill is reached from inside a Rhai program that `agents::ptc` runs
on a blocking thread with hard caps on operations, tool calls and wall
clock. A program's sub-calls go through the ordinary `ToolSubAgent`
pipeline and surface as live `ToolCallStarted`/`ToolCallFinished` events
nested under the `run-code` call — they are not written to the session
log, so the durable record is the `run-code` call and the one curated
result the model actually read. A model-direct call to anything else is
refused before the policy pipeline. The generated SDK is a prompt section
(`prompt::order::PTC_SDK`, 5000), so it costs nothing in `Text` or
`Native` mode, where `run-code` is also kept out of the catalogue
entirely.

v23 adds **session projections** (harness guide §3.3). `sica_core::project`
holds pure folds over the log — `SessionStats` (turns, messages, tool calls
and failures, retries, wall time), `TurnOutline` (one row per turn: the
opening user line, its source, hops, finish reason, and the `TurnStart` seq)
and `LastTokenUsage` — behind a `Projection { init, apply }` trait, and
`Request::SessionStats { session_id }` answers `Response::SessionStats
{ stats, outline, through_seq }`. They count *events*, not the derived
surface: a turn a compaction shadowed still happened, and a stats line that
shrank when the context was compacted would be lying about the session's
history. `through_seq` says how much of the log the answer covered, so a
client can tell a behind answer from a current one — the projection is never
wrong, only ever stale. Nothing is pushed: there is no state to subscribe
to, only a log that grew, so the FE re-asks on a session load and on
`TurnFinished`. It draws them as the stats line under the session crumb and,
in the sidebar under the open session's row, a collapsible turn outline whose
rows jump the Trajectory ledger to that turn's `TurnStart`. The same bump
adds `EventKind::Hook` and its `EventTag::Hook` for §13.1's user hooks.

v22 adds the **request envelope**. `EventKind::RequestEnvelope
{ fingerprint, system, tools, options }` records what one request went out
with — the composed system prompt, the `tools` array, and the sampling
options as JSON — and is appended by the hop that composed it **only when
the fingerprint differs from the last envelope in the log**, so a session
whose prompt never changes stores one copy and one whose `memory.md`
changed mid-session stores the before and the after. It never surfaces:
deriving it would send the system prompt twice. Every ledger row names the
envelope in force at it (`EventDump.envelope` — the newest at or before the
row), and the bodies travel once per page in
`Response::SessionEvents.envelopes` rather than once per row. This is what
makes the Trajectory inspector's Schema / System Prompt / Tools / Options
tabs truthful about the row you clicked rather than about the prompt as it
stands now.

v21 adds two optional fields to `Event::QuestionAsked`: `detail`, the body
under the headline, and `multi`, which turns the options into checkboxes.
`ask-user` gains the matching optional args (`detail`, `multi`); a
multi-select answer crosses back as the ticked labels joined with `; `, so
it is still one string and nothing downstream changes. Plan review passes
neither — it is Approve / Refuse.

v20 adds the Trajectory view's ledger (UI guide §10).
`LoadSessionEvents { session_id, from_seq, limit }` answers `SessionEvents
{ events, total, next_seq }` with the session's **raw** log rather than the
derived surface — `LoadSession` answers with what the model sees, this
answers with what the log holds, and the difference (the events a compaction
or a rewind shadowed) is the whole reason the view exists. `EventDump`
([backend/src/trajectory.rs](../crates/backend/src/trajectory.rs)) flattens each
`SessionEvent`: a coarse `EventTag`, one line of text, the payload/result
bodies, the provider's own token pair, the `ToolCall` join, the enclosing
`turn_id`, the event's JSON for the inspector's Raw tab, and the two fields
the transcript has no way to express — `shadowed` (asked of `derive_surface`
itself, so the ledger and the fold can never disagree) and `shadows`, the
span a `Replace` or a `Rewind` covered. Pages are capped at 500 rows and
`next_seq` says whether more remains.

`Event::ToolCallStarted` also gains `call_seq`: the live event carried only
the process-local tool id while a reloaded row carried the durable `ToolCall`
seq, so one call had two identities and the Inspect pill had nothing stable
to jump to. `ToolSubAgent::with_log_seq` carries it from the dispatch site;
it is `0` for a nested `SkillContext::sub` call, which is a live event only
and never reaches the log.

v26 adds **per-session working directories and the workspace registry**
(harness guide §3.8–§3.9). Two shape changes on the wire, one on disk.

`SessionCreated` — line 1 of every log, and now explicitly its *header* —
gains `format: u16` (`sica_core::event::SESSION_FORMAT`, currently 1) and
`cwd: Option<PathBuf>`, both `#[serde(default)]`, so an older log still
loads. A log from a *newer* format is skipped with a warning rather than
read through the wrong lens; one from an older format is migrated in
memory by `event::migrate` and rewritten — atomically — only on its next
append, so opening an old session never touches the disk.

The directory in that header is what every path-resolving surface now
reads: `ToolSubAgent.cwd` carries it into the skills, and prompt assembly
(`{{cwd}}`), the AGENTS.md chain, the write-confinement policy,
read-before-edit, the hooks and the shells all resolve against it instead
of the process-wide `paths::working_dir()`. That is what stops a session
made under one folder from silently reopening under another.

On top of it sits `backend::workspaces` — the registry of directories the
user has registered, one JSON document at `sica-settings/workspaces.json`
written through `sica_core::atomic::atomic_write`. Membership needs both an
entry on the workspace's account **and** a session header naming the same
canonical path, so the account is an ordering and the header is the truth;
deleting a workspace removes the registration only, and its sessions become
Ungrouped. The wire gains `ListWorkspaces` / `CreateWorkspace` /
`RenameWorkspace` / `DeleteWorkspace` / `MoveWorkspace` / `MoveSession`,
`Response::Workspaces` (`WorkspaceDump`), `Event::WorkspacesChanged`,
`SessionMeta.cwd`, and `NewSession` becomes
`NewSession { workspace_id: Option<u64> }`. The subsystem is invisible to
models: no skill reads it and nothing about it reaches a session log. Its
frontend surface is UI guide §4.3, which has since landed: the sidebar
groups by workspace, and a session created in a group takes its
directory.

v27 adds **durable orchestrated runs** (UI guide §6.11). A `workflow` run
writes four kinds of row — run start, member start, member end, run end —
as `EventKind::WorkflowRun { run_id, call_seq, phase, member, member_id,
state }`. Four rather than one summary at the end, because the run worth
seeing is the one that did not finish: an interrupted run is visible
*because* its terminal rows are missing. The rows are **non-surface** — a
workflow's children are deliberately absent from the model's history, and
only what the script printed reaches it.

`agents::workflow` reports edges through `subagent::RunNotifier`, which
`backend::chat::WorkflowBridge` implements — the same split `JobNotifier`
makes for background jobs. Each edge is appended and the whole run is
pushed as `Event::WorkflowRunChanged`, rebuilt from the log by
`sica_core::project::workflow_runs`; `SessionDump.runs` carries the same
fold on reload, so the live tree and the reloaded one cannot drift.
A row's `call_seq` is the seq of the `ToolCall` whose body started the
run: `ToolSubAgent::run_seq`, which `child()` takes from the dispatcher's
`log_seq` (inside a body `log_seq` is `None`, and until 2026-09-27 every
row said `0` — the FE keys runs by that seq, so no tool row found its
tree). A run started any deeper has no logged row of its own and says
`0`, which the FE never pairs with a row.

v28 adds **content-addressed attachments** (harness §9.6). An image is
stored once under `sessions/<id>/attachments/<sha256>.<ext>` and
`UserImage` carries `{ mime, sha, bytes }` instead of base64, so a session
with twenty screenshots is a log of references rather than megabytes
re-read on every load. Identical bytes are one file — the name is the
content — and the store is append-only. A message logged before the store
still carries its bytes inline and is read as it is, which is why this
needed no session-format migration. The request builder resolves a
reference back to base64; the frontend reads the file directly, sharing a
disk with the backend.

v29 (harness Wave 10 / UI-9) adds two requests — `SetWorkingDir { path }`,
which changes the backend's default folder for the sessions created from
then on without a restart, and `RateMessage { session_id, seq, rating,
note }`, which writes a log-only `MessageFeedback` row — and the reminder
surface of harness §12.8: `Event::SchedulesChanged { session_id, rows }`
carrying `ScheduleDump`s, `SessionDump.schedules`, and `SessionMeta.scheduled`
for the sidebar's alarm. `MessageDump.feedback`, `JobDump.started_at`,
`TurnUsage.last_seq` and `LlmOptions.retry_always` are the small additions.
The log gained `EventKind::Schedule` and `EventKind::MessageFeedback` (both
non-surface) and `TurnSource::Schedule`; `sica_core::project::schedules` and
`::feedback` are their folds.

v30 (idealist tickets) adds three requests — `InvestigateSession {
session_id }` (run the end-of-session investigator now; answers `Ok` or an
`Error` saying why nothing will run), `ListTickets` and `SetTicketStatus {
ticket_id, status }` (both answer `Response::Tickets` of `TicketSummary`) —
and `Event::IdealistInvestigated`. `IdealistTicketWritten` gained
`ticket_id`, `occurrences` and `reopened`. The log gained
`EventKind::TicketOpened` (audit only, never surfaced), written once per
ticket per session at its first failure. See
[notes/2026-09-26-idealist-investigator.md](notes/2026-09-26-idealist-investigator.md).

v31 (idealist fix sessions) adds `StartFixSession { ticket_id }`, answered by
`Response::FixSession { session_id, ticket_id, draft }`: a session in the
sica-rust checkout whose fix prompt the FE puts in the composer, unsent.
`Event::FixSessionReady` carries the same when `auto_fix_session` opened one
by itself, and `TicketSummary.fix_session` names it. See
[notes/2026-09-26-idealist-followups.md](notes/2026-09-26-idealist-followups.md).

v32 (memory) adds the agent's two memories. **Session memory** is a running
summary plus up to 15 key facts, stored in the session's own log as the
non-surface `EventKind::SessionMemory` (latest row wins,
`sica_core::project::session_memory`). `backend::memory_keeper` writes it
while the model is idle: a short timer after a session goes idle, one
completion over the conversation since the memory's `through_seq`, never
while any turn runs, and a compare-and-set against the row it started from.
After a compaction folds history, `ContextSource::SessionMemory` puts it
back at the tail. **Long-term memory** is a store of single facts, global
or tied to one project folder (`agents::long_term`,
`memories/long-term.json`). It reaches a session at turn start as a
`ContextSource::LongTermMemory` snapshot, reconciled like the `AGENTS.md`
one: a new row only when the store changed. Three harness-control tools
serve both: `remember '<fact>' [project|global|session]`, `recall '<query>'`
(the store plus every other session's memory, framed untrusted) and
`forget '<id>'` (`agents::remember`, seeded on as `skills/memory.md`). The
wire gains `ListMemories`, `SaveMemory`, `DeleteMemory` (all answered by
`Response::Memories`), `SetSessionMemory`, `RefreshSessionMemory`,
`Event::SessionMemoryChanged`, `Event::SessionMemoryUpdate`,
`Event::MemoriesChanged`, and `SessionDump.memory`. The frontend draws the
session memory in the header's Memory panel and the store in
Settings › Memory. See
[notes/2026-09-27-session-and-long-term-memory.md](notes/2026-09-27-session-and-long-term-memory.md).

v33 (the Issues surface) makes the idealist's tickets readable in the app.
`TicketSummary` gains a digest of the ticket body — `title`, `hint` (the
heuristic analysis, minus its copy of the message), and the latest
investigation's `root_cause`, `fix` and `files` — so a listing can say what
failed, why and how to fix it without the markdown
(`idealist::ticket::Ticket::digest`). `GetTicket { ticket_id }` answers
`TicketDetail { ticket, body }`, the whole body for the in-app view. The frontend now asks for the
list on every connect (the issue count under Settings) and finally sends
`ReportFrontendError`, from a queue file, for its own panics and for a
backend that would not start; the dispatcher files those as `fe_panic` or
`fe_error`. See
[notes/2026-11-03-issues-surface.md](notes/2026-11-03-issues-surface.md).

v34 (call dialects) lets a provider say how its model should *write* a
text-protocol tool call. `LlmOptions` gains `tool_dialect: ToolDialect`
(`Line` | `Json` | `Hermes` | `Xml`, default `Line`), read from
`tool_dialect` in the provider's TOML, and `Event::ToolDialectChanged
{ dialect }` reports the model changing it for itself with the unlisted
`set-dialect` tool, so the frontend can write the choice back to that file.
See [agent-loop.md](agent-loop.md#call-dialects-v34) and
[notes/2026-12-17-tool-call-dialects.md](notes/2026-12-17-tool-call-dialects.md).

v35 (a stable prefix, dsh port plan Wave 2) stops rewriting the front of
the history. `ContextSource` gains `PlanPolicy`, `PlanStatus`,
`TodoReminder` and `RestartNotice`. The runtime context is appended on
change instead of replaced, and plan mode leaves the system prompt.
`EventKind` gains `JobStarted`, which lets a restart tell which jobs died.
`TokenUsage` gains `cached_tokens`, `ttft_ms` and `model_ms`; old rows read
as absent. `TurnRowDump` gains `perf` (`TurnPerf`: context, output, cached,
first token, model time, tool time) for the trajectory's Statistics table.
`CompactPolicy` gains `handoff`. `ForkSession` gains `before_seq` (fork
just before a user message); the child's log carries
`EventKind::Forked { from, through_seq }`, and `SessionDump` carries
`inherited_through`. `SetSessionFolder { session_id, cwd }` moves a session
through `EventKind::WorkingDirChanged`, which `SessionLog::cwd` folds over
the header. A `Replace` span now removes the slice of
the view between its two ends when both are in view, which a chained
compaction needs; see
[notes/2026-12-18-stable-prefix.md](notes/2026-12-18-stable-prefix.md).
`ArchiveSession` gains `stop`, and `UnarchiveSession` /
`ListArchivedSessions` undo and list archives. A delegated agent has a
session of its own (port plan 4.1): `EventKind::DelegatedFrom { parent,
name, call_seq }` in its log, `SessionMeta.child_of` on the wire, and
`Event::ChildSessionChanged` when it starts or ends. `SendUserMessage` to
one is refused, and `InterruptTurn` on one stops that agent.
`TurnSource::Wake` marks a turn that background work started.
`EventKind::TeamTask` rows are the shared task board (4.4). `RateMessage`
gains `category`, and a poor rating that says something files a ticket (7.4).
`JobTail { session_id, id }` answers with the end of a job's output without
marking it read. Scheduled tasks (Wave 5) are `ListScheduledTasks`,
`ScheduledTaskAction { id, rev, action }` and `Event::ScheduledTasksChanged`;
`ScheduledTask` is also the type on disk, so a change to it is a change to
`scheduled-tasks.json`.

## On-disk surfaces (all at workspace root)

`sica_core::paths::workspace_root()` walks up from the running executable looking for `Cargo.toml`, so in dev everything below resolves against the repo root:

| Path | Owner | Notes |
| --- | --- | --- |
| `memory.md` | `agents::memory` | Prepended as the system message on **every** text-protocol turn; re-read from disk each turn, so edits apply without restarting. Seeded once from `memory::SEED` — which is also the normative spec of the tool-call syntax the parser implements, and now tells the model what the untrusted-result frame and the repeat-call notice mean. Strict `{{variable}}` interpolation applies (`{{cwd}}`, `{{os}}`, `{{date}}`, `{{model}}`); an unknown reference fails the turn loudly. |
| `AGENTS.md` / `CLAUDE.md` / `.sica/instructions.md` | `agents::instructions` | Discovered along the directory chain from the cwd up to the workspace root, combined under a 64 KiB budget (broadest omitted first, most specific truncated), and injected as one `<system-reminder>` snapshot (`ContextInjected { source: Instructions }`) that shadows its predecessor. Re-checked at turn start and after successful `read-file`/`write-file`/`edit-file` calls — no file watcher. `memory.md` is exempt from the budget. |
| `commands/*.md` | `agents::invoke`, `backend::catalog` | Listed in the `/` palette and resolved by a typed `/name` (`{{args}}` substitutes the rest of the line). Read per message — no restart needed. |
| `agents/*.md` | `agents::preset`, `agents::invoke`, `backend::catalog` | Session personas (v24): body → `PERSONA` prompt section, frontmatter `skills:` → registry view. A typed `/name` *selects* one rather than injecting it. Seeded once with `reviewer.md` and `investigator.md` (the idealist investigator's persona — its skills are capped at `read-file`/`glob`/`grep` whatever the file lists). Read at selection and once per turn — no restart needed. |
| `skills/*.md` | `agents::md_skill` | Scanned at BE startup only — adding a skill needs a BE restart. `plan-mode.md` is the plan-policy config, excluded from the scan by name. |
| `sessions/<id>.jsonl` | `backend::sessions_store` | One append-only event log per chat session (`sica_core::event::SessionEvent`, one JSON object per line). Line 1 is the `SessionCreated` **header**: id, title, created_at, `format` and the session's `cwd` (v26). A torn final line or a bad line mid-file is skipped, never fatal; a future `format` is skipped whole. Loaded eagerly at startup by `ChatHub::new_loaded`; `list_headers` answers from line 1 plus a scan for the rows that can change a listing, without deriving anything. A fresh session is not written until its first user message. Legacy `<id>.toml` files are migrated once into `LegacyMessage` events and renamed `<id>.toml.bak` (never deleted). |
| `sessions/<id>/attachments/<sha256>.<ext>` | `sica_core::attachments` | Every image a message carried (v28), named by the SHA-256 of its bytes. Written once, never rewritten, deduplicated by content; removed only with the session. |
| `spill/<session>/*.txt` | `agents::spill` | Full text of tool outputs too large to feed back into context; the model holds only a digest + this path. `.gitignore`d churn. |
| `sica-settings.json` | `frontend::settings_store` | FE settings, read at startup. Settings › General applies live (theme mode, content font size 12–17, Normal/Compact transcript, busy-Enter, reduce-motion) and writes through on every change; the other sections still have their own Apply / Connect buttons. |
| `sica-settings/llm-providers/*.toml` | `frontend::llm_providers` | One panel per provider; filename stem is the id. `.gitignore`d — may hold API keys. In the UI, `0` means "auto" for `max_tokens`/`context_window`. Each card shows a per-model recommendation (`llm::preset`, matched from the model string: temperature / thinking / tool mode per family) with a one-click Apply that persists to the TOML. |
| `idealist_workspace/tickets/<id>.md` | `idealist::ticket` | One improvement ticket per kind of failure: TOML front-matter between `+++` fences (status, origin, occurrences, sessions, diagnosis), then markdown — the message, the heuristic analysis, and one `## Investigation` section per investigator run. The id is the fingerprint's first 12 hex characters. `.gitignore`d churn. Older `Improvement-*.md` files are left as they are. |
| `idealist_workspace/sessions/<id>.toml` | `idealist::ledger` | Which tickets a session raised, where (`seq` of the `TicketOpened` row), how often, whether each tool failure was recovered from in its turn, and whether the investigator has looked. The startup sweep queues every ledger with uninvestigated entries. |
| `idealist_workspace/lessons.md` | `idealist::lessons` | One line per diagnosed `model_mistake` / `environment` ticket. Added to the system prompt only with `lessons_in_prompt = true`; delete a line to retire it. |
| `memories/long-term.json` | `agents::long_term` | Long-term memory (v32): `{ version, memories }`, one fact per entry (≤ 400 chars), `project` absent for a global one. Written whole through `atomic_write` under one process-wide lock; a document that will not parse is moved aside as `long-term.json.corrupt-<ts>`, one from a newer build is read but never rewritten. At most 500 entries — past that the oldest `auto` entry goes, never one a person or the model wrote. `.gitignore`d. Not to be confused with `memory.md`, which is the person's instruction brief. |
| `sica-settings/memory.toml` | `agents::long_term::MemoryConfig` | Optional: `session_summary` (true), `idle_seconds` (45), `min_new_chars` (400), `auto_remember` (true), `inject` (true), `prompt_items` (40), `prompt_chars` (4000), `timeout_secs` (180). Re-read per use, so Settings › Memory applies without a restart; a malformed file is a `LogLine` at startup and the defaults. |
| `skills/memory.md` | `agents::remember` | Seeded **on** (unlike `schedule.md.off`): its presence registers `remember` / `recall` / `forget` at BE start. Renaming it to `.md.off` removes the tools; remembered facts still reach the prompt unless `inject = false`. |
| `idealist_workspace/crash-<ts>.md` | `backend::incident` | Written synchronously by the panic hook, before anything else can fail. |
| `idealist_workspace/fe-crash-<ts>.md` | `frontend::fe_incident` | The GUI's panic hook writes it the same way; the report itself goes to `fe-pending.jsonl`. |
| `idealist_workspace/fe-pending.jsonl` | `frontend::fe_incident` | Frontend failures waiting for a backend to hear them — a GUI panic, a backend that would not start, or one that exited by itself (`frontend::supervisor::be_exit`) — one JSON `ReportFrontendError` per line, sent and deleted at the next `IpcConnected`, identical lines collapsed. Stops growing at 256 KiB. |
| `sica-settings/idealist.toml` | `idealist::config` | Optional: `investigate`, `idle_minutes` (10), `max_per_session` (5), `max_hops` (12), `timeout_secs` (300), `lessons_in_prompt` (false), `auto_fix_session` (false). Absent means those defaults; malformed is a `LogLine` and the defaults. Read at BE start. |
| `evals/*.toml` | `agents::model_eval` | One prompt suite per file; `default.toml` seeded once at BE start, user-owned after. Read per run, so edits need no restart. |
| `evals/reports/<suite>-<ts>.{md,json}` | `agents::model_eval` | Report + machine-readable baseline the next run of that suite diffs against. `.gitignore`d. |
| `.sica/hooks.json` (under the **working** directory) | `backend::hooks` | User hooks (guide §13.1), in Claude Code's own schema so an existing file can be copied across. Read once at BE start — a hooks file that could change under a running turn would make two calls in one turn answer to different rules. Absent by default; malformed is a `LogLine`, never fatal. `PreToolUse`/`PostToolUse` ride the tool pipeline as `HooksPolicy`; `UserPromptSubmit`/`SessionStart` are dispatched from `chat.rs`; `SessionEnd` (with a `reason`: `idle` or `archived`) from `investigate.rs`, whether or not investigations are on. A hook that fails to spawn, times out, or writes non-JSON **abstains** — the operator's script being broken must not become a permission decision. |
| `sica-settings/mcp/*.toml` | `agents::mcp` | One MCP server per file (`command`, `args`, `env`, `cwd`, `enabled`, `tool_loading`: `eager` or `on-demand`, which lists the tools by name and loads a schema when asked); the stem is the server name. Started at BE start over stdio, tools only, each bridged as a skill named `mcp__<server>__<tool>` whose JSON Schema goes into the `tools` array verbatim. A server that will not start is a `LogLine` and the agent comes up without it. |
| `sica-settings/workspaces.json` | `backend::workspaces` | The workspace registry (v26): `{ version, order, rows }`, one row per registered directory with its title and the manual order of its sessions. Written whole through `atomic_write` on every mutation. Missing on a fresh install and bootstrapped from session headers; a corrupt one is moved aside and rebuilt, a newer `version` is refused and left alone. |
| `sica-settings/.env` | `sica_core::creds` | Optional `KEY=value` file backing `${VAR}` references in the provider TOMLs and `web.toml`. Read on every resolution, so a rotated key needs no restart. Deliberately *not* the working directory's `.env` — that file arrives with `git clone`. `.gitignore` it. |
| `sica-settings/harness.toml` | `agents::limits` | Optional: `tool_hops` (12), `command_seconds` (30), `command_output_kib` (32), `jobs_per_session` (10), `job_window_kib` (256), `agents_running` (2), `spill_kib` (48), `prune_kib` (8). Edited in Settings › Skills › Harness. Read once at BE start, because tool descriptions quote some of them. A bad value is a `LogLine` and that limit's default. |
| `sica-settings/shell.toml` | `agents::env_guard` | Optional: `scrub_env` (true) withholds variables that look like secrets from commands, jobs and hooks; `allow_env` names the ones to pass on. Read per command. Malformed means everything is withheld. |
| `sica-settings/scheduled-tasks.json` | `agents::tasks` | The scheduled tasks (Wave 5): `{ version, next_id, tasks }`, written whole on every change. Delivered whether or not `skills/scheduled-tasks.md` offers the tools. A document that cannot be read is left alone and the tasks are off until someone looks. |
| `sica-settings/web.toml` | `agents::web` | `provider` (`brave` \| `exa` \| `tavily`) + `api_key` for `web-search` (a literal, or `"${BRAVE_API_KEY}"` to name an environment variable). Absent by default; the tool still registers and its failure text says exactly which file to write, because a tool that disappears when unconfigured teaches the model the capability does not exist. `.gitignore` it — it holds a key. |
| `snapshots/<scenario>/` | `frontend::bin::replay` | Recorded-session evals (guide §14.1): `session.jsonl` (the recording, which is *also* the replay script), optional `scenario.toml`, `replay.override.json`, `workspace/` and `workspace.expected/`. Source, not churn. |

## Adding a new request (the common task)

1. Add a variant to `Request` (and matching `Response`) in [crates/protocol/src/lib.rs](../crates/protocol/src/lib.rs), and bump `PROTOCOL_VERSION`.
2. Handle it in [crates/backend/src/dispatcher.rs](../crates/backend/src/dispatcher.rs), delegating to `chat.rs` or `be_core/`.
3. In the FE, send it via `UiCommand::SendRequest`; if it returns data the UI needs, add a `UiEvent` variant and map the `Response`/`Event` to it (`supervisor::forward_event` for events).

Step 1 is a protocol change → rebuild both binaries (`.\run.ps1 build --workspace`) and restart the GUI; auto-watch alone only rebuilds the BE.

Long-running handlers must not block the dispatcher loop — `ConnectLlm` spawns onto the runtime and reports back via `LlmStateChanged`; `SendUserMessage` spawns the whole turn task and returns `Ok` immediately.

## Things to know before editing

- The workspace deliberately avoids MSVC to skip the multi-GB Visual Studio Build Tools dependency. Don't switch the toolchain unless asked.
- Common dependency versions live in `[workspace.dependencies]` in the root [Cargo.toml](../Cargo.toml); reference them in member crates with `{ workspace = true }`.
- `bincode` (v1) is the **pipe** format: types crossing the pipe must use externally-tagged enums — no `#[serde(tag/content)]`, no `untagged`, no `flatten` with maps. The `untagged`/`tag` attributes on `llm::client::ChatContent` and `ContentPart` are fine because those go out as JSON to the LLM, never over the pipe.
- Session event logs are JSONL (`serde_json`, internally-tagged enums are fine there — they never cross the pipe); provider configs and eval suites are `toml`; the LLM wire format is `serde_json`. Three serialization formats coexist by design.
- [docs/deepseek-harness-ideas.md](deepseek-harness-ideas.md) catalogues the agent-harness ideas ported from DeepSeek's `dsh` (event log, step-level retry, tool timeouts, spill-to-file, and the Wave 1 hygiene set: repeat-tool reminder, untrusted-content frame, tool-result pruner, `retain`, `/name` expansion, fallback titles, Job Objects, provider `usage`) and the ones deliberately left for later.
- The FE's `SessionDump` carries injected context under the string role `"context"`; since protocol v13 each such message also carries `context_source` (the `ContextSource` label) so the FE can present runtime-context / instructions snapshots without re-parsing prose. [docs/harness-implementation-guide.md](harness-implementation-guide.md) is the long form: every dsh feature/plugin, its mechanism, and a concrete sica-rust design (module, types, events, protocol impact) plus a five-wave roadmap and the list of `EventKind` variants each wave adds. Read the relevant section before adding a loop guard, prompt-assembly, approval, plan-mode, subagent, or jobs feature — the design is already sketched there. [docs/harness-ui-guide.md](harness-ui-guide.md) is the FE counterpart: dsh's web-client design system (tokens, type, geometry, elevation), every shell/transcript/composer/control-plane/settings surface with its concrete values, the egui port for each, the additive protocol changes (v17), and a five-wave UI roadmap. Read it before restyling or adding a frontend surface — all five waves are implemented: **UI-1 (foundation)**, **UI-2 (transcript)**, **UI-3 (composer + control plane)**, **UI-4 (settings modal + session rows)**, **UI-5 (the Trajectory ledger + the event inspector)** and **UI-6 (the open items: the `@` file picker, produced-file chips and the branch action on the turn tail, `/goal edit`, and the question takeover's `detail`/`multi`)**. What is left is listed as **Open** in its §12 — only the composer's ghost hint after a claimed command.

The `@` picker ([crates/frontend/src/ui/chat/at_menu.rs](../crates/frontend/src/ui/chat/at_menu.rs)) is the frontend's own: `@` names a path in `workspace_root()`, which the FE resolves for itself, so a keystroke never queues behind the dispatcher. It walks with the `ignore` crate (the same one `glob` uses, so the two agree on what is in the tree), re-walks when the index is over 30 s old, opens on an `@` token under the *caret*, and browses into a directory on accept. The path it inserts is plain text — nothing resolves it, and the model reads it as written.

Produced-file chips on the turn tail are derived from the turn's own successful `write-file`/`edit-file` rows rather than collected backend-side, so they cannot disagree with the transcript above them. The tail's branch action is `ForkSession`, offered only on the newest *finished* turn, because that is where `fork_session` actually cuts.
- **The FE design system is `sica_core::theme` + `ui::kit`.** `theme` holds the
  static ramps and the two semantic alias maps; every widget reads an alias
  through `kit` and no module below it branches on light/dark or names a
  literal colour. `App::apply_visuals` pours the tokens into `egui::Style` and
  stashes the `Theme` in `Context` memory, which is how `kit` reaches it
  without a palette threaded through every signature. Icons are painted by
  `ui::icons` (no SVG dependency); the UI face is the platform sans loaded at
  runtime and the code face is the vendored IBM Plex Mono.
- Tracing logs go to stderr; the GUI captures backend stderr and renders it color-coded in the log panel, **at its own level** (`Event::LogLine.level` reaches `LogKind`, and a WARN/ERROR line also raises a toast over the conversation). `Event::LogLine` is the deliberate channel for anything the operator should see in the GUI — a `warn!` alone is invisible unless it also emits a `LogLine`.
- The FE talks to the supervisor over `tokio::sync::mpsc` (commands) and back over `std::sync::mpsc` + `ctx.request_repaint()` (events). `App` state is only mutated while draining that channel on the UI thread.
- Heartbeats arrive every 2 s and feed the IPC-dot watchdog; they are intentionally *not* logged to the user-visible panel.
