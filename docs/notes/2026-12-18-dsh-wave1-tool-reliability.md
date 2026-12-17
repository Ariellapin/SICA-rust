# Agent Note

Status: implemented
Class: architecture
Date: 2026-12-18

## Problem

Wave 1 of [the dsh 0.3 port plan](../dsh-0.3-port-plan.md) ports the tool
fixes dsh made since the 2026-09-19 baseline. Most of it is recorded per
item in the plan. This note keeps the decisions the code cannot explain.

## Decision

- **PowerShell output is UTF-8, set in the command.** `shell::pwsh_command`
  prefixes `[Console]::OutputEncoding` and `$OutputEncoding` (UTF-8, no
  byte-order mark). Measured before: an em dash reached the model as `-`
  and a Hebrew letter as one invalid byte. A command that must open with
  `using`, `param (` or `#requires` runs without the prefix.
- **The byte-order mark seen in tests is the terminal's, not ours.** On a
  console already at code page 65001, Windows PowerShell 5.1 puts a BOM in
  front of text piped to a native command, with or without the prefix. The
  backend's children share its hidden `CREATE_NO_WINDOW` console, which has
  the system code page, so production never sees it. The test gives each
  PowerShell such a console so it does not depend on who runs `cargo test`.
- **A timed-out foreground command becomes a job, from the session's own
  turn only.** `run_shell` reads the pipes itself so it still owns the
  process at the deadline. "Own turn" is `ctx.sub.depth <= 1`: a skill body
  runs one level below its call, so the session's calls see 1 and a child
  run's calls see 2 or more. A child has no later turn to read a job in,
  so its command is still killed. This supersedes the kill described in
  [2026-11-15-long-pwsh-commands-and-timeouts.md](2026-11-15-long-pwsh-commands-and-timeouts.md);
  its hint survives for the cases that still kill.
- **A completion notice can be taken back.** When `job-output` shows the
  model a settled job's end, `JobNotifier::withdraw` removes the notice if
  it is still in the inbox. The bridge pushes notices from a spawned task,
  so a withdrawal can arrive first; `JobsBridge::order` (an async lock plus
  a set of early withdrawals) makes either order come out right.
- **`apply-patch` is opt-in.** dsh ships it on. Plan decision D4 keeps it
  off until `evals/apply-patch.toml` passes reliably on the local model;
  off, it costs no catalogue tokens and no recording moves.
- **`web-search` still registers without a key** (plan item 1.9 not done).
  The reason in `main.rs`, that a vanished tool teaches the model the
  capability does not exist, is a decision the owner made; dsh decided the
  other way. Reversing it is the owner's call.

## Consequences

- Every replay recording re-priced by ~94 tokens (the `job-output` wait
  sentence and the read-file guidance), `ptc-program` by ~106.
- `JobStatus` has a `Stopped` variant; its label reaches the frontend's
  jobs list and the `JobFinished` audit line as `stopped by the user`.
- `PreDecision` derives `Debug`.

## Alternatives

- Registering every foreground command as a job from its start (dsh's
  shape). Rejected for now: it would list short commands in the jobs
  popover and change `run_shell`'s result for every call; adopting at the
  deadline gives the same result to the model.
- Trimming a settled job's window to 16 KiB (dsh). Not taken: the window
  already spills to disk, and trimming would put unread output behind a
  file reference.
