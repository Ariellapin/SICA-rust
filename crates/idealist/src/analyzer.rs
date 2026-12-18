//! Best-effort categorization of a `Trigger` into a short kind tag. The Python
//! version routed this through an LLM; here we keep it pattern-based so the
//! crate stays cheap to build and avoids a circular dep on `llm`.
//!
//! For triggers raised by failed sub-agent tool calls (see `classify` →
//! `SubAgentTool`), the analyzer also detects environment mismatches:
//! e.g. when `run-cli` fails on Windows because `cmd.exe` cannot resolve a
//! command that PowerShell would. In that case `suggested_skill` is set so
//! the ticket store can record an actionable suggestion in the improvement
//! ticket.

use crate::trigger_bus::Trigger;

#[derive(Debug, Clone)]
pub struct Analysis {
    pub summary:         String,
    pub category:        String,
    pub severity:        String,
    pub proposed_fix:    String,
    pub files_to_touch:  Vec<String>,
    /// Optional: the name of a skill that the LLM should use *instead of*
    /// the one that failed. Populated when the analyzer can map the
    /// observed failure to a known-better alternative on this host.
    pub suggested_skill: Option<String>,
}

pub fn analyze(t: &Trigger) -> Analysis {
    let lower = t.message.to_lowercase();
    let category = if lower.contains("permission") {
        "Permissions"
    } else if lower.contains("not found") || lower.contains("no such") {
        "Filesystem"
    } else if lower.contains("connection") || lower.contains("connect") {
        "Network"
    } else if lower.contains("panic") {
        "Panic"
    } else {
        "Logic"
    };
    let severity = if t.traceback.is_some() { "Error" } else { "Warning" };

    let (proposed_fix, suggested_skill) = propose_fix(t, &lower);

    Analysis {
        summary:         t.message.clone(),
        category:        category.into(),
        severity:        severity.into(),
        proposed_fix,
        files_to_touch:  Vec::new(),
        suggested_skill,
    }
}

/// A tool failure the model caused with its own input — a missing file, an
/// `edit-file` anchor that does not match, a missing argument — and that the
/// tool's error already tells it how to recover from. These are not defects
/// in the harness, so no improvement ticket is written for them; a model
/// probing error paths on purpose would otherwise file one per probe.
pub fn is_caller_error(t: &Trigger) -> bool {
    let Some(skill) = t.module.strip_prefix("agents::tool::") else {
        return false;
    };
    let lower = t.message.to_lowercase();
    if lower.starts_with("missing or empty `") || lower.starts_with("missing `") {
        return true;
    }
    // A shell failure the tool recognised ends with the fix it handed the
    // model (`agents::shell::failure_hint`: a PowerShell `$i:`, a doubled
    // quote, `;` under cmd.exe, …). Those are the model's own syntax, and
    // the result already says how to recover. A failure it did not
    // recognise has no hint and is still filed — that is how the cmd.exe
    // quoting bug surfaced.
    if matches!(skill, "run-cli" | "run-pwsh") && t.message.contains("\n--- hint ---\n") {
        return true;
    }
    // A build or test run that says what is wrong with the code is the
    // answer the model asked for, not a failed tool. The session opened to
    // fix ticket a7c09a07bb1f filed three more this way while it worked
    // (cf50b4508430, d5309ff6494e: its half-written edit did not compile;
    // 056e6901607d: its new test failed), each then queued for its own
    // investigation.
    if matches!(skill, "run-cli" | "run-pwsh") && is_build_verdict(&lower) {
        return true;
    }
    // `web-search` with no `sica-settings/web.toml`: the integration is
    // opt-in and absent by default, and the result already tells the model
    // to pass the setup step to the user (ticket e3f58b140117). A file that
    // is there but malformed or unreadable is still filed.
    if skill == "web-search" && lower.starts_with("web-search is not configured: no config file") {
        return true;
    }
    let not_found = lower.starts_with("no such file")
        || lower.contains("(os error 2)")
        || lower.contains("cannot find the file");
    match skill {
        "read-file" => not_found,
        // A guessed folder (ticket 455d30bafd28); the error lists the real
        // ones.
        "grep" => lower.starts_with("no such path: "),
        "edit-file" => {
            not_found
                || lower.starts_with("old text not found")
                || lower.starts_with("old text matches")
        }
        _ => false,
    }
}

/// cargo reporting on the code it was given: a compile error or a failing
/// test. Matched on cargo's own closing lines, which only it prints.
fn is_build_verdict(lower: &str) -> bool {
    lower.contains("error: could not compile `")
        || lower.contains("error: test failed, to rerun pass")
        || lower.contains("test result: failed.")
}

/// Returns `(human-readable fix, optional replacement skill name)`.
///
/// The replacement-skill suggestion is the actionable bit: when present, the
/// improvement ticket explicitly names which skill the LLM should pick next
/// time. The auto-apply path uses it to surface the swap in the ticket
/// summary as well.
fn propose_fix(t: &Trigger, lower: &str) -> (String, Option<String>) {
    // Sub-agent tool-call failures use the `agents::tool::<skill-name>` module
    // convention populated by `subagent::run`.
    if let Some(skill) = t.module.strip_prefix("agents::tool::") {
        return propose_fix_for_tool(skill, t, lower);
    }
    (
        String::from("Investigate the failing path; see traceback for the exact frame."),
        None,
    )
}

