//! Measurements against a **live** model server, for the questions the
//! replayed and synthetic checks cannot answer (dsh port plan 2.1, 2.6).
//! Not a gate: nothing here has a budget, and the numbers depend on the
//! machine and the model. Run it with nothing else using the server.
//! `live` is the other one: it sends your own prompts and prints what the
//! model did with them.
//!
//! ```text
//! livecheck prefix <base_url> [follow-ups]   first-token time, turn by turn
//! livecheck compact <base_url> [runs]         facts kept by each summary style
//! livecheck delegate <base_url>               one real `subagent` call, start to end
//! livecheck background <base_url>             an agent in the background, then a follow-up
//! livecheck fork <base_url>                   what a forked agent costs to start
//! livecheck patch <base_url>                  the apply-patch eval suite (D4)
//! livecheck schedule <base_url>               a task the model sets up, then runs
//! livecheck tools <base_url>                  who is offered which tool, and what a patch touches
//! ```
//!
//! **prefix** sends one cold question and then follow-ups over a seeded
//! conversation, each in a new clock minute: the pace a person types at,
//! and the one at which a request whose front changes loses its cache.
//!
//! **compact** folds the same conversation with both summary styles in
//! turn, [`FOLDS`] times over with new work between the folds, and counts
//! which of the facts planted in its first turns survive each one. One fold
//! is easy; what differs between styles is what a summary of a summary
//! still holds. Summaries are written to `livecheck-out/` in the temp folder so
//! they can be read.
//!
//! **delegate** asks the model to hand a small search to an agent, then
//! checks what the agent's own session recorded (port plan 4.1).
//!
//! **background** has the model start an agent with `background=true` and
//! end its turn: the report has to wake the session (D1). Then it sends the
//! finished agent a second task, which has to run on the same conversation
//! (4.2).
//!
//! **fork** starts a `subagent-fork` from a 36k-token conversation and times
//! the child's first reply (4.3). `SICA_LIVE_BACKEND` names another
//! backend.exe to measure instead of this checkout's.
//!
//! **schedule** asks in plain words for a recurring task, reads what the
//! model stored, then runs it: a new session has to open and do the work
//! (Wave 5).
//!
//! **tools** runs three requests and reads the logs: an agent delegated to
//! while scheduled tasks are on is not offered them; a patch of `AGENTS.md`
//! puts the new text in front of the model; a `run-code` program is not
//! offered the memory tools, which the model calls directly.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures::StreamExt;
use protocol::{CompactPolicy, Event, Frame, LlmOptions, LlmState, Payload, Request, Response};
use sica_core::event::{ContextSource, EventKind, SessionEvent, SurfaceOp, TurnSource};
use tokio::process::Child;

mod support;
use support::{push_event, read_rows};

const SESSION: u64 = 1;
/// Compactions per session in `compact`.
const FOLDS: usize = 3;
/// One model call, worst case: a cold prompt and a long think.
const PATIENCE: Duration = Duration::from_secs(600);

/// What a summary has to carry, and the turn that says it. Each is a
/// string no summary would contain by chance.
const FACTS: &[(&str, &str)] = &[
    ("crates/ingest/src/window.rs", "The bug is in crates/ingest/src/window.rs, not in the parser."),
    ("4173", "The staging collector listens on port 4173."),
    ("flush_partial", "The function to change is flush_partial; its caller stays as it is."),
    ("E-2291", "The failure in the log is code E-2291, raised when the window closes twice."),
    ("tokio 1.38", "We are pinned to tokio 1.38; do not upgrade it."),
    ("never edit the generated", "Rule from me: never edit the generated schema by hand."),
    ("retry_budget", "The setting is called retry_budget and lives in ingest.toml."),
    ("350 ms", "The agreed limit for a flush is 350 ms."),
    ("Marisol", "Marisol owns the dashboard, so ask before renaming a metric."),
    ("test_window_reopens", "The failing test is test_window_reopens."),
    ("feature/late-rows", "The work is on branch feature/late-rows."),
    ("ring buffer", "We decided on a ring buffer and rejected the linked list."),
    ("0.82", "The measured hit rate before the change was 0.82."),
    ("migration 0047", "Still to do: write migration 0047 for the new column."),
    ("UTC", "All timestamps must be stored in UTC."),
    ("backfill", "Still open: whether the backfill runs before or after the deploy."),
];

