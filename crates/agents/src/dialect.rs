//! The text protocol's call syntax, per model (protocol v34).
//!
//! `parse_tool_call` reads four shapes of call whatever the setting: the
//! contract's line, a ```` ```tool_call ```` JSON fence, a Hermes
//! `<tool_call>` JSON envelope, and Qwen's `<function=…><parameter=…>`
//! tags. What a *dialect* decides is which of them the prompt teaches. A
//! model whose chat template trained it on one wrapper tends to mix that
//! wrapper with the contract's line (`sessions/84`), and asking it for the
//! shape it already knows is cheaper than repairing the mixture.
//!
//! Two things set it:
//!
//! - the provider file (`tool_dialect = "hermes"`, Settings › LLM), sent
//!   with `ConnectLlm` as `LlmOptions::tool_dialect`;
//! - the model itself, with [`SET_DIALECT_NAME`]. That tool is a harness
//!   control — its body runs in `backend::chat`, which holds the live
//!   options — and it is deliberately *unlisted* ([`Skill::listed`]): a
//!   catalogue entry would cost every request of every session its tokens
//!   for a switch most sessions never touch. The model is told about it
//!   where it matters, in the correction it gets after a call that could
//!   not be read ([`crate::runner::syntax_correction_in`]) and in the
//!   dialect section of the prompt.
//!
//! `Line` contributes no prompt section at all, so a default connection's
//! system prompt is byte-for-byte what it was before dialects existed.

use async_trait::async_trait;
use protocol::ToolDialect;
use serde_json::Value;

use crate::skill::{Skill, SkillContext, SkillOutcome};

pub const SET_DIALECT_NAME: &str = "set-dialect";

/// How one call is written in `dialect`, as a template the model fills in.
/// Indented four spaces so it reads as a block in prose and in markdown.
pub fn call_form(dialect: ToolDialect) -> &'static str {
    match dialect {
        ToolDialect::Line => "    <skill-name> '<arg1>' '<arg2>' > <what you want to learn>",
        ToolDialect::Json => concat!(
            "    ```tool_call\n",
            "    {\"skill\": \"<skill-name>\", \"args\": {\"<arg-name>\": \"<value>\"}, ",
            "\"expectation\": \"<what you want to learn>\"}\n",
            "    ```",
        ),
        ToolDialect::Hermes => concat!(
            "    <tool_call>\n",
            "    {\"name\": \"<skill-name>\", \"arguments\": {\"<arg-name>\": \"<value>\"}, ",
            "\"expectation\": \"<what you want to learn>\"}\n",
            "    </tool_call>",
        ),
        ToolDialect::Xml => concat!(
            "    <tool_call>\n",
            "    <function=<skill-name>>\n",
            "    <parameter=<arg-name>>\n",
            "    <value, exactly as it should arrive — no quotes, no escapes>\n",
            "    </parameter>\n",
            "    <parameter=expectation>\n",
            "    <what you want to learn>\n",
            "    </parameter>\n",
            "    </function>\n",
            "    </tool_call>",
        ),
    }
}

/// A worked call in `dialect`: `read-file` on one path. The tests parse
/// each of these with the live parser, so the prompt can never teach a
/// shape the harness does not read.
pub fn example(dialect: ToolDialect) -> &'static str {
    match dialect {
        ToolDialect::Line => "    read-file 'src/main.rs' > what the entry point does",
        ToolDialect::Json => concat!(
            "    ```tool_call\n",
            "    {\"skill\": \"read-file\", \"args\": {\"path\": \"src/main.rs\"}, ",
            "\"expectation\": \"what the entry point does\"}\n",
            "    ```",
        ),
        ToolDialect::Hermes => concat!(
            "    <tool_call>\n",
            "    {\"name\": \"read-file\", \"arguments\": {\"path\": \"src/main.rs\"}, ",
            "\"expectation\": \"what the entry point does\"}\n",
            "    </tool_call>",
        ),
        ToolDialect::Xml => concat!(
            "    <tool_call>\n",
            "    <function=read-file>\n",
            "    <parameter=path>\n",
            "    src/main.rs\n",
            "    </parameter>\n",
            "    <parameter=expectation>\n",
            "    what the entry point does\n",
            "    </parameter>\n",
            "    </function>\n",
            "    </tool_call>",
        ),
    }
}

