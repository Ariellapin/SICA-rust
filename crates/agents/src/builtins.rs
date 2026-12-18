//! Built-in skills implemented in Rust: `run-cli`, `run-pwsh`, `read-file`,
//! `write-file`, `edit-file`, `glob`, `grep`.
//!
//! Each skill has a companion `skills/<name>.md` describing the contract for
//! the LLM (seeded on first BE start, see `seed_defaults`). The Rust impl
//! below is what actually runs when the skill is invoked through a
//! `ToolSubAgent`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;

use crate::shell::{self, Shell};
use crate::skill::{Concurrency, Skill, SkillContext, SkillOutcome};

const MAX_FILE: u64 = 1024 * 1024;
/// `glob` returns at most this many paths (newest first).
const MAX_GLOB: usize = 100;
/// `grep` reports at most this many matches inline.
const MAX_GREP_MATCHES: usize = 250;

pub const RUN_CLI_NAME:    &str = "run-cli";
pub const RUN_PWSH_NAME:   &str = "run-pwsh";
pub const READ_FILE_NAME:  &str = "read-file";
pub const WRITE_FILE_NAME: &str = "write-file";
pub const EDIT_FILE_NAME:  &str = "edit-file";
pub const GLOB_NAME:       &str = "glob";
pub const GREP_NAME:       &str = "grep";

pub const RUN_CLI_DESCRIPTION: &str =
    "Execute a shell command. Positional args: <command>. Optional named \
     args: cwd, background (`true` starts it as a background job and \
     returns a job id instead of waiting). Returns stdout/stderr/exit_code; \
     capped to 32 KiB output, 30 s timeout in the foreground.";

pub const RUN_PWSH_DESCRIPTION: &str =
    "Execute a PowerShell command (preferred on Windows). \
     Positional args: <command>. Optional named args: cwd, background \
     (`true` starts it as a background job and returns a job id instead of \
     waiting). Returns stdout/stderr/exit_code; capped to 32 KiB output, \
     30 s timeout in the foreground.";

pub const READ_FILE_DESCRIPTION: &str =
    "Read a UTF-8 file: its exact text, whole, with line numbers. \
     Positional args: <path>. Optional named args: start, end (1-based line \
     range), full. A file too long for one call returns a map of it first. \
     Relative paths resolve against the working directory; up to 1 MiB. \
     Use this — not shell commands such as Get-Content, type, more, cat, \
     sed, head or tail — to look at a text file; start and end read a line \
     range or continue a long one.";

pub const WRITE_FILE_DESCRIPTION: &str =
    "Write UTF-8 content to a file. Positional args: <path> <content>. \
     Optional named args: append (`true` adds to the end of the file — \
     write a large file in parts). Creates parent dirs; refuses `..` \
     traversal in relative paths.";

pub const EDIT_FILE_DESCRIPTION: &str =
    "Replace exact text in a file. Positional args: <path> <old> <new>. \
     <old> must occur exactly once; include enough surrounding lines to make \
     it unique. Returns the changed region with line numbers.";

pub const GLOB_DESCRIPTION: &str =
    "List files matching a glob pattern (gitignore-aware). \
     Positional args: <pattern> (e.g. 'src/**/*.rs'). \
     Returns up to 100 paths, most recently modified first.";

pub const GREP_DESCRIPTION: &str =
    "Regex search across files. Positional args: <regex> <path> — path is a \
     file or a directory (searched recursively, gitignore-aware). \
     Returns `path:line: text` rows, capped at 250 matches.";

/// One-sentence shell guidance composed into the system prompt (the
/// `SKILL_GUIDANCE` slot) — the "base every claim on a tool result" rule
/// lives with the tools it concerns, not in a central persona blob.
pub const SHELL_PROMPT_GUIDANCE: &str =
    "Check the `exit=N` marker at the top of every run-cli / run-pwsh \
     result — a non-zero exit means the command failed even when its output \
     looks plausible. Base every claim about the host system (installed \
     tools, file contents, command output) on an actual tool result from \
     this conversation, never on assumption.";

pub const RUN_CLI_SEED_MD: &str = r#"---
name: run-cli
description: Execute a shell command on the host (cmd.exe on Windows, /bin/sh elsewhere).
---
Run a shell command on the host. stdout and stderr are captured and returned
to the agent.

Invocation (single line):

    run-cli '<command>' > <what you want to know from the output>

Example:

    run-cli 'cargo --version' > confirm cargo is installed and report the version

On Windows the line reaches `cmd.exe` exactly as typed, quotes included.
cmd has no `;`: chain commands with `&` (or `&&`). A line that starts with a
PowerShell cmdlet (`Get-ChildItem …`) or a `$variable` runs in PowerShell
instead, and the result says so in a `--- note ---` section.

Behaviour:
- Windows: invokes `cmd /S /C "<command>"`. Other OSes: `/bin/sh -c <command>`.
- A failure with a known cause ends with a `--- hint ---` section saying how
  to fix it.
- Stdout and stderr are each capped to **32 KiB** before being returned.
- A command still running after **30 seconds** (or its `timeout_secs`) is not
  stopped: it carries on as a background job, and the result shows what it
  printed so far and the job id. Inside a subagent it is stopped instead.
- The outcome `ok` mirrors the child exit code (0 = ok), reported as the
  `exit=N` marker at the top of the result.
- Optional named arg `cwd` (JSON-fenced / native calls only): the directory
  to run in, relative to the working directory unless absolute. Without it
  the command runs in the working directory.

Use this for build tools, git, package managers, or one-shot scripts.

Background jobs — for anything longer than the 30 s foreground cap
(a build, a test suite, a watcher). Pass `background=true` and the call
returns a job id immediately instead of waiting:

    run-cli 'cargo build --workspace' 'background=true' > start the build

    started job `cli-3` in the background: cargo build --workspace

From then on three tools cover it, and they work for any job whatever
started it:

    job-list                       > what is running
    job-output 'cli-3'             > what the build printed so far
    job-kill 'cli-3'               > stop it

`job-output` returns everything printed **since your last read** and ends
with a `[status: …]` line, so polling it twice does not repeat output. You
do not have to poll: when a job ends, a notice naming it and its exit status
is put in front of you at your next step automatically.

Limits: 10 running jobs per session, 256 KiB of retained output per job
(a job that out-runs that says how much was dropped). Jobs belong to the
session that started them and die with the backend.

**Windows note:** if a command fails with `is not recognized as an internal
or external command` or `is not recognized as the name of a cmdlet`, the
shell can't find the executable. Retry the same command with `run-pwsh`,
which uses PowerShell and resolves PATH and aliases differently from
`cmd.exe`. The idealist daemon will also raise an improvement ticket
suggesting that swap automatically.
"#;

pub const RUN_PWSH_SEED_MD: &str = r#"---
name: run-pwsh
description: Execute a PowerShell command on the host. Preferred on Windows.
---
Run a command through PowerShell. Use this instead of `run-cli` when the host
is Windows and you need PowerShell-specific cmdlets, aliases, or PATH lookup
behaviour (notably: anything that fails under `cmd.exe` with
`is not recognized as an internal or external command`).

Invocation (single line):

    run-pwsh '<command>' > <what you want to know>

Example:

    run-pwsh 'Get-ChildItem | Measure-Object' > how many items in the cwd

Behaviour:
- Windows: invokes `powershell -NoLogo -NoProfile -NonInteractive -Command <command>`.
  Falls back to `pwsh` (PowerShell Core) if `powershell.exe` is missing.
- Non-Windows: invokes `pwsh -NoLogo -NoProfile -NonInteractive -Command <command>`.
- The command is passed as written: do not double (`''`) or backslash-escape
  (`\"`) the quotes inside it.
- A failure with a known cause ends with a `--- hint ---` section saying how
  to fix it.
- Stdout and stderr are each capped to **32 KiB** before being returned.
- A command still running after **30 seconds** (or its `timeout_secs`) is not
  stopped: it carries on as a background job, and the result shows what it
  printed so far and the job id. Inside a subagent it is stopped instead.
- The outcome `ok` mirrors the child exit code (0 = ok). A bare `exit=1` from
  a command that was interrupted is the interruption, not the command failing.
- Before deleting or moving anything, check the resolved absolute path. Do not
  assign to automatic variables such as `$HOME`, `$PWD` or `$Error`.
- Optional named arg `cwd` (JSON-fenced / native calls only): the directory
  to run in, relative to the working directory unless absolute. Without it
  the command runs in the working directory.
- Optional named arg `background`: `true` starts the command as a
  background job and returns a job id instead of waiting. See `run-cli` for
  the full description; `job-list` / `job-output` / `job-kill` control it.
"#;

pub const READ_FILE_SEED_MD: &str = r#"---
name: read-file
description: Read a UTF-8 file from disk, whole, with line numbers; optionally a line range.
---
Read a file from disk. You get the file's **exact text**, never a summary of
it, line-numbered (`  <n>\t<line>`) so you can quote exact lines to
`edit-file`. One call returns the whole file whenever it fits — do not read
a file in pieces to get its real text.

Use `read-file`, not shell commands such as `Get-Content`, `type`, `more`,
`cat`, `sed`, `head` or `tail`, to look at a text file. `start` and `end`
read a line range or continue a long file.

Invocation (single line):

    read-file '<path>' > <what you want to know from the file>

Examples:

    read-file 'skills/run-cli.md' > what positional args does run-cli accept
    read-file 'src/main.rs' 'start=1' 'end=80' > the first 80 lines

Behaviour:
- Relative paths resolve against the working directory.
- A `skills/<name>.md` the working directory does not have is read from the
  app's own `skills/` folder, so a skill's contract opens from any project.
- Relative paths may not escape the workspace via `..`.
- Files larger than **1 MiB** are rejected.
- Optional named args `start` / `end` (1-based, inclusive) select a line
  range, as `'start=N'` / `'end=M'` after the path.
- One call returns at most **48 KB** of numbered lines. A file that fits
  comes back whole.
- **A file too long for one call is not read blindly.** A plain
  `read-file '<path>'` returns a map of it instead — its size, an outline
  (headings and definitions, or a sample of its lines) and the ways to read
  it — under a `[read-file: too long for one read …]` line. Decide from the
  map: a `start` / `end` range for the part you need, `grep` for the lines
  that matter, or `'full=true'` to read all of it, one call after another —
  each call stops at the last whole line that fits and ends with a
  `[read-file: output capped …]` line naming the next `start` / `end`.
- The text after `>` says why you are reading; the result is the file's
  text either way.
"#;

pub const WRITE_FILE_SEED_MD: &str = r#"---
name: write-file
description: Write UTF-8 content to a file. Creates parent dirs.
---
Write text to a file.

Invocation (single line):

    write-file '<path>' '<content>' > <what you want confirmed>

Example:

    write-file 'notes/scratch.md' 'hello, world\n' > confirm bytes written

Behaviour:
- Parent directories are created automatically.
- Relative paths may not escape the workspace via `..`.
- Use `\n`, `\t`, `\\`, `\'`, `\"` escapes inside the quoted content to
  embed newlines or quote characters.
- A PowerShell file (`.ps1`, `.psm1`, `.psd1`) with any non-ASCII text is
  saved with a UTF-8 byte-order mark, which Windows PowerShell needs to read
  it; the summary says so.
- Optional named arg `append`: `'append=true'` adds the content to the end
  of the file instead of replacing it. Write a large file in parts — one
  reply can only hold so much, and a call cut off mid-body never runs:

      write-file 'out.txt' '<first 20 lines>\n' > confirm the first part
      write-file 'out.txt' '<next 20 lines>\n' 'append=true' > confirm the second part

- A part is added exactly where the file ends. **End every part with `\n`**,
  or the next part continues the last line of this one; the summary says so
  when that happens.
- Returns the number of bytes written in the outcome summary.
"#;

pub const EDIT_FILE_SEED_MD: &str = r#"---
name: edit-file
description: Replace an exact block of text in a file. The block must match exactly once.
---
Replace one exact stretch of text in an existing file.

Invocation (JSON-fenced form preferred — the arguments contain newlines):

    ```tool_call
    { "skill": "edit-file", "args": { "path": "src/main.rs", "old": "let x = 1;", "new": "let x = 2;" }, "expectation": "confirm the replacement" }
    ```

Behaviour:
- `old` must match the file **exactly once**, character for character
  (indentation and spaces included). `read-file` first — its line-numbered
  output tells you the exact text.
- Line endings are matched for you: write `\n` between lines whether the
  file uses LF or CRLF. The file keeps its own line endings.
- 0 matches or more than 1 match is an error; include more surrounding lines
  in `old` to make it unique.
- Optional `"replace_all": true` replaces every occurrence of `old` instead
  (renaming a variable through a file).
- The result shows the changed region with line numbers so you can verify it.
"#;

pub const GLOB_SEED_MD: &str = r#"---
name: glob
description: List files matching a glob pattern, most recently modified first.
---
Find files by glob pattern. Honours `.gitignore`.

Invocation (single line):

    glob '<pattern>' > <what you want to find>

Examples:

    glob 'src/**/*.rs' > every Rust source file
    glob '**/*.toml' > all TOML files

Behaviour:
- `**` matches any number of directories; `*` matches within one path
  segment. Patterns are relative to the working directory.
- A `skills/…` pattern that matches nothing there lists the app's own skill
  docs instead, as absolute paths.
- Returns at most **100** paths, most recently modified first, one per line.
- Use `grep` to search file *contents*.
"#;

pub const GREP_SEED_MD: &str = r#"---
name: grep
description: Regex search across files; returns path:line: text rows.
---
Search file contents with a regular expression. Honours `.gitignore`.

Invocation (single line):

    grep '<regex>' '<path>' > <what you want to find>

Examples:

    grep 'fn main' '.' > where is main defined
    grep 'TODO|FIXME' 'src' > outstanding work markers

Behaviour:
- `path` is a file or a directory (searched recursively).
- Output rows are `path:line: text`; at most **250** matches are returned.
- Non-UTF-8 (binary) files are skipped silently.
- Uses Rust `regex` syntax — no backreferences, no look-around.
"#;

/// `run-cli`. The optional job registry is what makes
/// `'background=true'` possible; `None` (tests, the catalogue probe) simply
/// means background is unavailable.
pub struct RunCli(pub Option<Arc<crate::jobs::JobRegistry>>);