struct Backend {
    child:  Child,
    reader: support::Reader,
    writer: support::Writer,
    root:   PathBuf,
    next:   u64,
}

fn backend_exe() -> Result<PathBuf> {
    match std::env::var_os("SICA_LIVE_BACKEND") {
        Some(exe) => Ok(exe.into()),
        None => support::backend_exe(support::PROFILE),
    }
}

impl Backend {
    /// A fresh backend over a scratch root, connected to `base_url`, with
    /// the background memory keeper off so it does not take the one slot
    /// (and its cache) between two measured turns.
    async fn start(base_url: &str, tag: &str, log: String, options: LlmOptions) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("sica-livecheck-{:010}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work"))?;
        std::fs::create_dir_all(root.join("sessions"))?;
        std::fs::create_dir_all(root.join("sica-settings"))?;
        std::fs::write(
            root.join("sica-settings/memory.toml"),
            "session_summary = false\nauto_remember = false\ninject = false\n",
        )?;
        std::fs::write(root.join(format!("sessions/{SESSION}.jsonl")), log)?;
        Self::start_in(base_url, tag, root, options).await
    }

    async fn start_in(base_url: &str, tag: &str, root: PathBuf, options: LlmOptions) -> Result<Self> {
        let pipe = format!(r"\\.\pipe\sica-rust-live-{}-{tag}", std::process::id());
        let child = support::backend(&backend_exe()?, &pipe, &root, &root.join("work"))
            .spawn()
            .context("start the backend")?;
        let (reader, writer) = support::connect(&pipe).await?;
        let mut be = Self { child, reader, writer, root, next: 1 };
        be.request(Request::ConnectLlm {
            base_url: base_url.to_string(),
            model: "local".into(),
            api_key: None,
            options,
        })
        .await?;
        loop {
            match be.event().await? {
                Event::LlmStateChanged { state: LlmState::Ready { .. } } => return Ok(be),
                Event::LlmStateChanged { state: LlmState::Error { message } } => bail!("LLM: {message}"),
                _ => {}
            }
        }
    }

    async fn request(&mut self, request: Request) -> Result<()> {
        let id = self.next;
        self.next += 1;
        support::send(&mut self.writer, id, request).await
    }

    async fn event(&mut self) -> Result<Event> {
        loop {
            let next = tokio::time::timeout(PATIENCE, self.reader.next()).await;
            let Ok(Some(bytes)) = next else { bail!("the backend went quiet") };
            match Frame::decode(&bytes?)?.payload {
                Payload::Event(Event::LogLine { level, message }) if level == "ERROR" => {
                    bail!("backend ERROR: {message}")
                }
                Payload::Event(ev) => return Ok(ev),
                Payload::Response(Response::Error { message }) => bail!("refused: {message}"),
                _ => {}
            }
        }
    }

    async fn stop(mut self) {
        self.close().await;
        self.discard();
    }

    /// Shut the backend down, leaving its files for the caller to read.
    async fn close(&mut self) {
        let _ = support::send(&mut self.writer, self.next, Request::Shutdown).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), self.child.wait()).await;
    }

    fn discard(self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// `turns` exchanges about one piece of work, the facts spread over the
/// first 60%: a retained tail must not be what carries them.
fn seeded_log(turns: usize, nonce: &str) -> String {
    let mut out = String::new();
    let mut seq = 0u64;
    let gap = (turns * 6 / 10 / FACTS.len()).max(1);
    let mut push = |kind: EventKind| {
        seq += 1;
        push_event(&mut out, seq, kind);
    };
    push(EventKind::SessionCreated {
        id: SESSION,
        title: "Late rows".into(),
        created_at: 1_797_000_000,
        format: sica_core::event::SESSION_FORMAT,
        cwd: None,
    });
    // Where a session's first turn puts it: the front. Without this row the
    // first snapshot lands after the seeded turns, and a backend that
    // rewrites it in place looks as cheap as one that never does.
    push(EventKind::ContextInjected {
        surface: SurfaceOp::Append,
        source: ContextSource::RuntimeContext,
        content: "The following information describes your current session:\n- OS: windows\n- Model: local".into(),
    });
    push_turns(&mut push, 0..turns, nonce, |turn| {
        (turn % gap == 0).then(|| FACTS.get(turn / gap)).flatten().map(|f| f.1)
    });
    out
}

/// More of the same work after `log`, with nothing new to remember in it.
fn continued_log(log: &str, turns: std::ops::Range<usize>, nonce: &str) -> String {
    let mut out = log.to_string();
    let mut seq = log
        .lines()
        .filter_map(|l| serde_json::from_str::<SessionEvent>(l).ok())
        .map(|e| e.seq)
        .max()
        .unwrap_or(0);
    let mut push = |kind: EventKind| {
        seq += 1;
        push_event(&mut out, seq, kind);
    };
    push_turns(&mut push, turns, nonce, |_| None);
    out
}

fn push_turns(
    push: &mut impl FnMut(EventKind),
    turns: std::ops::Range<usize>,
    nonce: &str,
    fact: impl Fn(usize) -> Option<&'static str>,
) {
    for turn in turns {
        let fact = fact(turn);
        push(EventKind::TurnStart { turn_id: turn as u64 + 1, source: TurnSource::Human });
        push(EventKind::UserMessage {
            surface: SurfaceOp::Append,
            content: format!(
                "Step {turn} ({nonce}). {} Walk me through how the ingest path treats batch {} \
                 when rows arrive late.",
                fact.unwrap_or("Carry on from there."),
                turn * 7 + 3,
            ),
            images: Vec::new(),
        });
        push(EventKind::AssistantMessage {
            surface: SurfaceOp::Append,
            content: format!(
                "Understood. For batch {} the collector first checks the arrival time of each \
                 row against the open window. Rows that are on time are appended in order; rows \
                 that are late are set aside and counted. When the window closes, the rows set \
                 aside are sorted and merged, and the merged batch is handed to the writer, which \
                 acknowledges it once it is on disk. Nothing in that path needs to change for \
                 step {turn}: the order of the checks is the same as in the step before, and the \
                 counters are reset when the next window opens.",
                turn * 7 + 3,
            ),
            reasoning: None,
            tool_calls: None,
        });
        push(EventKind::TurnEnd { turn_id: turn as u64 + 1, finish_reason: "stop".into(), hops: 1 });
    }
}

async fn until_next_minute() {
    let into = chrono::Utc::now().timestamp_millis() % 60_000;
    tokio::time::sleep(Duration::from_millis((60_500 - into) as u64)).await;
}

async fn prefix(base_url: &str, follow_ups: usize) -> Result<()> {
    let nonce = format!("run {}", std::process::id());
    let mut be =
        Backend::start(base_url, "prefix", seeded_log(200, &nonce), LlmOptions::default()).await?;
    let mut later = Vec::new();
    for turn in 0..=follow_ups {
        if turn > 0 {
            until_next_minute().await;
        }
        let started = Instant::now();
        be.request(Request::SendUserMessage {
            session_id: SESSION,
            text: format!("Without using any tool, say in one short sentence which batch step {} was about.", 20 + turn),
            images: Vec::new(),
        })
        .await?;
        let mut first = None;
        loop {
            match be.event().await? {
                Event::AssistantDelta { content, reasoning, .. }
                    if first.is_none() && !(content.is_empty() && reasoning.is_empty()) =>
                {
                    first = Some(started.elapsed());
                }
                Event::TurnFinished { session_id: SESSION, finish_reason, .. } => {
                    let first = first.context("the turn streamed nothing")?;
                    println!(
                        "livecheck: turn {turn} ({}) first token {:>6} ms, whole turn {:>6} ms, ended {finish_reason}",
                        if turn == 0 { "cold" } else { "follow-up" },
                        first.as_millis(),
                        started.elapsed().as_millis(),
                    );
                    if turn > 0 {
                        later.push(first);
                    }
                    break;
                }
                _ => {}
            }
        }
    }
    // What the server itself counted, where the log records it (v35).
    let log = std::fs::read_to_string(be.root.join(format!("sessions/{SESSION}.jsonl")))?;
    for row in log.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()) {
        if row["type"] == "token_usage" {
            println!("livecheck:   prompt {} tokens, from cache {}", row["prompt_tokens"], row["cached_tokens"]);
        }
    }
    later.sort();
    println!("livecheck: follow-up median first token {} ms", later[later.len() / 2].as_millis());
    be.stop().await;
    Ok(())
}