/// Every dialect by name with a few words on its shape — what a model is
/// shown when it may pick one.
pub fn choices() -> String {
    "`line` (one line: skill 'arg' > expectation), `json` (a ```tool_call fence \
     around one JSON object), `hermes` (a <tool_call> tag around one JSON object), \
     `xml` (<function=name> with <parameter=key> tags)"
        .to_string()
}

/// One sentence telling the model it can change the format itself.
pub fn switch_hint() -> String {
    format!(
        "If another call format comes more naturally to you, switch to it with \
         `{SET_DIALECT_NAME} '<name>'` — {} — and it stays in force for this model.",
        choices()
    )
}

/// How arguments are named in a dialect that names them. Empty for `Line`,
/// whose arguments are positional.
fn naming_rule(dialect: ToolDialect) -> &'static str {
    match dialect {
        ToolDialect::Line => "",
        ToolDialect::Xml => {
            "Name each argument as the skill's catalogue entry names it (the words in \
             angle brackets), one `<parameter=…>` block per argument. The `expectation` \
             parameter is a short phrase saying what you want to know from the result."
        }
        ToolDialect::Json | ToolDialect::Hermes => {
            "Name each argument as the skill's catalogue entry names it (the words in \
             angle brackets). `expectation` is a short phrase saying what you want to \
             know from the result. The object must be valid JSON: escape line breaks \
             in a value as `\\n` and double quotes as `\\\"`."
        }
    }
}

/// The call instructions inside a *child's* system prompt (`subagent`,
/// `ralph`, `agent-team`, `workflow`), from "reply with" to the blank line
/// before the hop budget. A delegated conversation is always text-protocol
/// and has no `memory.md` to override, so each charter states the form
/// itself; this is the part of that sentence the dialect decides.
///
/// For `Line` it is exactly the text the four charters each carried before
/// dialects existed, so a default connection's children read the same
/// prompt they always did.
pub fn child_form(dialect: ToolDialect) -> String {
    match dialect {
        ToolDialect::Line => "reply with a SINGLE line of exactly this form and nothing \
                              else:\n\n\
                              <skill-name> '<arg1>' '<arg2>' > <what you want to learn>\n\n"
            .to_string(),
        other => format!(
            "reply with exactly this form and nothing else:\n\n\
             {}\n\n\
             For example:\n\n\
             {}\n\n\
             {}\n\n",
            call_form(other),
            example(other),
            naming_rule(other),
        ),
    }
}

/// The system-prompt section for a connection's dialect. A dialect other
/// than the default gets the form, an example and the naming rule, since the
/// section has to override what `memory.md` teaches. [`ToolDialect::Line`]
/// gets two sentences that only say the switch exists: live, 2026-12-18, a
/// model asked to change its format on `line` searched the skills folder for
/// `set-dialect`, found nothing, and concluded there was no such tool.
pub fn prompt_section(dialect: ToolDialect) -> Option<String> {
    if dialect == ToolDialect::Line {
        return Some(format!(
            "## Tool-call format: line\n\n\
             The invocation form above is one of four this harness reads. \
             `{SET_DIALECT_NAME} '<name>'` switches to another and is not in the \
             catalogue: `json`, `hermes` or `xml`."
        ));
    }
    let names = naming_rule(dialect);
    Some(format!(
        "## Tool-call format: {label}\n\n\
         This overrides the invocation form described above. Write every tool call \
         in exactly this form, alone in the message:\n\n{form}\n\n\
         For example:\n\n{example}\n\n\
         {names} The rules above still hold: one call per message, then wait for \
         the result.\n\n\
         `{SET_DIALECT_NAME} '<name>'` changes this format — {choices}.",
        label = dialect.label(),
        form = call_form(dialect),
        example = example(dialect),
        choices = choices(),
    ))
}