fn propose_fix_for_tool(
    skill: &str,
    t: &Trigger,
    lower: &str,
) -> (String, Option<String>) {
    let host_os = parse_host_os(&t.traceback);

    match skill {
        // cmd.exe on Windows uses a *different* PATH resolution and command
        // lookup than PowerShell — the classic symptom is "is not recognized
        // as an internal or external command". PowerShell finds these via
        // its own resolver and reports the same situation as
        // "is not recognized as the name of a cmdlet".
        "run-cli" if host_os == Some("windows") && looks_like_cmd_lookup_failure(lower) => (
            // The message itself is the ticket's `## Message`: repeating it
            // here buried the advice under it on every listing.
            "On Windows, `cmd.exe` couldn't resolve the command. \
             Retry with the `run-pwsh` skill — PowerShell uses a \
             different PATH/alias resolver and is the wrapper-script \
             shell the project targets (see CLAUDE.md)."
                .into(),
            Some("run-pwsh".into()),
        ),
        "run-cli" if looks_like_timeout(lower) => (
            "The command exceeded its time limit. Split it into smaller \
             steps, run it with `background=true`, or raise the limit in \
             Settings › Skills › Harness (`command_seconds`)."
                .into(),
            None,
        ),
        "read-file" if lower.contains("escapes workspace") => (
            "The path tried to walk outside the workspace via `..`. Pass \
             a path relative to the workspace root, or an absolute one."
                .into(),
            None,
        ),
        "read-file" if lower.contains("too large") => (
            "File exceeded the 1 MiB read cap. Read a slice via `run-pwsh` \
             (`Get-Content -TotalCount N`) or split the file."
                .into(),
            None,
        ),
        "read-file" if lower.contains("stat ") || lower.contains("no such") => (
            "The file does not exist at the resolved path. Check the path \
             is relative to the workspace root, or list the directory \
             first with `run-pwsh`."
                .into(),
            None,
        ),
        "write-file" if lower.contains("escapes workspace") => (
            "The path tried to walk outside the workspace via `..`. Pass \
             a path relative to the workspace root, or an absolute one."
                .into(),
            None,
        ),
        "write-file" if lower.contains("permission") => (
            "Write was denied by the OS. Check the destination is not \
             read-only or held by another process; on Windows this often \
             means the file is open in another editor."
                .into(),
            None,
        ),
        _ => (
            format!(
                "Sub-agent tool `{skill}` returned an error (see the message). \
                 Investigate the args and retry; consider whether a \
                 different skill is a better fit for this environment."
            ),
            None,
        ),
    }
}

fn looks_like_cmd_lookup_failure(lower: &str) -> bool {
    // cmd.exe phrasing.
    if lower.contains("is not recognized as an internal or external command") {
        return true;
    }
    // PowerShell's variant (covered too in case the user is already on pwsh
    // and still hitting it).
    if lower.contains("is not recognized as the name of a cmdlet") {
        return true;
    }
    // Fallback: anything mentioning "command not found".
    lower.contains("command not found")
}

fn looks_like_timeout(lower: &str) -> bool {
    lower.contains("timeout after") || lower.contains("timed out")
}

/// The trigger's traceback field carries the host OS line written by the
/// backend (`host_os=windows`). Pull it out so the analyzer doesn't have to
/// guess from `cfg!(windows)` — the daemon may be running on a developer's
/// box different from the failing one in a future deployment.
fn parse_host_os(traceback: &Option<String>) -> Option<&'static str> {
    let tb = traceback.as_deref()?;
    for line in tb.lines() {
        if let Some(rest) = line.trim().strip_prefix("host_os=") {
            return match rest.trim() {
                "windows" => Some("windows"),
                "linux"   => Some("linux"),
                "macos"   => Some("macos"),
                _         => None,
            };
        }
    }
    None
}


#[cfg(test)]
mod tests {
    use super::*;

    fn t(module: &str, msg: &str, tb: Option<&str>) -> Trigger {
        Trigger {
            kind:      "tool_failed".into(),
            module:    module.into(),
            message:   msg.into(),
            traceback: tb.map(String::from),
            ..Default::default()
        }
    }

    #[test]
    fn windows_cmd_lookup_failure_suggests_pwsh() {
        let trig = t(
            "agents::tool::run-cli",
            "exit=1\n--- stderr ---\n'rg' is not recognized as an internal or external command,\noperable program or batch file.",
            Some("host_os=windows\nhost_family=windows\n"),
        );
        let a = analyze(&trig);
        assert_eq!(a.suggested_skill.as_deref(), Some("run-pwsh"));
        assert!(a.proposed_fix.contains("run-pwsh"));
    }

