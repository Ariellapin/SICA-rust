//! Performance gates (dsh port plan 8.2). Sibling of `smoke` and `replay`.
//!
//! ```powershell
//! .\run.ps1 run -p frontend --bin bench                 # every gate
//! .\run.ps1 run -p frontend --bin bench -- fold         # one
//! ```
//!
//! Two gates, both on synthetic input only, so a number moves because the
//! code moved and never because a recording changed:
//!
//! - **fold** — `derive_surface`, `derive_messages` and every load-time
//!   projection (`sica_core::project`) over a
//!   [`FOLD_EVENTS`]-event log, in process. dsh measured a 50,294-event
//!   session taking 8.9 s to fold because every event copied its parent's
//!   collections; this is the guard against the same thing here.
//! - **first-request** — a fresh backend opens a session with
//!   [`HISTORY_TURNS`] turns of history and is sent one message; the time
//!   from sending it to the first streamed token. The model is a replay
//!   script that answers at once, so the number is the harness's own work:
//!   loading the log, folding it, assembling and trimming the prompt.
//!
//! Each gate reports the median of [`RUNS`] runs against a budget that is a
//! source constant. A debug build is several times slower than a release
//! one, so each budget has both; the baseline for a change is the same
//! gate run on the code without it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use futures::{SinkExt, StreamExt};
use interprocess::local_socket::{
    tokio::{prelude::*, Stream as IpcStream},
    GenericNamespaced, ToNsName,
};
use protocol::{Event, Frame, Payload, Request};
use sica_core::event::{ContextSource, EventKind, SessionEvent, SurfaceOp, TurnSource};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};

/// Events in the fold gate's log (dsh's gate uses 40,000).
const FOLD_EVENTS: usize = 40_000;
/// Turns of history in the first-request gate's session: 8 events each.
const HISTORY_TURNS: usize = 1_000;
/// Runs per gate; the median is what is judged.
const RUNS: usize = 5;

/// Budgets: (debug, release). The debug ones are about three times the
/// medians measured on 2026-12-18 (fold 137 ms, first request 240 ms); the
/// release fold budget is dsh's. Tighten when a change makes them loose.
const FOLD_BUDGET: (Duration, Duration) = (Duration::from_millis(400), Duration::from_millis(100));
const FIRST_REQUEST_BUDGET: (Duration, Duration) =
    (Duration::from_millis(750), Duration::from_millis(400));

fn budget(pair: (Duration, Duration)) -> Duration {
    if cfg!(debug_assertions) { pair.0 } else { pair.1 }
}

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().parent().unwrap().to_path_buf()
}