async fn compact(base_url: &str, runs: usize) -> Result<()> {
    let out = std::env::temp_dir().join("livecheck-out");
    std::fs::create_dir_all(&out)?;
    for run in 0..runs {
        for handoff in [false, true] {
            let style = if handoff { "handoff" } else { "sections" };
            let policy: CompactPolicy = {
                let mut v = serde_json::to_value(CompactPolicy::default())?;
                v["handoff"] = handoff.into();
                serde_json::from_value(v)?
            };
            let options =
                LlmOptions { context_window: Some(48_000), compact: policy, ..LlmOptions::default() };
            let nonce = format!("run {}-{run}", std::process::id());
            let mut log = seeded_log(130, &nonce);
            for fold in 1..=FOLDS {
                let tag = format!("{style}-{run}-fold{fold}");
                let mut be = Backend::start(base_url, &tag, log.clone(), options.clone()).await?;
                let started = Instant::now();
                be.request(Request::RunCommand {
                    session_id: SESSION,
                    name: "compact".into(),
                    input: String::new(),
                })
                .await?;
                loop {
                    if let Event::ContextCompacted { ok, before_tokens, after_tokens, summary, .. } =
                        be.event().await?
                    {
                        // A summary writes `0047` and **1.38**; the marks are
                        // not part of the fact.
                        let low = summary.replace(['`', '*'], "").to_lowercase();
                        let lost: Vec<&str> = FACTS
                            .iter()
                            .map(|f| f.0)
                            .filter(|k| !low.contains(&k.to_lowercase()))
                            .collect();
                        std::fs::write(out.join(format!("{tag}.md")), &summary)?;
                        println!(
                            "livecheck: {tag}: ok={ok} kept {}/{} facts, {before_tokens} -> {after_tokens} \
                             tokens, summary {} chars, {} s, lost {lost:?}",
                            FACTS.len() - lost.len(),
                            FACTS.len(),
                            summary.len(),
                            started.elapsed().as_secs(),
                        );
                        break;
                    }
                }
                let file = be.root.join(format!("sessions/{SESSION}.jsonl"));
                be.close().await;
                log = continued_log(&std::fs::read_to_string(&file)?, fold * 130..(fold + 1) * 130, &nonce);
                be.discard();
            }
        }
    }
    println!("livecheck: summaries in {}", out.display());
    Ok(())
}

