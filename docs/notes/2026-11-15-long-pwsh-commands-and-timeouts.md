# Agent Note

Status: implemented
Class: architecture
Date: 2026-11-15

## Problem

Three tickets were unresolved on the Issues page.

- **`087d70bf3606` — `spawn powershell: The filename or extension is too
  long. (os error 206)`.** `run-pwsh` passed the whole command as one
  command-line argument. Windows refuses a command line over 32,767
  characters, and the model had sent a 46 KB array of lines to write.
- **`f7ec053282d8` — `timeout after 30s`.** A recursive `Get-ChildItem` over
  `C:\Users`. Stopping it was right. The result was the bare line, and
  neither the tool catalogue nor the seeded docs mention `timeout_secs`, so
  the model could not know it had other options.
- **`09760cdb215d` — a reasoning-only reply that was never nudged.** Fixed by
  commit 7d10799, which left the ticket open for a person to close.

## Decision

- **A long PowerShell command runs from a temp script.**
  `shell::pwsh_command` saves a command over 15,000 UTF-16 units to
  `%TEMP%\sica-pwsh-<pid>-<n>.ps1` and passes a short line that reads the
  file, deletes it and runs the text with `. ([scriptblock]::Create(...))`.
  The threshold is under half the limit because the quoting `Command::arg`
  adds can double a command's length. The script deletes its own file
  first, so a timeout or a background job leaves nothing behind.
- **Shorter commands are untouched.** They still go inline, so nothing about
  an ordinary call changes.
- **A timeout carries a `--- hint ---`** (`shell::timeout_message`): narrow
  the command, pass `'timeout_secs=N'` up to the skill's cap, or start it
  with `'background=true'`. It offers more time only when the call ran with
  less than the cap.
- **A hinted timeout is not a ticket.** This is the existing rule for
  hinted shell failures (`analyzer::is_caller_error`), and it needed no new
  code. The advice lives in the result, not in the tool description, so the
  prompt's size and the replay recordings did not move.

## Consequences

- For a command over the threshold, the exit code follows `exit` and
  uncaught errors only. PowerShell's "1 when the last statement failed" does
  not see through the script block. stderr still carries the error.
- A temp script is left behind if the process is never spawned (the job
  limit refuses a background start). It is a few KB in `%TEMP%`.
- A shell command that hangs for a reason in the harness would now go
  unticketed, because every timeout carries the hint. None has been seen;
  stdin is null and PowerShell runs `-NonInteractive`.
- The timeout still discards what the command printed before it was
  stopped.
- Tests: `powershell_runs_a_command_longer_than_a_command_line`,
  `only_a_long_command_goes_through_a_file`, `a_timeout_says_how_to_recover`
  and `run_pwsh_timeout_carries_a_hint`.

## Alternatives

- **`-EncodedCommand`.** Rejected: base64 over UTF-16 makes the command
  line almost three times longer, so it hits the same limit sooner.
- **Pipe the command to `-Command -`.** Rejected: PowerShell reads stdin
  like a prompt, statement by statement, and a multi-line block needs a
  blank line after it to run.
- **`-File` on the temp script.** Rejected: it is subject to the execution
  policy, and Windows PowerShell would read a script without a byte-order
  mark as ANSI.
- **Mention `timeout_secs` in the tool description.** Left for later: it
  changes the prompt's size, which means re-blessing every recording.
