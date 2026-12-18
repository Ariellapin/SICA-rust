# Plan: what to take from dsh 0.3.0-rc.4

Status on 2026-12-17. sica-rust is at commit `6a566e5`, protocol v33. The
dsh reference checkout (`C:\Users\User\Documents\Projects\deepseek-harness`)
was last pulled on 2026-09-19 at `ddefc45fbc7`, which is the baseline every
earlier port used. It is now at `9e7a0955611` (release 0.3.0-rc.4), about
14,000 commits later. This document is a survey of that range and a plan
for what to port, in order.

To see what changed in any dsh path since the baseline:

```powershell
git -C C:\Users\User\Documents\Projects\deepseek-harness diff --stat ddefc45fbc7 HEAD -- <path>
```

**How this was produced.** Six read-only surveys, one per area (agent loop
and context, tools, delegation and jobs, sessions, UI, safety and testing),
followed by a spot-check of the claims the plan leans on. Items marked
**(checked)** were confirmed in both codebases during this pass. Everything
else comes from the survey reports: read the cited dsh file before starting
the item. Sizes use the guides' scale (S / M / L / XL).

**What dsh did not change.** There is no new loop engine; the lifecycle hook
set is the same at both commits. The new work is many small model-visible
mechanisms, three redesigns (delegation, schedules, system-prompt
admission), and a long list of things dsh removed. The removals matter as
much as the additions, because sica-rust ported several of the removed
designs.