/// Send one prompt and wait for the request to end; returns every tool the
/// turn ran, with how it went, and the answer's text.
async fn ask(be: &mut Backend, text: &str) -> Result<(Vec<(String, bool)>, String)> {
    be.request(Request::SendUserMessage { session_id: SESSION, text: text.into(), images: Vec::new() })
        .await?;
    answered(be).await
}

/// Read the running request to its end, whoever started it.
async fn answered(be: &mut Backend) -> Result<(Vec<(String, bool)>, String)> {
    let (mut names, mut tools, mut answer) =
        (std::collections::HashMap::new(), Vec::new(), String::new());
    loop {
        match be.event().await? {
            Event::AssistantDelta { session_id: SESSION, content, .. } => answer.push_str(&content),
            Event::ToolCallStarted { id, name, .. } => {
                names.insert(id, name);
            }
            Event::ToolCallFinished { id, ok, .. } => {
                tools.push((names.remove(&id).unwrap_or_default(), ok));
            }
            // One per request, after its last hop.
            Event::TurnUsage { session_id: SESSION, .. } => return Ok((tools, answer)),
            _ => {}
        }
    }
}

async fn delegate(base_url: &str) -> Result<()> {
    let mut be = Backend::start(base_url, "delegate", seeded_log(0, ""), LlmOptions::default()).await?;
    for (name, text) in [
        ("alpha.txt", "The bridge opens at nine."),
        ("beta.txt", "A heron was seen by the north sluice."),
        ("gamma.txt", "Tickets are sold at the gate."),
    ] {
        std::fs::write(be.root.join("work").join(name), text)?;
    }
    let (tools, answer) = ask(
        &mut be,
        "Use the subagent tool exactly once: have an agent find which .txt file in the working \
         directory mentions a heron, and report the file name and the sentence. Then tell me.",
    )
    .await?;
    println!("livecheck: tools the request ran: {tools:?}");
    println!("livecheck: answer: {}", answer.trim().replace('\n', " "));
    be.close().await;

    let mut children = 0;
    for entry in std::fs::read_dir(be.root.join("sessions"))?.flatten() {
        let rows = read_rows(&entry.path());
        let Some(origin) = rows.iter().find(|r| r["type"] == "delegated_from") else { continue };
        children += 1;
        println!("livecheck: child {} — {origin}", entry.file_name().to_string_lossy());
        for r in &rows {
            let body = ["content", "summary", "name", "finish_reason", "system"]
                .iter()
                .find_map(|k| r[*k].as_str())
                .unwrap_or("")
                .replace('\n', " ");
            println!("livecheck:   {:>3} {:<18} {}", r["seq"], r["type"].as_str().unwrap_or(""), body.chars().take(150).collect::<String>());
        }
        anyhow::ensure!(rows.iter().any(|r| r["type"] == "tool_result"), "the child ran no tool");
        anyhow::ensure!(
            rows.last().is_some_and(|r| r["type"] == "turn_end" && r["finish_reason"] == "stop"),
            "the child's turn did not close"
        );
    }
    be.discard();
    anyhow::ensure!(children == 1, "expected one child session, found {children}");
    anyhow::ensure!(answer.contains("beta"), "the answer does not name the file");
    println!("livecheck: delegate OK");
    Ok(())
}