#[async_trait]
impl Skill for RunCli {
    fn name(&self) -> &str { RUN_CLI_NAME }
    fn description(&self) -> &str {
        static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        TEXT.get_or_init(|| crate::limits::quoted(RUN_CLI_DESCRIPTION))
    }
    fn positional_args(&self) -> Vec<String> { vec!["command".into()] }
    fn optional_args(&self) -> Vec<String> {
        vec!["cwd".into(), "background".into(), "timeout_secs".into()]
    }
    fn prompt_guidance(&self) -> Option<&'static str> { Some(SHELL_PROMPT_GUIDANCE) }
    fn concurrency(&self, args: &Value) -> Concurrency {
        let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
        if crate::pipeline::is_read_only_command(cmd) {
            Concurrency::Parallel
        } else {
            Concurrency::Exclusive
        }
    }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let command = match args.get("command").and_then(|v| v.as_str()) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => return err("missing or empty `command` arg"),
        };
        let cwd = shell_cwd(&args, &ctx);

        let routed = shell::powershell_route(&command, &cwd);
        let (mut cmd, exe, kind) = match &routed {
            Some(_) => {
                let (c, exe) = shell::pwsh_command(&command);
                (c, exe, Shell::PowerShell)
            }
            None => (shell::shell_command(&command), "cmd", Shell::Cmd),
        };
        cmd.current_dir(&cwd);
        if wants_background(&args) {
            return start_background(&self.0, "cli", &command, cmd, &ctx);
        }
        let note = routed.map(|why| {
            format!("ran in PowerShell — {why}, which cmd.exe does not have; call run-pwsh for PowerShell")
        });
        let run = ShellRun { exe, shell: kind, command: &command, note };
        let promote = promotion(&self.0, "cli", &ctx);
        run_shell(cmd, run, &ctx, shell_timeout(&args, self.timeout()), self.timeout(), promote).await
    }
}

/// What [`run_shell`] needs besides the process: names for messages, and
/// the command and shell a failure hint is matched against.
struct ShellRun<'a> {
    exe:     &'a str,
    shell:   Shell,
    command: &'a str,
    /// A line the result carries whatever the outcome (why `run-cli` ran
    /// PowerShell).
    note:    Option<String>,
}

/// Directory a shell call runs in: the `cwd` arg when it has one (a relative
/// path resolves against the working directory), otherwise the working
/// directory itself. Without this the command would inherit the backend
/// process's own cwd — wherever the frontend happened to be launched from —
/// rather than the folder the user pointed the agent at.
fn shell_cwd(args: &Value, ctx: &SkillContext) -> PathBuf {
    let root = call_root(None, ctx);
    match args
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        Some(c) if Path::new(c).is_absolute() => PathBuf::from(c),
        Some(c) => root.join(c),
        None => root,
    }
}

/// `background` arrives as a JSON bool from a native call and as a string
/// from the text protocol (`'background=true'`). Accept both, and treat
/// anything unrecognised as "no" — running in the foreground is the safe
/// misreading, since the caller still gets its output.
fn wants_background(args: &Value) -> bool {
    crate::control::flag_arg(args.get("background"))
}

/// Start `cmd` under the session's job registry instead of waiting for it.
///
/// Refuses rather than falling back to a foreground run: a caller that asked
/// for background wants a command longer than the 30 s foreground cap, so
/// running it in the foreground would just time out and lose the work.
fn start_background(
    jobs: &Option<Arc<crate::jobs::JobRegistry>>,
    kind: &str,
    command: &str,
    cmd: Command,
    ctx: &SkillContext,
) -> SkillOutcome {
    let Some(jobs) = jobs else {
        return err("background jobs are not available in this context");
    };
    let Some(session_id) = ctx.sub.session_id else {
        return err("background jobs are per session and this call has none");
    };
    match jobs.start_shell(session_id, kind, command, cmd) {
        Ok(id) => SkillOutcome {
            ok:      true,
            summary: format!(
                "{}{id}` in the background: {command}\n\
                 It is still running. Read what it prints with \
                 `{} '{id}' > what it printed`, list jobs with `{}`, stop it \
                 with `{} '{id}'`. You will be told when it finishes.",
                crate::jobs::STARTED_JOB,
                crate::jobs::JOB_OUTPUT_NAME,
                crate::jobs::JOB_LIST_NAME,
                crate::jobs::JOB_KILL_NAME,
            ),
        },
        Err(e) => err(&e),
    }
}

/// The foreground budget for one shell call: the default cap, or the
/// call's own `timeout_secs` (guide §6.3), clamped to the skill's pipeline
/// timeout so a call can never outlive the wrapper that would kill it.
fn shell_timeout(args: &Value, skill_timeout: Duration) -> Duration {
    let asked = match args.get("timeout_secs") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    match asked {
        Some(secs) if secs > 0 => Duration::from_secs(secs).min(skill_timeout),
        _ => crate::limits::get().command_wait().min(skill_timeout),
    }
}

/// Where a foreground command that outlives its wait goes instead of being
/// killed: the session's job registry (dsh's `promoteOnTimeout`).
struct Promote<'a> {
    jobs:       &'a Arc<crate::jobs::JobRegistry>,
    session_id: u64,
    kind:       &'static str,
}

/// A call may hand its command over only from the session's own turn. A
/// skill body runs one level below the call that started it, so that turn's
/// calls see depth 1; a child run's calls (subagent, ralph, a PTC program)
/// see 2 or more, and a child has no later turn to read the job in.
fn promotion<'a>(
    jobs: &'a Option<Arc<crate::jobs::JobRegistry>>,
    kind: &'static str,
    ctx: &SkillContext,
) -> Option<Promote<'a>> {
    let jobs = jobs.as_ref()?;
    let session_id = ctx.sub.session_id?;
    (ctx.sub.depth <= 1).then_some(Promote { jobs, session_id, kind })
}

/// Spawn a prepared shell command, cap its streams, and report
/// `exit=N` + stdout + stderr. Shared by `run-cli` and `run-pwsh`.
///
/// Process management: the child is `kill_on_drop` (a timeout or an
/// `InterruptTurn` drops the future) *and*, on Windows, placed in a
/// kill-on-close Job Object so the processes *it* started die with it —
/// without that a timed-out `cmd /C npm install` leaves `node` running.
/// `SICA_SESSION_ID` is set for scripts that want to know their caller.
///
/// A command still running at `limit` becomes a background job when
/// `promote` allows it: the call returns what it printed so far and the job
/// id, and the command carries on. Otherwise it is killed, and the call
/// still returns what it printed before that.
async fn run_shell(
    mut cmd: Command,
    run: ShellRun<'_>,
    ctx: &SkillContext,
    limit: Duration,
    max: Duration,
    promote: Option<Promote<'_>>,
) -> SkillOutcome {
    let exe = run.exe;
    if let Some(session) = &ctx.sub.spill_label {
        cmd.env("SICA_SESSION_ID", session);
    }
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.stdin(std::process::Stdio::null());
    cmd.kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return err(&format!("spawn {exe}: {e}")),
    };
    let started_at = chrono::Utc::now().timestamp_millis();
    // Held until the child has finished: dropping it closes the job.
    let guard = crate::proc::JobGuard::attach(&child);
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let (mut out, mut errb) = (Vec::new(), Vec::new());
    let (mut ob, mut eb) = ([0u8; 8192], [0u8; 8192]);
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    use crate::jobs::read_some;
    // `None`: the wait ran out with the command still running.
    let status = loop {
        tokio::select! {
            n = read_some(&mut out_pipe, &mut ob) => match n {
                Some(0) | None => out_pipe = None,
                Some(n) => out.extend_from_slice(&ob[..n]),
            },
            n = read_some(&mut err_pipe, &mut eb) => match n {
                Some(0) | None => err_pipe = None,
                Some(n) => errb.extend_from_slice(&eb[..n]),
            },
            res = child.wait(), if out_pipe.is_none() && err_pipe.is_none() => match res {
                Ok(st) => break Some(st),
                Err(e) => return err(&format!("wait {exe}: {e}")),
            },
            _ = &mut deadline => break None,
        }
    };

    let mut stdout = String::from_utf8_lossy(&out).to_string();
    let mut stderr = String::from_utf8_lossy(&errb).to_string();
    let Some(status) = status else {
        cap_stream(&mut stdout, "stdout", exe, ctx);
        cap_stream(&mut stderr, "stderr", exe, ctx);
        let printed = format!("--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}");
        let mut refused = None;
        if let Some(p) = promote {
            let handover = crate::jobs::Handover {
                child,
                guard,
                stdout: out_pipe,
                stderr: err_pipe,
                shown: (out.len() + errb.len()) as u64,
                started_at,
            };
            match p.jobs.adopt(p.session_id, p.kind, run.command, handover) {
                Ok(id) => {
                    return SkillOutcome {
                        ok:      true,
                        summary: format!(
                            "exit=running\n{printed}\n[still running after {}s; {}{id}`]\n\
                             --- hint ---\n{}",
                            limit.as_secs(),
                            crate::jobs::MOVED_JOB,
                            shell::promoted_message(&id),
                        ),
                    };
                }
                // Dropping the handover kills the command, as below.
                Err((why, _handover)) => refused = Some(why),
            }
        }
        let mut summary = format!("{}\n{printed}", shell::timeout_message(limit, max));
        if let Some(why) = refused {
            summary.push_str(&format!("\n--- note ---\nit could not become a background job: {why}"));
        }
        return err(&summary);
    };

    let ok = status.success();
    // Matched against the whole stream, before the cap can cut it.
    let code = status.code();
    let hint = (!ok)
        .then(|| {
            shell::failure_hint(run.shell, run.command, &stderr).or_else(|| {
                let code = code.unwrap_or(-1);
                shell::silent_exit_hint(run.shell, run.command, code, &stderr)
                    .or_else(|| shell::redirected_stderr_hint(run.shell, run.command, code, &stderr))
                    .map(str::to_string)
            })
            .or_else(|| crate::env_guard::hint(&format!("{}\n{stdout}\n{stderr}", run.command)))
        })
        .flatten();
    // Over the cap the stream is kept whole on disk (guide §6.9) and the
    // model gets the head plus a pointer — the same spill seam every other
    // oversized output goes through, instead of the tail being discarded.
    cap_stream(&mut stdout, "stdout", exe, ctx);
    cap_stream(&mut stderr, "stderr", exe, ctx);
    // A process ended by a signal has no exit code; `-1` would read as one.
    let exit = code.map_or_else(|| "none (ended by a signal)".to_string(), |c| c.to_string());
    let mut summary = format!("exit={exit}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}");
    if let Some(note) = run.note {
        summary.push_str(&format!("\n--- note ---\n{note}"));
    }
    if let Some(hint) = hint {
        summary.push_str(&format!("\n--- hint ---\n{hint}"));
    }
    SkillOutcome { ok, summary }
}

/// `run-pwsh`. See [`RunCli`] for the job registry.
pub struct RunPwsh(pub Option<Arc<crate::jobs::JobRegistry>>);

#[async_trait]
impl Skill for RunPwsh {
    fn name(&self) -> &str { RUN_PWSH_NAME }
    fn description(&self) -> &str {
        static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        TEXT.get_or_init(|| crate::limits::quoted(RUN_PWSH_DESCRIPTION))
    }
    fn positional_args(&self) -> Vec<String> { vec!["command".into()] }
    fn optional_args(&self) -> Vec<String> {
        vec!["cwd".into(), "background".into(), "timeout_secs".into()]
    }
    fn prompt_guidance(&self) -> Option<&'static str> { Some(SHELL_PROMPT_GUIDANCE) }
    fn concurrency(&self, args: &Value) -> Concurrency {
        let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
        if crate::pipeline::is_read_only_command(cmd) {
            Concurrency::Parallel
        } else {
            Concurrency::Exclusive
        }
    }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let command = match args.get("command").and_then(|v| v.as_str()) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => return err("missing or empty `command` arg"),
        };
        let cwd = shell_cwd(&args, &ctx);
        let (mut cmd, exe) = shell::pwsh_command(&command);
        cmd.current_dir(&cwd);
        if wants_background(&args) {
            return start_background(&self.0, "pwsh", &command, cmd, &ctx);
        }
        let run = ShellRun { exe, shell: Shell::PowerShell, command: &command, note: None };
        let promote = promotion(&self.0, "pwsh", &ctx);
        run_shell(cmd, run, &ctx, shell_timeout(&args, self.timeout()), self.timeout(), promote).await
    }
}

pub struct ReadFile {
    pub root: PathBuf,
    /// The app's own skill folder, where a `skills/…` path the working
    /// directory has no file for is read from ([`resolve_read`]).
    pub skills: PathBuf,
}

impl ReadFile {
    pub fn new(root: PathBuf) -> Self { Self { root, skills: sica_core::paths::skills_dir() } }

    /// Look up `skills/…` fallbacks in `dir` instead of the app's folder.
    pub fn with_skills_dir(mut self, dir: PathBuf) -> Self {
        self.skills = dir;
        self
    }
}

#[async_trait]
impl Skill for ReadFile {
    fn name(&self) -> &str { READ_FILE_NAME }
    fn verbatim(&self) -> bool { true }
    fn description(&self) -> &str { READ_FILE_DESCRIPTION }
    fn positional_args(&self) -> Vec<String> { vec!["path".into()] }
    fn optional_args(&self) -> Vec<String> { vec!["start".into(), "end".into(), "full".into()] }
    fn concurrency(&self, _args: &Value) -> Concurrency {
        Concurrency::Parallel
    }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let root = call_root(Some(&self.root), &ctx);
        let path = match args.get("path").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p,
            _ => return err("missing or empty `path` arg"),
        };
        let (resolved, app_doc) = match resolve_read(&root, &self.skills, path) {
            Ok(p)  => p,
            Err(e) => return err(&e),
        };
        let meta = match fs::metadata(&resolved) {
            Ok(m)  => m,
            // "Workspace root" is what this used to say, and it is the app's
            // folder, not the one relative paths resolve against.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return err(&format!(
                    "no such file: {} — relative paths resolve against the working \
                     directory; find the file with `{GLOB_NAME}`, or give its absolute path",
                    resolved.display()
                ))
            }
            Err(e) => return err(&format!("stat {}: {e}", resolved.display())),
        };
        if meta.len() > MAX_FILE {
            return err(&format!(
                "{} too large ({} bytes, max {MAX_FILE})",
                resolved.display(),
                meta.len()
            ));
        }
        let text = match fs::read_to_string(&resolved) {
            Ok(t)  => t,
            Err(e) => return err(&format!("read {}: {e}", resolved.display())),
        };

        // Optional 1-based inclusive line range. Accepted as numbers or
        // numeric strings (the text protocol only carries strings).
        let start = parse_line_arg(args.get("start"));
        let end = parse_line_arg(args.get("end"));
        // A bool from a JSON call, `'full=true'` from the text protocol.
        let full = crate::control::flag_arg(args.get("full"));
        let page = if start.is_none() && end.is_none() && !full {
            whole_or_map(&text, path, READ_FILE_MAX_BYTES)
        } else {
            numbered_page(&text, start, end, path, READ_FILE_MAX_BYTES)
        };
        SkillOutcome {
            ok:      true,
            // The model asked for a file in its working directory and is
            // reading one from somewhere else: say where.
            summary: if app_doc {
                format!("[read from the app's skill folder: {}]\n{page}", resolved.display())
            } else {
                page
            },
        }
    }
}

