//! One delegated LLM conversation (Wave 4, guide §12.1–§12.2).
//!
//! `ToolSubAgent` wraps one *tool call*; this module wraps one *child
//! conversation*: its own system prompt, its own transcript, a bounded
//! tool-hop loop over the parent's `ToolSubAgent::child`, and a single
//! report crossing back. Everything that delegates to a fresh model
//! conversation is built on it — `agent-team` teammates (§12.7),
//! `subagent` / `subagent-fork` (§12.1) and `ralph` rounds (§12.6) —
//! so the grounding rules live in one place instead of three.
//!
//! Two failure modes are handled here because every caller has them:
//!
//! - **Fluent prose about work never done.** A run that lands zero
//!   successful tool calls is reported as unverified ([`Report::verified`]);
//!   callers label it so the reader never sees a guess presented as fact.
//! - **A botched tool call read as a final answer.** A reply that looks
//!   like a tool call but does not parse buys one [`syntax_correction`]
//!   retry naming the defect (`parse_tool_call::rejected_attempt`) before
//!   it is accepted.
//!
//! **Structured output** (§12.2) closes a third: with a schema, the run's
//! result is only what arrives through the child-scoped
//! [`STRUCTURED_OUTPUT_NAME`] tool, validated against that schema. Prose
//! alone buys one reminder and is then reported unverified. Only a small
//! validated struct crosses the context boundary.

use std::sync::Arc;

use llm::client::{ChatMessage, LlmClient};
use serde_json::Value;
use sica_core::event::{ContextSource, EventKind, SurfaceOp};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::parse_tool_call;
use crate::registry::SkillRegistry;
use crate::skill::{Skill, SkillContext, SkillOutcome};
use crate::subagent::{ToolInvocation, ToolSubAgent};

/// Name of the child-scoped reporting tool registered when a run demands
/// structured output. Hyphenated like every other skill so the text
/// protocol's parser accepts it unchanged.
pub const STRUCTURED_OUTPUT_NAME: &str = "structured-output";

/// Sent to a model that emitted something tool-call-shaped the parser could
/// not read. `reason` is [`parse_tool_call::rejected_attempt`]'s account of
/// the defect: a bare restatement of the contract sent the model guessing
/// at what it got wrong — `sessions/3` spent 37k tokens of reasoning on a
/// JSON call one `}` short and still did not find it. The fence form is
/// offered because a one-line argument is the hard way to pass a script
/// full of quotes. The last part forbids the fallback the model would
/// otherwise take: writing up the output it *expected* the tool to produce.
///
/// The form shown is the one the connection's dialect teaches
/// (`crate::dialect`), so the correction never contradicts the prompt; for
/// `Line` without `can_switch` the text is byte for byte what it was before
/// dialects existed. With `can_switch` the notice also says
/// the model may change the format itself — the main loop passes `true`;
/// a child run has no `set-dialect` and passes `false`.
pub fn syntax_correction(
    reason: &str,
    dialect: protocol::ToolDialect,
    can_switch: bool,
) -> String {
    let how = match dialect {
        protocol::ToolDialect::Line => format!(
            "To call a tool, reply with exactly one call and nothing else: \
             either one line,\n\n\
             {}\n\n\
             or, when an argument is long or full of quotes (a script, a file \
             body), one JSON object in a fence:\n\n\
             {}\n\n\
             Every argument must be quoted and the expectation is required.",
            crate::dialect::call_form(protocol::ToolDialect::Line),
            crate::dialect::call_form(protocol::ToolDialect::Json),
        ),
        other => format!(
            "To call a tool, reply with exactly one call and nothing else, in \
             the `{}` format this session uses:\n\n\
             {}\n\n\
             Name every argument the way the skill's catalogue entry does.",
            other.label(),
            crate::dialect::call_form(other),
        ),
    };
    let switch = if can_switch {
        format!(" {}", crate::dialect::switch_hint())
    } else {
        String::new()
    };
    format!(
        "That was not a valid tool call, so NOTHING ran and you received no \
         output. The parser found {reason}.\n\n\
         {how} \
         Retry the call now if you still need it. If you do not, reply with \
         your report — but do NOT describe file contents, command output, or \
         whether a path exists unless a tool result above actually shows it; \
         say plainly that you could not verify it instead.{switch}"
    )
}

/// Sent to a model whose reply ended inside its reasoning: nothing said,
/// nothing called. `sessions/92`, `93` and `95` each ended a turn that way,
/// on 10-24 K tokens of thinking cut off mid-sentence, and the loop took the
/// silence for a finished answer. The reasoning is not part of the next
/// request, so the call the model drafted there — or, failing that, the
/// last of its thinking — is handed back: told only to try again, a model
/// that lost its way in a long plan tends to lose it again.
pub fn empty_reply_correction(drafted: Option<&str>, reasoning_tail: &str) -> String {
    let mut out = String::from(
        "Your last reply ended while you were still thinking: it had no visible text \
         and no tool call, so NOTHING ran. Your reasoning is not shown back to you, so \
         do not start the analysis over — act on the plan you already made.",
    );
    match drafted {
        Some(call) => {
            out.push_str("\n\nThe last tool call you drafted was:\n\n    ");
            out.push_str(call);
            out.push_str("\n\nIf that is still the right step, send exactly that line now.");
        }
        None if !reasoning_tail.trim().is_empty() => {
            out.push_str("\n\nYour reasoning ended with:\n\n«…");
            out.push_str(reasoning_tail.trim());
            out.push('»');
        }
        None => {}
    }
    out.push_str(
        "\n\nReply now with one tool call, and keep any thinking short — or, if the \
         work is done, give your final answer.",
    );
    out
}

