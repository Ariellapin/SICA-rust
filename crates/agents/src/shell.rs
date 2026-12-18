//! How a command line reaches the host shell, and what to tell the model
//! when it fails.
//!
//! One place for `run-cli`, `run-pwsh`, their background jobs and the
//! backend's user hooks, because each of them got the Windows quoting wrong
//! the same way: `Command::new("cmd").args(["/C", line])` lets Rust quote
//! `line` for the MSVC argument rules, which turns every inner `"` into
//! `\"` — and `cmd.exe` does not read `\"`. Six idealist tickets were that
//! one bug: `type "C:\a b\x.md"` arrived as `type \"C:\a b\x.md\"` ("the
//! filename, directory name, or volume label syntax is incorrect"), and
//! `findstr /C:"two words"` looked for `"two` in a file named `words"`.

use std::path::{Path, PathBuf};

use tokio::process::Command;

/// Which shell ran a failed command, for [`failure_hint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// `cmd.exe` on Windows, `/bin/sh` elsewhere.
    Cmd,
    PowerShell,
}

/// The host shell running `command` as one command line: `cmd.exe` on
/// Windows, `/bin/sh -c` elsewhere.
///
/// On Windows the line is handed to cmd **raw**, as `/S /C "<command>"`:
/// with `/S`, cmd strips exactly the outer pair of quotes and runs the rest
/// as typed, so the quotes inside it mean what they would at a prompt.
pub fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.raw_arg("/S /C").raw_arg(format!("\"{command}\""));
        crate::env_guard::scrub(&mut c);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", command]);
        crate::env_guard::scrub(&mut c);
        c
    }
}

/// PowerShell running `command`, and the executable's name for messages.
/// On Windows the system `powershell.exe`; everywhere else, and on a
/// Windows without it, `pwsh` (PowerShell Core).
///
/// Unlike cmd, `powershell.exe` splits its command line by the MSVC rules,
/// so the quoting `Command::arg` applies is the quoting it reads back.
pub fn pwsh_command(command: &str) -> (Command, &'static str) {
    let exe = if cfg!(windows) && which_in_path("powershell.exe").is_some() {
        "powershell"
    } else {
        "pwsh"
    };
    let mut c = Command::new(exe);
    c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]);
    match long_command_file(command) {
        Some(path) => c.arg(format!("{PWSH_UTF8_PREAMBLE}{}", run_file_line(&path))),
        None if must_open_the_script(command) => c.arg(command),
        None => c.arg(format!("{PWSH_UTF8_PREAMBLE}{command}")),
    };
    crate::env_guard::scrub(&mut c);
    (c, exe)
}

/// Run ahead of every PowerShell command so that what it prints is UTF-8.
///
/// Windows PowerShell 5.1 writes redirected output in the console's code
/// page, and the skills decode it as UTF-8: an em dash arrived as `-` and a
/// Hebrew letter as one invalid byte, so the model read text the command
/// never printed. `[Console]::OutputEncoding` is what PowerShell encodes its
/// own output with and decodes a native command's output with;
/// `$OutputEncoding` is what it pipes *to* a native command. The `try` is
/// for a process with no console at all, where the first assignment throws:
/// the command then runs as it did before. Each gets its own encoder
/// without a byte-order mark — `$OutputEncoding = [Console]::OutputEncoding`
/// put a BOM in front of text piped to `findstr`. No single quote in here:
/// [`run_file_line`]'s path is the first quoted thing on the line.
const PWSH_UTF8_PREAMBLE: &str = "try { [Console]::OutputEncoding = \
     [System.Text.UTF8Encoding]::new($false) } catch {}; \
     $OutputEncoding = [System.Text.UTF8Encoding]::new($false); ";

/// A command whose first statement PowerShell requires to be first:
/// `using namespace …` ("A 'using' statement must appear before any other
/// statements in a script"), a `param(…)` block, a `#requires` line. It is
/// run as written, without [`PWSH_UTF8_PREAMBLE`] in front of it.
fn must_open_the_script(command: &str) -> bool {
    let head = command.trim_start().to_ascii_lowercase();
    head.starts_with("using ")
        || head.starts_with("#requires")
        || head.strip_prefix("param").is_some_and(|rest| rest.trim_start().starts_with('('))
}

/// The longest PowerShell command passed on the command line, in UTF-16
/// units. Windows refuses a command line over 32,767 of them ("The filename
/// or extension is too long", os error 206 — ticket 087d70bf3606, a 46 KB
/// here-list of lines to write), and the quoting `Command::arg` adds can
/// double a command's length.
const PWSH_INLINE_MAX: usize = 15_000;

/// A command over [`PWSH_INLINE_MAX`], saved to a temp file for
/// [`run_file_line`] to run; `None` for a shorter one, or when the file
/// cannot be written (the command then goes inline and fails as before).
fn long_command_file(command: &str) -> Option<PathBuf> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if command.encode_utf16().count() <= PWSH_INLINE_MAX {
        return None;
    }
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("sica-pwsh-{}-{n}.ps1", std::process::id()));
    std::fs::write(&path, command).ok()?;
    Some(path)
}