    #[test]
    fn run_cli_timeout_explains_the_cap() {
        let trig = t(
            "agents::tool::run-cli",
            "timeout after 30s",
            Some("host_os=linux\n"),
        );
        let a = analyze(&trig);
        assert!(a.suggested_skill.is_none());
        assert!(a.proposed_fix.contains("command_seconds"));
    }

    #[test]
    fn read_file_traversal_is_called_out() {
        let trig = t(
            "agents::tool::read-file",
            "path \"../../../etc/passwd\" escapes workspace via `..`",
            None,
        );
        let a = analyze(&trig);
        assert!(a.proposed_fix.contains("workspace"));
    }

    #[test]
    fn linux_cmd_failure_does_not_suggest_pwsh() {
        // The classic "is not recognized" string is Windows-only; on Linux
        // a missing binary surfaces as "command not found", which we also
        // detect, but we never push someone toward PowerShell on Linux.
        let trig = t(
            "agents::tool::run-cli",
            "/bin/sh: 1: foo: not found",
            Some("host_os=linux\n"),
        );
        let a = analyze(&trig);
        assert!(a.suggested_skill.is_none());
    }

    #[test]
    fn unrelated_module_uses_generic_fix() {
        let trig = t("backend::dispatcher", "some panic", Some("trace"));
        let a = analyze(&trig);
        assert!(a.suggested_skill.is_none());
        assert!(a.proposed_fix.contains("Investigate"));
    }

    #[test]
    fn caller_input_errors_are_not_tickets() {
        let tb = Some("host_os=windows");
        for (skill, msg) in [
            ("read-file", "no such file: C:\\w\\x.txt — check the path"),
            ("read-file", "stat C:\\w\\x.txt: The system cannot find the file specified. (os error 2)"),
            ("grep", "no such path: C:\\w\\src — C:\\w exists; its folders: crates, docs"),
            ("edit-file", "old text not found — the file may have changed since you read it"),
            ("edit-file", "old text matches 3 times — include more surrounding lines"),
            ("edit-file", "no such file: x.txt — edit-file only edits existing files"),
            ("run-cli", "missing or empty `command` arg"),
            (
                "run-pwsh",
                "exit=1\n--- stdout ---\n\n--- stderr ---\nInvalidVariableReferenceWithDrive\n--- hint ---\nwrite `${name}:`",
            ),
            // f7ec053282d8: a timeout that names the ways out.
            ("run-pwsh", "timeout after 30s\n--- hint ---\nthe command was stopped"),
            // 3cd7dbdb2a59: PowerShell's silent exit 1, explained.
            (
                "run-pwsh",
                "exit=1\n--- stdout ---\ncargo 1.95.0\n\n--- stderr ---\n\n--- hint ---\nexit=1 with nothing on stderr",
            ),
            // cf50b4508430: the code under edit does not compile.
            (
                "run-pwsh",
                "exit=1\n--- stdout ---\n\n--- stderr ---\n   Compiling agents v0.1.0\nerror[E0308]: mismatched types\n\
                 error: could not compile `agents` (lib) due to 1 previous error",
            ),
            // 056e6901607d: a test of it fails.
            (
                "run-pwsh",
                "exit=1\n--- stdout ---\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n\n\
                 --- stderr ---\nerror: test failed, to rerun pass `-p agents --lib`",
            ),
            (
                "run-cli",
                "exit=101\n--- stdout ---\ntest result: FAILED. 3 passed; 2 failed\n--- stderr ---\n",
            ),
            // e3f58b140117: an opt-in integration nobody set up.
            (
                "web-search",
                "web-search is not configured: no config file\nCreate C:\\x\\sica-settings\\web.toml with:",
            ),
        ] {
            let m = format!("agents::tool::{skill}");
            assert!(is_caller_error(&t(&m, msg, tb)), "{skill}: {msg}");
        }
    }

    #[test]
    fn real_tool_failures_still_ticket() {
        let tb = Some("host_os=windows");
        assert!(!is_caller_error(&t("agents::tool::run-pwsh", "timeout after 30s", tb)));
        assert!(!is_caller_error(&t("agents::tool::write-file", "write x: Access is denied. (os error 5)", tb)));
        assert!(!is_caller_error(&t("agents::tool::read-file", "x too large (2000000 bytes, max 1048576)", tb)));
        // A shell failure with no recognised cause, or only a routing note.
        assert!(!is_caller_error(&t("agents::tool::run-cli", "exit=1\n--- stderr ---\nThe string is missing the terminator", tb)));
        assert!(!is_caller_error(&t(
            "agents::tool::run-cli",
            "exit=1\n--- stderr ---\nboom\n--- note ---\nran in PowerShell",
            tb
        )));
        // A web.toml that is there but broken is worth a ticket.
        assert!(!is_caller_error(&t(
            "agents::tool::web-search",
            "web-search is not configured: C:\\x\\web.toml is malformed: expected `=`",
            tb
        )));
        // Not a tool trigger at all.
        assert!(!is_caller_error(&t("backend::dispatcher", "old text not found", tb)));
    }
}