/// The rows of every delegated agent's session, oldest agent first, from
/// its `delegated_from` row on.
fn agent_logs(root: &std::path::Path) -> Result<Vec<Vec<serde_json::Value>>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root.join("sessions"))?.flatten() {
        let rows = read_rows(&entry.path());
        if let Some(at) = rows.iter().position(|r| r["type"] == "delegated_from") {
            out.push(rows[at..].to_vec());
        }
    }
    out.sort_by_key(|rows| rows[0]["ts"].as_i64());
    Ok(out)
}

async fn background(base_url: &str) -> Result<()> {
    let mut be =
        Backend::start(base_url, "background", seeded_log(0, ""), LlmOptions::default()).await?;
    for (name, text) in [
        ("alpha.txt", "The bridge opens at nine."),
        ("beta.txt", "A heron was seen by the north sluice."),
    ] {
        std::fs::write(be.root.join("work").join(name), text)?;
    }
    for prompt in [
        "Call subagent once, with 'name=scout' and 'background=true': have it find which .txt file \
         in the working directory mentions a heron. Then end your turn at once; when its report \
         arrives, tell me the file name.",
        "Now use send-message to ask scout at what time the bridge opens, according to the files. \
         End your turn at once and tell me the answer when it arrives.",
    ] {
        let (tools, answer) = ask(&mut be, prompt).await?;
        println!("livecheck: asked — tools {tools:?}, said: {}", answer.trim().replace('\n', " "));
        let started = Instant::now();
        let (tools, answer) = answered(&mut be).await?;
        println!(
            "livecheck: woken {} ms later — tools {tools:?}, said: {}",
            started.elapsed().as_millis(),
            answer.trim().replace('\n', " ")
        );
    }
    be.close().await;
    let logs = agent_logs(&be.root)?;
    let parent = std::fs::read_to_string(be.root.join(format!("sessions/{SESSION}.jsonl")))?;
    be.discard();
    anyhow::ensure!(logs.len() == 1, "expected one agent, found {}", logs.len());
    let turns = logs[0].iter().filter(|r| r["type"] == "turn_end").count();
    anyhow::ensure!(turns == 2, "the agent ran {turns} turn(s), not two on one conversation");
    let wakes = parent.matches(r#""source":"wake""#).count();
    anyhow::ensure!(wakes == 2, "the session was woken {wakes} time(s)");
    println!("livecheck: background OK");
    Ok(())
}

async fn fork(base_url: &str) -> Result<()> {
    let nonce = format!("fork {}", std::process::id());
    let mut be =
        Backend::start(base_url, "fork", seeded_log(200, &nonce), LlmOptions::default()).await?;
    ask(&mut be, "Without using any tool, say in one short sentence which batch step 20 was about.").await?;
    for n in [30, 40, 50] {
        let started = Instant::now();
        let (tools, _) = ask(
            &mut be,
            &format!(
                "Call subagent-fork exactly once, with this task: say in one short sentence which \
                 batch step {n} was about, from the conversation, without any tool. Then repeat \
                 its answer."
            ),
        )
        .await?;
        println!("livecheck: step {n}: request took {} ms, tools {tools:?}", started.elapsed().as_millis());
    }
    be.close().await;
    for rows in agent_logs(&be.root)? {
        let ts = |kind: &str| rows.iter().find(|r| r["type"] == kind).and_then(|r| r["ts"].as_i64());
        if let (Some(asked), Some(replied)) = (ts("context_injected"), ts("assistant_message")) {
            let reply = rows.iter().find(|r| r["type"] == "assistant_message");
            println!(
                "livecheck: {} replied after {} ms: {}",
                rows[0]["name"],
                replied - asked,
                reply.and_then(|r| r["content"].as_str()).unwrap_or("").replace('\n', " ")
            );
        }
    }
    be.discard();
    Ok(())
}

/// The suite that decides whether `apply-patch` may be on by default.
async fn patch(base_url: &str) -> Result<()> {
    // A first start to lay out the scratch root, then the two opt-ins a
    // backend reads at startup.
    let mut be = Backend::start(base_url, "patch", seeded_log(0, ""), LlmOptions::default()).await?;
    be.close().await;
    let root = be.root.clone();
    std::fs::write(root.join("skills/apply-patch.md"), agents::patch::APPLY_PATCH_SEED_MD)?;
    let suite = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../evals/apply-patch.toml");
    std::fs::create_dir_all(root.join("evals"))?;
    std::fs::copy(suite, root.join("evals/apply-patch.toml"))?;
    let mut be = Backend::start_in(base_url, "patch", root, LlmOptions::default()).await?;
    let (tools, _) = ask(
        &mut be,
        "Call this and nothing else, then stop: model-eval 'apply-patch' '5' > the pass rate of each case",
    )
    .await?;
    println!("livecheck: tools the request ran: {tools:?}");
    be.close().await;
    let mut reports: Vec<PathBuf> = std::fs::read_dir(be.root.join("evals/reports"))
        .context("the eval wrote no report")?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    reports.sort();
    println!("{}", std::fs::read_to_string(reports.last().context("no report")?)?);
    be.discard();
    Ok(())
}

async fn schedule(base_url: &str) -> Result<()> {
    let mut be = Backend::start(base_url, "schedule", seeded_log(0, ""), LlmOptions::default()).await?;
    be.close().await;
    let root = be.root.clone();
    std::fs::write(root.join("skills/scheduled-tasks.md"), agents::tasks::TASKS_SEED_MD)?;
    std::fs::write(root.join("work/notes.txt"), "pump 4 was replaced by Okafor\n")?;
    let mut be = Backend::start_in(base_url, "schedule", root, LlmOptions::default()).await?;
    let (tools, answer) = ask(
        &mut be,
        "Every weekday at nine in the morning, in a new session each time, I want you to read \
         notes.txt in the working directory and tell me who replaced the pump. Please schedule \
         that.",
    )
    .await?;
    println!("livecheck: asked — tools {tools:?}, said: {}", answer.trim().replace('\n', " "));
    let store = agents::tasks::Store::at(be.root.join("sica-settings/scheduled-tasks.json"));
    let tasks = store.list();
    for t in &tasks {
        println!(
            "livecheck: task {} \"{}\" — {} — to {} — {}",
            t.id,
            t.title,
            agents::tasks::describe_rule(&t.rrule),
            agents::tasks::describe_target(&t.target),
            t.prompt
        );
    }
    let [task] = &tasks[..] else { bail!("expected one task, found {}", tasks.len()) };
    anyhow::ensure!(task.target == protocol::TaskTarget::New, "not a new session each time");
    anyhow::ensure!(
        agents::tasks::describe_rule(&task.rrule).starts_with("Weekdays at 09:00"),
        "not every weekday at nine"
    );
    let action = protocol::TaskAction::RunNow;
    be.request(Request::ScheduledTaskAction { id: task.id, rev: task.rev, action }).await?;
    let mut said = String::new();
    loop {
        match be.event().await? {
            Event::AssistantDelta { session_id, content, .. } if session_id != SESSION => {
                said.push_str(&content)
            }
            Event::TurnUsage { session_id, .. } if session_id != SESSION => break,
            _ => {}
        }
    }
    println!("livecheck: the new session said: {}", said.trim().replace('\n', " "));
    be.close().await;
    be.discard();
    anyhow::ensure!(said.contains("Okafor"), "the scheduled run did not do its work");
    println!("livecheck: schedule OK");
    Ok(())
}

/// A backend with one opt-in tool doc on, over `files` in its work folder.
/// The first start lays out the scratch root; the doc is read at the second.
async fn start_with(
    base_url: &str,
    tag: &str,
    doc: Option<(&str, &str)>,
    files: &[(&str, &str)],
    options: LlmOptions,
) -> Result<Backend> {
    let mut be = Backend::start(base_url, tag, seeded_log(0, ""), options.clone()).await?;
    be.close().await;
    let root = be.root.clone();
    if let Some((stem, body)) = doc {
        std::fs::write(root.join(format!("skills/{stem}.md")), body)?;
    }
    for (name, text) in files {
        std::fs::write(root.join("work").join(name), text)?;
    }
    Backend::start_in(base_url, tag, root, options).await
}

/// Send one prompt, shut the backend down and hand back the session's rows.
async fn one_request(be: &mut Backend, prompt: &str) -> Result<Vec<serde_json::Value>> {
    let (tools, answer) = ask(be, prompt).await?;
    println!("livecheck:   tools {tools:?}");
    println!("livecheck:   said: {}", answer.trim().replace('\n', " "));
    be.close().await;
    Ok(read_rows(&be.root.join(format!("sessions/{SESSION}.jsonl"))))
}

/// One field of a log's first request envelope.
fn envelope<'a>(rows: &'a [serde_json::Value], field: &str) -> Result<&'a str> {
    let row = rows.iter().find(|r| r["type"] == "request_envelope").context("no request envelope")?;
    Ok(row[field].as_str().unwrap_or(""))
}

