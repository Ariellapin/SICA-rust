---
name: run-pwsh
description: Execute a PowerShell command on the host. Preferred on Windows.
---
Run a command through PowerShell. Use this instead of `run-cli` when the host
is Windows and you need PowerShell-specific cmdlets, aliases, or PATH lookup
behaviour (notably: anything that fails under `cmd.exe` with
`is not recognized as an internal or external command`).

Args (JSON):

```
{
  "command": "Get-ChildItem | Measure-Object",
  "cwd":     "."
}
```

One-line form:

    run-pwsh '<command>' > <what you want to know>

The command reaches PowerShell exactly as written between the outer quotes:
backslashes are literal (`C:\new\raw` stays a path, `\s+` stays a regex),
and quotes inside it are fine (`-ne ' '`, `"it's"`). So do not double
(`''`) or backslash-escape (`\"`) the quotes inside it. Put the
` > <expectation>` straight after the closing quote. PowerShell's own
escape is the backtick, so a `\"` inside a double-quoted string ends it:
for `python -c` or `node -e` use single quotes inside the script, or save
the script with `write-file` and run the file.

In a double-quoted string, `"$i:"` reads as a drive-qualified variable —
write `"${i}:"`. `+` takes its type from the value on its left, so
`($i+1) + ": "` tries to read `": "` as a number — write `"$($i+1): "`. A
script with non-ASCII text needs a UTF-8 byte-order mark for Windows
PowerShell to read it; `write-file` adds one to `.ps1` files.

Behaviour:
- Windows: invokes `powershell -NoLogo -NoProfile -NonInteractive -Command <command>`.
  Falls back to `pwsh` (PowerShell Core) if `powershell.exe` is missing.
- Non-Windows: invokes `pwsh -NoLogo -NoProfile -NonInteractive -Command <command>`.
- Stdout and stderr are each capped to **32 KiB** before being returned.
- A command still running after **30 seconds** (or its `timeout_secs`) is not
  stopped: it carries on as a background job, and the result shows what it
  printed so far and the job id. Inside a subagent it is stopped instead.
- The outcome `ok` mirrors the child exit code (0 = ok). A bare `exit=1` from
  a command that was interrupted is the interruption, not the command failing.
- Before deleting or moving anything, check the resolved absolute path. Do not
  assign to automatic variables such as `$HOME`, `$PWD` or `$Error`.
- A failure with a known cause ends with a `--- hint ---` section saying how
  to fix it.