/// Sent once to a run that owes structured output but replied in prose.
pub const STRUCTURED_REMINDER: &str = "\
That reply does not count as your result. Report your final answer by \
calling the `structured-output` tool with a single JSON argument matching \
the schema in its description — nothing else is read. Call it now.";

/// What one delegated conversation is asked to do.
pub struct RunSpec {
    /// Short name for log lines and chips (`subagent`, a teammate's role,
    /// `ralph round 3`).
    pub label:    String,
    /// The child's system prompt. Callers compose it; the runner never
    /// edits it beyond appending the structured-output directive.
    pub system:   String,
    /// Conversation the child starts from. Empty for a fresh child;
    /// the parent's *completed* turns for a fork (§12.1) — never the
    /// in-flight one.
    pub seed:     Vec<ChatMessage>,
    /// The task, appended as the first user message after the seed.
    pub task:     String,
    /// Tool calls this run may make before it must answer with what it has.
    pub max_hops: u8,
    /// When set, the run's result must arrive through `structured-output`
    /// and validate against this JSON Schema subset (see [`validate`]).
    pub schema:   Option<Value>,
    /// How many calls the child has already seen on this transcript. Ids
    /// continue from here, so a caller running several rounds over one
    /// conversation (`agent-team`) never shows `call-1` twice for two
    /// different calls — a citation from round 2 would otherwise resolve
    /// against round 1's result.
    pub call_seq_start: usize,
}

/// One tool call a run dispatched, as the child sees it.
///
/// The `id` is echoed to the child in the tool-result message
/// (`[id: call-3]`) so a structured report can *cite* the call that backs
/// each claim. A caller can then check the citation against this list
/// instead of taking the child's word for it: an id that names no
/// successful call is a fabricated citation, which is the failure mode
/// that made prose reports untrustworthy in the first place.
#[derive(Debug, Clone, PartialEq)]
pub struct CallRecord {
    pub id:    String,
    pub skill: String,
    pub ok:    bool,
}

/// What one delegated conversation produced.
pub struct Report {
    /// The child's prose report, or the raw JSON when structured.
    pub text:       String,
    /// The validated structured result, when the run demanded one and got
    /// it. `None` with `schema: Some(_)` means the child never reported
    /// properly — the run is unverified whatever `tool_ok` says.
    pub structured: Option<Value>,
    pub tool_ok:    u32,
    pub tool_err:   u32,
    pub hops:       u8,
    /// Every tool call this run dispatched, in order, with the ids the
    /// child was shown.
    pub calls:      Vec<CallRecord>,
}

impl Report {
    /// A run that called no tool successfully verified nothing: every
    /// concrete claim in its text is the model's guess. When the run owed
    /// structured output, failing to deliver it is equally unverified.
    pub fn verified(&self, wanted_schema: bool) -> bool {
        self.tool_ok > 0 && (!wanted_schema || self.structured.is_some())
    }

    /// Ids of the calls that actually succeeded — the only citations a
    /// caller should accept as evidence.
    pub fn ok_ids(&self) -> std::collections::HashSet<&str> {
        self.calls
            .iter()
            .filter(|c| c.ok)
            .map(|c| c.id.as_str())
            .collect()
    }

    /// Human-readable `call-2 read-file (ok)` lines, for a caller that
    /// wants to show the child's evidence trail.
    pub fn call_lines(&self) -> Vec<String> {
        self.calls
            .iter()
            .map(|c| format!("{} {} ({})", c.id, c.skill, if c.ok { "ok" } else { "error" }))
            .collect()
    }
}

/// Build the opening transcript for a spec: system prompt, the seed
/// conversation, then the task. Callers that run several rounds over one
/// transcript (a team) call this once and keep extending.
pub fn seed_transcript(spec: &RunSpec) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(spec.seed.len() + 2);
    let mut system = spec.system.clone();
    if let Some(schema) = &spec.schema {
        system.push_str(&structured_directive(schema));
    }
    out.push(ChatMessage::text("system", system));
    out.extend(spec.seed.iter().cloned());
    out.push(ChatMessage::text("user", spec.task.clone()));
    out
}

/// Trailing system-prompt section for a run that owes structured output.
/// Scoped to the run, exactly like dsh's child-scoped section: the tool
/// exists only for this conversation, so its contract is stated with it.
///
/// Public because a caller that seeds its own transcript rather than using
/// [`seed_transcript`] (`agent-team`, which carries one conversation across
/// rounds) still has to state the contract in its system message.
pub fn structured_directive(schema: &Value) -> String {
    format!(
        "\n\n## Reporting your result\n\
         When you have your final answer you MUST report it by calling the \
         `{STRUCTURED_OUTPUT_NAME}` tool with one JSON argument matching this \
         schema:\n\n```json\n{}\n```\n\n\
         Only that tool call counts as your result — prose replies are \
         discarded. Call it once, last.",
        serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string())
    )
}

/// The child-scoped reporting tool. Registered into the run's registry view
/// so the parser accepts the name and the catalogue lists it; its body is
/// never reached — [`run_conversation`] intercepts the call, validates the
/// argument and settles the run.
struct StructuredOutput {
    description: String,
}

