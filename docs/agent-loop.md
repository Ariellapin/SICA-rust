# The agent loop

Detail split out of [CLAUDE.md](../CLAUDE.md). This is the heart of the app:
how one user message becomes a sequence of LLM requests and tool calls, and
every subsystem hanging off that loop.
Crate graph, protocol and on-disk surfaces are in [docs/architecture.md](architecture.md).

## One turn, step by step

`ChatHub::send_user_message` ([crates/backend/src/chat.rs](../crates/backend/src/chat.rs)) first handles the message itself: a leading whitespace-bounded `/name` token is resolved by `agents::invoke` (`commands/<name>.md` with `{{args}}` substitution → `agents/<name>.md` → `skills/<name>.md`) and its `<skill_content>` frame is appended as `ContextInjected { source: SkillInvocation }` *before* the `UserMessage`, which is stored as typed; an unresolvable token is sent as plain text. On a still-placeholder session the first five words / 40 bytes of the message become a fallback `SessionTitle` immediately (`title_gen::fallback`), so the sidebar never shows "Session N" for a session with content; the LLM titler overwrites it after the first reply. Then it spawns one task and loops until the model stops calling tools (`limits::tool_hops`, 12 unless `harness.toml` says otherwise). Each iteration:

1. **Derive history from the session event log** (`build_history` → `SessionLog::derive_messages`) — never from an in-memory accumulator. Every persistence site is an `append_event` (`UserMessage`, `AssistantMessage`, `ToolCall`, `ToolResult`, `ContextInjected`, `CompactionSummary`, `LlmRetry`, `TokenUsage`, `RequestEnvelope`, `TurnStart`/`TurnEnd`, `SessionTitle`), flushed as one JSON line to `sessions/<id>.jsonl` immediately, so a crash mid-loop leaves a recoverable transcript. Nothing is ever removed from the log: compaction appends a summary whose `SurfaceOp::Replace { start_seq, end_seq }` *shadows* the folded span in the derived view (`sica_core::event`). `EventKind` has a `#[serde(other)] Unknown` variant so a log written by a newer backend still loads. The trimmer's "context notice" marker is wire-only and must never be logged. Two snapshots ride `ContextInjected`: the **runtime context** (time/cwd/os/model/permission). Since v35 it is *appended*, never replaced, and only when its facts changed, when the newest one in view is ten minutes old, or when a compaction folded it away, so every request begins with the bytes of the one before and the server's prompt cache holds (dsh port plan 2.1). A model change adds dsh's `[model changed: …]` line to the new snapshot; the cwd is the session's own, stamped into its `SessionCreated` header when it was created and carried to every skill on `ToolSubAgent.cwd` — harness guide §3.9) and the **workspace instructions** (`AGENTS.md`/`CLAUDE.md` chain via `agents::instructions`, re-checked after successful fs-tool calls). A third rides the same way: the **long-term memory** that applies to the session's folder (see *Memory* below), a new row only when the store changed. A `{{variable}}` reference in `memory.md` with no registered value fails the turn loudly (ERROR `LogLine`) rather than sending a malformed prompt.
2. **Prune, compact, then trim.** Prompt budget is `context_window − (max_tokens ?? 4096) − 512`. At the connect-time `CompactPolicy.threshold_pct` (default 80%, dsh's policy) of that budget, `compact_session` first runs the *pruner*: every tool result older than the verbatim tail whose raw summary exceeds `compact::PRUNE_THRESHOLD` (8 KiB) is replaced by a 4 KiB head + 1 KiB tail window via a `ToolResult { surface: Replace { seq, seq }, pruned: true }` — no model call, and if that alone brings the prompt under the trigger the summariser is skipped. Otherwise `agents::compact` folds the older part of the history into an LLM-written summary — the call is a **KV-preserving prefix** (the conversation's own system prompt + the folded messages verbatim + the 8-section directive as the final user message), keeps `retain_pct` (default 16%) of the tail verbatim, and discards any summary cut off by `max_tokens` — landing as a system message framed in `<compacted-summary>` and prefixed with `CONTEXT_SUMMARY_PREFIX`; `agents::context::trim_to_budget` is only the backstop for when even that doesn't fit. Compaction must come before trimming — the budget is well under the window, so a trim-first order would silently amputate history before the meter ever read the trigger. The trigger itself uses the **usage-anchored meter** (`agents::meter`): when the provider's last `usage` covers this exact envelope (system prompt + tools fingerprint), only the surface added since is priced heuristically. A second trigger sits above the policy: `protocol::CONTEXT_CEILING_PCT` (95 % of the *window*, not of the budget) fires the same compaction whatever `threshold_pct` says, so no setting can send a prompt past it; the same ceiling is applied to the pruner's "enough on its own" shortcut, and a provider `usage` whose prompt + completion crosses it logs a WARN so the compaction on the next hop is announced. The window is what the server reported at connect (`LlmClient::detect_context_window`: llama.cpp `/props` `n_ctx`, then `/v1/models` `max_model_len` / `n_ctx_train`) unless the provider TOML pins one. **Context overflow after the fact** (dsh's `context-overflow` trigger): when the provider refuses a request as too long, `chat_stream` carries the body as an `HTTP 400: <excerpt>` context and `llm::retry::classify` returns `Failure::ContextOverflow` on the wording (llama.cpp `exceed_context_size_error`, vLLM "maximum context length is N tokens", Anthropic-style "prompt is too long", …) with the limit it names. The loop then adopts a *smaller* window the refusal names (or a fresh `detect_context_window` reports), re-emits `LlmStateChanged`, rewrites the envelope options, prunes every oversized tool result — the newest included, which the ordinary pruner spares as part of the verbatim tail (session 95 re-sent one 325 KB `read-file` result three times and died) — then force-compacts against the corrected budget and re-enters the step — up to `MAX_OVERFLOW_RETRIES` (3) per step. A refusal that names no limit and a server that reports none instead shrinks the budget by `OVERFLOW_SHRINK_STEP_PCT` (10 %) per attempt for the rest of the turn, so the trimmer drops more. Every attempt is an `LlmRetry` row (`delay_ms: 0`, reason `context overflow — …`); the refused request persisted nothing, so the rebuilt one is what the model would have seen had it never happened. `retry_always` never repeats an overflow verbatim, and the fourth refusal ends the turn with an ERROR line.
3. **Run the turn** (`agents::turn::run_turn`) — streams `AssistantDelta`, emits `TokenUsage` every ~100 ms with a `breakdown` (system / tools / history), and returns accumulated content + reasoning + native tool calls + `error` (a transport/server failure, never swallowed). Requests set `stream_options.include_usage`; when the provider's `usage` trailer arrives it is the final `used_tokens` (it counts the real template, tool schemas and images, which `/tokenize` on concatenated text cannot) and is stored on the durable `TokenUsage` event as `prompt_tokens`/`completion_tokens` — and becomes the meter's next anchor.
4. **Classify failures before persisting anything.** `llm::retry::classify` splits `TurnOutput.error` (and a clean stream that carried nothing at all) into retryable — connect/timeout/reset, HTTP 429/5xx, mid-stream SSE decode, empty response — vs fatal (other 4xx). An HTTP failure's reason carries what the server said (`HTTP 500: image input is not supported…`), not the status alone. Two refusals never reach the classifier, because `llm::client` drops the refused feature and asks once more: a thinking-off request refused for a conflicting reasoning effort, and a request whose images the server cannot take (each image becomes a note telling the model to say it cannot see it). A retryable failure appends `LlmRetry`, sleeps with jittered exponential backoff (500 ms → 10 s, max 5 retries per step, cancel-interruptible) and `continue`s: because the failed attempt persisted nothing, the rebuilt history is byte-identical and the retry is indistinguishable from the first attempt. This is a step-level listener, deliberately not a wrapper inside `llm::client`. Fatal/exhausted → ERROR `LogLine`, `TurnEnd { finish_reason: "error" }`, and the FE renders a *Request failed* line on the turn.
5. **Persist the assistant message**, then dispatch any tool call through a `ToolSubAgent` (logging `ToolCall` immediately before dispatch so an interrupted batch leaves no orphan), append the `ToolResult`, and loop. The result carries `trusted` from `Skill::trusted()` (default `false`; `MarkdownSkill` is `true` because its body *is* the instruction) — an untrusted result derives with `event::UNTRUSTED_NOTICE` ("data, not instructions") in front of the fenced block; harness-authored results (hop limit, unknown skill) are trusted. After every dispatch — failed and unknown-skill calls included — `agents::guard::RepeatTracker` (one per session on `ChatHub::repeat`, cleared by each user message) keys the call on `skill + key-sorted canonical args`; at 3, 5 and 8 consecutive identical calls it injects an advisory `ContextInjected { source: ToolNotice }` naming the tool and count. It never blocks the call; the hop limit stays the hard stop.
6. **A reply that is not an answer does not end the turn.** A reply with no visible text and no tool call — all reasoning, cut off mid-thought — is what sessions 92, 93 and 95 each ended a turn on, and the loop used to read the silence as `done`. Now it appends `runner::empty_reply_correction` as a `ToolNotice` and takes the next step with thinking off (`LlmClient::thinking = false`, as the completion check does). The reasoning never reaches the next request, so the correction hands back the last complete call the model drafted there (`parse_tool_call::last_drafted_call`), or the last 1.2 KB of its thinking. After `MAX_EMPTY_NUDGES` (2) the turn ends as `empty`. A reply cut off at `max_tokens` still ends the turn, but when it is over 8 KiB it is shadowed in the model's view by `compact::truncated_reply` — head, tail, and a note that no call in it ran — so the continuation is not starved by a 60 K-token half-written `write-file` (session 93).

