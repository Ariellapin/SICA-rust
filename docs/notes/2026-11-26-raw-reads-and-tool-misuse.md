# A read returns the file, and other ways a tool call goes wrong

2026-11-26

## Problem

`sessions/123` and `sessions/124` are the same `/wildcards` run four days
apart. `123` ran into the 12-hop limit twice and needed two auto-continues
to finish; `124` opens with the same six reads. Read call by call, almost
every wasted hop is the model using a tool "wrongly" — and in almost every
case the tool had led it there. Hops are counted over both sessions.

| What the model did | Hops | Why |
| --- | --- | --- |
| Read one 8 KB instructions file 5 times (`123`) / 6 times (`124`): whole, whole again, `start=1 end=90`, `1-32`, `33-167`, then `Get-Content -Raw` | 12 | Every result over 2 000 bytes from a call with an expectation went through the expectation summariser. The model asked for "full raw content" and got ten lines *about* the file, with nothing saying they were a summary. It concluded the tool was truncating and tried smaller ranges. It never saw the file. |
| Read a 63 KB file in two calls only to be allowed to overwrite it | 2 | A plain read returned the first 48 KB — 12 K tokens of a head nobody chose — before saying how long the file was. |
| Wrote 111 one-line prompts in four parts, then repaired three merged lines | 5 | No part ended in `\n`. `append` adds exactly where the file ends, so each part continued the last line of the one before. `wrote N bytes` / `appended N bytes` showed nothing. The skill doc's own example had no `\n` either. |
| Sent a PowerShell one-liner with a `'` where a `)` belonged (ticket `ca17dda1e14c`) | 1 | The model's slip. But PowerShell reports it at `(:) []` — no position — so the result could not say where. |
| Read `skills/wildcards.md` twice, globbed, read the script, to find a command | 8 | The skill doc's last line was cut off at `run-pwsh ` with no command. |

So the causes are three, in order of cost:

1. **A result that is not what the tool says it returns.** The summariser
   silently replaced tool output with a paraphrase. For most tools that is
   the point (a 30 KB build log), but `read-file` is the tool a model calls
   *to have the text*, and there was no call that returned it.
2. **A result that hides the consequence of the call.** `appended 13819
   bytes` is true and useless when the bytes landed mid-line.
3. **An error with no location.** One more for `shell::failure_hint`'s list.

## Decision

**`read-file` returns the file.** Its output is never summarised
(`subagent.rs`, the `READ_FILE_NAME` exemption). The skill bounds its own
size instead:

- A plain `read-file '<path>'` returns the whole file when its numbered text
  fits one call (`READ_FILE_MAX_BYTES`, 48 KB).
- When it does not fit, the plain read returns a **map** and reads nothing
  (`builtins::file_map`): lines, bytes, an estimate in tokens, the longest
  line, an outline — headings and definitions when the file has them
  (`is_landmark`), otherwise an even sample of its lines, each cut to 100
  characters — and the three calls that read it, with numbers that fit this
  file: a `start`/`end` range, `grep`, or `'full=true'`.
- `'full=true'` is the old plain read: page after page, each ending with the
  `[read-file: output capped …]` line that names the next range.
- `start` / `end` are unchanged.

The map is computed, not asked of the model: it costs no request, cannot
misquote, and is the same on every call.

**A summary says it is one, and keeps what it replaced.** Every other tool's
summarised result now ends with `[this is a summary of N bytes of output,
written for your expectation; the exact output is saved to <path> — read-file
it when you need the text itself]`. The raw text goes to
`spill/<session>/…` through the same `spill::write` the oversized outputs
use (`ToolSubAgent::keep_raw`). Combined with the first decision that path
is a way out that works: the read of it comes back raw.

**`write-file` reports an open last line.** A write of several lines whose
last has no line break says an append would continue it; an append that
does land mid-line says so (`JOINED_NOTE`, `OPEN_LINE_NOTE`). The file is
written exactly as asked either way — inserting the newline would corrupt
the files that really are split mid-line (one long JSON line written in
parts). The doc's example now ends each part with `\n`.

**An unclosed PowerShell string is located** (`shell::unclosed_quote`), see
the ticket.

`skills/wildcards.md` got its command back.

## Consequences

- A read can now put up to 48 KB (about 12 K tokens) into the conversation
  where it used to put ten lines. That is what a native-mode call (no
  expectation) and a call without a summariser already did; pruning and
  compaction are the backstop. If small windows suffer, lower
  `READ_FILE_MAX_BYTES` — the map takes over at whatever the cap is.
- The first call on a long file returns no content. A model that wants the
  top of the file pays one more call; one that wanted a single function
  saves 12 K tokens. `ReadBeforeEdit` counts the map as a read, as it counts
  a partial page.
- Each summarised result leaves a file of at most 48 KB under `spill/`.
- `read-file`'s catalogue description grew by about 21 tokens, so every
  replay recording's `token_usage` moved by that much and all ten were
  re-blessed; nothing else in them changed. `read-file-is-the-file` is new:
  it fails against the previous backend, where the scripted final answer is
  consumed as the summary of the read.
- An unterminated-string failure carries a hint, so it no longer opens a
  ticket.

## Alternatives

- **Raise the summariser threshold for `read-file`** instead of exempting
  it. Any threshold keeps a size at which the model asks for text and gets
  prose; the skill's own cap already bounds the cost.
- **An opt-out per call** (`'raw=true'` on any tool). The model would have
  to know results are summarised to ask for it, which is the thing it did
  not know. Naming the saved file in the summary reaches the same text with
  no new argument.
- **Let the summariser write the "analysis" of a long file.** It sees 32 KB
  of head and tail, costs a request, and can misquote line numbers. An
  outline with real line numbers is what the next call needs.
- **Make `append` insert the missing newline.** Silent, and wrong for a file
  split mid-line.