#[async_trait::async_trait]
impl Skill for StructuredOutput {
    fn name(&self) -> &str {
        STRUCTURED_OUTPUT_NAME
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn positional_args(&self) -> Vec<String> {
        vec!["json".into()]
    }
    async fn run(&self, _args: Value, _ctx: SkillContext) -> SkillOutcome {
        SkillOutcome {
            ok:      false,
            summary: format!(
                "`{STRUCTURED_OUTPUT_NAME}` is settled by the run itself, not by a \
                 skill body — this call should never have been dispatched"
            ),
        }
    }
}

/// The registry a run's child sees: the caller's view plus, when a schema
/// is set, the child-scoped reporting tool.
pub fn run_registry(base: Option<&Arc<SkillRegistry>>, schema: Option<&Value>) -> Option<Arc<SkillRegistry>> {
    let schema = schema?;
    let mut view = base.map(|r| (**r).clone()).unwrap_or_default();
    view.register(Arc::new(StructuredOutput {
        description: format!(
            "Report this run's final result. Takes one JSON argument matching: {}",
            schema
        ),
    }));
    Some(Arc::new(view))
}

/// Write one row of the child's own log, when it has one.
async fn record(sub: &ToolSubAgent, kind: EventKind) -> u64 {
    match &sub.child_log {
        Some(log) => log.append(kind).await,
        None => 0,
    }
}

async fn record_reply(sub: &ToolSubAgent, reply: &str) {
    record(sub, EventKind::AssistantMessage {
        surface:    SurfaceOp::Append,
        content:    reply.to_string(),
        reasoning:  None,
        tool_calls: None,
    })
    .await;
}

/// Something the runner told the child between its replies.
async fn push_note(sub: &ToolSubAgent, transcript: &mut Vec<ChatMessage>, text: String) {
    record(sub, EventKind::ContextInjected {
        surface: SurfaceOp::Append,
        source:  ContextSource::ToolNotice,
        content: text.clone(),
    })
    .await;
    transcript.push(ChatMessage::text("user", text));
}

/// Pass on what other agents sent this one (port plan 4.2). Returns whether
/// anything arrived; `finishing` as in [`crate::subagent::ChildLog::messages`].
async fn read_messages(
    sub: &ToolSubAgent,
    transcript: &mut Vec<ChatMessage>,
    finishing: bool,
) -> bool {
    let messages = sub.child_log.as_ref().map(|l| l.messages(finishing)).unwrap_or_default();
    for text in &messages {
        record(sub, EventKind::ContextInjected {
            surface: SurfaceOp::Append,
            source:  ContextSource::AgentMessage { from: crate::delegate::LEAD.into() },
            content: text.clone(),
        })
        .await;
        transcript.push(ChatMessage::text("user", text.clone()));
    }
    !messages.is_empty()
}

/// Run one delegated conversation to its report.
///
/// `transcript` is seeded by the caller ([`seed_transcript`]) and extended
/// in place, so a caller running several rounds keeps one conversation.
/// `None` means every LLM call failed or the turn was interrupted — the
/// caller keeps whatever it had before.
pub async fn run_conversation(
    client:     &LlmClient,
    registry:   Option<&Arc<SkillRegistry>>,
    sub:        &ToolSubAgent,
    transcript: &mut Vec<ChatMessage>,
    spec:       &RunSpec,
    cancel:     &Option<CancellationToken>,
) -> Option<Report> {
    let view = run_registry(registry, spec.schema.as_ref());
    let reg = view.as_ref().or(registry);
    let mut hops: u8 = 0;
    let mut tool_ok: u32 = 0;
    let mut tool_err: u32 = 0;
    let mut calls: Vec<CallRecord> = Vec::new();
    let mut nudged = false;
    let mut reminded = false;
    // A message from another agent is new work and brings a new budget.
    let mut limit = spec.max_hops;

    loop {
        if read_messages(sub, transcript, false).await {
            limit = hops.saturating_add(spec.max_hops);
        }
        let reply = llm_call(client, cancel, transcript.clone()).await?;
        record_reply(sub, &reply).await;
        transcript.push(ChatMessage::text("assistant", reply.clone()));

        let call = reg.and_then(|r| parse_tool_call::extract_for(&reply, |n| r.arity(n)));

        let Some(call) = call else {
            // The finding itself as the reply, with no call around it, is
            // still the finding (see [`bare_structured`]).
            if let Some((raw, value)) = bare_structured(&reply, spec.schema.as_ref()) {
                info!(label = %spec.label, "runner: structured result accepted from a bare reply");
                return Some(Report { text: raw, structured: Some(value), tool_ok, tool_err, hops, calls });
            }
            // A reply that *looks* like a tool call but does not parse is a
            // miscall, not an answer: nudge once, then accept it.
            let rejected = reg.and_then(|r| {
                parse_tool_call::rejected_attempt(&reply, |n| r.by_name.contains_key(n))
            });
            if let Some(reason) = rejected {
                let retrying = !nudged && hops < limit;
                warn!(
                    label = %spec.label,
                    reason = %reason,
                    "runner: child emitted an unparsable tool call"
                );
                sub.events.emit(protocol::Event::LogLine {
                    level:   "WARN".into(),
                    message: format!(
                        "{}: emitted {reason} — {}",
                        spec.label,
                        if retrying {
                            "asking it to retry with the correct syntax"
                        } else {
                            "accepting its reply as an UNVERIFIED report"
                        }
                    ),
                });
                if retrying {
                    nudged = true;
                    // In the form the child's prompt taught it. No switch
                    // is offered: a child has no `set-dialect`.
                    push_note(sub, transcript, syntax_correction(&reason, sub.dialect, false)).await;
                    continue;
                }
            }
            // Prose where structured output was demanded is not a result.
            if spec.schema.is_some() && !reminded && hops < limit {
                reminded = true;
                sub.events.emit(protocol::Event::LogLine {
                    level:   "WARN".into(),
                    message: format!(
                        "{}: replied in prose but owes `{STRUCTURED_OUTPUT_NAME}` \
                         — reminding once",
                        spec.label
                    ),
                });
                push_note(sub, transcript, STRUCTURED_REMINDER.to_string()).await;
                continue;
            }
            if read_messages(sub, transcript, true).await {
                limit = hops.saturating_add(spec.max_hops);
                continue;
            }
            return Some(Report { text: reply, structured: None, tool_ok, tool_err, hops, calls });
        };
        // A call that parsed renews the correction round: the budget is one
        // per run of miscalls, not one per conversation.
        nudged = false;

        // The reporting tool settles the run instead of dispatching.
        if call.skill == STRUCTURED_OUTPUT_NAME {
            let raw = structured_argument(&call, spec.schema.as_ref());
            let parsed = parse_structured(&raw, spec.schema.as_ref()).map(|v| (raw.clone(), v)).or_else(|problem| {
                reg.and_then(|r| later_structured(&reply, r, spec.schema.as_ref())).ok_or(problem)
            });
            match parsed {
                Ok((raw, value)) => {
                    info!(label = %spec.label, "runner: structured result accepted");
                    return Some(Report {
                        text: raw,
                        structured: Some(value),
                        tool_ok,
                        tool_err,
                        hops,
                        calls,
                    });
                }
                Err(problem) if hops < limit => {
                    hops += 1;
                    tool_err += 1;
                    warn!(label = %spec.label, %problem, "runner: structured result rejected");
                    let note = format!(
                        "Tool result for `{STRUCTURED_OUTPUT_NAME}` (error):\n{problem}\n\n\
                         Nothing was recorded. Call it again with a corrected JSON \
                         argument."
                    );
                    push_note(sub, transcript, note).await;
                    continue;
                }
                Err(problem) => {
                    warn!(label = %spec.label, %problem, "runner: structured budget exhausted");
                    return Some(Report {
                        text: format!("invalid structured report: {problem}\n\n{raw}"),
                        structured: None,
                        tool_ok,
                        tool_err,
                        hops,
                        calls,
                    });
                }
            }
        }

        if hops >= limit {
            let note = format!(
                "Tool budget ({}) exhausted — reply with your final {} now, \
                 using what you already have.",
                spec.max_hops,
                if spec.schema.is_some() {
                    format!("`{STRUCTURED_OUTPUT_NAME}` call")
                } else {
                    "report".into()
                }
            );
            push_note(sub, transcript, note).await;
            let last = llm_call(client, cancel, transcript.clone()).await?;
            record_reply(sub, &last).await;
            transcript.push(ChatMessage::text("assistant", last.clone()));
            // One final chance to settle a structured run properly.
            if spec.schema.is_some() {
                if let Some((raw, value)) = bare_structured(&last, spec.schema.as_ref()) {
                    return Some(Report { text: raw, structured: Some(value), tool_ok, tool_err, hops, calls });
                }
                if let Some(c) = reg.and_then(|r| parse_tool_call::extract_for(&last, |n| r.arity(n))) {
                    if c.skill == STRUCTURED_OUTPUT_NAME {
                        let raw = structured_argument(&c, spec.schema.as_ref());
                        let parsed = parse_structured(&raw, spec.schema.as_ref())
                            .ok()
                            .map(|v| (raw, v))
                            .or_else(|| reg.and_then(|r| later_structured(&last, r, spec.schema.as_ref())));
                        if let Some((raw, value)) = parsed {
                            return Some(Report {
                                text: raw,
                                structured: Some(value),
                                tool_ok,
                                tool_err,
                                hops,
                                calls,
                            });
                        }
                    }
                }
            }
            if read_messages(sub, transcript, true).await {
                limit = hops.saturating_add(spec.max_hops);
                continue;
            }
            return Some(Report { text: last, structured: None, tool_ok, tool_err, hops, calls });
        }
        hops += 1;

        // `reg` is Some here — `call` only exists when it was.
        let r = reg.expect("tool call parsed without a registry");
        let resolved = r.resolve(&call);
        let call_seq = record(sub, EventKind::ToolCall {
            name:         call.skill.clone(),
            args_preview: call.raw_args.join(" "),
            expectation:  call.expectation.clone(),
            call_id:      None,
            args_json:    resolved.as_ref().map(|(_, args)| args.to_string()),
        })
        .await;
        let trusted = resolved.as_ref().map(|(skill, _)| skill.trusted()).unwrap_or(true);
        let outcome = match resolved {
            Some((skill, args)) => {
                sub.run(ToolInvocation {
                    skill:       &*skill,
                    args,
                    raw_args:    call.raw_args.clone(),
                    expectation: call.expectation.clone(),
                })
                .await
            }
            None => SkillOutcome {
                ok:      false,
                summary: r.unknown_skill_message(&call.skill),
            },
        };
        if outcome.ok { tool_ok += 1 } else { tool_err += 1 }
        record(sub, EventKind::ToolResult {
            surface:      SurfaceOp::Append,
            call_seq,
            skill:        call.skill.clone(),
            tool_call_id: None,
            ok:           outcome.ok,
            summary:      outcome.summary.clone(),
            trusted,
            pruned:       false,
        })
        .await;
        let call_id = format!("call-{}", spec.call_seq_start + calls.len() + 1);
        calls.push(CallRecord {
            id:    call_id.clone(),
            skill: call.skill.clone(),
            ok:    outcome.ok,
        });
        transcript.push(ChatMessage::text(
            "user",
            format!(
                "Tool result for `{}` ({}) [id: {call_id}]:\n{}",
                call.skill,
                if outcome.ok { "ok" } else { "error" },
                outcome.summary
            ),
        ));
        info!(
            label = %spec.label,
            skill = %call.skill,
            ok = outcome.ok,
            hop = hops,
            "runner: child tool call"
        );
    }
}

/// The JSON a `structured-output` call carries. The contract is one
/// argument holding the whole object, but a model that has the schema in
/// front of it often writes the object's *fields* as the call's arguments —
/// one `<parameter=category>` tag per field (the investigator's run on
/// ticket 0f5bc7048b33), or `"args": {"category": …}` in a fence
/// (b0bac7de2ac0). Both runs had a complete finding and were recorded as
/// "never reported a structured finding", because the first field's value
/// alone ("external") is not JSON. Those two shapes are put back together
/// here; the schema check that follows is the same for all three.
fn structured_argument(call: &parse_tool_call::ToolCall, schema: Option<&Value>) -> String {
    let props = schema.and_then(|s| s.get("properties")).and_then(Value::as_object);
    let is_field = |k: &str| props.is_some_and(|p| p.contains_key(k));
    if let Some(args) = call.args_json.as_ref().and_then(Value::as_object) {
        if args.keys().any(|k| is_field(k)) {
            return Value::Object(args.clone()).to_string();
        }
    }
    if call.named.iter().any(|(k, _)| is_field(k)) {
        let mut obj = serde_json::Map::new();
        for (key, value) in &call.named {
            let value = value.trim();
            // A tag holds text. It is JSON only where the schema does not
            // ask for a string — an `evidence` array, a `lesson` of null.
            let wants_string = props
                .and_then(|p| p.get(key))
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str)
                == Some("string");
            let parsed = if wants_string { None } else { serde_json::from_str::<Value>(value).ok() };
            obj.insert(key.clone(), parsed.unwrap_or_else(|| Value::String(value.to_string())));
        }
        return Value::Object(obj).to_string();
    }
    call.raw_args.first().cloned().unwrap_or_default()
}