fn backend_exe() -> PathBuf {
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    repo_root().join("target").join(profile).join(format!("backend{ext}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let only: Vec<String> = std::env::args().skip(1).collect();
    let wants = |g: &str| only.is_empty() || only.iter().any(|o| o == g);
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    println!("bench: {profile} build, median of {RUNS}");

    let mut failed = Vec::new();
    if wants("fold") {
        if !gate("fold", budget(FOLD_BUDGET), fold_once)? {
            failed.push("fold");
        }
    }
    if wants("first-request") {
        let exe = backend_exe();
        anyhow::ensure!(exe.exists(), "backend not built: {}", exe.display());
        let mut times = Vec::with_capacity(RUNS);
        for run in 0..RUNS {
            times.push(first_request_once(&exe, run).await?);
        }
        if !judge("first-request", budget(FIRST_REQUEST_BUDGET), times) {
            failed.push("first-request");
        }
    }
    if failed.is_empty() {
        println!("bench: OK");
        Ok(())
    } else {
        bail!("bench: over budget: {}", failed.join(", "))
    }
}

fn gate(name: &str, limit: Duration, once: impl Fn() -> Result<Duration>) -> Result<bool> {
    let mut times = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        times.push(once()?);
    }
    Ok(judge(name, limit, times))
}

fn judge(name: &str, limit: Duration, mut times: Vec<Duration>) -> bool {
    times.sort();
    let median = times[times.len() / 2];
    let ok = median <= limit;
    let all: Vec<String> = times.iter().map(|t| format!("{}", t.as_millis())).collect();
    println!(
        "bench: {name} {} — median {} ms, budget {} ms (runs: {} ms)",
        if ok { "OK" } else { "OVER" },
        median.as_millis(),
        limit.as_millis(),
        all.join(", ")
    );
    ok
}

/// The fold gate: parse is reported, not judged; the fold is judged.
fn fold_once() -> Result<Duration> {
    let jsonl = synthetic_log(1, FOLD_EVENTS / EVENTS_PER_TURN);
    let t = Instant::now();
    let events: Vec<SessionEvent> =
        jsonl.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let parse = t.elapsed();
    anyhow::ensure!(events.len() >= FOLD_EVENTS, "synthetic log too short: {}", events.len());
    let t = Instant::now();
    let surface = sica_core::event::derive_surface(&events);
    let messages = sica_core::event::derive_messages(&events);
    let derive = t.elapsed();
    // Every other fold a load or a dump runs over the whole log (port plan
    // 8.4): a projection that copies a growing collection per event shows
    // up here as the line that is not linear.
    use sica_core::project::Projection;
    let t = Instant::now();
    let outline = sica_core::project::TurnOutline::fold(&events);
    let stats = sica_core::project::SessionStats::fold(&events);
    let _ = sica_core::project::TodoProgress::fold(&events);
    let _ = sica_core::project::LastTokenUsage::fold(&events);
    let _ = sica_core::project::workflow_runs(&events);
    let _ = sica_core::project::schedules(&events);
    let _ = sica_core::project::session_memory(&events);
    let _ = sica_core::project::feedback(&events);
    let projections = t.elapsed();
    let fold = derive + projections;
    anyhow::ensure!(!surface.is_empty() && !messages.is_empty(), "the fold produced nothing");
    anyhow::ensure!(stats.turns > 0, "the projections saw no turns");
    let _ = outline;
    println!(
        "bench:   fold of {} events: parse {} ms, derive {} ms, projections {} ms",
        events.len(),
        parse.as_millis(),
        derive.as_millis(),
        projections.as_millis()
    );
    Ok(fold)
}

const EVENTS_PER_TURN: usize = 8;

/// A session log of `turns` ordinary turns, each a question, a tool call
/// and its result, and an answer, with a header and a runtime snapshot.
fn synthetic_log(id: u64, turns: usize) -> String {
    let mut out = String::with_capacity(turns * 2_000);
    let mut seq = 0u64;
    let mut push = |kind: EventKind| -> u64 {
        seq += 1;
        let ev = SessionEvent { seq, ts: 1_797_000_000_000 + seq as i64, kind };
        out.push_str(&serde_json::to_string(&ev).expect("serialises"));
        out.push('\n');
        seq
    };
    let _ = push(EventKind::SessionCreated {
        id,
        title: "bench".into(),
        created_at: 1_797_000_000,
        format: sica_core::event::SESSION_FORMAT,
        cwd: None,
    });
    push(EventKind::ContextInjected {
        surface: SurfaceOp::Append,
        source: ContextSource::RuntimeContext,
        content: "Current runtime context.\n- OS: windows\n- Model: replay".into(),
    });
    let body = "lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(8);
    for turn in 1..=turns as u64 {
        push(EventKind::TurnStart { turn_id: turn, source: TurnSource::Human });
        push(EventKind::UserMessage {
            surface: SurfaceOp::Append,
            content: format!("question {turn}: what does src/file{turn}.rs do?"),
            images: Vec::new(),
        });
        push(EventKind::AssistantMessage {
            surface: SurfaceOp::Append,
            content: format!("Reading it.\n\n```tool_call\nread-file src/file{turn}.rs\n```"),
            reasoning: None,
            tool_calls: None,
        });
        let call_seq = push(EventKind::ToolCall {
            name: "read-file".into(),
            args_preview: format!("src/file{turn}.rs"),
            expectation: String::new(),
            call_id: None,
            args_json: None,
        });
        push(EventKind::ToolResult {
            surface: SurfaceOp::Append,
            call_seq,
            skill: "read-file".into(),
            tool_call_id: None,
            ok: true,
            summary: format!("1| // file {turn}\n2| {body}"),
            trusted: false,
            pruned: false,
        });
        push(EventKind::AssistantMessage {
            surface: SurfaceOp::Append,
            content: format!("src/file{turn}.rs holds one comment and {body}"),
            reasoning: None,
            tool_calls: None,
        });
        push(EventKind::TokenUsage {
            used: 1_000,
            limit: 32_768,
            budget: 26_000,
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: None,
            ttft_ms: None,
            model_ms: None,
        });
        push(EventKind::TurnEnd { turn_id: turn, finish_reason: "stop".into(), hops: 2 });
    }
    out
}

/// One fresh backend over a scratch root holding the synthetic session.
async fn first_request_once(exe: &Path, run: usize) -> Result<Duration> {
    const SESSION: u64 = 1;
    let scratch = std::env::temp_dir().join(format!("sica-bench-{:010}-{run}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let work = scratch.join("work");
    let sessions = scratch.join("sessions");
    let script = scratch.join("script");
    std::fs::create_dir_all(&work)?;
    std::fs::create_dir_all(&sessions)?;
    std::fs::create_dir_all(&script)?;
    std::fs::write(sessions.join(format!("{SESSION}.jsonl")), synthetic_log(SESSION, HISTORY_TURNS))?;
    // The replay script: a few interchangeable answers, so a side call
    // (a title, the memory keeper) cannot leave the turn without one.
    let mut answers = String::new();
    for seq in 1..=4u64 {
        let ev = SessionEvent {
            seq,
            ts: 0,
            kind: EventKind::AssistantMessage {
                surface: SurfaceOp::Append,
                content: "Done.".into(),
                reasoning: None,
                tool_calls: None,
            },
        };
        answers.push_str(&serde_json::to_string(&ev)?);
        answers.push('\n');
    }
    std::fs::write(script.join("session.jsonl"), answers)?;

    let pipe_name = format!(r"\\.\pipe\sica-rust-bench-{}-{run}", std::process::id());
    let mut child = Command::new(exe)
        .arg("--ipc")
        .arg(&pipe_name)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .arg("--replay")
        .arg(&script)
        // Big enough that the history is sent whole: the gate measures
        // the path every turn takes, not a compaction.
        .arg("--replay-window")
        .arg("4000000")
        .env(sica_core::paths::WORKSPACE_ROOT_ENV, &scratch)
        .env(sica_core::paths::WORKING_DIR_ENV, &work)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let raw = pipe_name.strip_prefix(r"\\.\pipe\").unwrap();
    let mut stream: Option<IpcStream> = None;
    for _ in 0..200 {
        let ns = raw.to_ns_name::<GenericNamespaced>()?;
        match IpcStream::connect(ns).await {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let Some(stream) = stream else { bail!("first-request: could not connect to the backend") };
    let (r, w) = tokio::io::split(stream);
    let mut reader = FramedRead::new(r, LengthDelimitedCodec::new());
    let mut writer = FramedWrite::new(w, LengthDelimitedCodec::new());
    writer
        .send(
            Frame { id: 0, payload: Payload::ClientHello { protocol_version: protocol::PROTOCOL_VERSION } }
                .encode()?
                .into(),
        )
        .await?;

    let started = Instant::now();
    writer
        .send(
            Frame::request(1, Request::SendUserMessage {
                session_id: SESSION,
                text: "one more question".into(),
                images: Vec::new(),
            })
            .encode()?
            .into(),
        )
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let took = loop {
        let next = tokio::time::timeout_at(deadline, reader.next()).await;
        let Ok(Some(bytes)) = next else { bail!("first-request: no token within 120 s") };
        let frame = Frame::decode(&bytes?)?;
        match frame.payload {
            Payload::Event(Event::AssistantDelta { session_id, .. }) if session_id == SESSION => {
                break started.elapsed();
            }
            Payload::Event(Event::TurnFinished { session_id, .. }) if session_id == SESSION => {
                break started.elapsed();
            }
            Payload::Event(Event::LogLine { level, message }) if level == "ERROR" => {
                bail!("first-request: backend ERROR: {message}");
            }
            Payload::Response(protocol::Response::Error { message }) => {
                bail!("first-request: the backend refused the message: {message}");
            }
            _ => {}
        }
    };

    let _ = writer.send(Frame::request(2, Request::Shutdown).encode()?.into()).await;
    let _ = writer.get_mut().shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    let _ = std::fs::remove_dir_all(&scratch);
    Ok(took)
}