/// The PowerShell line that runs the command saved at `path`: read it (as
/// UTF-8, `ReadAllText`'s default), delete the file, then run the text in
/// the session's own scope — so the file is gone even when the call times
/// out or runs as a background job nobody waits for.
///
/// One difference from an inline command: the exit code follows `exit` and
/// uncaught errors only. PowerShell's "1 when the last statement failed"
/// does not see through the script block; stderr still carries the error.
fn run_file_line(path: &Path) -> String {
    let quoted = path.display().to_string().replace('\'', "''");
    format!(
        "$__sica_p='{quoted}'; $__sica_s=[IO.File]::ReadAllText($__sica_p); \
         [IO.File]::Delete($__sica_p); . ([scriptblock]::Create($__sica_s))"
    )
}

/// `name` in a directory on `PATH`, as given (no `PATHEXT`).
pub fn which_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|c| c.is_file())
}

/// Verbs PowerShell cmdlets start with: the approved list's common ones,
/// plus the pipeline cmdlets whose verbs are not on it (`ForEach-Object`,
/// `Where-Object`, `Sort-Object`, `Tee-Object`).
const CMDLET_VERBS: &[&str] = &[
    "add", "clear", "close", "compare", "compress", "convert", "convertfrom", "convertto",
    "copy", "debug", "disable", "enable", "enter", "exit", "expand", "export", "find",
    "foreach", "format", "get", "group", "import", "invoke", "join", "measure", "move",
    "new", "out", "pop", "push", "read", "receive", "remove", "rename", "resolve",
    "restart", "resume", "select", "send", "set", "sort", "split", "start", "stop",
    "suspend", "tee", "test", "update", "wait", "where", "write",
];

/// The cmdlet a command line opens with (`Get-ChildItem` in
/// `(Get-ChildItem *.txt).Count`), when it opens with one.
fn leading_cmdlet(command: &str) -> Option<&str> {
    let s = command.trim_start().trim_start_matches(['(', '@', '&', ' ']);
    let end = s
        .find(|c: char| c.is_whitespace() || "()|;,".contains(c))
        .unwrap_or(s.len());
    let token = &s[..end];
    let (verb, noun) = token.split_once('-')?;
    let noun_ok = noun.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && noun.chars().all(|c| c.is_ascii_alphanumeric());
    (noun_ok && CMDLET_VERBS.contains(&verb.to_ascii_lowercase().as_str())).then_some(token)
}

/// A command line that is PowerShell rather than cmd: it opens with a
/// cmdlet (`Get-ChildItem …`) or assigns a variable (`$n = …`). cmd.exe has
/// neither, so `run-cli` hands such a line to PowerShell instead of failing
/// with "is not recognized" and costing the model a turn (`sessions/103`).
/// Returns what gave it away, for the note on the result.
pub fn powershell_marker(command: &str) -> Option<String> {
    let s = command.trim_start();
    if s.starts_with('$')
        && s[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || c == '{')
    {
        return Some("it assigns a PowerShell variable".into());
    }
    leading_cmdlet(s).map(|c| format!("`{c}` is a PowerShell cmdlet"))
}

/// Why `run-cli` should run `command` in PowerShell rather than cmd.exe,
/// when it should: on Windows, a [`powershell_marker`] line — unless its
/// cmdlet is a program cmd would find. A PowerShell line sent to cmd can
/// only fail ("is not recognized"), so it runs where it can, and the
/// result carries this reason as a note.
pub fn powershell_route(command: &str, cwd: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let why = powershell_marker(command)?;
    if leading_cmdlet(command).is_some_and(|c| cmd_resolves(c, cwd)) {
        return None;
    }
    Some(why)
}

/// Whether cmd.exe would find `name` as a program: in `cwd` or on `PATH`,
/// as given or with a `PATHEXT` extension. A `Verb-Noun` batch file of the
/// user's own wins over the PowerShell reading.
fn cmd_resolves(name: &str, cwd: &Path) -> bool {
    let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(cwd.to_path_buf())
        .chain(std::env::split_paths(&path))
        .any(|dir| {
            dir.join(name).is_file()
                || exts
                    .split(';')
                    .filter(|e| !e.is_empty())
                    .any(|e| dir.join(format!("{name}{e}")).is_file())
        })
}

/// Whether `s` has a `;` outside quotes — a POSIX command separator that
/// cmd.exe passes to the program as an argument instead.
fn has_bare_semicolon(s: &str) -> bool {
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, ';') => return true,
            _ => {}
        }
    }
    false
}

/// A doubled quote opening a token (`-split ''@@''`): the model escaped
/// the quote for the outer quoting, which the one-line call does not need —
/// the command reaches the shell exactly as written. An empty string
/// (`-ne ''`) is not one, and neither is PowerShell's own escape inside a
/// string (`'it''s'`), which does not open a token.
fn has_doubled_quote(s: &str) -> bool {
    let b = s.as_bytes();
    (0..b.len().saturating_sub(2)).any(|i| {
        let pair = (b[i] == b'\'' && b[i + 1] == b'\'') || (b[i] == b'"' && b[i + 1] == b'"');
        let opens = i == 0 || b[i - 1].is_ascii_whitespace() || b"(=,{[".contains(&b[i - 1]);
        pair && opens && !b[i + 2].is_ascii_whitespace() && !b"),;}]".contains(&b[i + 2])
    })
}