/// A later `structured-output` fence in the same reply that does hold a
/// valid report, for when the first one did not. The investigator's last
/// reply on ticket b0bac7de2ac0 opened with a fence whose `args` were `{}`,
/// reasoned in prose, and only then wrote the fence with the finding in it;
/// the first call is the one the parser returns.
fn later_structured(reply: &str, reg: &SkillRegistry, schema: Option<&Value>) -> Option<(String, Value)> {
    reply.match_indices("```tool_call").skip(1).find_map(|(at, _)| {
        let call = parse_tool_call::extract_for(&reply[at..], |n| reg.arity(n))?;
        if call.skill != STRUCTURED_OUTPUT_NAME {
            return None;
        }
        let raw = structured_argument(&call, schema);
        parse_structured(&raw, schema).ok().map(|value| (raw, value))
    })
}

/// A reply that *is* the structured result: the JSON object on its own,
/// fenced or not, perhaps with a sentence around it, and no
/// `structured-output` call. The investigator's run on ticket cf50b4508430
/// ended with exactly `{"category":"model_mistake",…}` and was recorded as
/// having reported nothing. Only an object that passes the schema counts,
/// so prose that happens to hold braces is still prose. `None` without a
/// schema. Returns the JSON text and its value.
fn bare_structured(reply: &str, schema: Option<&Value>) -> Option<(String, Value)> {
    schema?;
    let whole = reply.trim();
    let braces = match (whole.find('{'), whole.rfind('}')) {
        (Some(a), Some(b)) if a < b => Some(&whole[a..=b]),
        _ => None,
    };
    [Some(whole), braces].into_iter().flatten().find_map(|raw| {
        let value = parse_structured(raw, schema).ok()?;
        value.is_object().then(|| (raw.to_string(), value))
    })
}