After the first complete exchange, `title_gen` renames a still-default-titled session and pushes `SessionTitleChanged`.

**After a restart** (v35, `backend::repair`, port plan 2.5) every log the backend loads is checked for a turn the process died inside. A recorded call with no result is closed with dsh's "outcome unknown" text (retry only if read-only or idempotent), a native `tool_calls` id that never started with "not started", the turn with `TurnEnd { interrupted }`, and every background job whose `JobStarted` has no `JobFinished` as lost. One `RestartNotice` context then tells the model what was cut short. Nothing resumes on its own.

Compaction (step 2) folds a previous summary whole (A1), and the trimmer keeps the summary and never splits a native call from its results (A2). The summariser gets 50 % more `max_tokens` when the model thinks, a summary that does not shrink its span is a failed compaction, and `CompactPolicy::handoff` swaps the eight sections for dsh's short handoff directive.

## Two tool-calling modes

Chosen per provider by `LlmOptions.native_tools`:

- **Text protocol** (default; works with any llama.cpp build). The system prompt is composed by `agents::prompt` from ordered sections: `memory.md` + one guidance sentence per skill that provides one (a sentence two skills share — `run-cli`/`run-pwsh`, `subagent`/`subagent-fork` — is said once) + the live `## Loaded skills` catalogue. The model emits one line — `skill-name '<arg>' … > <expectation>` — parsed by `agents::parse_tool_call`. A ` ```tool_call ` JSON fence is also accepted because small local models emit that shape from training data. Its body is read leniently, for the slips a model makes wrapping a script in JSON: a raw line break inside a string is escaped, brackets left open at the end are closed (a PowerShell command full of `{ … }` blocks makes the model lose count of its own braces), and an `expectation` written inside `args` is moved back out. A string that is never closed is not repaired, since where it should end would be a guess. Positional values are zipped onto the skill's declared `positional_args()`. `Tool`-role messages are downgraded to `user` on the wire, since local chat templates often lack a `tool` role. Successful outputs over 2 KB are re-summarised against the caller's `expectation` by a second LLM round-trip, keeping the main context tight; shorter output passes through verbatim (raw text is ground truth).
- **Native** (`vLLM --enable-auto-tool-choice`, OpenAI, Anthropic-compat). `SkillRegistry::tools_json()` fills the request's `tools` array (optional args like `cwd`/`start`/`end` appear as non-required properties); real `tool` role + `tool_call_id` correlation is preserved on the wire and in storage. No expectation/summariser indirection — raw output goes back, per the OpenAI convention. Native `tool_calls` are *not* persisted on an interrupted turn: a dangling `tool_calls` with no matching results poisons the next request's template. Native mode keeps `memory.md` in the composed prompt (an identity section states that function calling is the interface); only the catalogue section is dropped, because the `tools` array carries it.

Parsing is deliberately conservative. Only natural-language lines whose skill name is registered are accepted — otherwise prose like `cargo build > compiles fine` becomes a bogus call. When the model emits something tool-call-shaped that the parser rejects, `parse_tool_call::rejected_attempt` names the defect (a ```tool_call fence whose JSON does not parse, with serde's error, its position and the text just before it; a known-skill line missing its ` > <expectation>` clause, or leaving a quote open; an unreadable `<tool_call>` wrapper) and the caller surfaces it as a WARN `LogLine` instead of failing silently. Both `chat.rs` and `agent-team` use it — a rejected call that passes silently is indistinguishable from "the model chose not to use a tool", which is how fabricated tool output gets into a transcript. In `chat.rs` a rejected attempt is first *resampled* silently (v35, port plan 2.7): a `Rewind` shadows the malformed reply and an `LlmRetry` row records it, so the model never reads its own bad call. A second rejected attempt in a row buys one `runner::syntax_correction` round, appended as a `ToolNotice` context event. A call that parses renews both, so the budget is one of each per run of miscalls, not per turn. The correction quotes that reason, so the model fixes the actual defect instead of guessing, and offers the fence form for arguments too quote-heavy for one line. A miscall after the correction ends the turn as `bad-call` — not `done`: the reply was the model trying to act, and session 94 went idle after two unparsed reads — so the completion check reads it.