/// What a shell call that ran out of time reports: the `timeout after Ns`
/// line, and a `--- hint ---` with the ways out. Ticket f7ec053282d8 was a
/// recursive search of `C:\Users` that got the bare line — the tool
/// catalogue does not mention `timeout_secs`, so the model had no way to
/// know it could ask for longer.
pub fn timeout_message(limit: std::time::Duration, max: std::time::Duration) -> String {
    let longer = if limit < max {
        format!(
            "give it longer with a `'timeout_secs=N'` argument (up to {}), or ",
            max.as_secs()
        )
    } else {
        String::new()
    };
    format!(
        "timeout after {}s\n--- hint ---\nthe command was stopped; what it printed before \
         that is below. Narrow it (a smaller folder, fewer files), {longer}start it with a \
         `'background=true'` argument and read what it prints with job-output.",
        limit.as_secs()
    )
}

/// What a call whose command became a background job tells the model.
pub fn promoted_message(id: &str) -> String {
    format!(
        "the command is still running as job `{id}` — do not start it again. You will \
         be told when it finishes. To wait for it, call `job-output '{id}' 'wait=true'` \
         (not a sleep); `job-output '{id}'` reads what it printed since, and \
         `job-kill '{id}'` stops it."
    )
}

/// One line telling the model how to recover from a failure whose cause is
/// recognisable from the command and its stderr; `None` otherwise. Every
/// pattern here was a real idealist ticket the model then spent a turn on.
pub fn failure_hint(shell: Shell, command: &str, stderr: &str) -> Option<String> {
    if let Some(known) = known_failure(shell, command, stderr) {
        return Some(known.to_string());
    }
    // PowerShell reports a string with no end at "(:) []" — no line, no
    // column. The command is right here, so say where the string opened.
    (shell == Shell::PowerShell && stderr.contains("TerminatorExpectedAtEndOfString"))
        .then(|| unclosed_quote_hint(command))
}

/// What to say when PowerShell exits 1 and writes nothing to stderr.
/// `powershell -Command` exits 1 whenever its *last* statement did not
/// succeed, and there are two common ways for that to be silent: a lookup
/// under `-ErrorAction SilentlyContinue` that found nothing, and a native
/// program that exited non-zero (`findstr` with no match — its own code is
/// not passed through, `cmd /c exit 5` comes back as 1). Ticket
/// 3cd7dbdb2a59 was a version probe ending in
/// `Get-Command lmstudio,liteparse -ErrorAction SilentlyContinue`: every
/// answer was in stdout, and the bare `exit=1` was filed as a failure.
///
/// `None` for a command that holds its own `exit` (the 1 is deliberate) and
/// for one long enough to run from a file, whose exit code follows `exit`
/// and uncaught errors only (see [`run_file_line`]).
pub fn silent_exit_hint(shell: Shell, command: &str, code: i32, stderr: &str) -> Option<&'static str> {
    if !stderr.trim().is_empty() || !is_implicit_exit_1(shell, command, code) {
        return None;
    }
    Some(
        "exit=1 with nothing on stderr means only that the command's last statement did not \
         succeed — most often a lookup under `-ErrorAction SilentlyContinue` that found \
         nothing, or a program that exited non-zero (PowerShell reports any non-zero code \
         as 1) or whose stderr was redirected with `2>&1`. Nothing else went wrong: the stdout above is everything it printed, so read \
         it as the answer. For a program's real exit code, end the command with \
         `; $LASTEXITCODE`.",
    )
}

/// Whether PowerShell chose this exit code 1 itself, from how the last
/// statement went, rather than the command asking for it.
fn is_implicit_exit_1(shell: Shell, command: &str, code: i32) -> bool {
    shell == Shell::PowerShell
        && code == 1
        && command.encode_utf16().count() <= PWSH_INLINE_MAX
        && !has_exit_statement(command)
}

/// What to say when Windows PowerShell wrapped a program's stderr in an
/// error record. Under `2>&1` it does that to the first line the program
/// writes there, calls the statement failed, and exits 1 whatever the
/// program's own code was. Ticket ab36ea73783a was a `cargo check … 2>&1 |
/// Select-Object -Last 25` that had finished cleanly. The code cannot be
/// recovered afterwards, so the hint does not say the program succeeded.
pub fn redirected_stderr_hint(
    shell: Shell,
    command: &str,
    code: i32,
    stderr: &str,
) -> Option<&'static str> {
    if !stderr.contains("NativeCommandError") || !is_implicit_exit_1(shell, command, code) {
        return None;
    }
    Some(
        "exit=1 and the `NativeCommandError` block come from `2>&1`: Windows PowerShell turns \
         what a program writes to stderr into error records and then exits 1, even when the \
         program succeeded. Judge by the program's own output above. stderr is captured \
         without `2>&1`, so leave it out; if you need it for a pipe, end the command with \
         `; exit $LASTEXITCODE` to get the program's real exit code.",
    )
}