/// What `set-dialect` answers after a switch: the new form, spelled out,
/// since the result is the first place the model reads it.
pub fn switched_message(dialect: ToolDialect) -> String {
    format!(
        "tool-call format is now `{}`. From your next call on, write every call \
         in this form:\n\n{}\n\nFor example:\n\n{}",
        dialect.label(),
        call_form(dialect),
        example(dialect),
    )
}

/// What `set-dialect` answers to a name it does not know.
pub fn unknown_message(given: &str) -> String {
    let given = given.trim();
    let what = if given.is_empty() {
        "missing `dialect` arg".to_string()
    } else {
        format!("unknown dialect `{given}`")
    };
    format!("{what} — nothing changed. Choose one of: {}.", choices())
}

/// Read the tool's argument. `Err` carries the message for the model.
pub fn parse_arg(args: &Value) -> Result<ToolDialect, String> {
    let given = args.get("dialect").and_then(Value::as_str).unwrap_or("");
    ToolDialect::parse(given).ok_or_else(|| unknown_message(given))
}

/// Switch the call syntax the text protocol teaches this model. Handled by
/// the harness (see module docs); this stub carries the name and the
/// argument so the parser and `resolve` know the call.
pub struct SetDialect;

#[async_trait]
impl Skill for SetDialect {
    fn name(&self) -> &str {
        SET_DIALECT_NAME
    }
    fn description(&self) -> &str {
        "Change the format tool calls are written in: line, json, hermes or xml."
    }
    fn positional_args(&self) -> Vec<String> {
        vec!["dialect".into()]
    }
    fn listed(&self) -> bool {
        false
    }
    fn user_invocable(&self) -> bool {
        false
    }
    async fn run(&self, _args: Value, _ctx: SkillContext) -> SkillOutcome {
        SkillOutcome {
            ok: false,
            summary: format!(
                "`{SET_DIALECT_NAME}` is handled by the harness loop, not by a skill body — \
                 this call should never have been dispatched"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_tool_call::extract_for;

    fn arity(name: &str) -> Option<usize> {
        match name {
            "read-file" | SET_DIALECT_NAME => Some(1),
            _ => None,
        }
    }

    /// The prompt must never teach a shape the parser refuses: every
    /// dialect's worked example is a `read-file` call on the same path.
    #[test]
    fn every_dialects_example_is_a_call_the_parser_reads() {
        for dialect in ToolDialect::ALL {
            let reply = format!("I'll look at the entry point.\n\n{}", example(dialect));
            let call = extract_for(&reply, arity)
                .unwrap_or_else(|| panic!("{} example did not parse", dialect.label()));
            assert_eq!(call.skill, "read-file", "{}", dialect.label());
            assert_eq!(
                call.expectation, "what the entry point does",
                "{} expectation", dialect.label()
            );
            let path = match &call.args_json {
                Some(json) => json.get("path").and_then(Value::as_str).unwrap_or("").to_string(),
                None => call.raw_args.first().cloned().unwrap_or_default(),
            };
            assert_eq!(path.trim(), "src/main.rs", "{} path", dialect.label());
        }
    }

    /// A model writes the example without the prompt's indentation.
    #[test]
    fn examples_parse_without_their_indentation_too() {
        for dialect in ToolDialect::ALL {
            let flat: String = example(dialect)
                .lines()
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            let call = extract_for(&flat, arity)
                .unwrap_or_else(|| panic!("{} flat example did not parse", dialect.label()));
            assert_eq!(call.skill, "read-file", "{}", dialect.label());
        }
    }

    /// The switch itself has to be callable from inside any dialect.
    #[test]
    fn set_dialect_is_readable_in_every_dialect() {
        let calls = [
            "set-dialect 'hermes' > the format changes".to_string(),
            "```tool_call\n{\"skill\": \"set-dialect\", \"args\": {\"dialect\": \"hermes\"}}\n```".to_string(),
            "<tool_call>\n{\"name\": \"set-dialect\", \"arguments\": {\"dialect\": \"hermes\"}}\n</tool_call>".to_string(),
            "<tool_call>\n<function=set-dialect>\n<parameter=dialect>\nhermes\n</parameter>\n</function>\n</tool_call>".to_string(),
        ];
        for reply in calls {
            let call = extract_for(&reply, arity).unwrap_or_else(|| panic!("unread: {reply}"));
            assert_eq!(call.skill, SET_DIALECT_NAME);
            let mut reg = crate::registry::SkillRegistry::new();
            reg.register(std::sync::Arc::new(SetDialect));
            let (_, args) = reg.resolve(&call).expect("resolves");
            assert_eq!(parse_arg(&args), Ok(ToolDialect::Hermes), "{reply}");
        }
    }

    /// The four child charters each carried this sentence verbatim before
    /// dialects existed; a default connection's children must still read it.
    #[test]
    fn a_default_childs_call_instructions_keep_their_bytes() {
        assert_eq!(
            child_form(ToolDialect::Line),
            "reply with a SINGLE line of exactly this form and nothing else:\n\n\
             <skill-name> '<arg1>' '<arg2>' > <what you want to learn>\n\n"
        );
    }

    #[test]
    fn a_childs_call_instructions_show_the_dialects_form_and_example() {
        for dialect in [ToolDialect::Json, ToolDialect::Hermes, ToolDialect::Xml] {
            let form = child_form(dialect);
            assert!(form.contains(call_form(dialect)), "{form}");
            assert!(form.contains(example(dialect)), "{form}");
            assert!(form.contains("Name each argument"), "{form}");
            assert!(!form.contains("SINGLE line"), "{form}");
            assert!(form.ends_with("\n\n"), "the hop budget follows on its own line");
            // A child is never offered a switch it cannot call.
            assert!(!form.contains(SET_DIALECT_NAME), "{form}");
        }
    }

    #[test]
    fn every_dialects_section_names_the_switch() {
        // The default's section is a pointer, not a lesson: it must stay
        // short, because every request on every default connection pays it.
        let line = prompt_section(ToolDialect::Line).unwrap();
        assert!(line.contains(SET_DIALECT_NAME));
        assert!(line.len() < 220, "{} bytes: {line}", line.len());
        assert!(!line.contains("{{"), "{line}");
        for dialect in [ToolDialect::Json, ToolDialect::Hermes, ToolDialect::Xml] {
            let section = prompt_section(dialect).unwrap();
            assert!(section.contains(dialect.label()));
            assert!(section.contains(example(dialect)));
            assert!(section.contains(SET_DIALECT_NAME));
            // Strict interpolation would read `{{…}}` as a variable.
            assert!(!section.contains("{{"), "{section}");
        }
    }

    #[test]
    fn an_unknown_name_lists_the_choices() {
        let err = parse_arg(&serde_json::json!({ "dialect": "yaml" })).unwrap_err();
        assert!(err.contains("unknown dialect `yaml`"), "{err}");
        for dialect in ToolDialect::ALL {
            assert!(err.contains(&format!("`{}`", dialect.label())), "{err}");
        }
        assert!(parse_arg(&serde_json::json!({})).unwrap_err().contains("missing"));
        assert_eq!(parse_arg(&serde_json::json!({ "dialect": " 'XML' " })), Ok(ToolDialect::Xml));
    }

    #[test]
    fn the_switch_is_registered_but_not_in_the_catalogue_or_the_tools_array() {
        let mut reg = crate::registry::SkillRegistry::new();
        reg.register(std::sync::Arc::new(SetDialect));
        assert!(reg.get(SET_DIALECT_NAME).is_some());
        assert_eq!(reg.catalogue_markdown(), "");
        assert_eq!(reg.tools_json(), serde_json::json!([]));
    }
}