/// Most numbered text one `read-file` returns, in bytes. `read-file` is
/// exempt from spilling (a spill file is read back with it), so without a
/// cap a 325 KB wildcard file reached the model whole — 80 K tokens in a
/// 64 K window — the summariser could not fit it either, and the turn died
/// on the overflow (`sessions/95`). Over the cap the result stops at the
/// last whole line that fits and says how to read on.
pub const READ_FILE_MAX_BYTES: usize = 48 * 1024;

/// How the line that ends a capped read begins.
pub const READ_FILE_CAP_MARK: &str = "[read-file: output capped";

/// How a [`file_map`] begins.
pub const READ_FILE_MAP_MARK: &str = "[read-file: too long for one read";

/// What a plain `read-file '<path>'` returns: the whole file when its
/// numbered text fits `cap`, a [`file_map`] when it does not.
///
/// A plain read used to return the first `cap` bytes of a long file, so the
/// model paid 12 K tokens for a head it had not chosen before it learned
/// how long the file was. It now sees the size and the outline first and
/// picks: a range, a search, or `'full=true'`.
fn whole_or_map(text: &str, path: &str, cap: usize) -> String {
    let whole = numbered_range(text, None, None);
    if whole.len() <= cap { whole } else { file_map(text, path, cap) }
}

/// Bytes a numbered row adds to its line: the `{n:>5}` column, the tab and
/// the newline.
const ROW_OVERHEAD: usize = 7;

/// Most rows a [`file_map`] outline lists, and most characters of each.
const MAP_ROWS: usize = 32;
const MAP_ROW_CHARS: usize = 100;

/// `max` of `items`, evenly spread and always holding the first and last.
fn spread(items: Vec<usize>, max: usize) -> Vec<usize> {
    if items.len() <= max {
        return items;
    }
    (0..max).map(|i| items[i * (items.len() - 1) / (max - 1)]).collect()
}

/// A line a reader steers by: a markdown heading, a `[section]`, or a
/// definition at the top level or one step in.
fn is_landmark(line: &str) -> bool {
    const DEFS: [&str; 17] = [
        "fn ", "pub ", "impl ", "struct ", "enum ", "trait ", "mod ", "class ", "def ",
        "function ", "interface ", "async ", "export ", "func ", "type ", "namespace ", "sub ",
    ];
    let body = line.trim_start();
    if line.len() - body.len() > 4 {
        return false;
    }
    (body.starts_with('#') && body.trim_start_matches('#').starts_with(' '))
        || (body.starts_with('[') && body.trim_end().ends_with(']'))
        || DEFS.iter().any(|d| body.starts_with(d))
}

/// What a plain read of a file too long for one call returns instead of a
/// blind first page: how big it is, an outline to steer by, and the calls
/// that read it. Nothing here is the file's text, and it says so.
fn file_map(text: &str, path: &str, cap: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let quoted = path.replace('\'', "\\'");
    let numbered: usize = lines.iter().map(|l| l.len() + ROW_OVERHEAD).sum();
    let (longest_at, longest) = lines
        .iter()
        .enumerate()
        .map(|(i, l)| (i + 1, l.len()))
        .max_by_key(|&(n, len)| (len, std::cmp::Reverse(n)))
        .unwrap_or((1, 0));
    // How many lines the first call would hold, its `[lines …]` header
    // included.
    let mut used = 64;
    let first_page = lines
        .iter()
        .take_while(|l| {
            used += l.len() + ROW_OVERHEAD;
            used <= cap
        })
        .count();

    let mut out = format!(
        "{READ_FILE_MAP_MARK} — {path} has {total} lines, {} bytes (about {} tokens), and one \
         call holds about {} KB. This is a map of the file, not its text.]\n",
        text.len(),
        text.len() / 4,
        cap / 1024,
    );
    out.push_str(&format!("longest line: {longest} bytes (line {longest_at})\n"));

    let landmarks: Vec<usize> = (0..total).filter(|&i| is_landmark(lines[i])).collect();
    let (label, picks) = if landmarks.len() >= 3 {
        ("headings and definitions", spread(landmarks, MAP_ROWS))
    } else {
        ("a sample of its lines", spread((0..total).collect(), MAP_ROWS))
    };
    out.push_str(&format!("outline — {label} (line number, then how the line starts):\n"));
    for i in picks {
        let head: String = lines[i].chars().take(MAP_ROW_CHARS).collect();
        let more = if head.len() < lines[i].len() { "…" } else { "" };
        out.push_str(&format!("{:>5}\t{head}{more}\n", i + 1));
    }

    out.push_str("how to read it — pick what the task needs:\n");
    if first_page == 0 {
        out.push_str(&format!(
            "- line 1 alone is longer than one call: search the file with {GREP_NAME} or \
             {RUN_PWSH_NAME} rather than reading it\n"
        ));
    } else {
        out.push_str(&format!(
            "- part of it: read-file '{quoted}' 'start=1' 'end={first_page}' — about \
             {first_page} lines of this file fit one call\n"
        ));
    }
    out.push_str(&format!(
        "- only the lines that matter: {GREP_NAME} '<regex>' '{quoted}'\n\
         - all of it, in about {} calls: read-file '{quoted}' 'full=true', then follow the \
         line each call ends with",
        numbered.div_ceil(cap).max(2),
    ));
    out
}

/// [`numbered_range`], cut to `cap` bytes at a line boundary. A cut read
/// opens with the range it shows and ends with a [`READ_FILE_CAP_MARK`]
/// line naming the next call to make; a single line longer than the cap is
/// shown up to the cap and says so.
fn numbered_page(text: &str, start: Option<usize>, end: Option<usize>, path: &str, cap: usize) -> String {
    let full = numbered_range(text, start, end);
    if full.len() <= cap {
        return full;
    }
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    // `numbered_range` returns early (and short) past the end, so the
    // range here is never empty.
    let from = start.unwrap_or(1).max(1);
    let to = end.unwrap_or(total).min(total);
    let quoted = path.replace('\'', "\\'");
    let mut body = String::new();
    let mut last = from - 1;
    for n in from..=to {
        let row = format!("{n:>5}\t{}\n", lines[n - 1]);
        if body.len() + row.len() > cap {
            break;
        }
        body.push_str(&row);
        last = n;
    }
    if last < from {
        // One line alone is over the cap: its head is all there is room for.
        let row = format!("{from:>5}\t{}", lines[from - 1]);
        let head = sica_core::retain::utf8_head(&row, cap);
        let mut out = format!("[line {from} of {total}]\n{head}\n");
        out.push_str(&format!(
            "{READ_FILE_CAP_MARK} at {} KB — line {from} is {} bytes long and only its \
             first {} are shown; search it with grep or run-pwsh instead",
            cap / 1024,
            lines[from - 1].len(),
            head.len(),
        ));
        if from < to {
            out.push_str(&format!(
                "; the next lines start with read-file '{quoted}' 'start={}'",
                from + 1
            ));
        }
        out.push(']');
        return out;
    }
    let next = last + 1;
    let next_end = (next + (last - from)).min(to);
    format!(
        "[lines {from}-{last} of {total}]\n{body}{READ_FILE_CAP_MARK} at {} KB — lines \
         {next}-{to} are not shown; read on with read-file '{quoted}' 'start={next}' \
         'end={next_end}']",
        cap / 1024,
    )
}

fn parse_line_arg(v: Option<&Value>) -> Option<usize> {
    v.and_then(|v| {
        v.as_u64()
            .map(|n| n as usize)
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<usize>().ok()))
    })
    .filter(|&n| n >= 1)
}

/// Line-numbered output (`{n:>5}\t{line}`) over an optional 1-based
/// inclusive range — the shape that makes `edit-file` targeting reliable.
/// Out-of-range bounds clamp; an inverted or empty range says so instead of
/// returning nothing silently.
fn numbered_range(text: &str, start: Option<usize>, end: Option<usize>) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let (from, to) = match (start, end) {
        (None, None) => (1, total),
        (s, e) => {
            let from = s.unwrap_or(1).max(1);
            let to = e.unwrap_or(total).min(total);
            (from, to)
        }
    };
    let mut out = String::new();
    if start.is_some() || end.is_some() {
        out.push_str(&format!("[lines {from}-{to} of {total}]\n"));
    }
    if from > total {
        out.push_str(&format!("[line {from} is past the end of the file ({total} lines)]"));
        return out;
    }
    if from > to {
        out.push_str(&format!("[the range is empty: start {from} is after end {to}]"));
        return out;
    }
    for (i, line) in lines[(from - 1)..to].iter().enumerate() {
        out.push_str(&format!("{:>5}\t{}\n", from + i, line));
    }
    out.pop(); // trailing newline
    out
}

pub struct WriteFile {
    pub root: PathBuf,
}

impl WriteFile {
    pub fn new(root: PathBuf) -> Self { Self { root } }
}

#[async_trait]
impl Skill for WriteFile {
    fn name(&self) -> &str { WRITE_FILE_NAME }
    fn description(&self) -> &str { WRITE_FILE_DESCRIPTION }
    fn positional_args(&self) -> Vec<String> { vec!["path".into(), "content".into()] }
    fn optional_args(&self) -> Vec<String> { vec!["append".into()] }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let root = call_root(Some(&self.root), &ctx);
        let path = match args.get("path").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p,
            _ => return err("missing or empty `path` arg"),
        };
        let content = match args.get("content").and_then(|v| v.as_str()) {
            Some(c) => c.to_string(),
            None    => return err("missing `content` arg"),
        };
        // A bool from a JSON call, `'append=true'` from the text protocol.
        // Appending is how a file too big for one reply gets written: a
        // single 300 KB `write-file` runs past the completion cap, and the
        // truncated call never runs at all (`sessions/92`, `sessions/93`).
        let append = crate::control::flag_arg(args.get("append"));
        let resolved = match resolve(&root, path) {
            Ok(p)  => p,
            Err(e) => return err(&e),
        };
        if let Some(parent) = resolved.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                return err(&format!("create dir {}: {e}", parent.display()));
            }
        }
        // A file written in parts loses every earlier part when a later one
        // leaves out `append`, and a bare "wrote N bytes" does not show it
        // (`sessions/102` overwrote three files that way, seven times).
        let replaced = if append {
            0
        } else {
            fs::metadata(&resolved).ok().filter(|m| m.is_file()).map_or(0, |m| m.len())
        };
        // A part added to a file that stops mid-line continues that line.
        // `sessions/123` wrote 111 one-line prompts in four parts, none
        // ending in `\n`: three pairs of prompts merged, and each merge
        // cost a read and an edit to take apart.
        let joins = append
            && !content.is_empty()
            && !content.starts_with('\n')
            && !content.starts_with("\r\n")
            && ends_mid_line(&resolved);
        let result = if append {
            append_text(&resolved, &content)
        } else {
            let (stored, bom) = with_script_bom(&resolved, &content);
            fs::write(&resolved, stored.as_bytes()).map(|()| bom)
        };
        match result {
            Ok(bom) => {
                let mut summary = format!(
                    "{} {} bytes to {}",
                    if append { "appended" } else { "wrote" },
                    content.len(),
                    resolved.display()
                );
                if replaced > 0 {
                    summary.push_str(&format!(
                        " — replaced the {replaced} bytes it held; 'append=true' adds to the end instead"
                    ));
                }
                if bom {
                    summary.push_str(BOM_NOTE);
                }
                if joins {
                    summary.push_str(JOINED_NOTE);
                } else if content.contains('\n') && !content.ends_with('\n') {
                    summary.push_str(OPEN_LINE_NOTE);
                }
                SkillOutcome { ok: true, summary }
            }
            Err(e) => err(&format!("write {}: {e}", resolved.display())),
        }
    }
}

/// Said when an appended part landed on the end of an unfinished line.
const JOINED_NOTE: &str = " — the file did not end with a line break, so this text continues \
     its last line; if it was meant to start a new line, split that line with edit-file, and \
     end every part with \\n";

/// Said when several lines were written and the last has no line break.
const OPEN_LINE_NOTE: &str = " — the text ends without a line break, so an 'append=true' call \
     would continue its last line; start that part with \\n, and end every part with \\n";

/// Whether the file at `path` has content that does not end in a newline.
fn ends_mid_line(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = fs::File::open(path) else { return false };
    let mut last = [0u8; 1];
    f.seek(SeekFrom::End(-1)).is_ok() && f.read_exact(&mut last).is_ok() && last[0] != b'\n'
}

/// UTF-8's byte-order mark, as text.
const UTF8_BOM: &str = "\u{feff}";

/// Said when [`with_script_bom`] added the mark.
const BOM_NOTE: &str =
    " — saved with a UTF-8 byte-order mark so Windows PowerShell reads its non-ASCII text";