/// Where in the log `skill` first succeeded.
fn succeeded(rows: &[serde_json::Value], skill: &str) -> Result<usize> {
    rows.iter()
        .position(|r| r["type"] == "tool_result" && r["skill"] == skill && r["ok"] == true)
        .with_context(|| format!("{skill} never succeeded"))
}

async fn child_tools(be: &mut Backend) -> Result<()> {
    let rows = one_request(
        be,
        "Use the subagent tool exactly once: have an agent find which .txt file in the working \
         directory mentions a heron, and report the file name. Then tell me.",
    )
    .await?;
    let children = agent_logs(&be.root)?;
    let [child] = &children[..] else { bail!("expected one agent, found {}", children.len()) };
    let (parent, child_prompt) = (envelope(&rows, "system")?, envelope(child, "system")?);
    for name in ["scheduled-task-create", "scheduled-task-list", "scheduled-task-edit"] {
        anyhow::ensure!(parent.contains(name), "{name} is off: this run proves nothing");
        anyhow::ensure!(!child_prompt.contains(name), "the agent is offered {name}");
    }
    anyhow::ensure!(child_prompt.contains("read-file"), "the agent's prompt lists no tools");
    anyhow::ensure!(child.iter().any(|r| r["type"] == "tool_result" && r["ok"] == true), "the agent did no work");
    Ok(())
}