Hermes-style chat templates (Qwen 3.x) train the model to wrap a call in `<tool_call>` … `</tool_call>` with a `<function=name>` opener, and under the text protocol the model mixes that wrapper with the contract's line (session 84: `<function=read-file> 'src/x.cs' > …`). `unwrap_xml_call` strips the wrapper before the scan — envelope and closing tags become line breaks, the opener becomes the bare skill name (`read_file` spelled `read-file`) — and a `{"name": …, "arguments": …}` JSON body inside the envelope is read like the fence. Plain angle brackets in prose are left alone.

The live loops (`chat.rs` and `runner`) parse with `parse_tool_call::extract_for`, which is also told each skill's arity (`SkillRegistry::arity`) and so accepts more than `extract_known`: a one-argument skill (`run-pwsh`, `read-file`, `subagent`, …) takes everything between its outer quotes **verbatim** — only an escaped outer quote is unescaped, so a Windows path keeps its `\n`/`\t`/`\r` and a regex its `\\` (session 85 ran `…\local\raw` as a carriage return), and a quote inside the argument (`-ne ' '`, an apostrophe) no longer cuts the command short (session 92), while trailing `'key=value'` tokens still bind; Qwen's native `<function=name><parameter=key>value</parameter>` form is read as named arguments, a declared name binding as written and any other filling the positionals still missing (`ToolCall::named`, session 93); a closed `<function=name>` block whose body is the arguments — on the line below the tag, quoted or, for a one-argument skill, not — is a call; and a call inside such a block, or on the reply's last line, runs without its ` > <expectation>` (the summariser is skipped for it). `extract_known` stays strict: `model-eval` grades the model on the contract itself.

### Call dialects (v34)