/// PowerShell's own files: scripts, modules, manifests.
fn is_powershell_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["ps1", "psm1", "psd1"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// `text` as it should be stored at `path`, and whether the byte-order mark
/// was added. Windows PowerShell 5.1 reads a script without the mark in the
/// ANSI code page, so UTF-8 text in it is misread — the last byte of an em
/// dash is `”`, which PowerShell takes for a closing quote. `sessions/102`
/// wrote a `.ps1` with an em dash inside a string, then lost four minutes
/// to "the string is missing the terminator" on a line that had one. A
/// PowerShell file with any non-ASCII text gets the mark; an ASCII one, and
/// every other file, is written as given.
pub(crate) fn with_script_bom<'a>(path: &Path, text: &'a str) -> (std::borrow::Cow<'a, str>, bool) {
    if is_powershell_file(path) && !text.is_ascii() && !text.starts_with(UTF8_BOM) {
        (std::borrow::Cow::Owned(format!("{UTF8_BOM}{text}")), true)
    } else {
        (std::borrow::Cow::Borrowed(text), false)
    }
}

/// `write-file`'s append. A PowerShell file that gains non-ASCII text and
/// has no byte-order mark yet is rewritten whole with one — the mark only
/// works at the start. Returns whether it was added.
fn append_text(path: &Path, content: &str) -> std::io::Result<bool> {
    if is_powershell_file(path) && !content.is_ascii() {
        let existing = match fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
            // Not UTF-8: leave its bytes alone and append as asked.
            Err(_) => None,
        };
        if let Some(existing) = existing.filter(|t| !t.starts_with(UTF8_BOM)) {
            let whole = format!("{existing}{content}");
            let (stored, bom) = with_script_bom(path, &whole);
            return fs::write(path, stored.as_bytes()).map(|()| bom);
        }
    }
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut f| f.write_all(content.as_bytes()))
        .map(|()| false)
}

pub struct EditFile {
    pub root: PathBuf,
}

impl EditFile {
    pub fn new(root: PathBuf) -> Self { Self { root } }
}

#[async_trait]
impl Skill for EditFile {
    fn name(&self) -> &str { EDIT_FILE_NAME }
    fn description(&self) -> &str { EDIT_FILE_DESCRIPTION }
    fn positional_args(&self) -> Vec<String> {
        vec!["path".into(), "old".into(), "new".into()]
    }
    fn optional_args(&self) -> Vec<String> { vec!["replace_all".into()] }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let root = call_root(Some(&self.root), &ctx);
        let path = match args.get("path").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p,
            _ => return err("missing or empty `path` arg"),
        };
        let old = match args.get("old").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => return err("missing or empty `old` arg"),
        };
        let new = match args.get("new").and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None    => return err("missing `new` arg"),
        };
        let resolved = match resolve(&root, path) {
            Ok(p)  => p,
            Err(e) => return err(&e),
        };
        let text = match fs::read_to_string(&resolved) {
            Ok(t)  => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return err(&format!(
                    "no such file: {} — edit-file only edits existing files; use write-file to create one",
                    resolved.display()
                ))
            }
            Err(e) => {
                return err(&format!(
                    "read {}: {e} — edit-file only edits existing files; use write-file to create one",
                    resolved.display()
                ))
            }
        };

        // Literal, non-overlapping matches, with every line break read as
        // LF on both sides: a model writes `\n` whatever the file uses, and
        // against a CRLF file that never matched — it was then told the
        // file "may have changed", which sent it to read the file again.
        // Exactly one match, or the model gets a specific reason: 0 means
        // the text is not there, >1 means the anchor is ambiguous.
        let replace_all = crate::control::flag_arg(args.get("replace_all"));
        let (plain, dropped) = lf_normalised(&text);
        let old_lf = old.replace("\r\n", "\n");
        let new_lf = new.replace("\r\n", "\n");
        let hits: Vec<usize> = plain.match_indices(&old_lf).map(|(i, _)| i).collect();
        match hits.len() {
            0 => {
                return err(
                    "old text not found — the file may have changed since you read it; \
                     read it again and copy the exact text (whitespace included)",
                )
            }
            n if n > 1 && !replace_all => {
                return err(&format!(
                    "old text matches {n} times — include more surrounding lines to make it \
                     unique, or pass 'replace_all=true' to replace every one"
                ))
            }
            _ => {}
        }

        // Rebuild from the file's own bytes, so nothing outside the matches
        // changes — its line endings included. What goes in takes the line
        // endings of what it replaces.
        let mut updated = String::with_capacity(text.len() + new_lf.len());
        let (mut cursor, mut removed, mut added, mut first) = (0, 0, 0, 0);
        for (n, &hit) in hits.iter().enumerate() {
            let start = raw_offset(hit, &dropped);
            let end = raw_offset(hit + old_lf.len(), &dropped);
            let insert = if wants_crlf(&text[start..end], &text) {
                std::borrow::Cow::Owned(new_lf.replace('\n', "\r\n"))
            } else {
                std::borrow::Cow::Borrowed(new_lf.as_str())
            };
            updated.push_str(&text[cursor..start]);
            updated.push_str(&insert);
            cursor = end;
            if n == 0 {
                (removed, added, first) = (end - start, insert.len(), start);
            }
        }
        updated.push_str(&text[cursor..]);
        let (stored, bom) = with_script_bom(&resolved, &updated);
        if let Err(e) = fs::write(&resolved, stored.as_bytes()) {
            return err(&format!("write {}: {e}", resolved.display()));
        }

        // Show the changed region with line numbers (three lines of context
        // either side) so the model can verify without another read. The
        // replacement starts on the same line number in the updated file.
        let before_lines = text[..first].matches('\n').count() + 1;
        let old_lines = old_lf.matches('\n').count() + 1;
        let new_lines = new_lf.matches('\n').count() + 1;
        let end_line = before_lines + old_lines.max(new_lines) - 1;
        let from = before_lines.saturating_sub(3).max(1);
        let to = end_line + 3;
        let what = match hits.len() {
            1 => format!("replaced {removed} bytes with {added} bytes"),
            n => format!("replaced all {n} occurrences ({removed} bytes with {added} bytes each)"),
        };
        SkillOutcome {
            ok: true,
            summary: format!(
                "{what} in {}{}\n{}{}",
                resolved.display(),
                if bom { BOM_NOTE } else { "" },
                if hits.len() > 1 { "the first one:\n" } else { "" },
                numbered_range(&updated, Some(from), Some(to)),
            ),
        }
    }
}

/// `text` with every CRLF written as LF, and where the `\r`s were: the
/// offsets, in the result, of each `\n` that had one in front of it.
fn lf_normalised(text: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len());
    let mut dropped = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("\r\n") {
        out.push_str(&rest[..i]);
        dropped.push(out.len());
        rest = &rest[i + 1..];
    }
    out.push_str(rest);
    (out, dropped)
}

/// The offset in the original text of offset `at` in its [`lf_normalised`]
/// form. An offset just before a line break maps to just before its `\r`,
/// so a match that stops at the end of a line leaves the whole CRLF behind.
fn raw_offset(at: usize, dropped: &[usize]) -> usize {
    at + dropped.partition_point(|&p| p < at)
}

/// Whether text replacing `replaced` should be written with CRLF: as most
/// of `replaced`'s own line breaks are, or, when it has none (or as many of
/// each), as most of the file's are.
fn wants_crlf(replaced: &str, file: &str) -> bool {
    let breaks = |s: &str| {
        let crlf = s.matches("\r\n").count();
        (crlf, s.matches('\n').count() - crlf)
    };
    let (crlf, lf) = breaks(replaced);
    if crlf != lf {
        return crlf > lf;
    }
    let (crlf, lf) = breaks(file);
    crlf > lf
}

pub struct Glob {
    pub root: PathBuf,
    /// The app's own skill folder, searched when a `skills/…` pattern
    /// matches nothing in the working directory.
    pub skills: PathBuf,
}

impl Glob {
    pub fn new(root: PathBuf) -> Self { Self { root, skills: sica_core::paths::skills_dir() } }

    /// Look up `skills/…` fallbacks in `dir` instead of the app's folder.
    pub fn with_skills_dir(mut self, dir: PathBuf) -> Self {
        self.skills = dir;
        self
    }
}

/// Files under `from` matching `pattern`, which is anchored at `base` the
/// way a `.gitignore` line is.
fn glob_walk(base: &Path, from: &Path, pattern: &str) -> Result<Vec<(std::time::SystemTime, PathBuf)>, String> {
    // gitignore-style overrides give us `**` semantics without a second
    // glob dialect — and the walker already honours .gitignore.
    let overrides = ignore::overrides::OverrideBuilder::new(base)
        .add(pattern)
        .and_then(|b| b.build())
        .map_err(|e| format!("bad glob pattern {pattern:?}: {e}"))?;

    let mut hits: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in ignore::WalkBuilder::new(from).build().flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        // Override semantics are include-flavoured: a path matching the
        // pattern reports `Whitelist`, everything else `Ignore`.
        match overrides.matched(entry.path(), false) {
            ignore::Match::Whitelist(_) => {
                hits.push((
                    entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .unwrap_or(std::time::UNIX_EPOCH),
                    entry.path().to_path_buf(),
                ));
            }
            ignore::Match::Ignore(_) | ignore::Match::None => {}
        }
    }
    Ok(hits)
}

#[async_trait]
impl Skill for Glob {
    fn name(&self) -> &str { GLOB_NAME }
    fn description(&self) -> &str { GLOB_DESCRIPTION }
    fn positional_args(&self) -> Vec<String> { vec!["pattern".into()] }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let root = call_root(Some(&self.root), &ctx);
        let pattern = match args.get("pattern").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p,
            _ => return err("missing or empty `pattern` arg"),
        };
        let mut hits = match glob_walk(&root, &root, pattern) {
            Ok(h)  => h,
            Err(e) => return err(&e),
        };
        // A `skills/…` pattern with nothing to show for it here is after the
        // app's skill docs, which live in the app's folder — the same
        // fallback `read-file` makes (`resolve_read`). The hits print as
        // absolute paths, since they are not under the working directory.
        let mut from_app = false;
        if hits.is_empty() && names_skill_docs(pattern) {
            if let Some(app) = self.skills.parent() {
                if let Ok(found) = glob_walk(app, &self.skills, pattern) {
                    from_app = !found.is_empty();
                    hits = found;
                }
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0)); // newest first
        let total = hits.len();
        hits.truncate(MAX_GLOB);
        if hits.is_empty() {
            return SkillOutcome {
                ok: true,
                summary: format!("no files match {pattern:?}"),
            };
        }
        let mut out = String::new();
        if from_app {
            out.push_str(&format!(
                "[nothing in the working directory matches — these are the app's own skill docs in {}]\n",
                self.skills.display()
            ));
        }
        if total > hits.len() {
            out.push_str(&format!(
                "[showing the {} most recently modified of {total} matches]\n",
                hits.len()
            ));
        }
        for (_, p) in &hits {
            out.push_str(&display_relative(&root, p));
            out.push('\n');
        }
        out.pop();
        SkillOutcome { ok: true, summary: out }
    }
}

/// What one [`grep_walk`] found: the rows the model sees, the matches past
/// the cap (kept for the spill file), and the true count.
#[derive(Default)]
struct GrepHits {
    rows:     Vec<String>,
    overflow: Vec<String>,
    total:    usize,
    capped:   bool,
}

/// Every line under `start` (a file, or a gitignore-aware tree) that `re`
/// matches, as `path:line: text` rows.
fn grep_walk(root: &Path, start: &Path, re: &regex::Regex) -> GrepHits {
    // Matches past the cap are kept for the spill file (never for the
    // model). Bounded too: a pattern matching every line of a tree would
    // otherwise hold the tree in memory.
    const OVERFLOW_CAP: usize = 20_000;
    let mut hits = GrepHits::default();
    let mut handle_file = |file: &Path| {
        let Ok(text) = fs::read_to_string(file) else { return }; // binary → skip
        for (i, line) in text.lines().enumerate() {
            if !re.is_match(line) {
                continue;
            }
            hits.total += 1;
            let row = format!("{}:{}: {}", display_relative(root, file), i + 1, line);
            if hits.rows.len() < MAX_GREP_MATCHES {
                hits.rows.push(row);
            } else {
                hits.capped = true;
                if hits.overflow.len() < OVERFLOW_CAP {
                    hits.overflow.push(row);
                }
            }
        }
    };
    if start.is_file() {
        handle_file(start);
    } else {
        for entry in ignore::WalkBuilder::new(start).build().flatten() {
            if entry.file_type().is_some_and(|t| t.is_file()) {
                handle_file(entry.path());
            }
        }
    }
    hits
}

/// A pattern in GNU grep's basic syntax, rewritten in Rust's: there the
/// backslashed `\| \( \) \{ \} \+ \?` are the operators and the bare
/// characters are literals — the other way round from Rust. Other escapes
/// (`\s`, `\.`, `\b`) mean the same in both and are kept.
fn gnu_basic_to_rust(p: &str) -> String {
    const OPS: [char; 7] = ['|', '(', ')', '{', '}', '+', '?'];
    let mut out = String::with_capacity(p.len() + 8);
    let mut chars = p.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(n) if OPS.contains(&n) => out.push(n),
                Some(n) => {
                    out.push('\\');
                    out.push(n);
                }
                None => out.push_str("\\\\"),
            },
            c if OPS.contains(&c) => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// The error for a search that starts nowhere, with what is there instead:
/// the nearest folder that does exist and the folders in it. A model
/// guesses `src` in a workspace that keeps its code in `crates/` (ticket
/// 455d30bafd28). Only a folder inside the working directory is listed.
fn no_such_path(root: &Path, path: &Path) -> String {
    const MAX_LISTED: usize = 20;
    let mut msg = format!("no such path: {}", path.display());
    let Some(near) = path.ancestors().skip(1).find(|a| a.is_dir()) else { return msg };
    if !near.starts_with(root) {
        return msg;
    }
    let mut dirs: Vec<String> = fs::read_dir(near)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .collect();
    dirs.sort();
    let more = dirs.len().saturating_sub(MAX_LISTED);
    dirs.truncate(MAX_LISTED);
    msg.push_str(&format!(" — {} exists", near.display()));
    if !dirs.is_empty() {
        msg.push_str(&format!("; its folders: {}", dirs.join(", ")));
        if more > 0 {
            msg.push_str(&format!(" and {more} more"));
        }
    }
    msg
}

pub struct Grep {
    pub root: PathBuf,
    /// The app's own skill folder, searched for a `skills/…` path the
    /// working directory does not have ([`resolve_read`]).
    pub skills: PathBuf,
}