/// Whether `command` has an `exit` statement of its own.
fn has_exit_statement(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    lower.match_indices("exit").any(|(i, _)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + 4..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '-')
            && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

/// What to say about a PowerShell string that never ends (ticket
/// ca17dda1e14c: a `'` typed where a `)` belonged, 190 characters into a
/// one-liner, reported as a bare "The string is missing the terminator").
fn unclosed_quote_hint(command: &str) -> String {
    const VERBATIM: &str =
        "The command reaches PowerShell exactly as written between the outer quotes.";
    let Some((at, quote)) = unclosed_quote(command) else {
        return format!(
            "a quote inside the command has no partner — count the `'` and `\"` in it. {VERBATIM}"
        );
    };
    let before: String = command[..at].chars().rev().take(28).collect::<Vec<_>>().into_iter().rev().collect();
    let before = before.replace(['\r', '\n'], " ");
    let place = match before.trim() {
        "" => "at the very start of the command".to_string(),
        b => format!("right after `{b}`"),
    };
    let curly = if quote.is_ascii() { "" } else { " (a curly quote, which PowerShell reads as a quote)" };
    format!(
        "the {quote} at character {}{curly} — {place} — opens a string that is never closed, so \
         it swallows the rest of the command. Remove that quote or add its partner. {VERBATIM}",
        command[..at].chars().count() + 1,
    )
}

/// PowerShell reads the typographic quotes as quotes too.
fn is_single_quote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

fn is_double_quote(c: char) -> bool {
    matches!(c, '"' | '\u{201C}' | '\u{201D}' | '\u{201E}')
}

/// The byte offset and character of the quote that opens a string
/// `command` never closes, by PowerShell's rules: `''` inside a
/// single-quoted string and `""` or a backtick inside a double-quoted one
/// do not end it, and a `$( … )` inside a double-quoted string is code
/// again. `None` when every string closes.
fn unclosed_quote(command: &str) -> Option<(usize, char)> {
    let chars: Vec<(usize, char)> = command.char_indices().collect();
    let mut i = 0;
    scan_code(&chars, &mut i, false)
}

fn scan_code(c: &[(usize, char)], i: &mut usize, nested: bool) -> Option<(usize, char)> {
    let mut depth = 0usize;
    while *i < c.len() {
        let (at, ch) = c[*i];
        *i += 1;
        match ch {
            '`' => *i += 1,
            '(' => depth += 1,
            ')' if nested && depth == 0 => return None,
            ')' => depth = depth.saturating_sub(1),
            // A comment runs to the end of its line, quotes and all.
            '#' if *i < 2 || c[*i - 2].1.is_whitespace() => {
                while *i < c.len() && c[*i].1 != '\n' {
                    *i += 1;
                }
            }
            q if is_single_quote(q) => loop {
                match c.get(*i).map(|x| x.1) {
                    None => return Some((at, q)),
                    Some(e) if is_single_quote(e) => {
                        if c.get(*i + 1).is_some_and(|x| is_single_quote(x.1)) {
                            *i += 2;
                        } else {
                            *i += 1;
                            break;
                        }
                    }
                    Some(_) => *i += 1,
                }
            },
            q if is_double_quote(q) => {
                if let Some(open) = scan_double(c, i, (at, q)) {
                    return Some(open);
                }
            }
            _ => {}
        }
    }
    None
}

fn scan_double(c: &[(usize, char)], i: &mut usize, open: (usize, char)) -> Option<(usize, char)> {
    loop {
        let next = c.get(*i + 1).map(|x| x.1);
        match c.get(*i).map(|x| x.1) {
            None => return Some(open),
            Some('`') => *i += 2,
            Some(e) if is_double_quote(e) => {
                if next.is_some_and(is_double_quote) {
                    *i += 2;
                } else {
                    *i += 1;
                    return None;
                }
            }
            Some('$') if next == Some('(') => {
                *i += 2;
                if let Some(inner) = scan_code(c, i, true) {
                    return Some(inner);
                }
            }
            Some(_) => *i += 1,
        }
    }
}

/// Whether a double-quoted string in `command` is closed by a `"` that has
/// a backslash before it and more of the same word after it — `r\"C:\x`,
/// `(\"base\"` — which is a quote the model meant to escape. PowerShell's
/// escape is the backtick, so the string ends there. A path that ends in a
/// backslash (`"C:\dir\"`, followed by a space, a bracket or nothing) is
/// not one, and neither is `\"` inside a single-quoted string, where it is
/// the right way to hand a quote to a program.
fn backslash_quote_ends_string(command: &str) -> bool {
    let c: Vec<char> = command.chars().collect();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        i += 1;
        if ch == '`' {
            i += 1;
        } else if is_single_quote(ch) {
            // `''` inside the string reads as two adjacent strings here,
            // which lands in the same place.
            while i < c.len() && !is_single_quote(c[i]) {
                i += 1;
            }
            i += 1;
        } else if is_double_quote(ch) {
            while i < c.len() {
                if c[i] == '`' || (is_double_quote(c[i]) && c.get(i + 1).is_some_and(|n| is_double_quote(*n))) {
                    i += 2;
                } else if is_double_quote(c[i]) {
                    let glued = c.get(i + 1).is_some_and(|n| !n.is_whitespace() && !")]},;|".contains(*n));
                    if c[i - 1] == '\\' && glued {
                        return true;
                    }
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
        }
    }
    false
}

/// The failures with a fixed answer.
fn known_failure(shell: Shell, command: &str, stderr: &str) -> Option<&'static str> {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("collection was modified; enumeration operation may not execute") {
        return Some(
            "the loop changes the collection it is enumerating — enumerate a copy, \
             e.g. `foreach ($k in @($table.Keys))`.",
        );
    }
    match shell {
        Shell::PowerShell => {
            if stderr.contains("InvalidVariableReferenceWithDrive") {
                return Some(
                    "in a double-quoted string `$name:` reads as a drive-qualified variable \
                     (like `$env:PATH`) — write `${name}:` or `$($name):`.",
                );
            }
            // `[int]"abc"` fails with these same ids, so the command has to
            // hold a `+` for this to be about `+`. A loop's `$i++` is not one.
            let string_to_number = stderr.contains("InvalidCastFromStringToInteger")
                || stderr.contains("InvalidCastFromStringToDoubleOrSingle");
            if string_to_number && command.replace("++", "").contains('+') {
                return Some(
                    "`+` takes its type from the value on its left, so a number there tries \
                     to read the string on its right as a number — write the number inside \
                     the string instead, e.g. `\"$($i+1): text\"`.",
                );
            }
            let parse_error = stderr.contains("ParserError");
            if parse_error && (command.contains("\\\"") || has_doubled_quote(command)) {
                return Some(
                    "the command reaches PowerShell exactly as written between the outer \
                     quotes — do not double (`''`) or backslash-escape (`\\\"`) the quotes \
                     inside it.",
                );
            }
            // PowerShell parsed the command, so there is no ParserError to
            // go by: the `\"` closed the string and the program was handed
            // the pieces (ticket 0ffa2ebf12db, a `python -c "…\"…\"…"` whose
            // SyntaxError the model then blamed on a trailing backslash).
            if backslash_quote_ends_string(command) {
                return Some(
                    "`\\\"` is not an escape in PowerShell: the `\"` after the backslash still \
                     ends the string, so the command was cut into pieces there and the program \
                     got different text than you wrote. Use single quotes for the inner \
                     strings, or — for a script in another language (`python -c`, `node -e`) — \
                     save it with write-file and run the file.",
                );
            }
            if stderr.contains("TerminatorExpectedAtEndOfString")
                && command.to_ascii_lowercase().contains(".ps1")
            {
                return Some(
                    "Windows PowerShell 5.1 reads a script without a byte-order mark as ANSI, \
                     so a non-ASCII character (an em dash, a curly quote) can end a string \
                     early — rewrite the script with write-file, which saves `.ps1` files \
                     with the mark, or keep it ASCII.",
                );
            }
            None
        }
        Shell::Cmd => {
            if !cfg!(windows) {
                return None;
            }
            if lower.contains("is not recognized as an internal or external command") {
                return Some(
                    "cmd.exe could not find that program — if it is a PowerShell cmdlet or \
                     alias (`ls`, `cat`, `rm`), call run-pwsh instead.",
                );
            }
            if has_bare_semicolon(command) {
                return Some(
                    "cmd.exe does not separate commands with `;` — join them with `&` (or \
                     `&&` to stop at the first failure), or run the line with run-pwsh.",
                );
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmdlet_lines_read_as_powershell() {
        assert!(powershell_marker("Get-ChildItem poses_*.txt | Select-Object Name").is_some());
        assert!(powershell_marker("(Get-Content wk.txt).Count").is_some());
        assert!(powershell_marker("  where-object { $_ }").is_some());
        assert!(powershell_marker("$n = 3; $n * 2").is_some());
        assert!(powershell_marker("${x} = 1").is_some());
        assert_eq!(leading_cmdlet("@(Get-Item a).Length"), Some("Get-Item"));
    }

    #[test]
    fn cmd_lines_stay_cmd() {
        for line in [
            "git status",
            "dir /b *.txt",
            "cargo-fmt --all",
            "type \"C:\\a b\\x.md\"",
            "echo $HOME",
            "start-server.bat",
            "Get-",
            "Get-1x",
            "%PROGRAMFILES%\\x.exe",
        ] {
            assert_eq!(powershell_marker(line), None, "{line}");
        }
    }

    #[test]
    fn cmd_resolves_finds_a_batch_file_by_pathext() {
        let dir = std::env::temp_dir().join(format!("sica-shell-resolve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Start-Server.cmd"), "@echo off").unwrap();
        assert!(cmd_resolves("Start-Server", &dir));
        assert!(!cmd_resolves("Get-NoSuchThingAnywhere", &dir));
        // So a user's own `Verb-Noun` batch file stays a cmd line.
        assert_eq!(powershell_route("Start-Server --port 1", &dir), None);
        if cfg!(windows) {
            assert!(powershell_route("Get-NoSuchThingAnywhere x", &dir).is_some());
        } else {
            assert_eq!(powershell_route("Get-ChildItem", &dir), None, "cmd.exe only");
        }
    }

    #[test]
    fn hints_name_the_fix_for_each_ticketed_failure() {
        let ps = Shell::PowerShell;
        // 48f29b2a614d
        assert!(failure_hint(ps, "\"L$i: x\"", "+ FullyQualifiedErrorId : InvalidVariableReferenceWithDrive")
            .unwrap()
            .contains("${name}:"));
        // f39e36c14bb6
        assert!(failure_hint(ps, "& .\\x.ps1", "Collection was modified; enumeration operation may not execute.")
            .unwrap()
            .contains("@($table.Keys)"));
        // 6d8744a29a92
        assert!(failure_hint(ps, "$p=$ln -split ''@@'',2", "ParserError: (:) [] UnrecognizedToken")
            .unwrap()
            .contains("exactly as written"));
        // 7706070d9498
        assert!(failure_hint(
            ps,
            "powershell -File build_prompts.ps1",
            "+ FullyQualifiedErrorId : TerminatorExpectedAtEndOfString"
        )
        .unwrap()
        .contains("byte-order mark"));
        // 2abbd0a970d2
        assert!(failure_hint(
            ps,
            "for($i=34;$i -lt 45;$i++){ Write-Output (($i+1) + \": \" + $c[$i]) }",
            "+ FullyQualifiedErrorId : InvalidCastFromStringToInteger"
        )
        .unwrap()
        .contains("$($i+1)"));
        assert!(failure_hint(ps, "$x = 1.5; $x + \"a\"", "InvalidCastFromStringToDoubleOrSingle").is_some());
        // The same id from a cast has no `+` to blame, and `$i++` is not one.
        assert_eq!(failure_hint(ps, "[int]\"abc\"", "InvalidCastFromStringToInteger"), None);
        assert_eq!(
            failure_hint(ps, "for($i=0;$i -lt 2;$i++){ [int]\"abc\" }", "InvalidCastFromStringToInteger"),
            None
        );
        // An empty string, and PowerShell's own escape, are not doubled quotes.
        assert_eq!(failure_hint(ps, "$_.Trim() -ne ''", "ParserError"), None);
        assert_eq!(failure_hint(ps, "Write-Output 'it''s'", "ParserError"), None);
    }

    /// ca17dda1e14c: the command as the model sent it — a `'` where the
    /// `)` closing `(( … ).Sum` belonged.
    #[test]
    fn an_unclosed_string_is_located() {
        let ps = Shell::PowerShell;
        let err = "The string is missing the terminator: '.\r\n    + FullyQualifiedErrorId : TerminatorExpectedAtEndOfString";
        let cmd = "$c = Get-Content \"main_prompts.txt\"; \"lines=$($c.Count)\"; \"random_count=\" + \
                   (($c | Select-String -Pattern \"<random>\" -AllMatches | ForEach-Object { $_.Matches.Count } \
                   | Measure-Object -Sum).Sum'; \"lines_with_random=\" + ($c | Select-String -Pattern \"<random>\").Count";
        let at = cmd.find(".Sum'").unwrap() + 4;
        assert_eq!(unclosed_quote(cmd), Some((at, '\'')));
        let hint = failure_hint(ps, cmd, err).unwrap();
        assert!(hint.contains(&format!("the ' at character {}", at + 1)), "{hint}");
        assert!(hint.contains("Measure-Object -Sum).Sum`"), "{hint}");

        // Balanced commands have nothing to point at.
        for ok in [
            "'it''s' + \"say \"\"hi\"\"\"",
            "\"a $($t[\"k\"]) b\"; 'x'",
            "\"tick `\" still open\" # it's a comment",
            "Write-Output \"it's\"; Write-Output 'say \"hi\"'",
        ] {
            assert_eq!(unclosed_quote(ok), None, "{ok}");
        }
        // The first string left open is the one named, also inside `$( )`.
        assert_eq!(unclosed_quote("\"n=$($a['k)\""), Some((8, '\'')));
        assert_eq!(unclosed_quote("'a'; \"b"), Some((5, '"')));
        assert_eq!(unclosed_quote("Write-Output \u{2018}hi"), Some((13, '\u{2018}')));
        assert!(failure_hint(ps, "Write-Output \u{2018}hi", err).unwrap().contains("curly quote"));
        // Under cmd.exe the same words mean nothing.
        assert_eq!(failure_hint(Shell::Cmd, "echo 'x", err), None);
        // A script's own unterminated string is the encoding hint's case.
        assert!(failure_hint(ps, "& .\\x.ps1 'a", err).unwrap().contains("byte-order mark"));
    }

    /// 0ffa2ebf12db: the command as the model sent it. PowerShell ran it,
    /// so the only error was Python's, about text Python never should have
    /// been given.
    #[test]
    fn a_backslash_escaped_quote_is_named_without_a_parser_error() {
        let ps = Shell::PowerShell;
        let cmd = "python -c \"\nimport io\nbase = r\\\"C:\\Pograms\\Wildcards\\x-10.txt\\\"\n\
                   for label, p in [(\\\"base\\\", base)]:\n    print(label)\n\"";
        let err = "  File \"<string>\", line 3\r\n    base = r\" C:\\Pograms\\Wildcards\\x-10.txt\\\r\n\
                   SyntaxError: unterminated string literal (detected at line 4)";
        let hint = failure_hint(ps, cmd, err).expect("a hint");
        assert!(hint.contains("not an escape in PowerShell") && hint.contains("write-file"), "{hint}");

        // A path that ends in a backslash, a regex, and a quote handed to a
        // program from a single-quoted string are all fine as written.
        for ok in [
            "Get-ChildItem \"C:\\Pograms\\Wildcards\\\" -Filter *.txt",
            "(Get-Item \"C:\\dir\\\").Name; \"x\" -split \"\\\\\"",
            "python -c 'print(\\\"hi\\\")'",
            "$s = \"say `\"hi`\" and \"\"bye\"\"\"",
        ] {
            assert_eq!(failure_hint(ps, ok, "boom"), None, "{ok}");
        }
        assert_eq!(failure_hint(Shell::Cmd, cmd, err), None, "cmd.exe does read `\\\"`");
    }

    /// f7ec053282d8: a timeout names the ways out, and only offers more
    /// time when there is more to give.
    #[test]
    fn a_timeout_says_how_to_recover() {
        use std::time::Duration;
        let m = timeout_message(Duration::from_secs(30), Duration::from_secs(120));
        assert!(m.starts_with("timeout after 30s\n--- hint ---\n"), "{m}");
        assert!(m.contains("'timeout_secs=N'") && m.contains("up to 120"), "{m}");
        assert!(m.contains("'background=true'"), "{m}");
        let m = timeout_message(Duration::from_secs(120), Duration::from_secs(120));
        assert!(!m.contains("timeout_secs") && m.contains("'background=true'"), "{m}");
    }

    /// 3cd7dbdb2a59: PowerShell's silent exit 1 is explained, and only that.
    #[test]
    fn a_silent_exit_1_is_explained() {
        let ps = Shell::PowerShell;
        let probe = "ollama --version; cargo --version; Get-Command lmstudio,liteparse -ErrorAction SilentlyContinue";
        let hint = silent_exit_hint(ps, probe, 1, "  \r\n").expect("a hint");
        assert!(hint.contains("SilentlyContinue") && hint.contains("$LASTEXITCODE"), "{hint}");
        // Something on stderr, another code, another shell: not this case.
        assert_eq!(silent_exit_hint(ps, probe, 1, "Get-Command : not found"), None);
        assert_eq!(silent_exit_hint(ps, probe, 2, ""), None);
        assert_eq!(silent_exit_hint(Shell::Cmd, "findstr x a.txt", 1, ""), None);
        // A deliberate `exit 1`, in any case and position.
        for cmd in ["if (-not $ok) { exit 1 }", "Write-Output x; EXIT", "exit(1)"] {
            assert_eq!(silent_exit_hint(ps, cmd, 1, ""), None, "{cmd}");
        }
        // Words that only contain "exit" are not an exit statement.
        for cmd in ["cmd /c $LASTEXITCODE", "Get-Item exited.txt", "Test-Exit -Path x", "$exit = 1"] {
            assert!(silent_exit_hint(ps, cmd, 1, "").is_some(), "{cmd}");
        }
        // Run from a file, the exit code means something else.
        let long = format!("Write-Output '{}'", "x".repeat(PWSH_INLINE_MAX));
        assert_eq!(silent_exit_hint(ps, &long, 1, ""), None);
    }

    /// ab36ea73783a: `2>&1` on a program that succeeded comes back as
    /// exit 1, and the way out the hint names gives the real code.
    #[cfg(windows)]
    #[tokio::test]
    async fn redirected_stderr_is_explained() {
        let ps = Shell::PowerShell;
        let run = |command: String| async move {
            let out = pwsh_command(&command).0.output().await.expect("spawn");
            (out.status.code().unwrap(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let ok = "cmd /c \"echo note 1>&2\" 2>&1 | Select-Object -Last 5";
        let (code, stderr) = run(ok.into()).await;
        assert_eq!(code, 1, "{stderr}");
        let hint = redirected_stderr_hint(ps, ok, code, &stderr).expect("a hint");
        assert!(hint.contains("; exit $LASTEXITCODE"), "{hint}");

        for (program_code, expected) in [(0, 0), (3, 3)] {
            let cmd = format!(
                "cmd /c \"echo note 1>&2 & exit {program_code}\" 2>&1 | Select-Object -Last 5; exit $LASTEXITCODE"
            );
            let (code, stderr) = run(cmd.clone()).await;
            assert_eq!(code, expected, "{stderr}");
            // The code is the program's own now, even when it is a 1.
            assert_eq!(redirected_stderr_hint(ps, &cmd, 1, &stderr), None);
        }
        assert_eq!(redirected_stderr_hint(ps, ok, 1, "Get-Item : not found"), None);
        assert_eq!(redirected_stderr_hint(Shell::Cmd, ok, 1, &stderr), None);
    }

    #[test]
    fn only_a_long_command_goes_through_a_file() {
        assert_eq!(long_command_file("Get-ChildItem"), None);
        assert_eq!(long_command_file(&"x".repeat(PWSH_INLINE_MAX)), None);
        let long = format!("Write-Output '{}'", "é".repeat(PWSH_INLINE_MAX));
        let path = long_command_file(&long).expect("a temp file");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), long);
        std::fs::remove_file(&path).unwrap();
        // A quote in the temp path cannot end the string it is named in.
        assert!(run_file_line(Path::new("C:\\it's\\x.ps1")).contains("'C:\\it''s\\x.ps1'"));
    }

    /// 087d70bf3606: a 46 KB command could not be spawned at all (os error
    /// 206). It now runs, as written, and leaves no file behind.
    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_runs_a_command_longer_than_a_command_line() {
        let lines: Vec<String> =
            (0..600).map(|i| format!("'line {i} — \"quoted\", peach fuzz, {}'", "x".repeat(60))).collect();
        let command = format!("$lines = @(\n{}\n)\n$lines.Count; $lines[599]", lines.join(",\n"));
        assert!(command.len() > 40_000);

        let (mut cmd, _) = pwsh_command(&command);
        let script = cmd
            .as_std()
            .get_args()
            .last()
            .and_then(|a| a.to_str())
            .and_then(|a| a.split('\'').nth(1))
            .map(PathBuf::from)
            .expect("the temp script's path");
        assert!(script.is_file());

        let out = cmd.output().await.expect("spawn");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(stdout.starts_with("600"), "{stdout}");
        assert!(stdout.contains("line 599") && stdout.contains("\"quoted\""), "{stdout}");
        assert!(!script.exists(), "the script deletes its own file");

        // `exit` still sets the exit code.
        let (mut cmd, _) = pwsh_command(&format!("# {}\nexit 3", "x".repeat(PWSH_INLINE_MAX)));
        assert_eq!(cmd.output().await.unwrap().status.code(), Some(3));
    }

    /// What PowerShell prints reaches the skill as UTF-8 whatever the
    /// console's code page is. On a cp862 console an em dash used to arrive
    /// as `-` and a Hebrew letter as the lone byte 0x99.
    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_output_is_utf8() {
        // Each PowerShell gets a hidden console of its own, with the
        // system's code page, as under the backend (the frontend starts it
        // with CREATE_NO_WINDOW). Inheriting the test runner's console
        // would make the result depend on the terminal: on a UTF-8 console
        // (chcp 65001) Windows PowerShell 5.1 puts a byte-order mark in
        // front of text piped to a native command, with or without the
        // preamble.
        async fn run(command: &str) -> std::process::Output {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let (mut cmd, _) = pwsh_command(command);
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd.output().await.expect("spawn")
        }
        let utf8 = |out: std::process::Output| String::from_utf8(out.stdout).expect("utf-8");
        let text = "\u{2014}\u{5e9}\u{e9}";
        assert_eq!(utf8(run("[string][char]0x2014 + [char]0x05E9 + [char]0xE9").await).trim_end(), text);

        // Text piped to a native command, and what that command prints.
        let piped = run("[string][char]0x2014 + [char]0x05E9 + [char]0xE9 | findstr /R .").await;
        assert_eq!(utf8(piped).trim_end(), text);
        let piped = run("'a' | findstr .; 'print(2)' | findstr .").await;
        assert_eq!(utf8(piped), "a\r\nprint(2)\r\n", "no byte-order mark in front of piped text");

        // The exit code is still the command's own.
        assert_eq!(run("exit 7").await.status.code(), Some(7));
        assert_eq!(run("Get-Item C:\\no-such-file-here").await.status.code(), Some(1));

        // A command saved to a file because of its length prints UTF-8 too.
        let long = format!("# {}\n[string][char]0x2014", "x".repeat(PWSH_INLINE_MAX));
        assert_eq!(utf8(run(&long).await).trim_end(), "\u{2014}");
    }

    /// PowerShell refuses a `using` statement that is not the script's
    /// first, so such a command runs as written.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_statement_that_must_come_first_still_does() {
        for first in ["using namespace System.Text", "USING namespace System.Text", "#requires -Version 5", "param ($x = 1)"] {
            assert!(must_open_the_script(&format!("  {first}\n1")), "{first}");
        }
        for other in ["$using = 1", "Get-Item .", "parameters", "# a comment"] {
            assert!(!must_open_the_script(other), "{other}");
        }
        let (mut cmd, _) = pwsh_command("using namespace System.Text\n[Encoding]::UTF8.WebName");
        let out = cmd.output().await.expect("spawn");
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), "utf-8");
    }

    #[cfg(windows)]
    #[test]
    fn cmd_hints() {
        // d0d7dd031b68 (an alias, which routing does not catch)
        assert!(failure_hint(Shell::Cmd, "ls", "'ls' is not recognized as an internal or external command,")
            .unwrap()
            .contains("run-pwsh"));
        // 08cee6f916ee
        assert!(failure_hint(Shell::Cmd, "grep -c a f.txt; grep -c b f.txt", "grep: f.txt;: The system cannot find the file")
            .unwrap()
            .contains("`&`"));
        assert_eq!(failure_hint(Shell::Cmd, "echo \"a;b\"", "x"), None);
    }

    /// The bug behind six tickets: quotes inside a `run-cli` line must reach
    /// cmd.exe as typed.
    #[cfg(windows)]
    #[tokio::test]
    async fn cmd_gets_the_line_as_typed() {
        let dir = std::env::temp_dir().join(format!("sica shell quoting {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("two words.txt");
        std::fs::write(&file, "alpha\r\npeach fuzz here\r\nbeta\r\n").unwrap();

        let run = |line: String| async move {
            let out = shell_command(&line).output().await.unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        // 7514f52b417c: a quoted path with spaces.
        let (code, out) = run(format!("type \"{}\"", file.display())).await;
        assert_eq!(code, Some(0), "{out}");
        assert!(out.contains("peach fuzz here"));
        // 708173c0efeb: a quoted search string with a space in it.
        let (code, out) = run(format!("findstr /C:\"peach fuzz\" \"{}\"", file.display())).await;
        assert_eq!(code, Some(0), "{out}");
        assert_eq!(out.trim(), "peach fuzz here");
        // 95a820313c39: a nested `powershell -Command "…"` with escaped quotes.
        let (code, out) = run(format!(
            "powershell -NoProfile -Command \"(Get-Content -Path \\\"{}\\\" | Measure-Object -Line).Lines\"",
            file.display()
        ))
        .await;
        assert_eq!(code, Some(0), "{out}");
        assert_eq!(out.trim(), "3");
    }
}