async fn patch_effects(be: &mut Backend) -> Result<()> {
    let rows = one_request(
        be,
        "Read AGENTS.md. Then make one apply-patch call (not edit-file or write-file) that \
         changes `alpha` to `bravo` in AGENTS.md and adds a new file colors.txt with the single \
         line `blue`. Then tell me it is done.",
    )
    .await?;
    let at = succeeded(&rows, "apply-patch")?;
    // Right after the result: a later `read-file` would refresh them too.
    let next = rows[at + 1..]
        .iter()
        .take_while(|r| r["type"] != "assistant_message")
        .any(|r| r["source"]["kind"] == "instructions" && r["content"].as_str().is_some_and(|c| c.contains("bravo")));
    anyhow::ensure!(next, "the model was not given the new AGENTS.md");
    let call = rows[..at].iter().rev().find(|r| r["type"] == "tool_call").context("no call")?;
    let args: serde_json::Value = serde_json::from_str(call["args_json"].as_str().unwrap_or(""))?;
    let produced = agents::patch::input_arg(&args).map(agents::patch::produced).unwrap_or_default();
    println!("livecheck:   produced {produced:?}");
    for name in ["AGENTS.md", "colors.txt"] {
        anyhow::ensure!(produced.iter().any(|p| p.ends_with(name)), "{name} is not listed as produced");
        anyhow::ensure!(be.root.join("work").join(name).is_file(), "{name} is not on disk");
    }
    Ok(())
}