impl Grep {
    pub fn new(root: PathBuf) -> Self { Self { root, skills: sica_core::paths::skills_dir() } }

    /// Look up `skills/…` fallbacks in `dir` instead of the app's folder.
    pub fn with_skills_dir(mut self, dir: PathBuf) -> Self {
        self.skills = dir;
        self
    }
}

#[async_trait]
impl Skill for Grep {
    fn name(&self) -> &str { GREP_NAME }
    fn description(&self) -> &str { GREP_DESCRIPTION }
    fn positional_args(&self) -> Vec<String> { vec!["pattern".into(), "path".into()] }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let root = call_root(Some(&self.root), &ctx);
        let pattern = match args.get("pattern").and_then(|v| v.as_str()) {
            Some(p) if !p.is_empty() => p,
            _ => return err("missing or empty `pattern` arg"),
        };
        let path = args
            .get("path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        // `a\|b` is GNU grep's basic syntax for an alternation; in a Rust
        // regex it is a literal `|`. A model that writes it means the
        // alternation (ticket 0e9cd6118320: `fn parse(\|fn arity` was a
        // "bad regex", the bare `(` opening a group), so that reading is
        // tried when the pattern as written does not compile or finds
        // nothing.
        let basic = pattern.contains("\\|").then(|| gnu_basic_to_rust(pattern));
        let re = match (regex::Regex::new(pattern), &basic) {
            (Ok(r), _) => Some(r),
            (Err(_), Some(b)) if regex::Regex::new(b).is_ok() => None,
            (Err(e), _) => return err(&format!("bad regex {pattern:?}: {e}")),
        };
        let (start, _) = match resolve_read(&root, &self.skills, path) {
            Ok(p)  => p,
            Err(e) => return err(&e),
        };
        if !start.exists() {
            return err(&no_such_path(&root, &start));
        }

        let mut hits = match &re {
            Some(re) => grep_walk(&root, &start, re),
            None => GrepHits::default(),
        };
        let mut note = String::new();
        if hits.rows.is_empty() {
            if let Some(b) = basic.as_deref().and_then(|b| regex::Regex::new(b).ok()) {
                let again = grep_walk(&root, &start, &b);
                if !again.rows.is_empty() || re.is_none() {
                    hits = again;
                    note = format!(
                        "[read as GNU grep basic syntax, where `\\|` is an alternation: \
                         {:?} — this tool takes Rust regex syntax, `a|b`]\n",
                        b.as_str()
                    );
                }
            }
        }
        let GrepHits { rows, overflow, total, capped } = hits;

        if rows.is_empty() {
            return SkillOutcome {
                ok: true,
                summary: format!(
                    "{note}no matches for {pattern:?} under {}",
                    display_relative(&root, &start)
                ),
            };
        }
        let mut out = note;
        out.push_str(&rows.join("\n"));
        if capped {
            // The rest is not lost: every match goes to the spill seam
            // (guide §6.9) and the marker names the file.
            let spilled = ctx.sub.spill_label.as_deref().and_then(|label| {
                crate::spill::write(
                    &sica_core::paths::spill_dir(),
                    label,
                    GREP_NAME,
                    ctx.sub.parent_id.unwrap_or(0),
                    &overflow.join("\n"),
                )
                .ok()
            });
            match spilled {
                Some(path) => out.push_str(&format!(
                    "\n[{total} matches total — showing the first {MAX_GREP_MATCHES}; \
                     all of them are in {} — read-file it, or narrow the pattern]",
                    path.display()
                )),
                None => out.push_str(&format!(
                    "\n[{total} matches total — showing the first {MAX_GREP_MATCHES}; \
                     narrow the pattern or the path]"
                )),
            }
        }
        SkillOutcome { ok: true, summary: out }
    }
}

/// Ask the human a question and wait for the answer (Wave 3, guide
/// §10.1). The model asks; the tool blocks until the FE answers, and the
/// answer returns as an ordinary tool result so no loop mechanics change.
/// A runtime-owned child (teammate) never sees this skill — it must put
/// the unresolved question in its final report instead.
///
/// `options` is an optional JSON array of suggested answers shown as
/// buttons; the human may always answer in free text. `detail` is the body
/// under the headline — the context the person needs before choosing — and
/// `multi=true` makes the options checkboxes, so several can be picked at
/// once. Whatever the shape, the answer comes back as one string.
pub struct AskUser;

#[async_trait]
impl Skill for AskUser {
    fn name(&self) -> &str {
        crate::control::ASK_USER_NAME
    }
    fn description(&self) -> &str {
        "Ask the user a question and wait for their answer. Use when blocked on a human decision — never guess. Optional named args: detail (context shown under the question), options (a JSON array of suggested answers), multi (`true` lets the user pick several options)."
    }
    fn positional_args(&self) -> Vec<String> {
        vec!["question".into()]
    }
    fn optional_args(&self) -> Vec<String> {
        vec!["detail".into(), "options".into(), "multi".into()]
    }
    fn prompt_guidance(&self) -> Option<&'static str> {
        Some("When blocked on a decision only the user can make, ask-user with a precise question instead of guessing.")
    }
    fn timeout(&self) -> Duration {
        // Covers the broker's question wait with room to spare.
        Duration::from_secs(15 * 60)
    }
    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let question = match args.get("question").and_then(|v| v.as_str()) {
            Some(q) if !q.trim().is_empty() => q.trim().to_string(),
            _ => return err("missing or empty `question` arg"),
        };
        // The schema declares `options` a string, but native models often
        // send the real array — `array_arg` takes either shape.
        let options: Vec<String> = args
            .get("options")
            .and_then(crate::control::array_arg)
            .map(|vs| {
                vs.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .take(8)
                    .collect()
            })
            .unwrap_or_default();
        let detail = args
            .get("detail")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        // Checkboxes over one option are just a radio with extra steps, so
        // the flag only means anything once there are options to combine.
        let multi = crate::control::flag_arg(args.get("multi")) && options.len() > 1;
        let (Some(brokers), Some(session_id)) = (ctx.sub.brokers.clone(), ctx.sub.session_id)
        else {
            return err("cannot ask the user from this context (no broker) — \
                         include the unresolved question in your final report instead");
        };
        match brokers
            .ask_question(
                &ctx.sub.events,
                session_id,
                &question,
                detail.as_deref(),
                &options,
                multi,
                ctx.sub.cancel.clone(),
            )
            .await
        {
            Some(answer) if !answer.trim().is_empty() => SkillOutcome {
                ok: true,
                summary: format!("User answered: {}", answer.trim()),
            },
            _ => err("no answer — the question timed out or the turn was interrupted"),
        }
    }
}

/// Display a path relative to the working directory when it is under it —
/// relative paths are what the model should hand back to other skills.
fn display_relative(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .map(|r| r.display().to_string())
        .unwrap_or_else(|_| p.display().to_string())
}

/// Drop `skills/<name>.md` for each built-in skill if absent — the loader
/// reads them on startup so the LLM sees the contract alongside any user-
/// authored skills. Never clobbers a file the user already edited.
///
/// `agent-team` is deliberately **not** seeded here: its doc file doubles as
/// the on/off switch for the feature (see `team::AGENT_TEAM_SEED_MD` and the
/// registration in `backend::main`), so seeding it would turn the feature on
/// for everyone on first run.
pub fn seed_defaults(skills_dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(skills_dir)?;
    for (name, body) in [
        (RUN_CLI_NAME,    RUN_CLI_SEED_MD),
        (RUN_PWSH_NAME,   RUN_PWSH_SEED_MD),
        (READ_FILE_NAME,  READ_FILE_SEED_MD),
        (WRITE_FILE_NAME, WRITE_FILE_SEED_MD),
        (EDIT_FILE_NAME,  EDIT_FILE_SEED_MD),
        (GLOB_NAME,       GLOB_SEED_MD),
        (GREP_NAME,       GREP_SEED_MD),
        (crate::web::WEB_FETCH_NAME,  crate::web::WEB_FETCH_SEED_MD),
        (crate::web::WEB_SEARCH_NAME, crate::web::WEB_SEARCH_SEED_MD),
    ] {
        let path = skills_dir.join(format!("{name}.md"));
        if !path.exists() {
            fs::write(&path, body)?;
        }
    }
    Ok(())
}

/// Directory a call resolves relative paths against.
///
/// The session's own working directory wins (guide §3.9); `fallback` — the
/// root the skill was registered with — is what a call outside any session
/// gets, and `None` falls back to the process default. The registry is built
/// once at startup and shared by every session, so a skill that trusted only
/// its construction-time root would send every session to the same folder.
pub(crate) fn call_root(fallback: Option<&Path>, ctx: &SkillContext) -> PathBuf {
    ctx.cwd().unwrap_or_else(|| {
        fallback.map(Path::to_path_buf).unwrap_or_else(sica_core::paths::working_dir)
    })
}

/// `path` with the control characters an escape decoder made of it put
/// back. A call's later arguments have `\n`, `\t` and `\r` decoded, so a
/// Windows path written with single backslashes as `write-file`'s first
/// argument lost one: `…\Wildcards\transform.ps1` became `…\Wildcards`,
/// a TAB, `ransform.ps1` (os error 123). No path means a control
/// character, so each is read back as the escape it was decoded from.
pub(crate) fn restore_path_escapes(path: &str) -> std::borrow::Cow<'_, str> {
    if !path.contains(['\t', '\n', '\r']) {
        return std::borrow::Cow::Borrowed(path);
    }
    std::borrow::Cow::Owned(path.replace('\t', "\\t").replace('\n', "\\n").replace('\r', "\\r"))
}

pub(crate) fn resolve(root: &Path, path: &str) -> Result<PathBuf, String> {
    let path = &*restore_path_escapes(path);
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return Ok(candidate.to_path_buf());
    }
    // Walk components to ensure `..` doesn't pop above the root.
    let mut depth: i32 = 0;
    for c in candidate.components() {
        use std::path::Component::*;
        match c {
            Normal(_) => depth += 1,
            ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(format!("path {path:?} escapes workspace via `..`"));
                }
            }
            _ => {}
        }
    }
    Ok(root.join(candidate))
}

/// First segment of the path every prompt gives for a skill's contract —
/// `read-file 'skills/<name>.md'` in `memory.md`, the `read-file` doc and
/// the idealist's tickets.
const SKILL_DOCS_DIR: &str = "skills";

/// Where a *read* of `path` lands, and whether that is the app's own skill
/// doc rather than a file in the working directory.
///
/// The working directory first, as for any call. A relative `skills/…`
/// path with nothing there is then looked up in the app's `skills/` folder:
/// the prompt says a skill's contract is at `skills/<name>.md`, which is
/// only true of the app's folder, and since sessions got folders of their
/// own (guide §3.9) the working directory is usually a project elsewhere —
/// a session opened on one could not open a single contract (`sessions/96`).
/// Reads only: a write to `skills/…` still lands in the working directory,
/// where the permission policy checks it.
pub(crate) fn resolve_read(root: &Path, skills: &Path, path: &str) -> Result<(PathBuf, bool), String> {
    let resolved = resolve(root, path)?;
    if !resolved.exists() {
        if let Some(doc) = skill_doc_path(skills, path) {
            return Ok((doc, true));
        }
    }
    Ok((resolved, false))
}

/// `path` inside the app's `skills` folder, when it is a relative
/// `skills/…` path naming something there. Every segment after the first
/// has to be a plain name, so `skills/../sica-settings/.env` is not a way
/// out of the folder.
fn skill_doc_path(skills: &Path, path: &str) -> Option<PathBuf> {
    use std::path::Component;
    let mut parts = Path::new(path).components().filter(|c| !matches!(c, Component::CurDir));
    match parts.next() {
        Some(Component::Normal(first))
            if first.to_str().is_some_and(|f| f.eq_ignore_ascii_case(SKILL_DOCS_DIR)) => {}
        _ => return None,
    }
    let mut doc = skills.to_path_buf();
    for part in parts {
        match part {
            Component::Normal(name) => doc.push(name),
            _ => return None,
        }
    }
    doc.exists().then_some(doc)
}

/// Whether a glob pattern is after the skill docs: its first segment is
/// `skills`.
fn names_skill_docs(pattern: &str) -> bool {
    let p = pattern.trim_start_matches("./").trim_start_matches('/');
    p.split(['/', '\\']).next().is_some_and(|s| s.eq_ignore_ascii_case(SKILL_DOCS_DIR))
}

/// Cap one output stream at `limit` bytes, keeping the head. The omission
/// notice uses the shared `retain` wording so the model reads the same
/// sentence here as on a spill digest or a pruned result.
/// Cap one shell stream at `limits::command_output`. In a session the full stream is
/// spilled first, so the marker names a file to `read-file`; outside one
/// (tests, the catalogue probe) it is plain truncation.
fn cap_stream(s: &mut String, stream: &str, exe: &str, ctx: &SkillContext) {
    let cap = crate::limits::get().command_output();
    if s.len() <= cap {
        return;
    }
    if let Some(label) = ctx.sub.spill_label.as_deref() {
        let skill = format!("{exe}-{stream}");
        let id = ctx.sub.parent_id.unwrap_or(0);
        if let Ok(path) = crate::spill::write(&sica_core::paths::spill_dir(), label, &skill, id, s) {
            let window = sica_core::retain::head_only(s, cap);
            let marker = sica_core::retain::notice(
                window.omitted,
                &format!(
                    "full {stream} ({} bytes) saved to {}; use read-file '{}' to inspect it",
                    s.len(),
                    path.display(),
                    path.display()
                ),
            );
            *s = window.render(&marker);
            return;
        }
    }
    truncate(s, cap);
}

fn truncate(s: &mut String, limit: usize) {
    let window = sica_core::retain::head_only(s, limit);
    if window.omitted != sica_core::retain::Omitted::None {
        let marker = sica_core::retain::notice(
            window.omitted,
            "the stream was capped; narrow the command or redirect to a file",
        );
        *s = window.render(&marker);
    }
}

