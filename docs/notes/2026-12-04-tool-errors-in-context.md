# What the model sees when a tool fails

2026-12-04

## Problem

Two tickets from `sessions/126` were open, and both were failures the model
could not read the cause of.

| Ticket | What happened | Why the result did not help |
| --- | --- | --- |
| `0ffa2ebf12db` | `run-pwsh 'python -c "…\"…\"…"'` failed with a Python `SyntaxError`. | PowerShell's escape is the backtick, so each `\"` ended the string. PowerShell still parsed the pieces, so there was no `ParserError`, and the hint for backslash-escaped quotes fired only on one. The model blamed "a trailing backslash". |
| `801368d6d801` | A script the model had just written failed with `Test-Path : Illegal characters in path`. | The script held `"C:\…\add-ID-to-prompt\run-add_ids.bat"`. `write-file` has two arguments, so its content has escapes decoded, and `\r` became a carriage return. `wrote 2967 bytes` showed nothing. The model found it three hops later. |

The second is the harness's bug. The first is the model's slip, answered
with an error about text it never wrote.

The same session was read for a wider question: does a tool's error reach
the model whole, and in a form it can reason from?

## What reaches the context

- **A failed result is never rewritten.** The expectation summariser and
  the spill digest both run on `ok` outcomes only (`subagent.rs`), so the
  model gets the tool's own text: `exit=N`, stdout, stderr, and the
  `--- hint ---` when the cause is recognised.
- **It stays while it is recent.** Pruning touches only results over
  8 192 bytes that are older than the tail compaction keeps, and leaves
  4 096 bytes of head and 1 024 of tail. For a shell failure the tail is
  the end of stderr and the hint.
- **It survives compaction as a line.** The checkpoint has an
  `## Errors and Fixes` section and the directive asks for exact error
  strings. A long result is cut to head and tail before the summariser
  sees it, not to its head.
- **The model's reasoning before the call does not come back.** Reasoning
  is logged (`AssistantMessage.reasoning`) and shown in the GUI, and is
  not part of any later request. After a failure the model has its own
  visible text, the call and the result. It does not have why it chose
  the call. This is how the providers' chat templates work, and one hop
  of `sessions/126` held 6 600 tokens of reasoning.
- **Every result is a JSON string.** `tool_result_message` wraps the text
  as `{"skill":…,"ok":false,"summary":"…"}`. A multi-line PowerShell error
  is one line with `\r\n` in it, every backslash is doubled and every `"`
  is `\"`. The model said so itself in `sessions/126`: "the read-file
  display is ambiguous about whether that's a literal `\r` or a real
  carriage return". This is not changed here; see Alternatives.

## Decision

**A `\"` that ends a string is named, whatever failed.**
`shell::backslash_quote_ends_string` looks for a double-quoted string
closed by a `"` with a backslash before it and more of the word after it
(`r\"C:\x`, `(\"base\"`). The hint says the string ended there and gives
the two ways out: single quotes inside, or `write-file` the script and
run the file. A path ending in a backslash and a `\"` inside a
single-quoted string are not matched.

**The argument decoder leaves a Windows path's `\r` and `\t` alone.** In
`parse_tool_call::tokenize_args` a `\r` is a carriage return only when a
line feed follows it, and a `\t` is a TAB unless the text before it is a
path that opens with a drive (`C:\…`), either the word it is in or
everything since the quote that opened it. `\n` is always a line break.

**An unknown skill is told the names nearest to it**
(`SkillRegistry::unknown_skill_message`): the same name in another
spelling, or the skills sharing a word with it. The bare `unknown skill
` + name left the model to guess again.

## Consequences

- `C:\new` in the content of a `write-file` call is still a line break.
  Nothing tells a path's `\n` from the `\n` the call form asks for.
  `skills/write-file.md` says to write `C:\\new` or `C:/new`.
- A TAB written straight after a drive path with nothing between
  (`C:\x.txt\tnext`) now stays `\t`. A space, a quote or a line break
  before it keeps it a TAB.
- A lone `\r` in a `grep` or `edit-file` argument reaches the tool as the
  two characters. For a regex that is the same carriage return.
- A failure with the new hint is a caller error to the idealist, so it no
  longer opens a ticket.
- No catalogue description changed, so no recording's `token_usage`
  moved. All eleven replay scenarios pass unblessed.

## Alternatives

- **Send results as plain text instead of JSON.** It would remove the
  doubled backslashes and the `\"` that the model then copies into its
  commands. Not done here: the JSON string is also what stops fetched
  text from closing the block and forging a result, `memory.md` teaches
  the format, the frontend parses it, and every recording would be
  re-priced. It needs its own decision.
- **Replay the last reasoning after a failed call.** It would give the
  model its own plan back. It costs the reasoning's tokens on every
  retry, and most chat templates drop it anyway.
- **Decode no escapes in a path-like run at all.** `\n` cannot be told
  apart: `cd C:\work\npython x.py` and `C:\proj\node_modules` are both
  common.
- **Have `write-file` report a control character it wrote.** A note on
  every tab-indented file is noise; fixing the decoder removes the cause.
