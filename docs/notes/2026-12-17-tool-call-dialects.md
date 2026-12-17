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
  (`agents::dialect`). `Line` adds nothing.
- The model can switch for itself: `set-dialect '<name>'`. The harness
  applies it to the live options, so the very next request teaches the new
  form, and emits `Event::ToolDialectChanged`; the frontend writes it into
  the active provider's file, so the next connect starts there.
- `set-dialect` is **unlisted** — a new `Skill::listed()` that keeps a skill
  out of the catalogue and the `tools` array while `resolve` still accepts
  it. The model is told about it in the syntax correction the main loop
  sends after an unreadable call, and in the dialect section.

## Consequences

- A default connection's prompt, envelope options and child-run correction
  keep their exact bytes (tests pin all three), so no recording was
  re-priced. The one recording that moved is `syntax-correction-renewed`:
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