The parser reads all of those shapes whatever the setting; a **dialect** (`protocol::ToolDialect`, `agents::dialect`) decides which one the prompt *teaches*, per provider: `line` (the default — the contract in `memory.md`), `json` (the ```tool_call fence), `hermes` (`<tool_call>{"name", "arguments"}</tool_call>`) or `xml` (`<function=name><parameter=key>…`). It is `tool_dialect` in the provider's TOML (Settings › LLM, *Call format*) and travels as `LlmOptions::tool_dialect`. Under native tool calling the main agent ignores it, but its children do not (below). A dialect other than `line` adds one `DIALECT` section (order 100, straight after `memory.md`) that overrides the brief's invocation form; `line` gets two sentences there that only say `set-dialect` exists (47 tokens), because a model that is never told cannot ask for it. `syntax_correction_in` shows the same form the prompt does.

The model can change it for itself with **`set-dialect '<name>'`**. That tool is a harness control (its body is `ControlState::dialect_control`, which writes the live `llm_opts`) and is *unlisted* (`Skill::listed() == false`): registered and resolvable, but in no catalogue and no `tools` array, so it costs no catalogue entry. The model hears of it in two places — the main loop's syntax correction, and the dialect section, which every text-mode prompt has. The loop reads the dialect per hop, so the request after the switch already teaches the new form and its `RequestEnvelope` records it (`tool_dialect` appears in the options only when it is not `line`). `Event::ToolDialectChanged` has the frontend write the choice to the active provider's file (`App::adopt_tool_dialect`), which is what makes it last. The `set-dialect-switch` replay scenario covers the whole path.

**Children follow the same dialect.** A delegated conversation (`subagent`, `subagent-fork`, `ralph`, `agent-team`, `workflow`) is always text-protocol, whatever the main agent's tool mode, and has no `memory.md` to override, so each charter states the call form itself: that sentence is `dialect::child_form(dialect)`, with the template, a worked example and the naming rule for any dialect but `line`. The dialect reaches a child on `ToolSubAgent::dialect`, set by `ControlState::sub_agent` from the live options on every dispatch (so a `set-dialect` earlier in the turn already applies) and inherited by nested calls; `runner::run_conversation` writes its one syntax correction in that form too. A child still cannot call `set-dialect` (`CHILD_EXCLUDED`) and its correction never offers it — the format belongs to the connection, and the main agent is the one that changes it. For `line` every child prompt and correction keeps its earlier bytes. See [notes/2026-12-17-tool-call-dialects.md](notes/2026-12-17-tool-call-dialects.md).

## Skills

`Skill` is an async trait (`name`, `description`, `positional_args`, `run`). Registration happens once at BE startup ([crates/backend/src/main.rs](../crates/backend/src/main.rs)):

1. Seed `skills/*.md` docs and `memory.md` if absent (**never overwritten** — those files are the user's once on disk). `skills/plan-mode.md` is seeded the same way but excluded from the skill scan by name — it is the plan-mode policy config, not a callable skill.
2. `register` the Rust built-ins: `skill-creator`, `run-cli`, `run-pwsh`, `read-file` (the file's own text, line-numbered and never summarised; a plain read returns the whole file when it fits one 48 KB call and otherwise a *map* — size, outline, the calls that read it — under `[read-file: too long for one read …]`; `start`/`end` read a range and `full=true` reads everything page by page, each page stopping at a line boundary and ending with a `[read-file: output capped …]` line naming the next range), `write-file`, `edit-file` (literal single-match replace), `glob` (gitignore-aware, newest first, cap 100), `grep` (regex over files, cap 250 matches) — the three readers resolve a relative `skills/…` path (or `glob` pattern) the working directory has nothing for against the app's own `skills/` folder, because that is where the prompt says a skill's contract is, whatever folder the session works in (`builtins::resolve_read`; writes never fall back), `model-eval`, `ask-user` (blocks on the broker for a human answer), the Wave-4 delegation set (`subagent`, `subagent-fork`, `ralph` — all three need the finished registry, so they are attached after the markdown scan like `agent-team`), the Wave-4 job trio (`job-output`, `job-list`, `job-kill`), plus the `todo-write` / `exit-plan-mode` / `create-goal` / `get-goal` / `update-goal` stubs — catalogue entries whose bodies run in `chat.rs` (session-log mutation + turn control), intercepted before any sub-agent spins up.
3. `agent-team` (`agents::team`) and `workflow` (`agents::workflow`, Wave 8) each register **only if `skills/<name>.md` exists** — that file is the feature's on/off switch and is deliberately *not* seeded in step 1. Both spend many full LLM conversations per call: a team's teammates are the least reliable output in the app, and one `workflow` script can spawn 32 children while its scripting reference costs ~575 prompt tokens on every request of every session it is on for. So both stay out of the catalogue until someone puts the doc there. Rename it to `agent-team.md.off` / `workflow.md.off` (only `*.md` is scanned) and restart the BE to turn it off again.
4. `md_skill::register_all` scans `skills/*.md` and uses **`register_if_absent`** so a markdown file can't shadow a built-in of the same name. This matters: the seeded `skills/run-cli.md` is documentation *for* `RunCli`, and shadowing it would make `run-cli` return its own docs instead of executing anything.

A `MarkdownSkill` returns its body as the outcome, i.e. instructions fed back to the model, wrapped in the fixed `<skill_content name="…"><skill_resources>Base directory…</skill_resources><skill_instructions>…</skill_instructions></skill_content>` frame (`render_skill_content`) so relative resource paths in the body resolve. The same frame is what a typed `/name` injects. Frontmatter keys: `name` (required), `description`, `positional`.

`run-cli`/`run-pwsh` share `builtins::run_shell`: the child is `kill_on_drop` *and*, on Windows, placed in a kill-on-close Job Object (`agents::proc::JobGuard`) so a timed-out or interrupted `cmd /C npm install` takes `node` with it instead of leaving it detached. `SICA_SESSION_ID` is set in the child environment. Each stream is capped at 32 KiB with the shared `retain` omission sentence.

`ToolSubAgent` carries `depth`/`parent_id` (`max_depth = 4`) so a skill can spawn nested calls via `SkillContext::sub` and the FE can render the chain. Its pipeline (`agents::pipeline`, Wave 3) is: `pre_execute` policies (permission mode → plan mode → read-before-edit; first non-allow wins, `Ask` routes to the approval broker) → monotonic `guard`s (deny-only) → **cancel check** → **`Skill::timeout()`** (default 120 s; `agent-team` 30 min, `model-eval` 60 min, `skill-creator` 10 min, `ask-user`/`exit-plan-mode` 15 min — override it on any skill that drives its own LLM conversations, or the default kills it) → **spill-to-file** (`agents::spill`: a successful output over 48 KB is written to `spill/<session>/…` and the model gets a 4 KB head + omission marker naming the path + 1 KB tail; `read-file` is exempt so a follow-up read can't spill again) → `post_execute` (repeat-tool reminder rides `extra_context`; a `Block` replaces the outcome) → expectation summariser (a successful output over 2 000 bytes from a call that carried an expectation is rewritten as a ~10-line answer to it; `read-file` is exempt; the raw text is saved under `spill/<session>/…` and the summary ends with a `[this is a summary of N bytes …]` line naming that file) → failure sink. A `Deny`/`Block` is a failed outcome the model reads, never a defect: it skips the body and the sink, but still runs `post_execute` (so the repeat reminder counts denied calls) and still opens/closes its chip. Every failed *body* call (timeouts included) is also forwarded to a `ToolFailureSink`, which `main.rs` bridges into the idealist `TriggerBus` as a `tool_failed` trigger tagged `agents::tool::<skill>` — that's how a `cmd.exe`-only failure becomes a ticket suggesting `run-pwsh`. User interrupts are excluded (pressing Stop is not a defect). Every approval round-trip is appended as an `Approval` event for the audit; the model saw only the outcome.

## Control plane (Wave 3)

Permission modes (`read-only | workspace-write | danger-full-access`, policy level — no OS enforcement) and plan mode are per-session state on `ChatHub`, restored from the log's latest `PermissionMode`/`PlanMode` event on load, and rebuilt into pipeline policies on every dispatch so a flip applies on the next hop. Plan mode reaches the model as context rather than as a system-prompt section (v35, port plan 2.3): the first entry appends the policy from `skills/plan-mode.md` once, as `PlanPolicy`, and each switch appends a one-line `PlanStatus`; a compaction that folds either restores both. An open todo list that has not changed for ten assistant messages gets a `TodoReminder` with the current list (port plan 2.4), and a compaction re-attaches the list after its summary. Destructive-looking shell commands under `workspace-write` emit `ApprovalRequested` and wait on the broker (5 min → deny); `ask-user` and plan review emit `QuestionAsked` (10 min → fail the call). The FE answers via `ResolveApproval`/`AnswerQuestion` — both are **composer takeovers**: while a call is blocked on a human the composer is replaced in place by the approval card or the question panel, and the transcript stays scrollable above it. It renders the `todo-write` checklist as a dock card over the composer (cleared on the next turn start), and sends `/compact`/`/plan`/`permission` as `RunCommand` — harness commands that never create a model message and are audited as `Command` events. In native mode, consecutive `Parallel` calls (`read-file`, read-only shell) overlap in a bounded pool (cap 4) with model-order appends; everything else is an ordering barrier.

## Memory (v32)

Two memories, both kept by the harness rather than trusted to the model's
own habits. The decision record is
[notes/2026-09-27-session-and-long-term-memory.md](notes/2026-09-27-session-and-long-term-memory.md).

- **Session memory**: a running summary plus up to 15 key facts, stored as
  `EventKind::SessionMemory` rows in the session's own log (latest wins,
  never surfaced). When a turn ends and the session goes idle, the loop
  calls `memory_keeper::session_idle`, which arms a timer (`idle_seconds`,
  45 s). A new turn in the session cancels it. When the timer fires and
  there is at least `min_new_chars` of new conversation, the keeper waits
  until no turn runs anywhere. It then sends one completion over the
  surface after the memory's `through_seq`, using
  `session_memory::KEEPER_SYSTEM` (three fixed markdown headings: Summary,
  Key facts, Long-term). Any turn starting cancels the pass. The result
  lands only if the memory row it started from is still the newest;
  otherwise the session is queued again, so a `remember … session` or a
  person's edit made during the pass is folded in rather than overwritten.
  Up to three `## Long-term` bullets become `auto` long-term memories.
- **After a compaction** (both triggers, the overflow recovery and
  `/compact`), `reattach_after_compaction` appends the session memory as a
  `ContextInjected { SessionMemory }` snapshot at the tail, and re-attaches
  the long-term snapshot if the fold took it. The session snapshot is never
  added before anything has been folded: until then, the conversation it
  summarises is still in front of the model verbatim.
- **Long-term memory** (`memories/long-term.json`): single facts, global or
  per project folder. At turn start, `refresh_long_term` renders the ones
  that apply (global first, capped by `prompt_items` / `prompt_chars`, `{{`
  escaped) into a `ContextInjected { LongTermMemory }` snapshot that
  shadows its predecessor, and appends one only when the rendered block
  changed.
- **Tools**: `remember '<fact>' [project|global|session]`, `recall
  '<query>'` and `forget '<id>'` are harness controls
  (`control::is_control_skill`, bodies in `ControlState::memory_control`),
  excluded from children (`CHILD_EXCLUDED`). `recall` ranks the store and
  every *other* session's memory by query words, with prefix hits for terms
  of four letters or more. With no hit it lists the folder's most recent
  sessions. Its result is framed untrusted (`control::control_trusted`).
  `forget` only reaches memories visible from the session's folder.

## agent-team grounding

`ToolSubAgent` wraps one tool call; `agents::team::AgentTeam` (opt-in, above) instead runs up to 6 *LLM* teammates concurrently, each with its own transcript, and merges their reports through a lead pass. Its failure mode is the opposite of a skill's: a teammate that calls nothing still writes fluent prose about files it never opened, and the lead launders that into the deliverable. Three guards, all in [crates/agents/src/team.rs](../crates/agents/src/team.rs):

- **Reports are typed** (`teammate_schema`, Wave 4): a teammate reports through the child-scoped `structured-output` tool as a list of claims, each citing the ids of the tool results that back it. The citations are checkable, not asserted — `runner` gives every dispatched call a stable id, echoes it to the child (`[id: call-2]`) and returns the trail on `Report.calls`, and `RunSpec.call_seq_start` keeps ids unique across the rounds a team runs over one transcript. A claim citing nothing, or citing an id that named no *successful* call, renders as `unverified:` in the board, the lead prompt and the final summary; a teammate with no cited claim is headed **UNVERIFIED**, a partly-cited one says so rather than passing as clean, and if nothing anywhere is cited the whole outcome gets a warning banner — that string is all the main agent ever sees.
- A reply with no parsable tool call is checked with `parse_tool_call::rejected_attempt`. A botched call (`read-file 'README.md'` with no ` > ` clause) buys one `syntax_correction` retry plus a WARN `LogLine`; previously it was silently accepted as the teammate's final answer, which is exactly how "the file exists" reached the user for a file that didn't.
- Teammates see the catalogue via `catalogue_markdown_excluding(&[AGENT_TEAM_NAME])` — a teammate spawning its own team only unwinds at the depth limit.

## Delegation (Wave 4)

`agents::runner::run_conversation` is the one place a *child conversation*
runs: its own system prompt, its own transcript, a bounded hop loop over
`ToolSubAgent::child`, and one report crossing back. `agent-team`'s
teammates, `subagent`/`subagent-fork` and every `ralph` round go through it,
so the two grounding rules live once instead of three times — a run with
zero successful tool calls is reported **UNVERIFIED**, and a reply that
looks like a tool call but does not parse (`parse_tool_call::rejected_attempt`)
buys one `syntax_correction` retry before it is accepted as an answer.

**Structured output.** `RunSpec.schema` registers a *child-scoped*
`structured-output` skill (present only in that run's registry view) and
appends its contract to the child's system prompt: only a call to it counts
as the result. The argument is validated against a JSON Schema subset
implemented in `runner::validate` — `type`, `properties`, `required`,
`items`, `enum`, `minItems`, with unknown keywords deliberately ignored
rather than rejected. There is no `jsonschema` dependency: every schema in
the workspace is authored in this crate and stays inside that subset. A
rejected argument is fed back as a tool error and retried within the hop
budget; prose where a schema was demanded buys one reminder and is then
reported unverified.

Each child of `subagent` / `subagent-fork` is a session of its own (dsh port
plan 4.1): named (`name`, else `agent-N`), logged row by row as it runs,
nested under its parent in the sidebar, and read-only. Its task arrives as a
message from agent `lead`, not as a user message. An operation that needs
approval is refused in a child rather than asked about.

With `background=true` the call returns at once and the report arrives as
injected context. `send-message` reaches a running agent at its next step
and starts another turn for a finished one, always in the background;
`list-agents` says who there is. At most two run per session
(`agents::crew`).

**Waking.** A notice from a background job or agent reaches a running turn
at its next step. A session that ended its own turn is woken to read it
(`ChatHub::wake_if_idle`, `TurnSource::Wake`), for one auto-continue each;
after a Stop it waits for the person's next message. With an armed goal the
next round reads the notice instead, and starts only when no agent is
running.

A `subagent-fork` under the text protocol runs on its parent's own system
prompt, so the server reuses what it has read; tools a child may not use
are listed there and refuse.

- **`subagent 'task'`** — fresh child, empty conversation, so the task must
  be self-contained. **`subagent-fork 'task'`** — child seeded with the
  parent session's *completed* turns (`chat::fork_seed` cuts at the last
  `TurnEnd`; the in-flight turn never crosses, since its tool results have
  not landed). The two descriptions differ deliberately: the description is
  what tells the model how to write the task. A fork with nothing to
  inherit fails loudly rather than silently running as `subagent`.
- **`ralph 'objective' 'max_rounds'`** — up to `MAX_ROUNDS` (64, default 8)
  brand-new agents against one immutable objective. A round sees no parent
  transcript and no earlier round — only the workspace (the stated source of
  truth) and the previous round's bounded 16 KiB report. Each round must
  report `{status, summary, evidence, next_steps, blocker}` through
  `structured-output`; `ralph::check_report` then enforces the cross-field
  rules the schema cannot express (`complete` needs evidence and no
  `next_steps`; `continue` needs a `next_step` and no blocker; `blocked`
  needs a concrete blocker). The loop stops on complete / blocked / round
  limit / a round that fails to report. The portable idea is the one to
  keep: *only a small validated struct crosses a context boundary.*

- **`workflow '<script>'`** (Wave 8, §12.5) — a Rhai script whose only
  verbs are delegation, run in the same sandbox as `run-code`
  (`agents::script`) with **no tools bound at all**: `agent(prompt)` and
  `agent(prompt, #{label, max_hops, schema})` for one child,
  `parallel([…])` for up to 8 concurrently (genuinely concurrent — the
  futures belong to the host, not the single-threaded engine), `pipeline`,
  `phase`/`log` to the operator's log, and `args` for the `input` argument.
  A child failure throws from `agent` and becomes `()` inside `parallel`.
  Caps: 32 children per script, 200 000 operations, 45 minutes. Like
  `agent-team` it registers **only if `skills/workflow.md` exists** — one
  call can spend 32 conversations, and its scripting reference costs ~575
  prompt tokens per request, so both stay off until someone asks.

Every delegated child runs on `registry.excluding(control::CHILD_EXCLUDED)`
— no harness controls (`ask-user`, `todo-write`, `exit-plan-mode`) and no
further delegation (`subagent`, `subagent-fork`, `ralph`, `agent-team`,
`workflow`), since nested delegation would otherwise only unwind at
`ToolSubAgent::max_depth` after spending a whole conversation per level.

## The inbox (Wave 4)

`ChatHub.inbox` ([crates/backend/src/inbox.rs](../crates/backend/src/inbox.rs))
is where input waits when the loop is busy, and the loop claims from it at
two points: **at the top of every hop** it drains `Steer` (user text) and
`Inject` (runtime context) into the log *before* `build_history`, so they
ride the very next request; **at the end of the turn** it claims one
`Followup` and starts the next turn itself. A `SendUserMessage` while a
turn is running therefore queues instead of cancelling that turn;
`SteerTurn` and `InjectContext` are the other two doors. `start_turn` is
split from `send_user_message` for the handoff: the slot stays *reserved*
across the gap (so a send arriving mid-handoff still queues), and going
back through the queue gate while holding it would re-queue the followup it
just claimed. Interrupting drops steers and injects aimed at the dying turn
but keeps queued user messages — sending a message and then pressing Stop
is how a user says "do this instead".

What waits there is visible and addressable: every change publishes
`InboxChanged` (the depth) and `QueueChanged` (the rows) together, and the
composer's queue dock renders the rows with Edit · Remove · Steer.
`Inbox` mints a stable id per item for this — a *position* stops naming the
same message the moment the loop claims one, so an edit racing a claim would
rewrite the wrong text. A verb whose id no longer names a waiting row is
answered with an error rather than a silent no-op, because "the loop already
took it" is a normal outcome the user has to see. Only followups are rows: a
steer or inject is spent at the next hop, so there is never a moment to edit
one. Steering a queued message is a promotion — it leaves the queue and joins
the running turn — and is refused for a message carrying images, which a
steer cannot take. In the FE the composer stays live during a
turn: plain Enter follows the Settings > General "Enter behavior while busy"
preference (Queue by default, so a send queues and shows in the queue dock)
and Ctrl+Enter always does the other one - dsh's accelerated submit.

## Background jobs (Wave 4)

`run-cli` / `run-pwsh` with `background=true` start a job under
`agents::jobs::JobRegistry` instead of waiting out the 30 s foreground cap,
and return `started job cli-3`. Three generic tools cover it from then on —
`job-output` (everything since the last read, ending in `[status: …]`),
`job-list`, `job-kill` — so a PTY or a detached subagent would need no new
controls. Jobs are per session (ids are invisible to any other) and die
with the process; 10 running per session, 256 KiB of retained output each,
and a read that lost bytes to that cap says so. Completion is **pushed**:
`backend::jobs_bridge` turns a finished job into a durable `JobFinished`
line plus a `ContextInjected { source: JobNotice }` in that session's
inbox, so the model is told at its next step whether or not it thought to
ask. An idle session is woken to read it; see *Waking* above.

Since 2026-12-17 (dsh port plan items 1.3 and 1.4):

- A foreground `run-cli` / `run-pwsh` still running at its timeout is not
  killed: `JobRegistry::adopt` takes the live process, the call returns
  `exit=running`, what it printed so far and `[still running after Ns;
  moved to background job cli-4]`, and the job's first read starts after
  that. Only the session's own turn hands over; a child run's call (depth
  2 or more) is still killed, and says what it printed first.
- A notice whose whole text fits 2,048 bytes carries the job's unread
  output (`Output:` and the text), which then counts as read. One with
  nothing unread says `No new output.`. A job the model killed with
  `job-kill` gets no notice; one the person stopped settles as `stopped by
  the user`.
- `job-output 'id' 'wait=true'` (`timeout_secs` default 30, up to 600)
  returns when the job settles, the wait runs out (`[status: running,
  wait ran out]`) or the person sends a message (`…, user steered`);
  `ChatHub::enqueue` calls `JobRegistry::user_spoke`. A read that shows a
  settled job's end withdraws its notice if that has not reached the model
  yet (`JobNotifier::withdraw` → `Inbox::withdraw_inject`).

Note the enabling change in `SkillRegistry::resolve`: a surplus positional
of the form `key=value` binds to a **declared** optional arg. Without it
the text protocol could not reach `background` or `cwd` at all — the value
was dropped and the call quietly did something other than what it said.

## Goals and the round driver (Wave 4)

One durable objective per session (`agents::goal`, `EventKind::GoalChange`).
While a goal is `Active` **and armed** and under its round cap, the driver
in `chat.rs` opens a fresh turn against it every time the agent goes idle,
carrying the `<goal_round>` prompt (`round_prompt`) that tells the model the
workspace — not its own earlier narration — is authoritative. Skills
`create-goal`, `get-goal`, `update-goal` are harness controls like
`todo-write`; `/goal [continue|pause|complete|block <why>|edit <text>]` is the human
door.

Four rules bound it, and each answers a specific way autonomy goes wrong:

- **Compare-and-set on `revision`.** A round superseded by a human edit is
  refused, not silently applied over it.
- **Authority at execution.** Create / pause / resume need a direct human
  turn — which is what `TurnStart.source` (`sica_core::event::TurnSource`)
  records. A queued followup still carries human authority; a goal round
  does not. Complete / block also accept the current round.
- **`BLOCKED_AFTER_CONSECUTIVE_ROUNDS`.** A round may not declare the goal
  blocked in its first three attempts; a human may at any time.
- **Arming is process-local and never persisted.** A restored active goal
  comes back disarmed and waits for `/goal continue`, and pressing Stop
  disarms — otherwise the Stop button would be a lie.

The round is recorded *before* it runs, so an objective that crashes every
time still exhausts its budget. At turn end the continuation — queued
followup, auto-continue, goal round, or idle — is decided under one
`active_turns` lock; a queued human message wins, because the person is
here now.

## The completion check (stopping is not finishing)

A turn can end for reasons that say nothing about whether the work is
done: `hop-limit`, `max_tokens`, `error`, `empty` (replies that stayed
all reasoning after the nudges) and `bad-call` (a tool call that still
did not parse after the correction). Those stops used to be silent —
the session went idle mid-task and the person had to notice, guess why,
and type "continue".

So `backend::verdict` gives every **abnormal** stop one tool-less LLM
round-trip. It is shown the human objective
(`verdict::objective` — the last user message that opened a turn with
human authority, so a continuation turn is audited against the original
request rather than against the prompt the harness wrote for it) and a
digest of the turn's tool *calls* and their outcomes (`verdict::digest`;
results are omitted — the judge needs to know lines 65-70 were read, not
what was on them). It answers `{ reached, reason, next_step }`, recorded
as `EventKind::TurnVerdict` and surfaced as a `LogLine`. The judge call
runs with thinking off (`LlmClient::thinking = false`): a reasoning model
given the check's small completion cap otherwise spends all of it inside
`<think>` and never reaches the JSON, which is how session 85's hop-limit
stop went unaudited. The client also sends `reasoning_effort: "off"` when
a template served with a default effort refuses thinking off on its own
("Conflicting thinking settings"): before that, every check against such
a llama.cpp server failed and sessions 133 and 136 went idle at the hop
limit. A check that fails anyway — timeout, request error, empty reply, no
`reached` in the reply — after an abnormal stop continues on
`verdict::unchecked` ("nothing confirms it is finished"), counted against
the same budget and recorded as no `TurnVerdict`; after a continuation the
model ended itself it is a WARN `LogLine` naming why, with `continue` as
the recovery. It never blocks the turn's end.

When `reached` is false and budget remains, the harness opens one more
turn carrying `verdict::continue_prompt` under
`TurnSource::AutoContinue`. Five rules bound it:

- **Abnormal stops only** — plus a *continuation* that ends `done`
  (`verdict::needs_check`), which is where a model most often announces
  its next step and stops. A human turn that ends `done` is never checked,
  so ordinary conversation costs exactly what it did before.
- **Never after an interrupt.** `finish` is already `interrupted` when the
  user pressed Stop, and that is not abnormal — Stop has answered the
  question this check asks, the same reasoning that disarms the goal
  driver there.
- **A budget that tracks progress** (`verdict::Spent`). Every
  continuation is counted *before* it runs, so one that crashes still costs
  an attempt, and the count resets only on a human message. A continuation
  that ran at least one tool call successfully (`verdict::made_progress`)
  is refunded, so a long job — 124 lines edited a dozen hops per turn —
  keeps going while each turn moves it; `MAX_STALLED_CONTINUES = 2` in a
  row with nothing done stop it, and `MAX_AUTO_CONTINUES = 12` bound it
  whatever happens.
- **Advice that fits the stop.** `continue_prompt` says what to do
  differently: after `max_tokens`, write in parts with `'append=true'`
  ("work in larger steps", the hop-limit advice, sent session 92 back to
  write a bigger file); after `empty`, keep the thinking short and send
  the call.
- **Machine authority.** `TurnSource::AutoContinue` is not `is_human()`,
  so a continuation cannot create, pause or resume a goal.
- **The check never fails a turn.** No connection, a timeout, an
  unparseable reply, or a `reached` the model would not state plainly all
  return `None`, and the turn ends exactly as it would have. Defaulting
  `reached` either way is worse than not checking: `true` hides
  unfinished work, `false` auto-continues finished work.

Ordering matters at the continuation point: a queued human message beats
an auto-continue, which beats a goal round. The person waiting wins; but
finishing the request a limit interrupted comes before starting a fresh
objective round, which would otherwise leave the cut-short work undone
*and* spend a round.

## model-eval (measuring the prompt configuration)

`agents::model_eval::ModelEval` replays a suite of prompts against the **connected** model and scores each reply, so "did that `memory.md` edit help" stops being a matter of opinion. One run: load `evals/<suite>.toml` → per case, `repeats` fresh single-turn conversations carrying the *real* system prompt (`memory.md` + the live catalogue, the same shape `chat.rs::build_history` builds) → score → write `evals/reports/<suite>-<ts>.md` plus a `.json` baseline → diff against the previous baseline for that suite.

- **Nothing is dispatched.** Tool-call cases are validated with `parse_tool_call::extract_known` / `rejected_attempt` — the strict form of the parser `chat.rs` dispatches through (`extract_for` accepts a superset) — so a passing case is a call the backend would really have executed, a sloppy one is not scored as clean, and a suite is safe to run unattended.
- Failures are bucketed by `FailKind`, and each bucket carries a `lever()` naming the fix (a `memory.md` section, a skill description, the sampling temperature). The buckets exist because "answered from memory instead of calling the tool" and "reached for the tool and fumbled the syntax" look identical in a pass/fail column and need opposite fixes.
- `repeats` (default 2, max 5) turns a coin flip into a pass *rate*; a case that passes some repeats and fails others is reported as **FLAKY**, which points at sampling settings rather than wording.
- Caps: 40 cases/suite, 150 LLM calls/run, and the returned summary is held under 2 KB so `ToolSubAgent`'s summarizer never paraphrases the numbers.
- Judge cases (`judge = "<rubric>"`) are graded by the same model under test — the weakest signal in the report, labelled as such; an unparsable verdict counts as a pass.

## Scheduled tasks

`agents::tasks` holds tasks that no session owns: a prompt, one `DTSTART` and
one `RRULE`, and a target (`this_session`, `new_once`, `new`). The timer that
delivers reminders also calls `ChatHub::deliver_due_tasks` every ten seconds.
A task whose session is busy stays due. One that has to open a session waits
until no turn is running anywhere, since all sessions share one model server.
The occurrence is claimed in the store first (the latest that has passed, never
the backlog), then the session is opened or its slot taken, and the message
starts an ordinary turn with `TurnSource::Schedule`, so it carries no human
authority. A task whose session is archived or gone, or whose folder is
missing, is paused with the reason, which Settings › Scheduled tasks shows.
