# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A two-binary Rust desktop app that hosts a local-LLM chat agent:

- **`backend`** — long-lived daemon (`crates/backend`). Holds chat sessions, the LLM connection, the skill (tool) registry, and the idealist daemon.
- **`frontend`** — egui/eframe GUI (`crates/frontend`) that spawns the backend as a child process, talks to it over a Windows named pipe, and offers rebuild/restart controls.

The split exists so the GUI can hot-reload backend logic. The FE watcher rebuilds
**only** `backend`, so a change to any other crate needs the FE restarted too.
See [docs/architecture.md](docs/architecture.md#what-this-is).

## Build / run / test

**Always use the wrapper scripts.** This workspace targets `x86_64-pc-windows-gnullvm` (pinned in [rust-toolchain.toml](rust-toolchain.toml)) and needs LLVM-MinGW on PATH; the wrappers prepend it. Direct `cargo …` invocations will fail.

```powershell
.\run.ps1 build --workspace
.\run.ps1 test  --workspace
.\run.ps1 run   -p frontend                  # launches the GUI
.\run.ps1 run   -p frontend --bin smoke      # headless E2E smoke test
.\run.ps1 run   -p frontend --bin replay     # recorded-session evals
.\run.ps1 run   -p frontend --bin live -- --base-url http://127.0.0.1:8001 --model <id> --dialect hermes "a prompt"   # one real turn against a running model, in a scratch tree; prints what the model did, asserts nothing
```

Cargo filters are forwarded verbatim (`.\run.ps1 test -p agents md_skill`). To pass
flags to the test binary use PowerShell's stop-parsing token:
`.\run.ps1 --% test -p agents proc -- --nocapture`. `run.bat` is the cmd.exe
equivalent; `start.bat` builds + launches the GUI; `.\run.ps1 cmd <exe> <args…>`
runs any other binary with the same PATH.

No clippy/rustfmt/lints config and no CI. Tests are inline `#[cfg(test)]` modules
(~530, concentrated in `agents`). [crates/frontend/src/bin/smoke.rs](crates/frontend/src/bin/smoke.rs)
is the canonical end-to-end check — run it after any change to the protocol, IPC,
dispatcher, or `be_core`. It reads `target/debug/backend.exe`, so build first.

[crates/frontend/src/bin/replay.rs](crates/frontend/src/bin/replay.rs) is the
second one: it replays the recordings in [snapshots/](snapshots/) against the
real harness with the LLM served from the recording (guide §14.1), and diffs
the session log each run produces against the recording. Run it after any
change to the turn loop, compaction, the spill policy or the tool pipeline.
`--bless` re-records; a scenario name limits it to one
(`.\run.ps1 run -p frontend --bin replay -- spill-digest`). Every run also
turns on the §14.3 invariant companions, and treats a backend ERROR line as
a failure.

[crates/frontend/src/bin/livecheck.rs](crates/frontend/src/bin/livecheck.rs)
asks the questions those two cannot, against a real model server:
`.\run.ps1 run -p frontend --bin livecheck -- schedule http://127.0.0.1:8001`.
It is not a gate. Run it with nothing else using the server. `--bin live`
(above) is the free-form one: your prompts, and what the model did with them.

## Workspace layout

Seven crates, dependency direction strictly downward. Details in
[docs/architecture.md](docs/architecture.md#workspace-layout).

| Crate | Role |
| --- | --- |
| `protocol` | Wire types only + `PROTOCOL_VERSION`. Shared by both binaries. |
| `sica-core` | Shared utilities: `paths`, `event` (session log + `derive_surface`), `retain`, `message`/`session`, `build_id`, `theme`. |
| `llm` | HTTP client for OpenAI-compatible `/v1/chat/completions`, SSE streaming, connection state, token counting. |
| `agents` | Agent runtime: turns, skills, prompt assembly, compaction, delegation, jobs, goals, evals, memory (`long_term`, `session_memory`, `remember`). |
| `idealist` | Classifies failures, writes improvement tickets to `idealist_workspace/`. |
| `backend` | Long-lived binary: dispatcher, `ChatHub` agent loop, the memory keeper, legacy demo state. |
| `frontend` | egui GUI: supervisor (BE child + IPC + watcher), `app.rs` state, `ui/` surfaces. |

## Reference docs

- **[docs/architecture.md](docs/architecture.md)** — the crate graph, the wire
  protocol (framing, `PROTOCOL_VERSION` history v17–v35), every on-disk surface,
  how to add a new request, and the conventions to respect when editing.
- **[docs/agent-loop.md](docs/agent-loop.md)** — one turn end to end: history
  derivation, prune/compact/trim, retry classification, the two tool-calling
  modes, skills and the `ToolSubAgent` pipeline, the control plane, delegation,
  the inbox, background jobs, goals, and `model-eval`.
- [docs/harness-implementation-guide.md](docs/harness-implementation-guide.md) —
  every dsh feature and its concrete sica-rust design. Read the relevant section
  before adding a loop guard, prompt-assembly, approval, plan-mode, subagent, or
  jobs feature.
- [docs/harness-ui-guide.md](docs/harness-ui-guide.md) — the FE design system and
  every UI surface. Read it before restyling or adding a frontend surface.
- [docs/deepseek-harness-ideas.md](docs/deepseek-harness-ideas.md) — the ported
  ideas catalogue, and the ones deliberately left for later.
- [docs/remaining-work.md](docs/remaining-work.md) — what is still open after
  Wave 10 / UI-9, with a recipe per item. Start there for the next wave.
- [docs/long-session-plan.md](docs/long-session-plan.md) — what breaks over a
  session that runs for hours (compaction chain, prefix churn, restarts, hop
  budgets) and the six waves that fix it, with a recipe per item.

## Before you edit

- The workspace deliberately avoids MSVC. Don't switch the toolchain unless asked.
- Common dependency versions live in `[workspace.dependencies]` in the root [Cargo.toml](Cargo.toml).
- `vendor/epaint` is epaint 0.28.1 with one line added, swapped in through
  `[patch.crates-io]`. Without it, wrapped markdown with a long path pushes the
  transcript off the left edge. The bug is still in upstream egui, so an egui
  upgrade must carry the same line. See
  [docs/notes/2026-10-10-epaint-wrap-drift.md](docs/notes/2026-10-10-epaint-wrap-drift.md).
- Three serialization formats coexist by design: `bincode` over the pipe (externally-tagged enums only), JSONL for session logs, `toml` for configs, `serde_json` for the LLM wire.
- Changing `Request`/`Response`/`Event` means bumping `PROTOCOL_VERSION` and rebuilding **both** binaries.
- Nothing is ever removed from a session event log; compaction and rewind shadow spans in the derived view.
- `Event::LogLine` is the channel for anything the operator should see in the GUI — a `warn!` alone is invisible.
- The FE design system is `sica_core::theme` + `ui::kit`; no module below `kit` names a literal colour.
- Harness limits are in `agents::limits` (`sica-settings/harness.toml`,
  Settings › Skills › Harness), read once at backend start. Use
  `limits::get()`, not the constant that holds a default; a tool description
  that quotes a limit goes through `limits::quoted`.
- Commands the app starts do not see environment variables that look like
  secrets (`agents::env_guard`, `sica-settings/shell.toml` to allow one).
- Optional integrations are opt-in files, absent by default and never fatal when
  malformed: `.sica/hooks.json` in the working directory (user hooks, §13.1),
  `sica-settings/mcp/*.toml` (one MCP server each, §13.2), `sica-settings/web.toml`
  (the `web-search` provider key, §13.3), `sica-settings/idealist.toml` (the
  end-of-session investigator's knobs), `sica-settings/memory.toml` (the memory
  knobs — re-read per use, so Settings › Memory applies without a restart). Each
  reports what it could not load as a `LogLine` rather than failing startup.
- Memory (v32) comes in two parts. **Session memory** is `EventKind::SessionMemory`
  rows in a session's log, kept up to date by `backend::memory_keeper` while the
  model is idle and re-attached after compactions. **Long-term memory** is
  `memories/long-term.json` (`.gitignore`d), injected at turn start. The
  `remember` / `recall` / `forget` tools are seeded **on** (`skills/memory.md`)
  and cost ~170 tokens per request; renaming the doc to `.md.off` removes them.
  See
  [docs/notes/2026-09-27-session-and-long-term-memory.md](docs/notes/2026-09-27-session-and-long-term-memory.md).
- Report a new failure path through `backend::incident` (not only a `LogLine`),
  so it becomes an idealist ticket the end-of-session investigator can read.
  See [docs/notes/2026-09-26-idealist-investigator.md](docs/notes/2026-09-26-idealist-investigator.md).
  A failure the **frontend** sees goes through `fe_incident::queue` (sent as
  `ReportFrontendError` at the next connect). Tickets surface as the issue
  count under the sidebar's Settings and in Settings › Issues (v33). See
  [docs/notes/2026-11-03-issues-surface.md](docs/notes/2026-11-03-issues-surface.md).
- Run a shell command line through `agents::shell::shell_command`, never
  `Command::new("cmd").args(["/C", line])`: Rust quotes the line for the MSVC
  rules, turning inner `"` into `\"`, which cmd.exe does not read. See
  [docs/notes/2026-11-03-shell-quoting-and-ticket-fixes.md](docs/notes/2026-11-03-shell-quoting-and-ticket-fixes.md).
- A change to the prompt's size moves no replay recording: `replay` subtracts
  each log's own system prompt before comparing. A recording that differs has
  a changed history, so read the diff before `--bless`.
- Scheduled tasks (`agents::tasks`) belong to no session and live in
  `sica-settings/scheduled-tasks.json`. They are not the reminders of
  `agents::schedule`, which are rows in one session's log. Tasks are delivered
  with the tools on or off.
- Six skills are off until a doc turns them on: `skills/agent-team.md` registers
  `agent-team` (§12.7), `skills/workflow.md` registers `workflow` (§12.5),
  `skills/schedule.md` registers the three reminder tools (§12.8; seeded as
  `schedule.md.off`), `skills/scheduled-tasks.md` the three scheduled-task
  tools, `skills/team-tasks.md` the shared task board (`agents::board`), and `skills/apply-patch.md` registers `apply-patch`
  (`agents::patch`; seeded as `apply-patch.md.off`). The first two spend many
  LLM conversations per call, `workflow` also adds ~575 tokens of scripting
  reference to every system prompt while it is on, and the reminder tools add
  ~250 tokens of catalogue. `apply-patch` stays off until
  `model-eval 'apply-patch'` (`evals/apply-patch.toml`) shows the model writes
  the format reliably. Settings › Integrations has the switches.
- The text protocol's call format is per provider (v34): `tool_dialect` in the
  provider TOML (`line` | `json` | `hermes` | `xml`), and the model can change
  it with the unlisted `set-dialect` tool. Child runs (`subagent`, `ralph`,
  `agent-team`, `workflow`) are taught the same format through
  `ToolSubAgent::dialect` and `dialect::child_form`. The default (`line`) adds
  only a two-sentence pointer to `set-dialect` to the prompt, and must keep the
  envelope options, the child charters and the child-run correction
  byte-identical — tests pin them — and every example a dialect
  teaches has to parse (`agents::dialect` tests). See
  [docs/notes/2026-12-17-tool-call-dialects.md](docs/notes/2026-12-17-tool-call-dialects.md).
- Decisions the code cannot explain go in `docs/notes/<date>-<topic>.md`
  (harness guide §14.4): problem, decision, consequences, alternatives.
- The two guide docs are CRLF like the sources (git's autocrlf checkout);
  patch them with a universal-newline read and a CRLF write.