Most of the 14,000 commits are out of scope for a single-user local agent:
accounts and sign-in, IM connectors, the plugin market, remote execution
hosts and SSH, the forge (GitHub/GitLab) integration, liveshare, computer
use, telemetry. They are listed under [Not taking](#not-taking).

## Ground rules

The rules in [remaining-work.md](remaining-work.md#ground-rules-that-apply-to-every-item)
apply unchanged: build through `.\run.ps1`, keep check, test, smoke and
replay green, bump `PROTOCOL_VERSION` for any wire change, never remove
from a session log, report through `LogLine` and `backend::incident`, write
a `docs/notes/` entry for a decision the code cannot explain. Three more
for this plan:

- **Anything that changes the prompt or the catalogue re-prices replay
  recordings.** Each item below says whether it does. Batch the re-pricing
  items of one wave into one commit and re-bless once.
- **dsh's numbers were tuned for cloud models and a loop with no hop cap.**
  Where a number is carried over, the item says so; where it will not fit a
  12-hop turn on a local model, the item gives a starting value to tune.
- **One model server.** dsh assumes parallel inference. Every delegation
  and scheduling item is restated for a single llama.cpp slot, where parent
  and child alternate and a shared prompt prefix is what makes switching
  cheap.

## Decisions dsh reversed that sica-rust ported

These need a decision before the waves that depend on them. Each has a
recommendation.

| # | What dsh did | Stated reason | sica-rust today | Recommendation |
| --- | --- | --- | --- | --- |
| R1 | Removed the `workflow` and `ralph` tools, their engine and the run card (`cfe24186a1f`, 2026-12-16) **(checked)** | None in the commit or the upgrade guide. Earlier notes: ralph's "completion is a worker self-declaration with no independent evaluator"; workflow "added a second orchestration language with different execution semantics". The guide says to use the subagent tools | Both are opt-in skills (`skills/workflow.md`, `ralph`) | Freeze both: no new work, keep them opt-in. Revisit removal after Wave 4, when subagents cover the same ground |
| R2 | Removed runtime invariant companions (2026-09-30, −15,409 lines) | None at the removal. Earlier notes: 209 companions were "explained-empty", others re-checked what types already guarantee; a useful invariant "relates observations over time or across a mutable data structure" | Invariants run in replay only (§14.3) | Keep them where they are. Add a new one only when it relates two independently produced observations. This is already close to where dsh ended up |
| R3 | Replaced the 8-section compaction directive with a short handoff instruction (2026-11-30) **(checked)** | None stated | `compact::COMPACTION_INSTRUCTION` is the 8-heading form; long-session plan A4 wants to validate the headings | A/B the two on the local model before building A4 (item 2.6) |
| R4 | Added "retry oversized summaries with smaller prefixes", reverted it a day later | None stated. README now says a summary request is not split | Long-session plan E4 proposes chunked folds | Drop the chunking half of E4. Keep the summarisation-model knob |
| R5 | Ships the read-before-write guard disabled | "Benchmark runs … were compared against the baseline"; no numbers given | `ReadBeforeEdit` always on (`pipeline.rs:225`) | Keep it on. The evidence is for stronger models, and sica-rust's own tickets show a weak model editing blind |
| R6 | Removed foreground and job-backed subagents; every child is now asynchronous | Four paths each owned creation, cancellation, capture and cleanup | `subagent` blocks for one bounded conversation; remaining-work L2 plans a design that matches neither old nor new dsh | Rewrite L2 (Wave 4). Keep the blocking call as the default on one model server and add the asynchronous path beside it |
| R7 | Replaced session-local reminders with host-wide persistent scheduled tasks | — | The old design, opt-in (`skills/schedule.md.off`) | Port the redesign only if "run this every morning in a new session" is wanted (Wave 5) |
| R8 | Job-completion wake cap went from 3 to unlimited | The fourth notice sat in an inbox nothing would wake, so the session looked hung | An idle session is deliberately never woken (`jobs_bridge.rs:9-14`) **(checked)** | See decision D1 |
| R9 | Removed the model's `working_directory` tool and the `{{cwd}}` prompt variable | The tool was called once in 6,229 calls while 61% of shell commands were prefixed with `cd`; a path in the system prompt breaks the cached prefix across folders | No such tool. Personas and skill docs interpolate `{{cwd}}` (`preset.rs:168`) **(checked)** | Item 2.2 |
| R10 | Plan policy no longer appears and disappears from the system prompt | Each toggle rewrote the prefix | `set_plan_mode` adds and removes `PLAN_POLICY` (`chat.rs:1972`, `prompt.rs:282`) **(checked)** | Item 2.3 |

Two more reversals need no action: dsh removed its `web_fetch`
private-address block (sica-rust never had one), and dsh's session-local
schedule bundle went optional and back (covered by R7).

## Open decisions for the operator

- **D1. Should a finished background job or child wake an idle session?**
  dsh says yes, unbounded. sica-rust says never. Recommendation: wake only
  when the model's last turn ended while something it started was still
  running (a promoted command from item 1.3, an asynchronous child from
  Wave 4), and charge the wake to the existing auto-continue budget. A job
  the operator started stays a notice.
- **D2. Should a restart resume an interrupted turn?** dsh has an
  experimental auto-resume, shipped off. `chat.rs:162` states a restart
  must never resume an autonomous loop on its own, and the frontend
  restarts the backend on every rebuild. Recommendation: ship the repair
  and the brief (item 2.5), and offer resume as a card the operator clicks,
  never automatically.
- **D3. Scrub secrets from the environment of spawned commands?** dsh
  drops variables matching `*KEY*`, `*SECRET*`, `*TOKEN*`, `*PASSWORD*`.
  sica-rust passes the whole environment (item 7.2). Scrubbing breaks
  commands that rely on such a variable (`gh` with `GH_TOKEN`).
  Recommendation: a setting, on by default, with an allow-list.
- **D4. `apply-patch` as a default tool?** Item 1.12 ships it opt-in.
  Promote it only if `model-eval` shows the local model writes the format
  reliably.

## Wave 1 — tool reliability (S × 9, M × 2)

The cheapest wave and the one with the most direct effect on a weak model.
It continues the work of the last four commits. Items 1.1 and 1.2 are bugs.

### 1.1 `edit-file` matches across line endings (checked) — S

`builtins.rs:1098` runs `text.match_indices(&old)` on the raw file. The
sources here are CRLF, and a model writes a multi-line `old` with `\n`, so
the match fails and the model is told "the file may have changed since you
read it", which is false and sends it to re-read.

dsh (`packages/util/file-operations/src/index.ts:304-310`): normalise both
the file and `old_string` from CRLF to LF, match, then write back in the
file's own style, where the style is CRLF when CRLF lines are the majority
in the first 4,096 characters. Port that, and add `replace_all` (dsh has
it; the "matches N times" error then names it as the way out). Keep
`with_script_bom`. Tests: a CRLF file edited with an LF `old` keeps CRLF;
a mixed file keeps its majority; the zero-match message no longer blames a
stale read when the only difference was line endings.

Replay: adding an optional argument re-prices only the PTC scenario.

**Shipped (2026-12-17).** Matching is over an LF view of the file and of
`old`/`new`; the result is rebuilt from the file's own bytes, so nothing
outside a match changes. The style decision differs from dsh's on
purpose: what goes in takes the line endings of the text it replaces, and
only when that text has no line break of its own (or a tie) does it fall
back to the file's majority. A file with both kinds keeps both. A match
that ends at a line end leaves the `\r` behind with its `\n`.
`replace_all` is a named optional argument, and the "matches N times"
error names it. PTC re-priced by 11 tokens.

### 1.2 PowerShell output is UTF-8 (checked) — S

`shell.rs:59` launches `powershell -NoLogo -NoProfile -NonInteractive
-Command` and `builtins.rs:506` decodes with `from_utf8_lossy`. Windows
PowerShell 5.1 writes in the console code page (cp1255 on this machine), so
non-ASCII output is garbled before the model sees it. dsh prefixes every
command with (`packages/shell/pwsh-local/src/index.ts:40`):

```
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); $OutputEncoding = [System.Text.UTF8Encoding]::new($false);
```

Add the preamble in `agents::shell` for `run-pwsh` and for background
pwsh jobs. Test: a command that echoes Hebrew and an em dash round-trips.
Check that `powershell_marker` and the quoting hints still see the
operator's command, not the preamble.

**Shipped (2026-12-17)** in `shell::pwsh_command`, so `run-pwsh`, routed
`run-cli` lines and background pwsh jobs all get it. Measured on this
machine (console code page 862, not 1255): an em dash came back as `-` and
a Hebrew letter as the lone byte 0x99. Three things the recipe missed:

- The console assignment is wrapped in `try`, for a process without a
  console.
- A command that opens with `using`, `param (` or `#requires` runs without
  the preamble, because PowerShell requires those to come first.
- On a console whose code page is already 65001, Windows PowerShell 5.1
  puts a byte-order mark in front of text piped to a native command,
  with or without the preamble. The backend's children never see this:
  they share the backend's own hidden console (`CREATE_NO_WINDOW`), which
  has the system code page. The test gives each PowerShell such a console
  so the result does not depend on the terminal that runs `cargo test`.

### 1.3 A command that outlives its timeout becomes a background job (checked) — M

Today `run-cli` / `run-pwsh` kill at 30 s (`builtins.rs:22`) and return
"the command was stopped and its output is lost" (`shell.rs:228`). The
model then re-runs with `background`, paying the first 30 s twice.

dsh registers every foreground command as a job at its start and has the
call wait on that job. In time: the ordinary result, and the model never
sees an id. Past the timeout: the command keeps running and the call
returns the output so far plus

```
[still running after <ms>ms; moved to background job <id>]
```

`job_output` then continues after what was already returned. A stop by the
person renders `[stopped: <reason>]` so the model does not read it as a
command failure. Falls back to kill when the job registry refuses the job.
Reference: `packages/shell/tool-pwsh/README.md:61`, `src/render.ts:101`.

Port: spawn through `agents::jobs` from the start, wait on the job with the
timeout, hand over instead of killing. Update `timeout_message`, the
`timeout_secs` line in `skills/run-cli.md` and `run-pwsh.md`, and the note
[2026-11-15-long-pwsh-commands-and-timeouts.md](notes/2026-11-15-long-pwsh-commands-and-timeouts.md).
Children (`CHILD_EXCLUDED`) keep the kill, since a child has no later turn
to read the job in.

**Shipped (2026-12-18).** `run_shell` reads the pipes itself instead of
`wait_with_output`, so at the deadline it still owns the process and its
pipes and hands them to `JobRegistry::adopt` with the bytes already shown.
The result is `ok`, starts `exit=running` and ends with dsh's
`[still running after Ns; moved to background job <id>]` plus a hint that
names `job-output … 'wait=true'`. "A child has no later turn": the rule is
`ctx.sub.depth <= 1`, because a skill body runs one level below its call,
so the session's own calls see 1 and a child run's see 2. A refusal by the
per-session job limit kills as before and says why. The kill path now
returns what the command printed before it was stopped. A stop by the
person settles as `JobStatus::Stopped`, `stopped by the user`.

### 1.4 Job notices carry the output; `job-output` can wait (checked) — S

`jobs::completion_notice` always says "N byte(s) of output are unread —
read it with `job-output`", which costs a hop for a job that printed two
lines. dsh:

- The notice inlines unread output when the whole notice fits
  `inlineOutputBytes` (2,048): `… finished [status: …]. Output:` then the
  text. Otherwise `Read its output with job_output.` With nothing unread:
  `No new output.`
- A `job_output` call that collects the job while the notice is still
  pending withdraws the notice. A job the model killed gets none.
- `job_output(wait: true, timeout_ms)`: default 30,000, cap 600,000. It
  returns on settlement, on timeout, or as soon as the person queues a
  message (`[status: running, user steered]`), leaving the job alive.
- Settled jobs keep 16 KiB of output; live ones 256 KiB.

Reference: `packages/jobs/tool-jobs/README.md:32-66`. With `wait`, add one
sentence to the job guidance: wait with `job-output`, not with
`Start-Sleep`. dsh measured the equivalent sentence for subagents at 0
sleep calls against 29 in 300 requests.

**Shipped (2026-12-18)**, without the 16 KiB trim of settled jobs: the
window spills to disk already, and trimming would only move unread output
behind a file reference. The inline threshold applies to the whole
notice. Withdrawal is ordered by a lock in `JobsBridge` so a `job-output`
that lands before the notice reaches the inbox still cancels it. `wait`
uses sica-rust's `timeout_secs` rather than `timeout_ms`. `job-output`
joined `guard::RESTART_AFTER`. The "wait, not sleep" sentence sits in
`job-output`'s description and in the hand-over hint rather than in a
prompt section (rule P.1, item 1.8).

### 1.5 Repeat guard: bookkeeping calls and polls (checked) — S

`guard::RepeatTracker` resets on any different call and counts every call.
Two consequences: a `todo-write` between two identical calls hides a loop,
and polling `job-output` with the same arguments draws a false warning.
dsh's base bundle (`packages/bundle/base/cordis.patch.yml:474-479`):

- `exclude: [todo_write, team_task_update, update_goal]` — neither counted
  nor a reset.
- `restartCountAfter: [wait_agent, job_output, ask_user_question]` — a
  *successful* call clears the chain without counting; a failed one counts.
- Calls made inside a PTC program neither count nor reset.

Also take the second-tier wording for thresholds 5 and 8: "The repeated
calls are not making progress. Do not call this tool with these exact
arguments again. Inspect the latest result and choose a different action,
different arguments, or finish the task if enough evidence has been
gathered."

Replay: none unless a scenario reaches a threshold.

**Shipped (2026-12-17), smaller than described.** The first consequence
above was wrong: `todo-write` and the goal, schedule and memory skills are
harness controls that never reach the tracker, so they already neither
count nor reset, which is dsh's `exclude`. What shipped:

- The second-tier wording at 5 and 8.
- `guard::RESTART_AFTER`, applied in `RepeatReminder::post_execute` where
  the outcome is known. It holds only `ask-user` for now. `job-output`
  stays out until it can wait (1.4); until then repeated identical
  `job-output` calls are a real poll loop and the notice is right.

### 1.6 Do not reject harmless arguments — S

dsh's rule, from recorded failures: "Rejecting these calls adds retries
without protecting any state."

- An optional argument that is exactly empty counts as omitted (`grep`'s
  `include`, for example).
- A known argument that does not apply to the chosen action is ignored
  (`update_goal` no longer rejects `objective` on a non-edit action).
- Types, required arguments and anything that widens authority stay
  validated. dsh rejected "normalise all empty, null or zero values"
  because such values can be meaningful.
- An unknown tool answers with the callable list: `unknown tool "X"; tools
  you can call directly: a, b, c`. sica-rust has "Did you mean"
  (`registry.rs:77`); add the list when there is no near match.

Audit every built-in's argument checks in `builtins.rs`, `control.rs` and
`goal.rs` against the first two rules. One test per relaxed check.

**Shipped (2026-12-18), mostly already true.** Every built-in already
treats an empty optional argument as omitted, and none rejects an
argument it does not use; `goal` reads only what its action needs. What
changed: an unknown skill with no near name now gets the whole callable
list, `… The skills you can call are: `a`, `b`, ….`

### 1.7 Read guidance that names the shell commands (checked absent) — S

A dsh session read files with `sed -n X,Yp` 60 times. The fix was one
sentence in the read tool's own description: "Use the read tool — not shell
commands like cat, sed, head, or tail — to inspect text files. Use offset
and limit to read a line range or continue a large file." No equivalent is
in `skills/read-file.md` or `prompt.rs`. Add it with the PowerShell names
(`Get-Content`, `type`, `more`). dsh lost this sentence once to an
unrelated prompt revert, so pin it with a test.

Replay: re-prices every recording (catalogue text).

**Shipped (2026-12-18)** in `READ_FILE_DESCRIPTION` (the catalogue line),
the seed and `skills/read-file.md`, pinned by
`read_file_says_to_use_it_instead_of_the_shell`. With the `job-output`
sentence it re-priced every recording by ~94 tokens.

### 1.8 Tool guidance lives with the tool — S

dsh rule P.1 (`docs/core-guidelines/prompt.md`): describe a tool in its own
description, not in a system-prompt section. A prompt section is only for
guidance that relates two tools or a habit across calls. Guidance renders
only while the tool is callable. Apply it as a review of
`agents::prompt`: move single-tool sentences into the skill's catalogue
line or doc, and make any remaining tool-specific section conditional on
the skill being registered. The ~575-token `workflow` reference is the
largest example.

Replay: re-prices every recording. Do it in the same commit as 1.7.

**Already the design.** `Skill::prompt_guidance` renders a skill's
guidance only while it is registered, and the `workflow` reference is
added only when `workflow` is. The one unconditional tool list is
`memory.md`'s index, which is the user's file once seeded; it is left
alone.

### 1.9 Offer `web-search` only when it can work (checked) — S

`main.rs:258` registers `web-search` whether or not a provider key is set;
commit `a32eba5` only stopped ticketing the failure. dsh adds or removes
the web tools by a provider readiness check (credential present, no network
call). Register `web-search` only when `sica-settings/web.toml` holds a
key, and re-evaluate when the settings watcher sees the file change.

Replay: the scratch tree has no key, so the catalogue shrinks and every
recording re-prices. Same commit as 1.7 and 1.8.

**Not done: it reverses a recorded decision.** `main.rs` registers
`web-search` without a key on purpose: "a tool that disappears when
unconfigured teaches the model the capability does not exist, when what
is true is that the *user* has a file to write". dsh's reason is the
other side: the catalogue line costs every request, and the model calls
a tool that cannot work. Left for the owner to choose.

### 1.10 Report independent outcomes independently — S

A process can time out and still exit 0; a killed process on Windows
settles as exit 1 with no signal. dsh reports `timedOut`, `signal` and
`exitCode` as separate facts, and its pwsh description says: "treat a bare
exit 1 after an interruption as a termination, not a command failure."
Check `agents::proc` and the result text for places where one outcome
hides another. Also from the same description, two sentences worth adding
to `skills/run-pwsh.md`: verify the resolved absolute path before any
delete or move, and do not assign to automatic variables such as `$HOME`.

**Shipped (2026-12-18).** sica-rust already kept timeout and exit apart
(a timed-out command never reported an exit code). A process with no exit
code now reads `exit=none (ended by a signal)` instead of `exit=-1`, and
`skills/run-pwsh.md` and its seed gained the interruption, resolved-path
and automatic-variable sentences.

### 1.11 Spill digest and fetch errors — S

- `spill.rs` keeps a fixed 4,096-byte head and 1,024-byte tail. dsh gives
  each end half of the inline budget. For build and test output the tail
  holds the failure, so an even split is the better default. Re-bless
  `spill-digest`. **Shipped (2026-12-17)** as 2,560 + 2,560, the same
  total, so `spill-digest`'s token count did not move; only the digest
  text did.
- dsh classifies fetch failures into six plain causes ("could not resolve
  the host name", "the server refused the connection", "the connection
  timed out", "the server certificate could not be verified", "the
  connection was interrupted", "the network or host is unreachable").
  Map `reqwest` errors the same way in `web.rs`.

**Fetch errors shipped (2026-12-18)** in `web::fetch_error`: the cause
comes first, then reqwest's whole `source()` chain, for `web-fetch` and
`web-search` alike.

### 1.12 `apply-patch` — M, opt-in

New in dsh and on by default there. One string argument named `input`
(14% of 2,226 recorded calls used that key while it was named `patch`).
Codex-style envelope: `*** Begin Patch`, `*** Add File:`, `*** Update
File:` with optional `*** Move to:`, `*** Delete File:`, `@@` hunks,
`*** End Patch`. What makes it tolerant:

- Hunk matching tries four passes: exact, trailing whitespace trimmed,
  both ends trimmed, Unicode dashes/quotes/spaces mapped to ASCII.
- The parser accepts CRLF, indented headers and a heredoc wrapper.
- The whole patch is checked before anything is written: "a rejected patch
  changes nothing". The commit is sequential and reports Completed /
  Failed / Not executed.

Reference: `packages/fs/fs-patch/README.md`, `src/apply.ts:29-49`,
`src/parse.ts`. Register it opt-in on `skills/apply-patch.md` (seeded as
`.md.off`, switch in Settings › Integrations) so recordings do not
re-price, and add a `model-eval` case before deciding D4. It must go
through `ReadBeforeEdit` like `edit-file`.

**Shipped (2026-12-18)** as `agents::patch` and the `apply-patch` skill,
opt-in on `skills/apply-patch.md` with a switch in Settings ›
Integrations. Both argument names are read (`input`, then `patch`).
`ReadBeforeEdit` requires a current read of every file the patch updates
or deletes and observes every file it leaves; the permission and plan
policies treat it as a write to every path it names. Differences from
dsh: problems are reported all at once, not first-only; added lines take
the line endings of the lines they replace (a mixed file stays mixed); an
`@@` anchor that is not found is ignored rather than failing the hunk.
`evals/apply-patch.toml` holds three cases for D4. Run on 2026-12-18 against
Qwen4-35B-A3B Q4_K_M (`livecheck patch`, five runs a case): add-file 5/5,
several-files 5/5, update-hunk 3/5. Both misses read the file first instead
of patching, so every patch it did write was well formed. It stays opt-in:
the update case is the common one, and this is one model.

## Wave 2 — a stable prefix and a model that keeps its place (M × 3, S × 6)

This wave supersedes Waves A–C of [long-session-plan.md](long-session-plan.md).
A1 and A2 from that plan are unchanged and still open **(checked:**
`compact.rs:252` still excerpts every folded message, a previous summary
included); do them first, as written. The rest is restated here because dsh
has since built the same things with exact wording and numbers.

### 2.1 Runtime context: append on change, clock every ten minutes (checked) — M

Replaces plan item B1. `chat::append_runtime_context` rebuilds one message
(cwd, OS, model, permission, plan, time, elapsed) every turn and
`Replace`s the previous one in place, which changes bytes near the front of
the history on every turn and discards the server's prompt cache.

dsh's design is simpler than B1's separate clock source:

- The snapshot is appended only when its sections differ from the last one
  still in view. Nothing earlier is rewritten.
- First: "The following information describes your current session:".
  Later: "The following information describes your current session. It
  replaces earlier versions of this context, including any retained in
  conversation summaries."
- If a compaction folds the snapshot away, a fresh one is appended before
  the next request.
- The time lines refresh at most every 600,000 ms, not every step.

Reference: `packages/core/agent-loop/src/runtime-context.ts`,
`packages/context/time-context`. Port: compare against the last retained
`RuntimeContext` entry, append instead of replace, throttle the clock, hook
the re-emit into `reattach_after_compaction`. Measure with
`TurnUsage.ttft_ms` on turn N of a 30-turn session before and after, and
record the numbers in a note. Re-bless every scenario with more than one
turn.

**Shipped (2026-12-18)** with A1 and A2 ahead of it. `append_runtime_context`
appends a snapshot only when its `- ` lines (the clock lines aside) differ
from the newest one still in view, when that one is older than
`prompt::CLOCK_REFRESH_MS`, or when none is in view; `build_history`
re-appends one after a compaction folded it. The plan line left the
snapshot (2.3). `chat::each_request_begins_with_the_previous_one` pins the
property: three turns, each request's messages a prefix of the next. Measured
on a live llama.cpp server with `livecheck prefix`: a follow-up on a 36,000-token
conversation reads about 30 new tokens instead of 559 (0.4 s to the first
token against 0.6 s). The premise above, that every turn discarded the
whole cache, was wrong; the note has the trace. The
Statistics table (6.3's first half) shows `FIRST TOKEN` per turn.
Shipping this exposed a bug that was already there: a chained compaction
names a span from the previous summary (a high seq) into the tail that
summary kept (lower seqs), and `derive_surface` read the span as a seq
range, so it shadowed nothing. A `Replace` now removes the slice of the
view between its two ends when both are in view, and falls back to the
seq range otherwise
([notes/2026-12-18-stable-prefix.md](notes/2026-12-18-stable-prefix.md)).

### 2.2 The working directory leaves the system prompt (checked) — S

dsh removed `{{cwd}}` from prompt sections and carries one JSON-quoted
runtime-context line instead: `Current working directory: "<path>".`
Reason: the cached system prompt is then identical across folders, and
across children that run elsewhere. In sica-rust the built-in personas
(`preset.rs:168`, `:187`) and skill docs interpolate `{{cwd}}`. Move the
fact into the runtime context of 2.1 and reword the personas to "the
working directory". Keep `{{cwd}}` resolvable for user-written skill docs.

**Shipped (2026-12-18).** The runtime context carries
`- Current working directory: "<json-quoted>"`, and the `reviewer` persona
says "the session's working directory". The `investigator` persona keeps
`{{cwd}}`: it renders its own child prompt, outside any session's prefix.

### 2.3 Plan mode stops rewriting the prefix (checked) — S/M

dsh: the first entry into plan mode appends the policy ("The following
instructions apply only while plan mode is active." plus the section) and
keeps it for the rest of the session. A separate status notice flips
between "Plan mode is active. Follow the plan-mode instructions." and
"Plan mode is inactive. The plan-mode instructions no longer apply."
After a compaction, policy and current status are restored together.
Reference: `packages/plan/plan-mode/src/index.ts:185-208`.

Port: stop composing `PLAN_POLICY` as a section; inject the policy once as
context and append a status line per switch. Leave `exit-plan-mode`
registered (in text mode, disclosing a tool later would itself change the
prefix).

**Shipped (2026-12-18)** as `chat::reconcile_plan_context` with two new
context sources, `PlanPolicy` and `PlanStatus` (v35). `for_main_agent` lost
its plan parameter. A status is appended only when the newest one in view
says otherwise, and a compaction that folds either restores both.

### 2.4 Stale-todo reminder (checked) — S

Covers plan item A3 (the todo list survives compaction) and adds a nudge.
dsh counts assistant messages since the last `todo_write` or last reminder,
armed only while some item is not completed, and injects the current list
with this guidance (`packages/todo/tool-todo/src/reminder.ts:22-37`):

> An open task list has remained unchanged while the work continued.
> Reconcile it with actual progress before proceeding when the list is
> still useful. … If tracking adds no value, clear the recorded list with
> `todos: []`. Keep this maintenance note out of the response to the user.

The counter is folded from the log, so it survives a reopen and a
compaction. dsh's interval is 64 steps and the feature ships off; with a
12-hop turn start at **10 hops** and tune. Also take dsh's validation: at
most one `in_progress`, no empty or duplicate items.

Port: a fold in `sica_core::project`, a `ContextSource::TodoReminder`, the
check at the pre-hop boundary in `chat.rs`, and a re-attach of the list in
`reattach_after_compaction`. Protocol bump for the new context source.

**Shipped (2026-12-18)** at `control::TODO_REMINDER_AFTER` = 10 assistant
messages, folded by `project::TodoProgress`. A `todo-write` with `[]` now
clears the list, as the guidance tells the model to do. The re-attach
after a compaction is A3 (`chat::reattach_todos`), and the directive says
not to restate the list. Not taken: the at-most-one-`in_progress` rule,
because sica-rust's control already accepts several and nothing showed
it hurting.

### 2.5 Restart repair and brief (checked) — M

Plan item C2, with dsh's wording. On load, for a log that ends inside a
turn, append a failed result for every unanswered call and close the turn.
dsh distinguishes two cases (`packages/core/session/src/repair.ts:32-36`):

- Recorded as started, no result: "The tool call was interrupted after it
  was recorded, but no result was durably recorded. Its outcome is unknown.
  … retry only if the operation is read-only or idempotent; if it may have
  side effects, first verify external state or ask the user. Do not retry
  blindly."
- Never started: "… Retry it if it is still needed."

Then the brief of C2: which jobs died with the process (this needs the
start records of item 3.5), and the session memory. dsh's rule for state
that does not survive is to say so once, in a notice that stays pending
until it enters the history.

Resume is decision D2. If accepted, take dsh's crash-loop guard: a flag
written false at startup and true after 60 s without a further restore; an
unsettled previous run asks instead of resuming.

**Shipped (2026-12-18)** as `backend::repair`, run by `ChatHub::new_loaded`
on every log it loads. It closes recorded-but-unanswered calls with dsh's
"outcome unknown" text, closes native `tool_calls` ids that were never
started with "not started", appends `TurnEnd { interrupted }`, closes jobs
whose `JobStarted` (3.5) has no `JobFinished` as lost, and appends a
`RestartNotice` context that ends "Nothing was resumed automatically". D2:
nothing resumes; the operator resumes from the card of 6.2.

### 2.6 Compaction: headroom, shrink check, and the instruction A/B (checked) — S + S

- **Trigger.** dsh moved from 80% of the window to
  `min(W × 0.8, W − O − B)`, where `O` is the output cap and `B` a
  headroom. Its small-window example: threshold 0.7, headroom 4,096,
  summary cap 4,096, retain 2,048. A session died because 80% of the
  window sat above what the provider would still accept.
- **Reasoning counts.** The summary's token cap includes reasoning tokens.
  For a thinking model the `max_tokens` of the summariser call must leave
  room for the reasoning or the summary truncates and fails closed.
- **Shrink check.** A framed summary that is not smaller than the span it
  replaces is a failed compaction.
- **Instruction (R3).** Build a two-arm comparison on the
  `compaction-replace` scenario and on plan item F1's chained scenario:
  the current eight headings against dsh's short handoff instruction
  (`packages/compaction/compaction-basic/src/summarizer.ts:35-49`). Judge
  by whether a fact from turn 1 survives two compactions. Build A4 only if
  the headings win.

**Shipped (2026-12-18), except the judging.** The trigger needed nothing:
sica-rust's threshold is already a share of `W − max_tokens − 512`, under
the 95 % ceiling. The summariser's cap grows by
`compact::REASONING_ROOM_PCT` (50 %) when the client thinks. A summary
whose tokens are not below the folded span's fails the compaction
(`compact::shrinks`), with a WARN and an incident, and the trimmer takes
over. `CompactPolicy::handoff` (Settings › LLM, "Handoff sum") sends dsh's
handoff directive instead of the eight sections.

**Judged (2026-12-18): a tie, so the eight sections stay the default.**
`livecheck compact` plants 16 facts in the first 60% of a 130-turn session,
folds it three times with 130 turns of new work before each later fold, and
looks for every fact in each summary (Qwen4-35B-A3B Q4_K_M, four runs per
style). Both styles kept 16 of 16 in every fold; sizes and times were
close. Two limits: the facts are one plain sentence each, easier to keep
than something said in passing, and it is one model. A4 was conditional on
the headings winning, so it is not built.

### 2.7 A malformed call is resampled once before the model is corrected — S/M

dsh made unparseable tool-call arguments a retryable request error
(`INVALID_TOOL_ARGUMENTS`): the attempt persists nothing and a fresh
request samples again, so the model never sees its own bad output. In
sica-rust `syntax_correction` feeds the bad text back with a nudge, which
costs a hop and leaves the malformed call in history where a weak model
can copy it. The default temperature is 0.2 (`llm/src/client.rs:201`), so
a resample can differ.

Port: one silent resample for a reply that fails `extract_for` with call
marks present, then the existing correction. Count resamples in
`TurnUsage` so the idealist can see them. Check first how this interacts
with the uncommitted correction-budget work in `runner.rs`.

**Shipped (2026-12-18)** in the main loop only (child runs keep the
correction). The malformed reply is shadowed by a `Rewind` and an
`LlmRetry` row with reason "malformed tool call (…) — resampled" records
it, so the retry list in the transcript and the idealist both see it;
that row is the count, rather than a new `TurnUsage` field. The runner's
correction budget was committed before this and is unchanged.
Since the merge with the call-dialect work (v34), a call that parses renews
the resample together with the correction: one of each per run of miscalls.

Related, frontend-only: dsh offers "Continue generating" in an empty idle
composer after a turn that ended on a rate limit, server error, timeout,
transport error, empty response, closed stream or invalid arguments. It
sends an empty retry message shown as a small receipt, not a user bubble.

### 2.8 Smaller items — S each

- **Returned input.** If a turn dies before its first request, dsh puts
  the claimed inbox batch back at the head of the queue. Check what
  `chat.rs` does with a claimed steer/followup when the first request
  fails; fix if it is dropped.
- **Progress updates.** A 40-token prompt section: "Send the user a 1–2
  sentence update before starting and at natural checkpoints so they can
  follow along. Say what you just found or finished, and what you're doing
  next." Try it behind a setting; watch that a text-only update is not
  read by the completion check as a stop.
- **Model switch notice.** `[model changed: assistant turns above this
  point were generated by <from>; the session continues with <to>]`, and
  measure the history against the new model's window before the switch.
- **Process-specific values stay out of the system prompt** (ports, the
  app checkout path). Audit `agents::prompt` once for any.

**Shipped (2026-12-18).** A followup claimed for a turn that cannot start
(no LLM) goes back to the head of the queue (`Inbox::return_followup`); a
steer is claimed only inside a running turn, after its first request
could already have failed with the steer in the log, so nothing else was
dropped. `sica-settings/prompt.toml` with `progress_updates = true` adds
the section (off by default; the completion check was not re-tested
against it). A snapshot whose model differs from the previous one carries
the model-changed line; measuring the history against the new window
before a switch was not done, because every request is already measured
against the current window. The prompt audit found no port or checkout
path: the only process value was `{{cwd}}`, moved by 2.2.

## Wave 3 — sessions (S × 4, M × 2, L × 1)

### 3.1 Fork from any message — M

`ChatHub::fork_session` (`chat.rs:1694`) cuts at the last `TurnEnd` only.
dsh has four cut kinds; the valuable one is `message-before { messageId }`:
branch immediately before a chosen user message. Also from dsh:

- The child log marks where inherited history ends; the transcript shows a
  divider "Inherited history above".
- A cut inside an open turn appends child-owned closers. Wording for an
  unanswered call: "The history inherited by this branch records this tool
  call starting but does not include its result. The parent session may
  have completed it after the fork point. …"
- A fork is an independent session, not a child: no parent link, no
  indent. dsh found that one field serving both copied history and
  delegation made forks look like subagents.

Reference: `docs/subsystems/session.md:821-886`. Protocol:
`ForkSession { before_seq: Option<u64> }`, an inherited-count field in the
header. UI: "Fork from here" on any user message.

**Shipped (2026-12-18).** `ForkSession` takes `before_seq`. The child log
ends its copy with `EventKind::Forked { from, through_seq }`, and
`SessionDump.inherited_through` places the transcript's divider. A cut
inside a turn gets dsh's forked closers and `TurnEnd { forked }`; the
closer code is shared with restart repair (`repair::open_turn_closers`).
Job rows stay with the parent: a fork that inherited a `JobStarted` would
report it lost on its next load. "Fork from here" sits beside "Edit" on
every user bubble and puts that prompt back in the composer.

### 3.2 A session's folder can move, and recovers when it vanishes — S/M

`session_cwd` reads the immutable header. dsh logs a
`workspace-root/change { cwd }` event (host operations only, never a model
tool), folds it over the header, and before every prompt assembly checks
the folder still exists: if not, it restores the original in one event and
tells the model "The working directory <previous> is unavailable. The
working directory is now <directory>." Both gone fails the turn with a
named error. Existing shells keep their own directory.

Reference: `docs/subsystems/working-directory.md`. This is the prerequisite
for worktrees (3.7) and gives the header menu a "Move to folder…" action.

**Shipped (2026-12-18)** as `EventKind::WorkingDirChanged { cwd, previous }`,
folded by `SessionLog::cwd` and by the header-only listing.
`Request::SetSessionFolder` sets it; `MoveSession` was already taken for
reordering within a workspace. The request is refused while a turn runs.
"Move to folder…" is in the session row's menu. `chat::recover_cwd` runs
before each turn. It falls back to the original folder with dsh's notice,
or refuses the turn with an ERROR and an incident when both folders are
gone. The runtime context names the new folder because its cwd line
changed.

### 3.3 Lazy bodies with a projection sidecar — L

Remaining-work M2 / plan E3, now with a concrete design to copy
(`packages/session/session-projection-cache/README.md`):

- One record per session beside the log, holding the folded projections
  the list and the header need.
- Written at session creation, at every turn end, at shutdown, and in
  between every 200 events or 5 s. "The log leads and the cache follows."
- A record whose format version, creation time or cwd does not match the
  log is discarded, never migrated. A cold open seeds the fold from the
  record and replays only the tail.
- The list reuses a header while the file's revision (size and mtime) is
  unchanged, and orders by latest human prompt time, not by log tail.
- Rule: a cache miss is an explicit "unknown" the caller renders, never a
  silent full read.

dsh measured a 50,294-event session taking 8,950 ms to fold because each
event copied its parent's collections. Add a fold benchmark (8.2) before
and after.

**Measured and deferred (2026-12-18).** The bench's fold gate now also runs
every load-time projection (8.4). On a debug build, 40,002 events take
about 210 ms to parse, 145 ms to derive and 7 ms for all the projections
together; opening a 1,000-turn session to its first request takes 295 ms.
Each is linear and inside its budget. The parse is the largest share, and
it is what a sidecar would save. Until a real session gets near these
sizes, a cache that can disagree with the log costs more than it saves.
Revisit when the first-request gate fails, or when a session passes about
20,000 events.

### 3.4 Archive that knows what is running; pin; undo — S/M

`archive_session` (`chat.rs:1715`) appends `SessionArchived` without
looking at the session **(checked)**. dsh refuses to archive a session
with a running turn, job, child or schedule unless asked to stop them, and
then stops them through the normal paths so the log closes regularly. The
dialog lists the work by kind. Also: pin and unpin (pinned sessions lead
every view), archive without a dialog plus an undo notice, a three-way
filter (hide archived / all / archived only), and unarchive. Unarchive
reverses the guide's §13 decision; it is what makes undo possible.

**Shipped (2026-12-18).** `ArchiveSession { session_id, stop }` refuses a
session with a running turn, running jobs or reminders, naming each kind
(`ChatHub::running_work`). With `stop` it ends that work first: it
interrupts the turn, stops the jobs as the person's own stop, and deletes
the reminders. `EventKind::SessionUnarchived` and `UnarchiveSession` make
the archive reversible. The newest of the two rows decides, in
`SessionLog::archived` and in the header-only listing. In the sidebar, a
row with visible work offers "Archive and stop". An archive from the menu
offers Undo for eight seconds. View › "Show archived" lists archived
sessions (`ListArchivedSessions`) with Unarchive. That is two views rather
than dsh's three-way filter. Pin is 6.3.

### 3.5 Durable job start records — S

dsh appends `job/registered` and `job/settled` to the owner's log, with
the creating tool call and a cause (`producer | kill | teardown`). Ids are
`<kind>-<16 hex>` so they never collide across restarts. sica-rust logs
`JobFinished` only, with ids like `cli-3`. Add `EventKind::JobStarted`
and random ids; item 2.5 then knows which jobs a restart lost. Also from
dsh: the UI reads job output at absolute offsets without moving the
model's read cursor, and a kill by the person is distinct from the model's
own, so the model is still told.

### 3.6 A list of past sessions for the model — S, opt-in

`list_session({ workspace_id?, archived?, limit, offset })` returns ids,
titles and times from cached metadata, newest human prompt first. Pair it
with the existing `@session:<id>`. Opt-in on a skill doc; about 350 tokens
by estimate. Do **not** port the five session-search tools: dsh itself
ships them hidden and off, and they cost an estimated 1,000–1,500 tokens
of schema per request.

### 3.7 Git worktrees — L, later, opt-in

`enter_worktree({ name?, from? })` / `exit_worktree()`: a branch and a
worktree under `<checkout>/.agents/worktrees/<name>`, the session's folder
moved through 3.2, cleanup on archive only when git reports the worktree
clean. Measured use in dsh was low (one call in 6,599). Worth it here
mainly for running two sessions on one repository without collisions.
Reference: `docs/subsystems/worktrees.md`.

## Wave 4 — delegation, rewritten (replaces remaining-work L2) — XL in four steps

dsh's current design: every `subagent` call returns at once with `started
subagent <name>`; the result arrives later as a runtime-written notice;
children are real sessions with names; any member of the tree can message
any other. The team feature is now only a task board over that tree.
Reference: `docs/subsystems/subagent.md`,
`packages/subagent/tool-subagent-control/README.md`,
`docs/upgrade-guide/v0.2.1-alpha.1/subagent-activations/guide.md`.

On one model server the asynchronous start buys no parallelism. What it
buys is a child the parent can continue, a child the operator can open and
steer, and a log of what the child did. So the port keeps the blocking
call and goes in steps, each shippable alone.

### 4.1 Children are sessions — L

A child gets its own event log, a `parent` field in its header, and a
name (1–32 lower-case letters, digits or hyphens; `lead` reserved for the
root; default `agent-N`; unique per creator). The blocking `subagent`
call stays, but its conversation is now recorded and openable. Take dsh's
framing verbatim:

- The task reaches the child as `Agent <parent name> sent a message: …`,
  not as a user message, followed by the return guidance: "Your final
  answer is delivered automatically if your parent is still online.
  Include the result and relevant evidence in that answer; the parent does
  not receive your full transcript, tool output, or reasoning."
- The child's fixed context says it is delegated, that its permission
  scope cannot be widened, and that operations needing approval are
  rejected: "do not retry the denied operation; state the limitation in
  your reply".
- At the depth cap, a context line instead of a hidden tool: "Delegation
  depth for `subagent`: current 1, maximum 1, remaining levels 0. Do not
  call `subagent` at this depth; carry out the work directly."

UI: child rows nested under the parent; the run tree links to the child's
transcript. Protocol: `SessionMeta.parent`. This also unblocks replay for
delegated conversations, since the child now has a log (§14.1's limit).

**Shipped (2026-12-18)** for `subagent` and `subagent-fork`. The runner
writes the conversation through `ToolSubAgent::child_log`
(`agents::subagent::ChildSessions`, implemented by `chat::ChildBridge`).
Where it differs from the text above:

- The parent link is a row, `EventKind::DelegatedFrom { parent, name,
  call_seq }`, not a header field, so it also says which call started the
  child. On the wire it is `SessionMeta.child_of`.
- A child reports through `Event::ChildSessionChanged`, not
  `TurnStarted` / `TurnFinished`: the frontend applies those to the request
  on screen, which is the parent's.
- A forked child inherits the completed turns but not the parent's
  reminders or goal; a reload would have fired each reminder twice.
- A child is read-only until 4.2 (`ChatHub::read_only_reason`); forking it
  gives a session the operator can continue. It is archived and deleted
  with its parent.
- `agent-team`, `ralph` and `workflow` members still leave no log.
- The log stores tool results in the main loop's form, not the runner's
  `Tool result for …` wording, so a child's log is not byte for byte what
  the child read.

`livecheck delegate` runs a real one. Its first run found that Qwen4-35B copies
the angle brackets of the contract's `<skill-name>` placeholder
(`<grep> '…' > …</grep>`), which nothing parsed or flagged: the child's
first call became its report. `parse_tool_call` now reads that form.

### 4.2 Continue and message — M

`send-message({agent, message})` returns only `message delivered to agent
<agent>`; an idle child starts a turn, a cold one is resumed from its log.
`list-agents` prints `<name> [running|inactive] — <description>`. The
child's next report arrives as a settlement notice, not as the tool
result. Take the notice texts as they are:

- `Background subagent <name> finished and will do no further work unless
  you send it more.` / `… was stopped before it finished.` / `… ran out of
  room before it finished.` / `… declined the task.` / `… failed before it
  finished.`
- then `Its closing message:` and the text, or `It left no closing
  message.`

with a machine-readable stop reason beside the text. `subagent` gains
`background: true` for the asynchronous start, and the parent prompt gains
the sentence dsh measured (ended turn 291 of 300 against 179): "When only
waiting for their results remains, end your turn instead of sleeping or
polling; the next result starts a new turn." That sentence requires
decision D1. `interrupt-agent` is off in dsh's shipped bundles; the
operator's Stop on the child session is enough.

Cap resident children at 2, not dsh's 8.

**Shipped (2026-12-18).** `agents::crew::Crew` knows who is running;
`ChildSessions` gained `resume`, `list` and `settled`. Both tools and the
`background=true` argument are always in the catalogue, at about 132 prompt
tokens together with the sentence above. Where it differs from dsh:

- Only the root sends messages. A child's answer already reaches the root,
  and with two children at most there is little for them to say to each
  other.
- The notice reasons are `stop`, `interrupted`, `timeout` and `error`. The
  runner cannot tell a full context window from another failed request, so
  `ran out of room` is not used.
- D1 is `ChatHub::wake_if_idle` and `TurnSource::Wake`: a woken turn opens
  with no user message, reads the notice at its first step, and costs one
  auto-continue. It covers background jobs as well. Work the person stopped
  wakes nobody.
- The completion check skips a turn that ended itself while its jobs or
  agents still run; it would have made the model poll.
- After a restart the parent is told which agents were cut off.

`livecheck background` runs it on a real model: an agent in the background, the
report waking the session, then a second task on the same conversation.

### 4.3 A fork child keeps the parent's exact prefix — M

dsh gives a fork child the same tool definitions and policy text as its
parent and enforces the restrictions at execution: a schedule tool answers
"A delegated subagent cannot use scheduled tasks.", `ask_user_question`
fails with a named code, the delegation tool at the depth cap returns an
error. Reason: a byte-identical prefix. sica-rust gives every child a
different system prompt (`delegate::child_system`) and a reduced
catalogue, so a `subagent-fork` child and its parent share nothing the
server can reuse. On one slot this is the difference between a fork
costing its new tokens and costing the whole prompt twice (once going in,
once coming back). Apply to `subagent-fork` only; a fresh child gains
nothing.

**Shipped (2026-12-18)** for the text protocol. The child's charter travels
with its task, and the tools it may not use stay listed and refuse
(`SkillRegistry::refusing`). Under native tool calling a fork keeps its own
prompt: children speak the text protocol, which the native prompt does not
teach. Measured with `livecheck fork` on a 36,000-token conversation (llama.cpp
b13385, one slot): the first fork's first reply came after 0.5 s instead of
5.1 s. The second and third took 0.6 s both before and after, because the
server keeps recent prompts in host memory.

### 4.4 Team as a task board — M, after 4.2

Four tools over the tree: create, get, list, update, where update is
`claim | release | edit | set_dependencies | complete | reopen | reassign |
delete`, compare-and-set on a revision, with `blocked_by` forming an
acyclic graph. Task changes wake nobody: "Use send_message when another
agent needs to act on a task." It replaces the internals of `agent-team`,
which becomes a mode switch per root session. Keep sica-rust's
cited-claims check; dsh's board has no grounding guard.

**Shipped (2026-12-18), beside `agent-team` rather than inside it.**
`agents::board` has the four tools (`task-create`, `task-list`, `task-get`,
`task-update`), opt-in on `skills/team-tasks.md`; the tasks are
`EventKind::TeamTask` rows in the root's log. The roster skill stays as it
is: its teammates report claims that cite their tool calls, which a board
cannot ask for, and replacing it would have dropped that. The board has a
lighter form of the check: a task completed by an agent with no successful
tool call since it claimed it is marked unverified, judged from that
agent's own log. The switch is per app, not per session, like every other
opt-in here. There is no panel for it yet; the trajectory shows each change.

### 4.5 Goal driver refinements — S, any time

- A round starts only after the agent's running children settle.
- A round prompt still queued when the agent goes idle is withdrawn, so
  the person's input does not wait behind it.
- `update-goal` ignores fields that do not apply to the action (1.6).
- A shutdown disarms the driver but leaves the goal active.

**Shipped (2026-12-18).** The first is `ChatHub::machine_next`. The second
cannot happen here: a round starts directly and is never queued. The last
was already so (`goal_armed` is not persisted).

## Wave 5 — scheduled tasks across sessions — L, only if wanted (R7)

dsh's redesign: tasks live in a host store, survive restarts, and name a
delivery target: `this_session`, `new_once` (one new session, reused), or
`new` (a new session per run). Timing is one `DTSTART` plus one `RRULE`
line. Edits are compare-and-set. After downtime only the latest missed
occurrence is delivered; a delivery to a busy target waits. The model sees
`[SCHEDULE REMINDER]` followed by "This is a scheduled message from the
user". Prompt rule: "Only create or modify scheduled tasks at the user's
explicit request".

For this app the value is a recurring job that opens its own session
("every morning, in a new session, summarise yesterday's tickets"), with
pause, resume and run-now in the GUI. On one model server, `new` targets
must queue. Old session-log reminders keep working unchanged; dsh did not
migrate them and neither should this. Reference:
`packages/schedule/schedule/README.md`, `packages/schedule/tool-schedule/README.md`.

**Shipped (2026-12-18)** as `agents::tasks`: a store at
`sica-settings/scheduled-tasks.json`, three tools (`scheduled-task-create`,
`-list`, `-edit`) opt-in on `skills/scheduled-tasks.md`, and Settings ›
Scheduled tasks with pause, resume, run now and delete. Where it differs from
dsh:

- An occurrence is claimed in the store *before* it is delivered, so a crash
  between the two loses that run. dsh delivers first and can repeat one.
- A start without a zone is read as the user's own clock and stored with this
  computer's zone. dsh refuses it; a small model does not know the zone.
- A task can only be created in a turn a person opened, and changed only in
  such a turn or in a scheduled run. dsh has the prompt rule alone.
- Two runs of a rule are at least five minutes apart (dsh: one), as for the
  reminders.
- Archiving a session with "stop" pauses its tasks; dsh deletes them.
- The delivery message adds that the user may not be there to answer.

A task that opens a new session waits until no session has a turn running.
One that waits for an approval therefore holds the others back. There is no
form for creating a task by hand and no delivery history beyond the last run.
The rule is evaluated by the `rrule` crate, which needed no crate the
lockfile did not have.

## Wave 6 — UI

Ordered by value for one person at a desktop. Read
[harness-ui-guide.md](harness-ui-guide.md) at the matching section first.

| # | Surface | What changes | Size |
| --- | --- | --- | --- |
| 6.1 | Shortcuts | One command table; a reference dialog on `Ctrl+/` with search; tooltips and menus show the binding. Stop becomes `Esc Esc` within 500 ms (a single `Esc` stops a turn today, `composer.rs:865`). Rebinding stored as overrides only, later | S (M with rebinding) |
| 6.2 | Composer | Up/Down recalls earlier prompts in an empty draft; "Continue generating" after a failed turn (2.7); the send button names its mode while busy ("Queue message" / "Steer message"); the draft clears only once the backend accepts it | S each |
| 6.3 | Sidebar rows | Pin; mark unread; a red mark for a failed turn; while pending, the time is replaced by "Approval", "Plan review" or "Answer"; archive undo and filter (3.4); "Copy session ID" | S each |
| 6.4 | Work details | Four modes (Compact / Standard / Detailed / Verbose) in place of Normal / Compact; process rows grouped between replies, each group headed by a category count (`read=2, commands=1`); "Completed in …" folds the whole turn while replies stay visible; a failed turn stays open | M |
| 6.5 | Context menus | Right-click on a session row, workspace header, file path, link or image opens the same menu as its ⋯ button. Nothing in `ui/` handles a secondary click today | S/M |
| 6.6 | Tool rows | An exit-code capsule on a failed command; nested rows titled by what the calls do ("Read file ×2"); retry row titled "{label} ({n}/{max})"; a job row that expands into its live output | S each, M for live output |
| 6.7 | Statistics | A per-turn table: context, output, cache hit, first token, model time, output speed, tool time. Token-weighted cache hit per turn. This is plan item F3 with a design, and the instrument for 2.1 | M |
| 6.8 | Harness settings | Remaining-work M1 with dsh's field pattern: the field shows the effective value, an "Overridden" badge and "Reset to default" once changed, nothing written until Save, empty saves as a reset | M |
| 6.9 | Question card | After answering, one bubble lists each question with the chosen answers and stays visible when the turn folds; the tool row reopens the card read-only; typed answers move to the draft if the request ends first | S |
| 6.10 | Session island | When the details column is hidden, its toggle shows a count per kind of ongoing work. Rule: only work running now appears, never a status or a finished result | S/M |
| 6.11 | Smaller | Secret masking in sent text (first eight characters kept; `sk-…`, `ghp_…`, JWTs, PEM blocks; display only); separate font sizes for text, code and terminal with `Ctrl +` / `Ctrl -`; "Inherited history above" divider (3.1); a per-message Quote action in place of dsh's selection pill, which egui's per-label selection cannot do | S each |

**Shipped (2026-12-18): 6.1–6.3 and 6.7, in part.**
- **6.1.** `ui::shortcuts::TABLE` lists every binding, and `Ctrl+/` opens it with a search field. Stop is `Esc Esc` within `composer::ESC_STOP_WINDOW`; the first press shows a toast. Tooltips name the keys. Rebinding is not done.
- **6.2.** Up/Down in an empty draft recalls this session's earlier prompts. "Continue generating" appears after a turn that ended `error` or `interrupted`; it is D2's resume. It sends a plain user message, not dsh's receipt row. While a turn runs, the send button is labelled "Queue message" or "Steer message". Not done: the draft clearing only after the backend accepts it, which needs an acknowledgement on the wire.
- **6.3.** Rows can be pinned above the groups (stored in `settings.json`) and marked unread. A red dot marks a session whose last turn failed. While a session waits on a person, "Approval", "Plan review" or "Answer" replaces its time. "Copy session ID" is in the menu. Archive undo and filter belong to 3.4.
- **6.7.** The trajectory's Statistics table.

**Shipped (2026-12-18): 6.4–6.6 and 6.8–6.11, in part.**
- **6.4.** `work_details::WorkDetails`, Settings › General. A turn still running has a header per model step, not one for the whole turn: a running turn is one row per step in the transcript, and only a reloaded one is whole.
- **6.5.** `file_menu`: session rows, workspace headers, produced files, file tool rows and sent images. Not done: links and paths inside a reply, because egui's markdown viewer does not say which link is under the pointer.
- **6.6.** All of it. A job row's output comes from `Request::JobTail`, asked once a second while the row is open.
- **6.8.** `agents::limits` reads `sica-settings/harness.toml` once per process, so a limit and the description that quotes it agree and the prompt does not change under a session. Eight limits can be edited; the compaction shares, repeat-guard thresholds, parallel pool and agent depth stay constants.
- **6.9.** The answered card, the read-only card in the row, and the typed answer returned to the draft.
- **6.10.** A menu "N agents running" in the header, shown only while some are. Jobs keep their own button, which also lists finished jobs, because it is the way to their output.
- **6.11.** Secret masking, code and terminal sizes with `Ctrl +` / `Ctrl -` / `Ctrl 0`, and Quote. egui's whole-window zoom on those keys is off. The fork divider came with 3.1.

The work turned up an older bug: `kit::pill` sensed hover only, so egui never reported a click on it. Every pill toggle had been dead since 2026-09-04: the log-panel filters, the details tabs, Inspect/Details on tool rows, onboarding's provider pills and the trajectory toggles. `kit::tests::a_pill_takes_a_click` pins the fix. Three more came out of the second half: a question card stayed on screen after its question had timed out, produced-file chips opened the app's default folder instead of the session's, and the MCP on/off switch could write `enabled` into a file's `[env]` table. The surfaces are covered by headless click tests; nobody has looked at them in the running app yet.

**Review rules to add to the UI guide** (from `docs/ui-design-review-cases.md`,
`docs/ui-radius.md`, `docs/defensive-patterns/client-components.md`),
because they describe bugs an egui app has too:

- Review the whole screen, not the widget. Legal tokens do not excuse bad
  alignment.
- Gaps inside a group are smaller than gaps between groups; a heading sits
  closer to its own content than to the section above.
- Revealing a row's hover actions must not move its title. Reserve the
  slot.
- Design the state combinations: selected beside a hovered neighbour,
  selected and disabled, expanded with a menu open.
- Radius by role, then size: 8 for compact controls, 12 for standard
  controls, 16 for grouped content and code, 20 for cards and bubbles,
  28 for the composer and dialogs. Inner radius = outer radius − inset.
- Widget state is keyed by what it identifies, never by an index, and
  survives a session switch.
- Hold a transient state for a minimum time (dsh: 800 ms for
  "Reconnecting") so it does not flicker.
- Per-frame work must not grow with the whole transcript.

## Wave 7 — safety and integrations

### 7.1 Windows sandbox: the recipe in remaining-work L4 has a hole — XL, last

L4 as written (a restricted token plus a write grant on the working
folder) reproduces a bug dsh shipped: `cmd /c del` removed files outside
the workspace, because Windows also authorises a delete from the parent
folder's `FILE_DELETE_CHILD` right. dsh's fix, per grant, is one
`SetNamedSecurityInfoW` call with three edits: an allow entry for a
workspace SID (inherited), a **deny** of `FILE_DELETE_CHILD` to Everyone
on containers, and a Low integrity label; the token is lowered to Low.
Measured dead ends: Untrusted integrity cannot start PowerShell; an
inherited deny breaks every full-access open; `CREATE_NO_WINDOW` kills
children. Known costs: the first grant walks the whole tree, the Low label
is permanent, reads and network stay unconfined. Any Win32 failure exits
127; never an unconfined spawn.

Reference: `packages/sandbox/sandbox-windows-acl/README.md` and the note
`2026-09-19-windows-acl-mandatory-integrity-confinement.md` under
`.agents/notes/implemented/feature/`. Replace L4's steps 1–2 with this
before anyone starts it. Extra writable folders (the `memories/` folder)
stay a file-tool matter, as in dsh.

### 7.2 Environment scrubbing (checked absent) — S

Decision D3. `builtins.rs:486` adds `SICA_SESSION_ID` and removes nothing.
Implement in `agents::shell::shell_command` so every spawn path gets it.

**Shipped (2026-12-18)** as `agents::env_guard`, applied to shell commands,
background jobs and user hooks; `SICA_SESSION_ID` stays. Names containing
`KEY`, `PASSWORD`, `SECRET` or `TOKEN` are withheld. `sica-settings/shell.toml`
has `scrub_env` and `allow_env`, also in Settings › Integrations, and is read
per command. A file that does not parse withholds everything. MCP servers are
left alone: the person configured them.

### 7.3 MCP — M + M + S

- **On-demand tool loading.** With `toolLoading: on-demand`, a server
  contributes one loader tool (`mcp__<server>__load_tools`) and a prompt
  section listing each tool's name and the first line of its description
  (160 characters). Motivation: one hosted server's 46 tools came to about
  214,500 characters. For a local model's window this decides whether a
  large server is usable at all. Add `tool_loading = "on-demand"` to the
  `sica-settings/mcp/*.toml` schema.
- **Import** servers from Claude Code (`.claude.json`) and Codex
  (`config.toml`): copy name plus URL or command and arguments, never
  headers, tokens or environment; one confirmation that names the local
  commands that will run. Settings › Integrations.
- **Probe** (connect, list, close, without mounting) behind a "Test"
  button, and error codes that say whether a call's outcome is known.

**Shipped (2026-12-18).** `tool_loading = "on-demand"` adds
`mcp__<server>__load_tools` and lists the other tools by name and one line.
They stay callable under their own names, so hooks and approval rules see the
same calls. `agents::mcp_import` reads both tools' files and names the
variables a server had there without copying a value. Only servers started as a
command can be imported: the client speaks stdio. "Test" starts a server,
lists its tools and stops it.

### 7.4 Feedback categories — S

dsh's message ratings carry one of seven categories (task result,
instruction following, product interaction, service stability, resource
cost, security/privacy/permission, other) and are never shown to the
model. Add the category to `RateMessage` and feed a thumbs-down into the
idealist as a ticket source.

**Shipped (2026-12-18).** A poor rating opens a row with the seven categories
and a note. Choosing one files a ticket, whose text is the note and the
category; a bare thumbs-down files nothing, since there is nothing to act on.

## Wave 8 — testing and measurement

- **8.1 Stop re-blessing everything for a prompt change — M.** dsh's
  recordings replace system prompts and tool schemas with tokens and keep
  one readable sidecar per header class, so a prompt edit touches the
  sidecar and not 250 scenarios. sica-rust's recordings embed the counts
  that a prompt-size change shifts. Design the equivalent for `replay.rs`:
  record the prompt-dependent part of `token_usage` once per scenario
  class and compare the rest exactly. This needs a design note first; it
  is an inference from dsh's layout, not a recipe.
  **Shipped (2026-12-18)**, simpler than that: `snapshot::discount_prompt`
  subtracts the system prompt's own size, which each log carries in its
  envelopes, from both sides before comparing. A prompt edit moves no
  recording, and none had to be re-recorded. The estimate rounds up, so a
  count that is off by one is accepted.
- **8.2 A `bench` binary beside smoke and replay — M.** Two gates to start:
  prompt-to-first-request on a long synthetic history (dsh: median of five
  fresh processes against a fixed budget), and a fold of a 40,000-event
  log (dsh's budget: 100 ms). Rules: synthetic inputs only, budgets as
  source constants, the baseline is the path without the change. This is
  the measurement for 2.1, 3.3 and plan item E1.
- **8.3 Rules to adopt.** A guard only guards if the regression fails it
  (already in the project memory); a test waits on the state it asserts,
  never on a timer; every model-visible change adds or updates a recorded
  scenario in the same commit; pin measured prompt sentences with a test.
- **8.4 Fold cost is O(1) per event.** Review `derive_surface` and the
  projections for per-event copies of growing collections before 3.3.
  **Done (2026-12-18)** by measurement rather than reading: the fold gate
  times every projection a load or a dump runs; see 3.3.

## Not taking

| dsh area | Why not |
| --- | --- |
| Accounts, sign-in, model catalogue from an account, notifications | Cloud product |
| IM connectors (Lark, QQ, Telegram, WeCom, DingTalk), connector accounts | Not a desktop single-user need |
| Plugin market, plugin manager, Claude Code mods | sica-rust has skills and MCP; no plugin runtime |
| Execution hosts, SSH, allowed-hosts policy, remote workspaces | Local only |
| Forge (GitHub/GitLab), webhooks, liveshare | Out of scope |
| Computer use (CUA), app cast, shared texture | macOS-first, large, unrelated to the loop |
| Voice input, read aloud, translation | Need a second model |
| Document tools and the Office kit | The LibreOffice engine is declared for Linux only; results are images |
| SQLite event store | JSONL is a design decision here. dsh keeps JSONL as the default too. The idea worth borrowing (derived per-call rows as versioned folds) fits the sidecar of 3.3 |
| PTC as a TypeScript REPL | Several hundred words of description; not for a small context |
| Timeline (weighted task tree, timed reports) | XL, five tools, extra model calls on one slot. The one idea to keep: check what remains before a final answer, which the completion check already does |
| Auto review (a model reviews each tool call) | One more inference per call on the same local model, by a reviewer no stronger than the actor |
| Session search tools, `session_send_message` | Schema cost; dsh ships them off. The second can wake two sessions in a loop |
| Append-only system-prompt deltas | L, and local chat templates take a system message only at index 0. Items 2.1–2.3 get most of the cache benefit |
| External agent CLIs as subagents (OAR, Codex, Claude Code providers) | One local model |

## Suggested order

1. **Wave 1**, in two sessions: 1.1, 1.2, 1.5, 1.6, 1.10 and 1.11 first
   (no catalogue change apart from the spill re-bless); then 1.3 and 1.4
   together; then 1.7, 1.8 and 1.9 in one commit with one re-bless of
   every recording. 1.12 on its own. *Wave 1 shipped on 2026-12-17/18
   except 1.9, which waits on the owner (it reverses a recorded
   decision).*
2. **Plan items A1 and A2**, then **8.2** and **6.7**, so Wave 2 is
   measured.
3. **Wave 2**: 2.1 with 2.2 and 2.3 (one re-bless, one protocol bump);
   then 2.4 and 2.5 with 3.5; then 2.6 and 2.7.
4. **UI 6.1, 6.2, 6.3**, which are small and independent; they can
   interleave with step 3.
5. **Wave 3**: 3.1, 3.2, 3.4; then 3.3 with 8.4.
6. **Wave 4** in its four steps, after decision D1. 4.5 can go any time.
7. **6.4–6.11**, **7.2–7.4** and **8.1** as fill-in work.
   *All of 1–7 shipped on 2026-12-18, apart from 3.3 (measured, not
   needed yet).*
8. **Wave 5** shipped with them. **7.1** last, on a machine where the ACL
   behaviour can be checked by hand. **3.7** after 3.2 if two sessions on
   one repository becomes a real need.

When an item ships: update the matching section of the two guides, move
the superseded entries out of [remaining-work.md](remaining-work.md) (L2,
L4's recipe, M1, M2) and [long-session-plan.md](long-session-plan.md)
(A3, A4, B1, C2, E3, E4, F3), and record in a note any place where the
port deliberately differs from dsh.

## What was not read

The surveys read package READMEs, subsystem docs, upgrade guides, the
tool catalogue diff and about 25 of the 277 agent notes written since the
baseline; source files only where a mechanism needed its exact text.
Not read at all: the postmortems (unchanged), `docs/subsystems/sidebar-right.md`,
`slots.md`, `client-modules.md`, the terminal and PTC runtime sources,
`apps/web/tests/expected/*`, and most of the subagent manager
(`packages/subagent/subagent/src/manager.ts`, 1,602 lines). Before
starting Wave 4, read that file and the two design notes on tree-wide
communication and the team task board.