fn err(msg: &str) -> SkillOutcome {
    SkillOutcome { ok: false, summary: msg.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tempdir() -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "sica-builtins-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn ctx() -> SkillContext {
        let sink: std::sync::Arc<dyn crate::agent::EventSink> =
            std::sync::Arc::new(NullSink);
        SkillContext { sub: crate::ToolSubAgent::root(sink) }
    }

    struct NullSink;
    impl crate::agent::EventSink for NullSink {
        fn emit(&self, _ev: protocol::Event) {}
    }

    /// Plan 1.7, pinned because dsh lost the same sentence once to an
    /// unrelated prompt change: the read tool names the shell commands it
    /// replaces, in its catalogue line and in both copies of its doc.
    #[test]
    fn read_file_says_to_use_it_instead_of_the_shell() {
        for text in [READ_FILE_DESCRIPTION, READ_FILE_SEED_MD] {
            for name in ["Get-Content", "type", "cat", "sed", "head", "tail"] {
                assert!(text.contains(name), "{name} missing from: {text}");
            }
        }
        let doc = include_str!("../../../skills/read-file.md");
        assert!(doc.contains("not shell commands such as `Get-Content`"), "{doc}");
    }

    #[test]
    fn resolve_blocks_parent_traversal() {
        let root = PathBuf::from("/work");
        assert!(resolve(&root, "../../etc/passwd").is_err());
        assert!(resolve(&root, "a/../b").is_ok());
        assert!(resolve(&root, "a/../../b").is_err());
    }

    #[tokio::test]
    async fn read_write_roundtrip() {
        let dir = tempdir();
        let w = WriteFile::new(dir.clone());
        let r = ReadFile::new(dir.clone());

        let out = w.run(json!({ "path": "hello.txt", "content": "hi" }), ctx()).await;
        assert!(out.ok, "write failed: {}", out.summary);

        let out = r.run(json!({ "path": "hello.txt" }), ctx()).await;
        assert!(out.ok);
        assert_eq!(out.summary, "    1\thi");
    }

    #[tokio::test]
    async fn read_numbers_lines_and_slices_ranges() {
        let dir = tempdir();
        std::fs::write(dir.join("f.txt"), "a\nb\nc\nd\ne").unwrap();
        let r = ReadFile::new(dir.clone());
        let out = r.run(json!({ "path": "f.txt", "start": "2", "end": "4" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(out.summary, "[lines 2-4 of 5]\n    2\tb\n    3\tc\n    4\td");
        // Clamps rather than erroring.
        let out = r.run(json!({ "path": "f.txt", "start": 4, "end": 99 }), ctx()).await;
        assert!(out.summary.ends_with("    5\te"), "{}", out.summary);
        // Past-the-end is reported, not silent.
        let out = r.run(json!({ "path": "f.txt", "start": 9, "end": 12 }), ctx()).await;
        assert!(out.summary.contains("past the end"), "{}", out.summary);
    }

    #[tokio::test]
    async fn write_appends() {
        let dir = tempdir();
        let w = WriteFile::new(dir.clone());
        w.run(json!({ "path": "log.txt", "content": "a" }), ctx()).await;
        w.run(json!({ "path": "log.txt", "content": "b", "append": true }), ctx()).await;
        let text = std::fs::read_to_string(dir.join("log.txt")).unwrap();
        assert_eq!(text, "ab");
    }

    /// `'append=true'` from the text protocol arrives as a string.
    #[tokio::test]
    async fn write_appends_on_a_text_protocol_flag() {
        let dir = tempdir();
        let w = WriteFile::new(dir.clone());
        w.run(json!({ "path": "log.txt", "content": "a" }), ctx()).await;
        let out = w.run(json!({ "path": "log.txt", "content": "b", "append": "true" }), ctx()).await;
        assert!(out.summary.starts_with("appended 1 bytes"), "{}", out.summary);
        assert_eq!(std::fs::read_to_string(dir.join("log.txt")).unwrap(), "ab");
        assert_eq!(WriteFile::new(dir).optional_args(), vec!["append".to_string()]);
    }

    /// `sessions/102`: part two of a file written in parts, sent without
    /// `append`, replaced part one under a plain "wrote N bytes".
    #[tokio::test]
    async fn an_overwrite_says_what_it_replaced() {
        let dir = tempdir();
        let w = WriteFile::new(dir.clone());
        let out = w.run(json!({ "path": "p.txt", "content": "part one\n" }), ctx()).await;
        assert!(!out.summary.contains("replaced"), "a new file replaces nothing: {}", out.summary);
        let out = w.run(json!({ "path": "p.txt", "content": "part two\n" }), ctx()).await;
        assert!(out.ok);
        assert!(out.summary.contains("replaced the 9 bytes it held"), "{}", out.summary);
        assert!(out.summary.contains("'append=true'"), "{}", out.summary);
        let out = w.run(json!({ "path": "p.txt", "content": "three", "append": "true" }), ctx()).await;
        assert!(!out.summary.contains("replaced"), "{}", out.summary);
    }

    /// `sessions/123`: three appended parts each landed on the last line of
    /// the part before. The write that leaves a line open says so, and so
    /// does the append that continues one.
    #[tokio::test]
    async fn a_part_that_joins_the_last_line_says_so() {
        let dir = tempdir();
        let w = WriteFile::new(dir.clone());
        let out = w.run(json!({ "path": "p.txt", "content": "one\ntwo" }), ctx()).await;
        assert!(out.summary.contains("ends without a line break"), "{}", out.summary);
        let out = w.run(json!({ "path": "p.txt", "content": "three\nfour\n", "append": true }), ctx()).await;
        assert!(out.ok);
        assert!(out.summary.contains("continues its last line"), "{}", out.summary);
        assert_eq!(std::fs::read_to_string(dir.join("p.txt")).unwrap(), "one\ntwothree\nfour\n");
        // Parts that end their lines, a part that opens with one, a single
        // word and a new file have nothing to report.
        for (content, append) in
            [("five\n", true), ("six", true), ("seven", true), ("\neight\n", true), ("a\nb\n", false), ("word", false)]
        {
            let out = w.run(json!({ "path": "p.txt", "content": content, "append": append }), ctx()).await;
            if content == "seven" {
                assert!(out.summary.contains("continues its last line"), "{}", out.summary);
            } else {
                assert!(!out.summary.contains("line break"), "{content:?}: {}", out.summary);
            }
        }
        let out = w.run(json!({ "path": "new.txt", "content": "x\n", "append": true }), ctx()).await;
        assert!(!out.summary.contains("line break"), "{}", out.summary);
    }

    /// `sessions/123`, `sessions/124`: a plain read is the file itself,
    /// whole — and one too long for a call is mapped before it is read.
    #[tokio::test]
    async fn a_file_too_long_for_one_read_is_mapped_first() {
        let dir = tempdir();
        let r = ReadFile::new(dir.clone());
        assert_eq!(r.optional_args(), vec!["start".to_string(), "end".to_string(), "full".to_string()]);

        // 40 KB of text fits one call: every line comes back, as written.
        let body: String = (1..=400).map(|i| format!("line {i} {}\n", "y".repeat(90))).collect();
        std::fs::write(dir.join("fits.txt"), &body).unwrap();
        let out = r.run(json!({ "path": "fits.txt" }), ctx()).await;
        assert!(out.summary.starts_with("    1\tline 1 y"), "{}", &out.summary[..40]);
        assert_eq!(out.summary.lines().count(), 400);
        assert!(out.summary.ends_with(&format!("  400\tline 400 {}", "y".repeat(90))));

        // A long markdown file: its headings are the outline.
        let mut doc = String::new();
        for s in 1..=30 {
            doc.push_str(&format!("## Section {s}\n\n"));
            for _ in 0..12 {
                doc.push_str(&format!("{}\n", "prose ".repeat(40)));
            }
        }
        std::fs::write(dir.join("doc.md"), &doc).unwrap();
        let out = r.run(json!({ "path": "doc.md" }), ctx()).await;
        assert!(out.ok);
        assert!(out.summary.starts_with(READ_FILE_MAP_MARK), "{}", &out.summary[..80]);
        assert!(out.summary.len() < 6_000, "{}", out.summary.len());
        assert!(out.summary.contains("doc.md has 420 lines"), "{}", out.summary);
        assert!(out.summary.contains("not its text"), "{}", out.summary);
        assert!(out.summary.contains("headings and definitions"), "{}", out.summary);
        assert!(out.summary.contains("    1\t## Section 1\n"), "{}", out.summary);
        assert!(out.summary.contains("  407\t## Section 30\n"), "{}", out.summary);
        assert!(out.summary.contains("grep '<regex>' 'doc.md'"), "{}", out.summary);
        assert!(out.summary.ends_with("then follow the line each call ends with"), "{}", out.summary);
        // The range it offers is one that fits a call, whole.
        let end: usize = out.summary.split("'end=").nth(1).unwrap().split('\'').next().unwrap().parse().unwrap();
        let part = r.run(json!({ "path": "doc.md", "start": 1, "end": end }), ctx()).await;
        assert!(!part.summary.contains(READ_FILE_CAP_MARK), "{end}");
        assert!(part.summary.len() <= READ_FILE_MAX_BYTES + 64, "{}", part.summary.len());
        assert!(part.summary.lines().last().unwrap().starts_with(&format!("{end:>5}\t")));

        // No landmarks: a sample of lines, first and last included, cut short.
        let flat: String = (1..=200).map(|i| format!("row {i} {}\n", "z".repeat(400))).collect();
        std::fs::write(dir.join("flat.txt"), &flat).unwrap();
        let out = r.run(json!({ "path": "flat.txt" }), ctx()).await;
        assert!(out.summary.contains("a sample of its lines"), "{}", out.summary);
        assert!(out.summary.contains("    1\trow 1 z") && out.summary.contains("  200\trow 200 z"), "{}", out.summary);
        assert!(out.summary.contains("…\n"), "{}", out.summary);

        // One line longer than a call cannot be read by range.
        std::fs::write(dir.join("one.json"), "y".repeat(100_000)).unwrap();
        let out = r.run(json!({ "path": "one.json" }), ctx()).await;
        assert!(out.summary.contains("line 1 alone is longer than one call"), "{}", out.summary);
        assert!(out.summary.contains("longest line: 100000 bytes (line 1)"), "{}", out.summary);
    }

    /// `sessions/95`: a 325 KB file came back whole and overflowed the
    /// window. A read over the cap stops at a line boundary and names the
    /// call that reads on.
    #[tokio::test]
    async fn a_long_read_stops_at_the_cap_and_says_how_to_read_on() {
        let dir = tempdir();
        let line = "x".repeat(2_600);
        let body: String = (0..124).map(|_| format!("{line}\n")).collect();
        std::fs::write(dir.join("wk.txt"), &body).unwrap();
        let r = ReadFile::new(dir.clone());
        let out = r.run(json!({ "path": "wk.txt", "full": "true" }), ctx()).await;
        assert!(out.ok);
        assert!(out.summary.len() <= READ_FILE_MAX_BYTES + 512, "{}", out.summary.len());
        // Each numbered row is 2 607 bytes: 18 fit in 48 KB.
        assert!(out.summary.starts_with("[lines 1-18 of 124]\n    1\t"), "{}", &out.summary[..40]);
        let last = out.summary.lines().last().unwrap();
        assert!(last.starts_with(READ_FILE_CAP_MARK), "{last}");
        assert!(last.contains("read-file 'wk.txt' 'start=19' 'end=36'"), "{last}");
        // Reading on picks up exactly where it stopped.
        let out = r.run(json!({ "path": "wk.txt", "start": "19", "end": "36" }), ctx()).await;
        assert!(out.summary.starts_with("[lines 19-36 of 124]"), "{}", &out.summary[..40]);
        assert!(out.summary.lines().last().unwrap().starts_with("   36\t"));
        // One line longer than the cap is shown up to the cap, and says so.
        std::fs::write(dir.join("one.json"), "y".repeat(100_000)).unwrap();
        let out = r.run(json!({ "path": "one.json", "full": true }), ctx()).await;
        assert!(out.summary.len() <= READ_FILE_MAX_BYTES + 512, "{}", out.summary.len());
        assert!(out.summary.contains("line 1 is 100000 bytes long"), "{}", out.summary.lines().last().unwrap());
    }

    /// An inverted range used to slice `lines[start..end]` backwards and
    /// panic the turn.
    #[tokio::test]
    async fn an_inverted_range_is_reported_not_a_panic() {
        let dir = tempdir();
        std::fs::write(dir.join("f.txt"), "a\nb\nc\nd\ne").unwrap();
        let r = ReadFile::new(dir);
        let out = r.run(json!({ "path": "f.txt", "start": 5, "end": 2 }), ctx()).await;
        assert!(out.summary.contains("range is empty"), "{}", out.summary);
    }

    #[tokio::test]
    async fn read_missing_file_fails_cleanly() {
        let dir = tempdir();
        let r = ReadFile::new(dir);
        let out = r.run(json!({ "path": "nope.txt" }), ctx()).await;
        assert!(!out.ok);
        assert!(out.summary.starts_with("no such file: "), "{}", out.summary);
        assert!(out.summary.contains("glob"), "{}", out.summary);
    }

    /// An app folder holding one skill doc, and an empty project folder
    /// beside it: a session opened on a project elsewhere (§3.9).
    fn app_and_project() -> (PathBuf, PathBuf) {
        let base = tempdir();
        let skills = base.join("app").join("skills");
        let work = base.join("project");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(skills.join("agent-team.md"), "---\nname: agent-team\n---\nTEAM CONTRACT\n").unwrap();
        std::fs::write(base.join("app").join("secret.txt"), "SECRET").unwrap();
        (skills, work)
    }

    /// `sessions/96`: the prompt says a skill's contract is at
    /// `skills/<name>.md`, and a session working in another folder got
    /// `no such file` for every one of them.
    #[tokio::test]
    async fn a_skill_doc_opens_from_any_working_directory() {
        let (skills, work) = app_and_project();
        let r = ReadFile::new(work.clone()).with_skills_dir(skills.clone());
        let out = r.run(json!({ "path": "skills/agent-team.md" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("TEAM CONTRACT"), "{}", out.summary);
        // It says where the file really is.
        let first = out.summary.lines().next().unwrap();
        assert!(first.starts_with("[read from the app's skill folder: "), "{first}");
        assert!(first.contains(&skills.join("agent-team.md").display().to_string()), "{first}");

        // A project's own `skills/` file of that name is the one it means.
        std::fs::create_dir_all(work.join("skills")).unwrap();
        std::fs::write(work.join("skills").join("agent-team.md"), "PROJECT COPY").unwrap();
        let out = r.run(json!({ "path": "skills/agent-team.md" }), ctx()).await;
        assert_eq!(out.summary, "    1\tPROJECT COPY");

        // Neither has it: the error names the working directory — not the
        // "workspace root" it used to, which is the app's folder.
        let out = r.run(json!({ "path": "skills/nope.md" }), ctx()).await;
        assert!(!out.ok);
        assert!(out.summary.starts_with("no such file: "), "{}", out.summary);
        assert!(out.summary.contains("working directory"), "{}", out.summary);
    }

    /// Only a plain `skills/<name>` reaches the fallback: a `..` must not
    /// make it a way into the rest of the app's folder.
    #[test]
    fn the_skill_doc_fallback_stays_inside_the_folder() {
        let (skills, _work) = app_and_project();
        let doc = skills.join("agent-team.md");
        assert_eq!(skill_doc_path(&skills, "skills/agent-team.md"), Some(doc.clone()));
        assert_eq!(skill_doc_path(&skills, "./skills/agent-team.md"), Some(doc.clone()));
        assert_eq!(skill_doc_path(&skills, "Skills/agent-team.md"), Some(doc.clone()));
        assert_eq!(skill_doc_path(&skills, "skills/../secret.txt"), None);
        assert_eq!(skill_doc_path(&skills, "skills/missing.md"), None);
        assert_eq!(skill_doc_path(&skills, "docs/agent-team.md"), None);
        assert_eq!(skill_doc_path(&skills, &doc.display().to_string()), None);
    }

    /// `glob 'skills/*.md'` was the model's next move in `sessions/96`, and
    /// it matched nothing for the same reason; `grep` follows `read-file`.
    #[tokio::test]
    async fn a_skills_glob_or_grep_falls_back_to_the_app_folder() {
        let (skills, work) = app_and_project();
        let g = Glob::new(work.clone()).with_skills_dir(skills.clone());
        let out = g.run(json!({ "pattern": "skills/*.md" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert!(
            out.summary.starts_with("[nothing in the working directory matches"),
            "{}",
            out.summary
        );
        assert!(out.summary.contains(&skills.join("agent-team.md").display().to_string()), "{}", out.summary);
        // Any other pattern is the working directory's business alone.
        let out = g.run(json!({ "pattern": "**/*.md" }), ctx()).await;
        assert!(out.summary.contains("no files match"), "{}", out.summary);

        let gr = Grep::new(work).with_skills_dir(skills);
        let out = gr.run(json!({ "pattern": "TEAM", "path": "skills" }), ctx()).await;
        assert!(out.summary.contains("TEAM CONTRACT"), "{}", out.summary);
    }

    #[tokio::test]
    async fn edit_missing_file_points_at_write_file() {
        let dir = tempdir();
        let e = EditFile::new(dir);
        let out = e.run(json!({ "path": "nope.txt", "old": "a", "new": "b" }), ctx()).await;
        assert!(!out.ok);
        assert!(out.summary.starts_with("no such file: "), "{}", out.summary);
        assert!(out.summary.contains("write-file"), "{}", out.summary);
    }

    #[tokio::test]
    async fn edit_replaces_exactly_once() {
        let dir = tempdir();
        std::fs::write(dir.join("f.txt"), "one\ntwo\nthree\n").unwrap();
        let e = EditFile::new(dir.clone());
        let out = e.run(
            json!({ "path": "f.txt", "old": "two", "new": "TWO" }),
            ctx(),
        ).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "one\nTWO\nthree\n");
        assert!(out.summary.contains("TWO"), "{}", out.summary);
    }

    #[tokio::test]
    async fn edit_rejects_ambiguous_and_missing_anchors() {
        let dir = tempdir();
        std::fs::write(dir.join("f.txt"), "x\ny\nx\n").unwrap();
        let e = EditFile::new(dir.clone());
        let dup = e.run(json!({ "path": "f.txt", "old": "x", "new": "z" }), ctx()).await;
        assert!(!dup.ok);
        assert!(dup.summary.contains("2 times"), "{}", dup.summary);
        let miss = e.run(json!({ "path": "f.txt", "old": "nope", "new": "z" }), ctx()).await;
        assert!(!miss.ok);
        assert!(miss.summary.contains("not found"), "{}", miss.summary);
        let absent = e.run(json!({ "path": "ghost.txt", "old": "a", "new": "b" }), ctx()).await;
        assert!(!absent.ok);
        assert!(absent.summary.contains("write-file"), "{}", absent.summary);
        // The ambiguous anchor names the other way out, and nothing was written.
        assert!(dup.summary.contains("'replace_all=true'"), "{}", dup.summary);
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "x\ny\nx\n");
    }

    /// The sources here are CRLF and a model writes `\n`: a multi-line
    /// `old` never matched, and the reply blamed a stale read.
    #[tokio::test]
    async fn edit_matches_across_line_endings_and_keeps_the_files_own() {
        let dir = tempdir();
        let e = EditFile::new(dir.clone());
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();

        // LF `old` and `new` against a CRLF file: it matches, and what goes
        // in is CRLF like the rest.
        std::fs::write(dir.join("crlf.rs"), "fn a() {\r\n    one();\r\n}\r\nfn b() {}\r\n").unwrap();
        let out = e
            .run(
                json!({ "path": "crlf.rs", "old": "fn a() {\n    one();\n}", "new": "fn a() {\n    one();\n    two();\n}" }),
                ctx(),
            )
            .await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(read("crlf.rs"), "fn a() {\r\n    one();\r\n    two();\r\n}\r\nfn b() {}\r\n");
        assert!(out.summary.contains("    3\t    two();"), "{}", out.summary);

        // A one-line `old` has no line break of its own to copy, so a
        // multi-line `new` takes the file's.
        let out = e.run(json!({ "path": "crlf.rs", "old": "fn b() {}", "new": "fn b() {\n}" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert!(read("crlf.rs").ends_with("}\r\nfn b() {\r\n}\r\n"), "{:?}", read("crlf.rs"));

        // CRLF `old` (copied from somewhere else) against an LF file.
        std::fs::write(dir.join("lf.rs"), "a\nb\nc\n").unwrap();
        let out = e.run(json!({ "path": "lf.rs", "old": "a\r\nb", "new": "A\r\nB" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(read("lf.rs"), "A\nB\nc\n");

        // A file with both: only the matched lines change, and each
        // replacement follows the lines it replaces.
        std::fs::write(dir.join("mixed.txt"), "one\r\ntwo\r\nthree\nfour\nfive\r\n").unwrap();
        let out = e.run(json!({ "path": "mixed.txt", "old": "three\nfour\n", "new": "3\n4\n" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(read("mixed.txt"), "one\r\ntwo\r\n3\n4\nfive\r\n");
        let out = e.run(json!({ "path": "mixed.txt", "old": "one\ntwo\n", "new": "1\n2\n" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(read("mixed.txt"), "1\r\n2\r\n3\n4\nfive\r\n");

        // A match that stops at the end of a line leaves its CRLF whole,
        // and one that starts with the line break takes the `\r` with it.
        std::fs::write(dir.join("ends.txt"), "héllo\r\nwörld\r\n").unwrap();
        let out = e.run(json!({ "path": "ends.txt", "old": "héllo", "new": "hi" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(read("ends.txt"), "hi\r\nwörld\r\n");
        let out = e.run(json!({ "path": "ends.txt", "old": "\nwörld", "new": "" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(read("ends.txt"), "hi\r\n");
    }

    #[tokio::test]
    async fn edit_replace_all_replaces_every_occurrence() {
        let dir = tempdir();
        let e = EditFile::new(dir.clone());
        std::fs::write(dir.join("f.rs"), "let old_name = 1;\r\nuse(old_name);\r\nold_name\r\n").unwrap();
        let out = e
            .run(json!({ "path": "f.rs", "old": "old_name", "new": "new_name", "replace_all": "true" }), ctx())
            .await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(
            std::fs::read_to_string(dir.join("f.rs")).unwrap(),
            "let new_name = 1;\r\nuse(new_name);\r\nnew_name\r\n"
        );
        assert!(out.summary.starts_with("replaced all 3 occurrences (8 bytes with 8 bytes each)"), "{}", out.summary);
        // One occurrence reads as an ordinary edit.
        let out = e.run(json!({ "path": "f.rs", "old": "use(", "new": "call(", "replace_all": true }), ctx()).await;
        assert!(out.summary.starts_with("replaced 4 bytes with 5 bytes"), "{}", out.summary);
        // Still an error when the text is not there.
        let out = e.run(json!({ "path": "f.rs", "old": "absent", "new": "x", "replace_all": true }), ctx()).await;
        assert!(!out.ok && out.summary.contains("not found"), "{}", out.summary);
    }

    #[test]
    fn lf_offsets_map_back_to_the_original() {
        let (plain, dropped) = lf_normalised("a\r\nbc\nd\r\n\r\ne");
        assert_eq!(plain, "a\nbc\nd\n\ne");
        assert_eq!(dropped, vec![1, 6, 7]);
        // Before a break that had a `\r`: before the `\r`. After it: after the `\n`.
        assert_eq!(raw_offset(1, &dropped), 1);
        assert_eq!(raw_offset(2, &dropped), 3);
        assert_eq!(raw_offset(5, &dropped), 6);
        assert_eq!(raw_offset(plain.len(), &dropped), "a\r\nbc\nd\r\n\r\ne".len());
        assert_eq!(lf_normalised("no breaks"), ("no breaks".to_string(), vec![]));
    }

    #[tokio::test]
    async fn glob_lists_newest_first_and_caps() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.join("src/b.rs"), "fn b() {}").unwrap();
        std::fs::write(dir.join("README.md"), "# hi").unwrap();
        let g = Glob::new(dir.clone());
        let out = g.run(json!({ "pattern": "src/**/*.rs" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("a.rs") && out.summary.contains("b.rs"), "{}", out.summary);
        assert!(!out.summary.contains("README"), "{}", out.summary);
        let none = g.run(json!({ "pattern": "**/*.zzz" }), ctx()).await;
        assert!(none.summary.contains("no files match"), "{}", none.summary);
        let bad = g.run(json!({ "pattern": "[" }), ctx()).await;
        assert!(!bad.ok, "an invalid glob must be an error");
    }

    #[tokio::test]
    async fn grep_finds_matches_with_locations() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn main() {}\nfn helper() {}\n").unwrap();
        std::fs::write(dir.join("src/b.rs"), "nothing here\n").unwrap();
        let g = Grep::new(dir.clone());
        let out = g.run(json!({ "pattern": "fn \\w+", "path": "src" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("a.rs:1: fn main"), "{}", out.summary);
        assert!(out.summary.contains("a.rs:2: fn helper"), "{}", out.summary);
        assert!(!out.summary.contains("b.rs"), "{}", out.summary);
        let none = g.run(json!({ "pattern": "zebra", "path": "." }), ctx()).await;
        assert!(none.summary.contains("no matches"), "{}", none.summary);
        let bad = g.run(json!({ "pattern": "(", "path": "." }), ctx()).await;
        assert!(!bad.ok);
    }

    /// Ticket 0e9cd6118320: `\|` is GNU grep's basic-syntax alternation.
    /// Written with a bare `(` it does not compile as a Rust regex; without
    /// one it compiles to a literal `|` and finds nothing. Both are read as
    /// the alternation the model meant, and the result says so.
    /// 455d30bafd28: `src` guessed in a workspace that has `crates/`.
    #[tokio::test]
    async fn grep_on_a_missing_path_says_what_is_there() {
        let dir = std::env::temp_dir().join(format!("sica-grep-missing-{}", std::process::id()));
        for d in ["crates", "docs", ".git"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("Cargo.toml"), "x").unwrap();
        let g = Grep::new(dir.clone());
        let out = g
            .run(serde_json::json!({ "pattern": "x", "path": "src/deep" }), ctx())
            .await;
        assert!(!out.ok && out.summary.starts_with("no such path: "), "{}", out.summary);
        assert!(out.summary.ends_with("exists; its folders: crates, docs"), "{}", out.summary);
        // Nothing outside the working directory is listed.
        let outside = no_such_path(&dir.join("crates"), &dir.join("nope"));
        assert!(!outside.contains("folders"), "{outside}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_reads_gnu_basic_alternation() {
        let dir = tempdir();
        std::fs::write(
            dir.join("p.rs"),
            "fn parse(s: &str) {}\nfn arity(n: &str) {}\nfn other() {}\nlet t = \"a|b\";\n",
        )
        .unwrap();
        let g = Grep::new(dir.clone());
        let out = g.run(json!({ "pattern": "fn parse(\\|fn arity(", "path": "p.rs" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("p.rs:1: fn parse"), "{}", out.summary);
        assert!(out.summary.contains("p.rs:2: fn arity"), "{}", out.summary);
        assert!(!out.summary.contains("fn other"), "{}", out.summary);
        assert!(out.summary.contains("GNU grep basic syntax"), "{}", out.summary);

        let out = g.run(json!({ "pattern": "fn parse\\|fn arity", "path": "p.rs" }), ctx()).await;
        assert!(out.summary.contains("p.rs:2: fn arity"), "{}", out.summary);

        // A literal `|` that matches as written stays a literal.
        let out = g.run(json!({ "pattern": "a\\|b", "path": "p.rs" }), ctx()).await;
        assert!(out.summary.contains("p.rs:4:"), "{}", out.summary);
        assert!(!out.summary.contains("GNU"), "{}", out.summary);

        assert_eq!(gnu_basic_to_rust(r"\(a\|b\)+\s"), r"(a|b)\+\s");
    }

    #[tokio::test]
    async fn cli_echoes() {
        let out = RunCli(None).run(
            json!({ "command": if cfg!(windows) { "echo hi" } else { "echo hi" } }),
            ctx(),
        ).await;
        assert!(out.ok, "cli failed: {}", out.summary);
        assert!(out.summary.contains("hi"));
        assert!(out.summary.starts_with("exit=0"));
    }

    #[tokio::test]
    async fn cli_sees_session_id_when_labelled() {
        let sink: std::sync::Arc<dyn crate::agent::EventSink> = std::sync::Arc::new(NullSink);
        let ctx = SkillContext { sub: crate::ToolSubAgent::root(sink).with_spill_label("77") };
        let command = if cfg!(windows) { "echo %SICA_SESSION_ID%" } else { "echo $SICA_SESSION_ID" };
        let out = RunCli(None).run(json!({ "command": command }), ctx).await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("77"), "{}", out.summary);
    }

    #[test]
    fn truncate_caps_with_shared_notice() {
        let mut s = "x".repeat(100);
        truncate(&mut s, 100);
        assert_eq!(s.len(), 100, "at the limit nothing changes");
        let mut s = "x".repeat(150);
        truncate(&mut s, 100);
        assert!(s.starts_with(&"x".repeat(100)));
        assert!(s.contains("[… 50 bytes omitted; the stream was capped"), "{s}");
    }

    #[test]
    fn seed_defaults_writes_files_once() {
        let dir = tempdir();
        seed_defaults(&dir).unwrap();
        for name in [
            RUN_CLI_NAME, RUN_PWSH_NAME, READ_FILE_NAME, WRITE_FILE_NAME,
            EDIT_FILE_NAME, GLOB_NAME, GREP_NAME,
            crate::web::WEB_FETCH_NAME, crate::web::WEB_SEARCH_NAME,
        ] {
            let p = dir.join(format!("{name}.md"));
            assert!(p.exists(), "expected {}", p.display());
        }
        // `agent-team` is opt-in — seeding its doc would silently enable it.
        assert!(
            !dir.join(format!("{}.md", crate::team::AGENT_TEAM_NAME)).exists(),
            "agent-team.md must not be seeded"
        );
        // Tamper, re-seed: file must not be clobbered.
        let path = dir.join(format!("{RUN_CLI_NAME}.md"));
        std::fs::write(&path, "edited").unwrap();
        seed_defaults(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
    }

    #[test]
    fn background_is_recognised_from_both_call_shapes() {
        // Native calls send a JSON bool; the text protocol sends a string.
        assert!(wants_background(&json!({ "background": true })));
        assert!(wants_background(&json!({ "background": "true" })));
        assert!(wants_background(&json!({ "background": "YES" })));
        // Anything else runs in the foreground — the safe misreading, since
        // the caller still gets its output.
        assert!(!wants_background(&json!({ "background": "later" })));
        assert!(!wants_background(&json!({ "background": false })));
        assert!(!wants_background(&json!({})));
    }

    #[tokio::test]
    async fn background_without_a_registry_fails_instead_of_running_in_the_foreground() {
        // Falling back would run a command the caller expected to outlive
        // the 30 s foreground cap, and time it out.
        let out = RunCli(None)
            .run(json!({ "command": "echo hi", "background": true }), ctx())
            .await;
        assert!(!out.ok);
        assert!(out.summary.contains("not available"), "{}", out.summary);
    }

    #[tokio::test]
    async fn a_background_shell_call_returns_a_job_id_and_keeps_running() {
        let jobs = std::sync::Arc::new(crate::jobs::JobRegistry::new());
        let mut c = ctx();
        c.sub.session_id = Some(7);
        let out = RunCli(Some(jobs.clone()))
            .run(json!({ "command": "echo hi", "background": "true" }), c)
            .await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("cli-1"), "{}", out.summary);
        assert!(out.summary.contains(crate::jobs::JOB_OUTPUT_NAME));
        assert_eq!(jobs.list(7).len(), 1);
        jobs.clear(7);
    }

    // --- Regression tests for the idealist tickets of 2026-11-03 ---------

    /// d2c6930a8645: `write-file`'s path is its first of two arguments, so
    /// the call parser decodes escapes in it, and a single-backslash
    /// Windows path lost its `\t` to a TAB.
    #[test]
    fn a_decoded_escape_in_a_path_is_read_back() {
        // The decoder has since learned to leave a drive path alone
        // (801368d6d801); a relative one still reaches it as a TAB.
        let call = crate::parse_tool_call::extract(
            r"write-file 'C:\\work\\Wildcards\transform.ps1' 'x' > write it",
        )
        .unwrap();
        assert_eq!(call.raw_args[0], r"C:\work\Wildcards\transform.ps1");
        let call = crate::parse_tool_call::extract(
            r"write-file 'work\\Wildcards\transform.ps1' 'x' > write it",
        )
        .unwrap();
        assert!(call.raw_args[0].contains('\t'), "the decoder still makes a TAB of it");
        assert_eq!(restore_path_escapes(&call.raw_args[0]), r"work\Wildcards\transform.ps1");
        assert_eq!(restore_path_escapes("a\nb\rc"), r"a\nb\rc");
        assert!(matches!(restore_path_escapes("plain/path.txt"), std::borrow::Cow::Borrowed(_)));
        let root = PathBuf::from("/work");
        assert_eq!(resolve(&root, "dir\tfile").unwrap(), root.join(r"dir\tfile"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn write_file_lands_where_a_tab_mangled_path_meant() {
        let dir = tempdir();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let w = WriteFile::new(dir.clone());
        let mangled = format!("{}\\sub\transform.txt", dir.display());
        let out = w.run(json!({ "path": mangled, "content": "ok" }), ctx()).await;
        assert!(out.ok, "{}", out.summary);
        assert_eq!(std::fs::read_to_string(dir.join("sub").join("transform.txt")).unwrap(), "ok");
    }

    fn has_bom(path: &Path) -> bool {
        std::fs::read(path).unwrap().starts_with(&[0xEF, 0xBB, 0xBF])
    }

    /// 7706070d9498: a `.ps1` with an em dash inside a string, saved
    /// without a byte-order mark, does not parse in Windows PowerShell.
    #[tokio::test]
    async fn powershell_files_with_non_ascii_get_a_bom() {
        let dir = tempdir();
        let w = WriteFile::new(dir.clone());
        let dash = "Write-Output \"one \u{2014} two\"\n";

        let out = w.run(json!({ "path": "s.ps1", "content": dash }), ctx()).await;
        assert!(out.ok && out.summary.contains("byte-order mark"), "{}", out.summary);
        assert!(has_bom(&dir.join("s.ps1")));
        // Written again, the mark is not doubled.
        w.run(json!({ "path": "s.ps1", "content": dash }), ctx()).await;
        assert_eq!(std::fs::read_to_string(dir.join("s.ps1")).unwrap().matches(UTF8_BOM).count(), 1);

        // ASCII scripts and other files are written byte for byte.
        w.run(json!({ "path": "plain.ps1", "content": "Write-Output 1\n" }), ctx()).await;
        assert!(!has_bom(&dir.join("plain.ps1")));
        w.run(json!({ "path": "notes.txt", "content": dash }), ctx()).await;
        assert!(!has_bom(&dir.join("notes.txt")));

        // An append that brings the first non-ASCII text adds the mark at
        // the start; one to a file that has it adds no second.
        let out = w
            .run(json!({ "path": "plain.ps1", "content": dash, "append": true }), ctx())
            .await;
        assert!(out.ok, "{}", out.summary);
        let text = std::fs::read_to_string(dir.join("plain.ps1")).unwrap();
        assert_eq!(text, format!("{UTF8_BOM}Write-Output 1\n{dash}"));
        w.run(json!({ "path": "plain.ps1", "content": dash, "append": true }), ctx()).await;
        assert_eq!(std::fs::read_to_string(dir.join("plain.ps1")).unwrap().matches(UTF8_BOM).count(), 1);

        // So does an edit that brings it.
        std::fs::write(dir.join("e.ps1"), "Write-Output \"a - b\"\n").unwrap();
        let e = EditFile::new(dir.clone());
        let out = e
            .run(json!({ "path": "e.ps1", "old": "a - b", "new": "a \u{2014} b" }), ctx())
            .await;
        assert!(out.ok && out.summary.contains("byte-order mark"), "{}", out.summary);
        assert!(has_bom(&dir.join("e.ps1")));
    }

    /// The same ticket, end to end: Windows PowerShell runs the script.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_powershell_runs_a_script_write_file_saved() {
        if crate::shell::which_in_path("powershell.exe").is_none() {
            return;
        }
        let dir = tempdir();
        let w = WriteFile::new(dir.clone());
        let script = "$n = 2\nWrite-Output \"count: $n \u{2014} done\"\nWrite-Output \"end\"\n";
        assert!(w.run(json!({ "path": "t.ps1", "content": script }), ctx()).await.ok);
        let out = RunPwsh(None)
            .run(
                json!({
                    "command": "powershell -NoProfile -ExecutionPolicy Bypass -File t.ps1",
                    "cwd": dir.display().to_string(),
                }),
                ctx(),
            )
            .await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("count: 2") && out.summary.contains("end"), "{}", out.summary);
    }

    /// d0d7dd031b68: a cmdlet sent to `run-cli` runs in PowerShell.
    #[cfg(windows)]
    #[tokio::test]
    async fn run_cli_runs_a_cmdlet_in_powershell() {
        let dir = tempdir();
        std::fs::write(dir.join("poses_a.txt"), "x").unwrap();
        let out = RunCli(None)
            .run(
                json!({
                    "command": "Get-ChildItem poses_*.txt | Select-Object -ExpandProperty Name",
                    "cwd": dir.display().to_string(),
                }),
                ctx(),
            )
            .await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("poses_a.txt"), "{}", out.summary);
        assert!(out.summary.contains("ran in PowerShell"), "{}", out.summary);
    }

    /// 7514f52b417c / 708173c0efeb, through the skill: a quoted path with
    /// spaces reaches cmd.exe as typed.
    #[cfg(windows)]
    #[tokio::test]
    async fn run_cli_keeps_quotes_as_typed() {
        let dir = tempdir().join("with space");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("athletic notes.md"), "peach fuzz\r\n").unwrap();
        let out = RunCli(None)
            .run(json!({ "command": format!("type \"{}\"", dir.join("athletic notes.md").display()) }), ctx())
            .await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.contains("peach fuzz"));
        assert!(!out.summary.contains("--- note ---"), "a cmd line is not routed");
    }

    /// 48f29b2a614d: a PowerShell failure the model can fix carries the fix.
    #[cfg(windows)]
    #[tokio::test]
    async fn run_pwsh_failure_carries_a_hint() {
        let out = RunPwsh(None).run(json!({ "command": "$i = 1; \"L$i: x\"" }), ctx()).await;
        assert!(!out.ok);
        assert!(out.summary.contains("--- hint ---") && out.summary.contains("${name}:"), "{}", out.summary);
    }

    /// 2abbd0a970d2: a number plus a string, with PowerShell's real error text.
    #[cfg(windows)]
    #[tokio::test]
    async fn run_pwsh_hints_at_a_number_plus_a_string() {
        let out = RunPwsh(None)
            .run(json!({ "command": "$i = 1; Write-Output (($i+1) + \": x\")" }), ctx())
            .await;
        assert!(!out.ok);
        assert!(out.summary.contains("--- hint ---") && out.summary.contains("$($i+1)"), "{}", out.summary);
    }

    /// 3cd7dbdb2a59: a probe whose last lookup finds nothing exits 1 with
    /// an empty stderr. The result says why, which also keeps it off the
    /// ticket list.
    #[cfg(windows)]
    #[tokio::test]
    async fn run_pwsh_explains_a_silent_exit_1() {
        let out = RunPwsh(None)
            .run(
                json!({ "command": "Write-Output 'found'; Get-Command sica-no-such-tool -ErrorAction SilentlyContinue" }),
                ctx(),
            )
            .await;
        assert!(!out.ok);
        assert!(out.summary.starts_with("exit=1\n--- stdout ---\nfound"), "{}", out.summary);
        assert!(out.summary.contains("--- hint ---\nexit=1 with nothing on stderr"), "{}", out.summary);
    }

    /// f7ec053282d8: a command that runs out of time is told the ways out.
    #[cfg(windows)]
    #[tokio::test]
    async fn run_pwsh_timeout_carries_a_hint() {
        let out = RunPwsh(None)
            .run(json!({ "command": "Start-Sleep -Seconds 20", "timeout_secs": 1 }), ctx())
            .await;
        assert!(!out.ok);
        assert!(out.summary.starts_with("timeout after 1s\n--- hint ---\n"), "{}", out.summary);
        assert!(
            out.summary.contains("'timeout_secs=N'") && out.summary.contains("'background=true'"),
            "{}",
            out.summary
        );
    }

    /// Plan 1.3: a command that outlives its wait carries on as a job, and
    /// the job's first read starts after what the call returned. A child
    /// run's call is still stopped, and says what it printed first.
    #[tokio::test]
    async fn a_command_past_its_wait_becomes_a_background_job() {
        let jobs = std::sync::Arc::new(crate::jobs::JobRegistry::new());
        let command = if cfg!(windows) {
            "echo first& ping -n 4 127.0.0.1 > NUL & echo second"
        } else {
            "echo first; sleep 3; echo second"
        };
        let mut c = ctx();
        c.sub.session_id = Some(9);
        c.sub.depth = 1;
        let out = RunCli(Some(jobs.clone()))
            .run(json!({ "command": command, "timeout_secs": 1 }), c)
            .await;
        assert!(out.ok, "{}", out.summary);
        assert!(out.summary.starts_with("exit=running\n--- stdout ---\nfirst"), "{}", out.summary);
        assert!(out.summary.contains("[still running after 1s; moved to background job `cli-1`]"), "{}", out.summary);
        assert!(out.summary.contains("job-output 'cli-1' 'wait=true'"), "{}", out.summary);
        assert_eq!(
            jobs.wait(9, "cli-1", Duration::from_secs(20)).await,
            crate::jobs::WaitEnd::Settled
        );
        let (rest, lost, status, _) = jobs.read(9, "cli-1").unwrap();
        assert_eq!((lost, status), (0, crate::jobs::JobStatus::Exited { code: 0 }));
        assert!(rest.contains("second") && !rest.contains("first"), "{rest:?}");

        // From inside a child run: stopped, with what it printed so far.
        let mut c = ctx();
        c.sub.session_id = Some(9);
        c.sub.depth = 2;
        let out = RunCli(Some(jobs.clone()))
            .run(json!({ "command": command, "timeout_secs": 1 }), c)
            .await;
        assert!(!out.ok);
        assert!(out.summary.starts_with("timeout after 1s\n--- hint ---\n"), "{}", out.summary);
        assert!(out.summary.contains("--- stdout ---\nfirst"), "{}", out.summary);
        assert_eq!(jobs.list(9).len(), 1, "no second job");
        jobs.clear(9);
    }
}
