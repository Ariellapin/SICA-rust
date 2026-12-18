# Tool-call dialects: a per-provider call format the model can change

2026-12-17 · protocol v34

## Problem

Under the text protocol every model is taught one way to call a tool, the
line in `memory.md`:

    read-file 'src/main.rs' > what the entry point does

Open-source models arrive with a different habit each. A Hermes-template
model wraps a JSON object in `<tool_call>`, Qwen-coder writes
`<function=name><parameter=key>` tags, small models fall back to a JSON
fence. The parser has grown to read all of these (`parse_tool_call`), but
the prompt still asked for the line, so a model kept mixing its trained
wrapper with the contract (`sessions/84` is one recorded case, and
several parser fixes since answer one more mixture each). There was no way
to say "this model writes Hermes calls; ask it for those".

## Decision

A **dialect** is which call form the prompt teaches. It does not change what
the parser accepts.

- `protocol::ToolDialect` — `Line` (default), `Json`, `Hermes`, `Xml` — is a
  field of `LlmOptions`, set per provider by `tool_dialect = "…"` in its
  TOML (Settings › LLM, *Call format*). An empty or unknown word is `line`.
- A dialect other than `Line` adds one system-prompt section
  (`prompt::order::DIALECT`, right after `memory.md`) that says it overrides
  the brief's invocation form and shows the template and a worked example
  (`agents::dialect`). `Line` gets two sentences in the same place that
  only say `set-dialect` exists (about 47 tokens; see the 2026-12-18
  addendum).
- The model can switch for itself: `set-dialect '<name>'`. The harness
  applies it to the live options, so the very next request teaches the new
  form, and emits `Event::ToolDialectChanged`; the frontend writes it into
  the active provider's file, so the next connect starts there.
- `set-dialect` is **unlisted** — a new `Skill::listed()` that keeps a skill
  out of the catalogue and the `tools` array while `resolve` still accepts
  it. The model is told about it in the syntax correction the main loop
  sends after an unreadable call, and in the dialect section (every
  dialect's, `line` included).

## Consequences

- A default connection's envelope options, child charters and child-run
  correction keep their exact bytes (tests pin them). Its prompt did too
  until 2026-12-18, when the `line` pointer went in and every recording was
  re-blessed. Before that the one recording that moved was
  `syntax-correction-renewed`:
  the main loop's correction gained the sentence that offers the switch
  (+85 tokens on each correction, nothing on any other request).
- A non-default dialect costs about 260 prompt tokens per request.
- Switching changes the system prompt, so it drops the provider's prompt
  cache once and re-anchors the usage meter. It is meant to happen once per
  model, not per task.
- The setting is per provider file, which is the unit that names a model.
  Two models behind one provider entry share a dialect; give them an entry
  each.
- Every worked example in the prompt is parsed by the live parser in a test
  (`dialect::tests`), so the prompt cannot teach a shape the harness
  refuses. A new dialect has to pass that test before it can be offered.
- Children (`subagent`, `subagent-fork`, `ralph`, `agent-team`, `workflow`)
  are taught the same dialect: it rides `ToolSubAgent::dialect`, each
  charter takes its call instructions from `dialect::child_form`, and the
  runner's syntax correction uses the same form. They still cannot call
  `set-dialect` and are never offered it — one model, one format, changed
  in one place.
- Under native tool calling the main agent ignores the dialect and
  `set-dialect` refuses, but children are text-protocol even then, so the
  provider's `tool_dialect` still decides how *they* are asked to write a
  call. The Settings control is therefore never greyed out.
- A child charter in a non-default dialect is longer by the template and
  the example (about 150 to 250 tokens, once per child conversation).

## Alternatives

- **Restrict the parser to the chosen dialect.** Rejected: leniency is what
  keeps a turn alive when a model slips, and a model that was just switched
  still has old-format calls in its history to imitate.
- **List `set-dialect` in the catalogue.** One more entry on every request
  of every session, and a re-bless of every recording, for a switch most
  sessions never use.
- **Switch automatically** when the model keeps writing another shape. The
  parser already runs those calls, so the gain is small, and a prompt that
  changes without anyone asking is hard to explain when reading a log. The
  model asking for it leaves a `set-dialect` call in the transcript.
- **A session-scoped dialect** (an event in the session log). The habit
  belongs to the model, not to the conversation; a per-session value would
  have to be relearned in every new session.
- **Model presets that pick the dialect** (`llm::preset`). Left out until
  `model-eval` runs say which dialect each family actually does better
  with; the field is there for a preset to set.

## Addendum, 2026-12-18: the first live run

Run against a local llama.cpp server (a Qwen GGUF) with the new
`--bin live` driver, which starts the real backend in a scratch tree and
prints what the model did.

- All four dialects carried a read-then-write task, and a `subagent` child
  under `xml` wrote its call in xml (seen on the wire through a logging
  pass-through; the session log does not hold child replies).
- **The model could not find `set-dialect` on `line`.** Asked to switch its
  format, it globbed the skills folder, found no such doc and reported that
  the tool does not exist. Told the name, it switched at once. An unlisted
  tool the default prompt never mentions is one the model only meets after
  a failed call, which is not "the model can change it for itself". So
  `prompt_section(Line)` now returns a two-sentence pointer. Cost: 47 tokens
  on every text-mode request, and a re-bless of all 13 recordings (only
  `request_envelope.system`/`fingerprint`, `token_usage.used`, the runtime
  clock and a retry's jitter moved). The catalogue alternative above stays
  rejected: the pointer is shorter than an entry and keeps the tool out of
  the native `tools` array.
- **A fence named in a sentence was read as a broken call.** A final answer
  saying "the fenced ```tool_call``` JSON form" drew a syntax correction.
  `parse_tool_call::opens_tool_call_fence` now requires the fence to open a
  line.
- **A JSON-bodied call's preview showed its arguments swapped**
  (`write-file 'PELICAN' 'answer.txt'`): `serde_json` sorts keys, and the
  preview took the object's values in that order. The call bound them by
  name and ran correctly. `parse_tool_call::preview_values` now orders them
  as the model wrote them, for the `json` and `hermes` dialects and for
  native calls alike.
- Left as found: the model sometimes writes an invented `tool_result` after
  its call, of which the harness runs only the call.
