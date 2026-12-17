# The nine tickets open on 2026-12-17

2026-12-17

## Problem

Nine tickets were open or had a failed investigation, from sessions 137,
139, 140 and 141. Read together they were six causes.

| Tickets | What happened | Whose fault |
| --- | --- | --- |
| `a7c09a07bb1f`, `b9900f34082a` | `run-pwsh '…"avg=$(…)" > whether the 113 prompts satisfy the contract'`: the expectation written inside the argument's own quotes. No ` > ` sat outside them, the whole span became the command, and PowerShell read ` > whether` as a redirect. | Harness: the parser. |
| `0e9cd6118320` | `grep 'fn parse(\|fn arity('` was a "bad regex". `\|` is GNU grep's basic-syntax alternation; in a Rust regex it is a literal pipe, and the bare `(` opened a group. | Model's habit, answered with an error about a group it never meant. |
| `0f5bc7048b33` | Session 140 sent an image to a llama.cpp server with no vision projector. Every request got HTTP 500, each turn spent five retries on it, and auto-continue repeated the turn twice more. The log said "HTTP 500" fifteen times and never why. | Harness: the body that said why was dropped. |
| `b0bac7de2ac0` | A turn spent its one syntax correction on hop 2, made five good calls, and was ended as `bad-call` by a second slip on hop 7. | Harness: the budget was per turn. |
| `cf50b4508430`, `d5309ff6494e`, `056e6901607d` | The session opened to fix `a7c09a07bb1f` ran `cargo test` on its own half-written edit. Two compile errors and one failing test were each filed as a failed tool. | Nobody's. The tool worked. |
| `001d6c9e50a2` | A script the model had just written had no `#>` to close its header comment. PowerShell said so, with the file and line, and the model fixed it on the next hop. | Model's slip, already well reported. |

Four of the nine had also been investigated, and all four investigations
ended "the run never reported a structured finding". Each run *had*
written one, in a shape the runner did not read.

## Decision

- **An expectation inside the argument's quotes is still the expectation**
  (`parse_tool_call::split_inside_open_quote`). It is tried last, after the
  two readings that find a ` > ` outside the quotes, and only when the
  intent is not in doubt: the argument's closing quote ends the line, the
  ` > ` comes straight after a quote that closed the command, and what
  follows is a phrase. A redirect target is one word and follows a word,
  so `'Get-Content a.txt > out.txt and count'` stays one command.
- **`grep` reads `\|` as GNU basic syntax when the Rust reading fails.**
  "Fails" means the pattern does not compile, or compiles and matches
  nothing. `gnu_basic_to_rust` swaps the escaped and bare forms of
  `| ( ) { } + ?`. The result starts with a line saying how the pattern
  was read. A `\|` that matches as a literal pipe is left alone, so a
  search for a markdown table's `\|` still works.
- **An HTTP failure carries what the server said.** `llm::retry::classify`
  kept only the status; it now appends the error body's `message` (or the
  body itself), capped at 200 characters. The retry rows, the final error
  and the ticket all show it.
- **Images a server refuses are replaced by a note, and the request is
  sent once more** (`llm::client::strip_refused_images`). The note quotes
  the server and tells the model to say it cannot see the image. Without
  this the image stays in the history and every later request of the
  session fails the same way. It follows the existing
  `effort_off_kwargs` pattern: a feature the server refuses is dropped and
  the request repeated, inside the client, at most once.
- **A call that parses renews the syntax correction.** The budget is one
  correction per run of miscalls, in `chat.rs` and in `runner.rs`. Two
  miscalls in a row still end the turn as `bad-call`. The hop limit bounds
  a model that alternates, because every good call costs a hop.
- **cargo's verdict on the code is not a failed tool**
  (`idealist::analyzer::is_build_verdict`). A `run-cli` / `run-pwsh` result
  holding `error: could not compile`, `error: test failed, to rerun pass`
  or `test result: FAILED.` is not filed.
- **The runner reads a finding in four more shapes**
  (`runner::structured_argument`, `bare_structured`, `later_structured`):
  its fields as one `<parameter=…>` tag each; its fields as the fence's
  `args` object; the JSON object as the whole reply with no call around
  it; and a second fence in the same reply when the first one was empty.
  All four still go through the schema check, so prose is still not a
  result.
- **`001d6c9e50a2` gets no code.** The error named the file, the line and
  the missing terminator. It is closed as noise.

## Consequences

- A session whose model server cannot take images now gets an answer that
  says so, instead of an error. The image is still in the session log; it
  is only left out of the request. The operator sees no `LogLine` for the
  resend, because the client has no event sink — the model's reply is how
  they learn. Loading a vision model makes later requests carry the image
  again with no other change.
- Tickets for HTTP failures now fingerprint on the server's reason, so two
  different 500s are two tickets.
- A compile error caused by the harness itself (an edit applied wrongly,
  say) would no longer be filed from the `cargo` result. The `edit-file` /
  `write-file` result is where that would have to show.
- A long turn can now receive several syntax corrections, each ~150 tokens
  of history.
- `snapshots/syntax-correction-renewed` covers the turn-loop change. It
  fails on a backend without the fix: the turn ends `bad-call` and
  `out.txt` is never written.

## Alternatives

- **Classify the image refusal as fatal and stop there.** The turn would
  fail once instead of fifteen times, but the session would stay unusable
  until the user rewound past the image.
- **Translate `\|` always.** Rejected: `\|` is the correct Rust pattern for
  a literal pipe, and it must keep working when it matches.
- **Do not file a script error PowerShell locates in a `.ps1` file**, which
  would have covered `001d6c9e50a2`. Rejected: the last time a written
  script failed (`801368d6d801`) the cause was `write-file` mangling its
  content, and the ticket is how that was found.
- **Give the turn two corrections outright.** Rejected: two miscalls in a
  row are a model that did not understand the first correction, and a
  third identical reply is the likely result.