/// Parse a `structured-output` argument and check it against the schema.
fn parse_structured(raw: &str, schema: Option<&Value>) -> Result<Value, String> {
    let trimmed = strip_json_fence(raw.trim());
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("the argument is not valid JSON ({e})"))?;
    if let Some(schema) = schema {
        let problems = validate(&value, schema, "$");
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
    }
    Ok(value)
}

/// Models wrap JSON in a fence even when told not to. Unwrap it rather
/// than failing a report that is otherwise correct.
fn strip_json_fence(s: &str) -> &str {
    let Some(rest) = s.strip_prefix("```") else { return s };
    let rest = rest.strip_prefix("json").unwrap_or(rest);
    let rest = rest.trim_start_matches(['\r', '\n']);
    rest.strip_suffix("```").map(str::trim_end).unwrap_or(rest)
}

/// Validate `value` against the JSON Schema subset this crate emits:
/// `type`, `properties`, `required`, `items`, `enum`, `minItems`. Anything
/// else in the schema is ignored rather than rejected.
///
/// A full `jsonschema` dependency buys nothing here — every schema in the
/// workspace is authored in this crate (the Ralph report, teammate claims)
/// and stays inside this subset. Unsupported keywords being *ignored* is
/// the deliberate failure mode: a schema this cannot check fully still
/// validates as far as it goes rather than failing every report.
pub fn validate(value: &Value, schema: &Value, path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(obj) = schema.as_object() else { return out };

    if let Some(expected) = obj.get("type").and_then(Value::as_str) {
        if !type_matches(value, expected) {
            out.push(format!("{path}: expected {expected}, got {}", type_name(value)));
            return out; // every deeper check assumes the type held
        }
    }
    if let Some(allowed) = obj.get("enum").and_then(Value::as_array) {
        if !allowed.contains(value) {
            let names: Vec<String> = allowed.iter().map(ToString::to_string).collect();
            out.push(format!("{path}: must be one of {}", names.join(" | ")));
        }
    }
    if let Some(required) = obj.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if value.get(key).is_none() {
                out.push(format!("{path}: missing required field `{key}`"));
            }
        }
    }
    if let (Some(props), Some(map)) = (
        obj.get("properties").and_then(Value::as_object),
        value.as_object(),
    ) {
        for (key, sub_schema) in props {
            if let Some(v) = map.get(key) {
                out.extend(validate(v, sub_schema, &format!("{path}.{key}")));
            }
        }
    }
    if let Some(arr) = value.as_array() {
        if let Some(min) = obj.get("minItems").and_then(Value::as_u64) {
            if (arr.len() as u64) < min {
                out.push(format!("{path}: needs at least {min} item(s), got {}", arr.len()));
            }
        }
        if let Some(items) = obj.get("items") {
            for (i, v) in arr.iter().enumerate() {
                out.extend(validate(v, items, &format!("{path}[{i}]")));
            }
        }
    }
    out
}

