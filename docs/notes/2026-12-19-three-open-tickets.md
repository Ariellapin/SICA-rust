# The three tickets open on 2026-12-19

2026-12-19

## Problem

Session 142 left three tickets.

| Ticket | What happened | Whose fault |
| --- | --- | --- |
| `1f2135a891c4` | `run-pwsh '…' background='true' > …`: a bare name with a quoted value. The parser read `'key=value'` and `key=value` but not this, so the whole tail became part of the command. | Harness: the parser. |
| `ab36ea73783a` | `cargo check … 2>&1 \| Select-Object -Last 25` finished cleanly and came back `exit=1`. Windows PowerShell 5.1 turns a program's redirected stderr into error records and then exits 1, whatever the program's code was. | PowerShell, unexplained by the harness. |
| `455d30bafd28` | `grep` in `<repo>\src`, which does not exist. The next call found the real layout. | Model's guess, answered with a bare error. |

## Decision

- **`key='value'` is a named argument** (`parse_tool_call::peel_quoted_value_kv`,
  and `tokenize_args` for skills with several positionals). The value may
  hold spaces. For a one-argument skill it must follow the quote that closed
  the argument, so `X='y'` inside a command stays in the command.
- **The `2>&1` exit code is explained** (`shell::redirected_stderr_hint`).
  The hint says the code proves nothing either way, and how to get the real
  one: leave `2>&1` out, or end with `; exit $LASTEXITCODE`.
- **`grep` on a missing path names the nearest folder that exists and the
  folders in it**, when that folder is inside the working directory. It is no
  longer filed, as a missing file for `read-file` is not.

## Consequences

- A failure that carries a hint is not filed, so a program that really failed
  under `2>&1` no longer opens a ticket. The model still sees its output.

## Alternatives

- **Append `; exit $LASTEXITCODE` to every command.** Rejected: it hides a
  failing cmdlet after a successful program, and `$LASTEXITCODE` is empty when
  no program ran.
- **Report such a call as ok.** Rejected: the program's real code is lost by
  then, and a failed build would read as a success.