async fn program_tools(be: &mut Backend) -> Result<()> {
    let rows = one_request(
        be,
        "With one run-code program, read alpha.txt and beta.txt and print both. Then remember \
         for this project at what time the bridge opens. Then tell me what the files say.",
    )
    .await?;
    let (system, direct) = (envelope(&rows, "system")?, envelope(&rows, "tools")?);
    anyhow::ensure!(system.contains("- `read_file("), "the prompt lists no program functions");
    for name in ["remember", "recall", "forget"] {
        anyhow::ensure!(!system.contains(&format!("- `{name}(")), "a program is offered {name}");
        anyhow::ensure!(direct.contains(&format!("\"{name}\"")), "{name} is not offered directly");
    }
    succeeded(&rows, "run-code")?;
    succeeded(&rows, "remember")?;
    let kept = std::fs::read_to_string(be.root.join("memories/long-term.json")).unwrap_or_default();
    anyhow::ensure!(kept.contains("bridge"), "the fact is not in long-term memory");
    Ok(())
}

async fn tools(base_url: &str) -> Result<()> {
    const FILES: &[(&str, &str)] = &[
        ("alpha.txt", "The bridge opens at nine."),
        ("beta.txt", "A heron was seen by the north sluice."),
    ];
    let mut failed = 0;
    for tag in ["child", "patch-effects", "program"] {
        println!("livecheck: {tag}");
        let options = LlmOptions::default();
        let (mut be, result) = match tag {
            "child" => {
                let doc = (agents::tasks::TASKS_DOC_STEM, agents::tasks::TASKS_SEED_MD);
                let mut be = start_with(base_url, tag, Some(doc), FILES, options).await?;
                let result = child_tools(&mut be).await;
                (be, result)
            }
            "patch-effects" => {
                let doc = (agents::patch::APPLY_PATCH_DOC_STEM, agents::patch::APPLY_PATCH_SEED_MD);
                let files = [("AGENTS.md", "# Project\n\nThe release code name is alpha.\n")];
                let mut be = start_with(base_url, tag, Some(doc), &files, options).await?;
                let result = patch_effects(&mut be).await;
                (be, result)
            }
            _ => {
                let options = LlmOptions { tool_mode: protocol::ToolMode::Ptc, ..options };
                let mut be = start_with(base_url, tag, None, FILES, options).await?;
                let result = program_tools(&mut be).await;
                (be, result)
            }
        };
        match result {
            Ok(()) => {
                println!("livecheck: {tag} OK");
                be.discard();
            }
            Err(e) => {
                failed += 1;
                be.close().await;
                println!("livecheck: {tag} FAILED — {e:#} (kept: {})", be.root.display());
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} of 3 failed");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let n = |default: usize| args.get(2).and_then(|a| a.parse().ok()).unwrap_or(default);
    match (args.first().map(String::as_str), args.get(1)) {
        (Some("prefix"), Some(url)) => prefix(url, n(3).max(1)).await,
        (Some("compact"), Some(url)) => compact(url, n(3)).await,
        (Some("delegate"), Some(url)) => delegate(url).await,
        (Some("background"), Some(url)) => background(url).await,
        (Some("fork"), Some(url)) => fork(url).await,
        (Some("patch"), Some(url)) => patch(url).await,
        (Some("schedule"), Some(url)) => schedule(url).await,
        (Some("tools"), Some(url)) => tools(url).await,
        _ => bail!(
            "usage: livecheck prefix|compact|delegate|background|fork|patch|schedule|tools <base_url> [count]"
        ),
    }
}