fn type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "object"  => value.is_object(),
        "array"   => value.is_array(),
        "string"  => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number"  => value.is_number(),
        "boolean" => value.is_boolean(),
        "null"    => value.is_null(),
        _         => true, // unknown type keyword: not our business
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null      => "null",
        Value::Bool(_)   => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_)  => "array",
        Value::Object(_) => "object",
    }
}

/// One non-streaming chat round-trip raced against the turn's cancellation
/// token. `None` on cancel, transport error, or an empty reply.
pub async fn llm_call(
    client:   &LlmClient,
    cancel:   &Option<CancellationToken>,
    messages: Vec<ChatMessage>,
) -> Option<String> {
    let res = match cancel {
        Some(token) => tokio::select! {
            biased;
            _ = token.cancelled() => return None,
            r = client.chat_once(messages) => r,
        },
        None => client.chat_once(messages).await,
    };
    match res {
        Ok(s) if !s.trim().is_empty() => Some(s),
        Ok(_) => None,
        Err(e) => {
            warn!(error = %e, "runner: LLM call failed");
            None
        }
    }
}

pub fn is_cancelled(cancel: &Option<CancellationToken>) -> bool {
    cancel.as_ref().is_some_and(|t| t.is_cancelled())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "required": ["status", "summary", "evidence"],
            "properties": {
                "status":  {"type": "string", "enum": ["continue", "complete", "blocked"]},
                "summary": {"type": "string"},
                "evidence": {"type": "array", "items": {"type": "string"}},
            }
        })
    }

    #[test]
    fn empty_reply_correction_hands_back_the_draft_or_the_tail() {
        let with = empty_reply_correction(Some("read-file 'a.txt' > the top"), "ignored");
        assert!(with.contains("NOTHING ran"), "{with}");
        assert!(with.contains("\n    read-file 'a.txt' > the top\n"), "{with}");
        assert!(!with.contains("ignored"), "{with}");
        let without = empty_reply_correction(None, "  so I will edit line 2 next  ");
        assert!(without.contains("«…so I will edit line 2 next»"), "{without}");
        assert!(!empty_reply_correction(None, "").contains('«'));
    }

    #[test]
    fn syntax_correction_names_the_defect_and_offers_the_fence() {
        let reason = crate::parse_tool_call::rejected_attempt(
            "```tool_call\n{\"skill\": \"run-pwsh\", \"args\": {\"command\": \"dir\"}, }\n```",
            |_| true,
        )
        .unwrap();
        let text = syntax_correction(&reason, protocol::ToolDialect::Line, false);
        assert!(text.starts_with("That was not a valid tool call, so NOTHING ran"), "{text}");
        assert!(text.contains(&format!("The parser found {reason}.")), "{text}");
        assert!(text.contains("```tool_call\n"), "the fence form is offered: {text}");
        assert!(text.contains("could not verify it"), "{text}");
    }

    /// A child run's correction is the text it was before dialects existed:
    /// recordings hold it, and it never offers a switch a child cannot call.
    #[test]
    fn the_default_correction_keeps_its_bytes() {
        let expected = "That was not a valid tool call, so NOTHING ran and you received no \
             output. The parser found R.\n\n\
             To call a tool, reply with exactly one call and nothing else: \
             either one line,\n\n    \
             <skill-name> '<arg1>' '<arg2>' > <what you want to learn>\n\n\
             or, when an argument is long or full of quotes (a script, a file \
             body), one JSON object in a fence:\n\n    \
             ```tool_call\n    \
             {\"skill\": \"<skill-name>\", \"args\": {\"<arg-name>\": \"<value>\"}, \
             \"expectation\": \"<what you want to learn>\"}\n    \
             ```\n\n\
             Every argument must be quoted and the expectation is required. \
             Retry the call now if you still need it. If you do not, reply with \
             your report — but do NOT describe file contents, command output, or \
             whether a path exists unless a tool result above actually shows it; \
             say plainly that you could not verify it instead.";
        let plain = syntax_correction("R", protocol::ToolDialect::Line, false);
        assert_eq!(plain, expected);
        assert!(!plain.contains("set-dialect"));
    }

    #[test]
    fn a_dialects_correction_shows_its_own_form_and_the_main_loop_offers_the_switch() {
        let hermes = syntax_correction("R", protocol::ToolDialect::Hermes, true);
        assert!(hermes.contains("<tool_call>\n"), "{hermes}");
        assert!(!hermes.contains("\"skill\":"), "the fence form is not offered: {hermes}");
        assert!(hermes.contains("set-dialect '<name>'"), "{hermes}");
        let line = syntax_correction("R", protocol::ToolDialect::Line, true);
        assert!(
            line.starts_with(&syntax_correction("R", protocol::ToolDialect::Line, false)),
            "{line}"
        );
        assert!(line.contains("`hermes`") && line.contains("`xml`"), "{line}");
    }

    #[test]
    fn validate_accepts_a_well_formed_report() {
        let v = json!({"status": "complete", "summary": "s", "evidence": ["a"]});
        assert!(validate(&v, &schema(), "$").is_empty());
    }

    #[test]
    fn validate_names_every_defect_with_its_path() {
        let v = json!({"status": "maybe", "evidence": [1]});
        let problems = validate(&v, &schema(), "$");
        assert!(problems.iter().any(|p| p.contains("missing required field `summary`")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("$.status: must be one of")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("$.evidence[0]: expected string")), "{problems:?}");
    }

    #[test]
    fn validate_stops_at_a_type_mismatch_instead_of_cascading() {
        let problems = validate(&json!("nope"), &schema(), "$");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("expected object, got string"));
    }

    #[test]
    fn validate_ignores_keywords_it_does_not_implement() {
        let s = json!({"type": "string", "pattern": "^a", "maxLength": 1});
        assert!(validate(&json!("zzzz"), &s, "$").is_empty());
    }

    #[test]
    fn validate_enforces_min_items() {
        let s = json!({"type": "array", "minItems": 1, "items": {"type": "string"}});
        assert!(!validate(&json!([]), &s, "$").is_empty());
        assert!(validate(&json!(["a"]), &s, "$").is_empty());
    }

    /// The investigator's last reply on ticket 0f5bc7048b33: the finding's
    /// fields as `<parameter=…>` tags instead of one JSON argument.
    #[test]
    fn a_structured_report_written_as_separate_parameters_is_read() {
        let schema = json!({
            "type": "object",
            "required": ["category", "root_cause", "evidence"],
            "properties": {
                "category":   { "type": "string", "enum": ["external", "harness_bug"] },
                "root_cause": { "type": "string" },
                "evidence":   { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                "lesson":     {}
            }
        });
        let arity = |n: &str| (n == STRUCTURED_OUTPUT_NAME).then_some(1usize);
        let reply = "<tool_call>\n<function=structured-output>\n<parameter=category>\nexternal\n</parameter>\n\
                     <parameter=root_cause>\nThe server answered 500 on every attempt.\n</parameter>\n\
                     <parameter=evidence>\n[\"Log #9-#13 RETRY\", \"chat.rs:3377\"]\n</parameter>\n\
                     <parameter=lesson>\nnull\n</parameter>\n</function>\n</tool_call>";
        let call = parse_tool_call::extract_for(reply, arity).expect("a call");
        let v = parse_structured(&structured_argument(&call, Some(&schema)), Some(&schema)).unwrap();
        assert_eq!(v["category"], "external");
        assert_eq!(v["root_cause"], "The server answered 500 on every attempt.");
        assert_eq!(v["evidence"][1], "chat.rs:3377");
        assert!(v["lesson"].is_null());

        // The object alone as the whole reply (ticket cf50b4508430), bare,
        // fenced, or after a sentence — but never prose, and never an
        // object the schema refuses.
        let bare = r#"{"category":"external","root_cause":"r","evidence":["e"]}"#;
        for reply in [bare.to_string(), format!("```json\n{bare}\n```"), format!("My finding:\n{bare}")] {
            let (_, v) = bare_structured(&reply, Some(&schema)).expect(&reply);
            assert_eq!(v["root_cause"], "r");
        }
        assert!(bare_structured("The cause is {unknown}.", Some(&schema)).is_none());
        assert!(bare_structured(r#"{"category":"external"}"#, Some(&schema)).is_none());
        assert!(bare_structured(bare, None).is_none());

        // The same fields as the fence's `args` object (ticket b0bac7de2ac0).
        let reply = "```tool_call\n{\"skill\": \"structured-output\", \"args\": {\"category\": \"harness_bug\", \
                     \"root_cause\": \"x\", \"evidence\": [\"a.rs:1\"]}, \"expectation\": \"final report\"}\n```";
        let call = parse_tool_call::extract_for(reply, arity).expect("a call");
        let v = parse_structured(&structured_argument(&call, Some(&schema)), Some(&schema)).unwrap();
        assert_eq!(v["category"], "harness_bug");

        // An empty first fence, prose, then the fence with the finding.
        let reg = run_registry(None, Some(&schema)).unwrap();
        let two = format!(
            "```tool_call\n{{\"skill\": \"structured-output\", \"args\": {{}}, \"expectation\": \"final report\"}}\n```\n\n\
             **Reasoning from what I read**\n\n{reply}"
        );
        let first = parse_tool_call::extract_for(&two, arity).expect("a call");
        assert!(parse_structured(&structured_argument(&first, Some(&schema)), Some(&schema)).is_err());
        let (_, v) = later_structured(&two, &reg, Some(&schema)).expect("the second fence");
        assert_eq!(v["category"], "harness_bug");
        assert!(later_structured(reply, &reg, Some(&schema)).is_none(), "one fence has no later one");

        // The contract's own shape is untouched, in either wrapper.
        let reply = "```tool_call\n{\"skill\": \"structured-output\", \"args\": {\"json\": \
                     \"{\\\"category\\\": \\\"external\\\", \\\"root_cause\\\": \\\"y\\\", \\\"evidence\\\": [\\\"b\\\"]}\"}, \
                     \"expectation\": \"report\"}\n```";
        let call = parse_tool_call::extract_for(reply, arity).expect("a call");
        let v = parse_structured(&structured_argument(&call, Some(&schema)), Some(&schema)).unwrap();
        assert_eq!(v["root_cause"], "y");
        let reply = "<tool_call>\n<function=structured-output>\n<parameter=json>\n\
                     {\"category\": \"external\", \"root_cause\": \"z\", \"evidence\": [\"c\"]}\n\
                     </parameter>\n</function>\n</tool_call>";
        let call = parse_tool_call::extract_for(reply, arity).expect("a call");
        let v = parse_structured(&structured_argument(&call, Some(&schema)), Some(&schema)).unwrap();
        assert_eq!(v["root_cause"], "z");
    }

    #[test]
    fn structured_argument_survives_a_json_fence() {
        let raw = "```json\n{\"status\": \"complete\", \"summary\": \"s\", \"evidence\": []}\n```";
        let v = parse_structured(raw, Some(&schema())).unwrap();
        assert_eq!(v["status"], "complete");
    }

    #[test]
    fn structured_argument_reports_bad_json_and_schema_misses_separately() {
        let bad_json = parse_structured("{not json", Some(&schema())).unwrap_err();
        assert!(bad_json.contains("not valid JSON"), "{bad_json}");
        let bad_shape = parse_structured(r#"{"status": "complete"}"#, Some(&schema())).unwrap_err();
        assert!(bad_shape.contains("missing required field"), "{bad_shape}");
    }

    #[test]
    fn seeded_transcript_is_system_seed_task_and_carries_the_directive() {
        let spec = RunSpec {
            label:    "child".into(),
            system:   "SYSTEM".into(),
            seed:     vec![ChatMessage::text("user", "earlier")],
            task:     "TASK".into(),
            max_hops: 4,
            schema:   Some(schema()),
            call_seq_start: 0,
        };
        let t = seed_transcript(&spec);
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].role, "system");
        assert_eq!(t[1].role, "user");
        assert_eq!(t[2].role, "user");
        let sys = t[0].content.text();
        assert!(sys.contains("SYSTEM"));
        assert!(sys.contains(STRUCTURED_OUTPUT_NAME), "the directive is scoped to the run");
    }

    #[test]
    fn no_schema_means_no_directive_and_no_extra_tool() {
        let spec = RunSpec {
            label: "c".into(), system: "S".into(), seed: vec![],
            task: "T".into(), max_hops: 2, schema: None, call_seq_start: 0,
        };
        assert!(!seed_transcript(&spec)[0].content.text().contains(STRUCTURED_OUTPUT_NAME));
        assert!(run_registry(None, None).is_none());
    }

    #[test]
    fn run_registry_adds_the_reporting_tool_without_touching_the_base() {
        let mut base = SkillRegistry::new();
        base.register(Arc::new(crate::control::TodoWrite));
        let base = Arc::new(base);
        let view = run_registry(Some(&base), Some(&schema())).unwrap();
        assert!(view.by_name.contains_key(STRUCTURED_OUTPUT_NAME));
        assert!(view.by_name.contains_key("todo-write"), "base skills stay visible");
        assert!(!base.by_name.contains_key(STRUCTURED_OUTPUT_NAME), "base is untouched");
    }

    #[test]
    fn verified_needs_a_tool_call_and_the_structured_report_when_one_was_owed() {
        let r = |tool_ok, structured| Report {
            text: String::new(), structured, tool_ok, tool_err: 0, hops: 0, calls: vec![],
        };
        assert!(r(1, None).verified(false));
        assert!(!r(0, None).verified(false), "no successful tool call");
        assert!(!r(1, None).verified(true), "owed a structured report, gave none");
        assert!(r(1, Some(json!({}))).verified(true));
    }

    #[test]
    fn call_ids_continue_from_the_caller_s_offset() {
        // Two runs over one transcript must not both hand out `call-1`:
        // a claim citing `call-1` in round 2 would otherwise resolve
        // against round 1's result.
        let id = |start: usize, nth: usize| format!("call-{}", start + nth + 1);
        assert_eq!(id(0, 0), "call-1");
        assert_eq!(id(3, 0), "call-4");
    }

    #[test]
    fn ok_ids_lists_only_successful_calls() {
        let r = Report {
            text: String::new(), structured: None, tool_ok: 1, tool_err: 1, hops: 2,
            calls: vec![
                CallRecord { id: "call-1".into(), skill: "read-file".into(), ok: true },
                CallRecord { id: "call-2".into(), skill: "grep".into(), ok: false },
            ],
        };
        let ids = r.ok_ids();
        assert!(ids.contains("call-1"));
        assert!(!ids.contains("call-2"), "a failed call is not evidence");
        assert_eq!(r.call_lines(), vec!["call-1 read-file (ok)", "call-2 grep (error)"]);
    }
}
