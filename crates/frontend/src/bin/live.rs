//! Live-model check. Sibling of `smoke` and `replay`.
//!
//! `replay` fakes the model and proves the harness; this fakes nothing. It
//! starts the real backend in a scratch tree, connects it to a provider that
//! is actually running, sends one or more prompts and prints what the model
//! did with them: every reply, call, result, correction and turn end, read
//! back from the session log the run produced. It asserts nothing — a model
//! is not deterministic — so the output is for a person (or an agent) to
//! read.
//!
//! ```powershell
//! .\run.ps1 run -p frontend --bin live -- --base-url http://127.0.0.1:8001 --model qwen "read notes.txt and tell me what it says"
//! .\run.ps1 run -p frontend --bin live -- --dialect hermes --thinking off "prompt one" "prompt two"
//! ```
//!
//! Flags: `--base-url` (default `http://localhost:8080`), `--model`
//! (default `local`), `--dialect line|json|hermes|xml`, `--native`,
//! `--thinking on|off`, `--max-tokens N`, `--workspace DIR` (files the run
//! starts with; without it the working folder holds one `notes.txt`),
//! `--full` (print replies and results whole). Everything after the flags
//! is a prompt, one turn each, in the same session.
//!
//! Nothing here touches the checkout: sessions, skills, memory and the
//! working folder all live under `%TEMP%\sica-live-<pid>`, which is left in
//! place so the full log can be read afterwards.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Result};
use protocol::{Event, LlmOptions, LlmState, Payload, Request, Response, ToolDialect, ToolMode};
use tokio::io::AsyncWriteExt;

mod support;
use support::{read_frame, read_rows, send};

/// A real model thinking on a local GPU is slow; this is a ceiling against
/// a hang, not an expectation.
const TURN_TIMEOUT: Duration = Duration::from_secs(900);

/// How long the log must stay on a `turn_end` before the turn counts as
/// over. The completion check may reopen a turn a moment after it ends.
const SETTLE: Duration = Duration::from_secs(4);

struct Args {
    base_url:  String,
    model:     String,
    dialect:   ToolDialect,
    native:    bool,
    thinking:  bool,
    max_tokens: Option<u32>,
    workspace: Option<PathBuf>,
    full:      bool,
    prompts:   Vec<String>,
}

fn parse_args() -> Result<Args> {
    let mut a = Args {
        base_url:   "http://localhost:8080".into(),
        model:      "local".into(),
        dialect:    ToolDialect::Line,
        native:     false,
        thinking:   true,
        max_tokens: None,
        workspace:  None,
        full:       false,
        prompts:    Vec::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            it.next().ok_or_else(|| anyhow::anyhow!("live: {name} needs a value"))
        };
        match arg.as_str() {
            "--base-url" => a.base_url = value("--base-url")?,
            "--model" => a.model = value("--model")?,
            "--dialect" => {
                let word = value("--dialect")?;
                a.dialect = ToolDialect::parse(&word)
                    .ok_or_else(|| anyhow::anyhow!("live: unknown dialect {word:?}"))?;
            }
            "--native" => a.native = true,
            "--thinking" => a.thinking = value("--thinking")? != "off",
            "--max-tokens" => a.max_tokens = Some(value("--max-tokens")?.parse()?),
            "--workspace" => a.workspace = Some(PathBuf::from(value("--workspace")?)),
            "--full" => a.full = true,
            other if other.starts_with("--") => bail!("live: unknown flag {other:?}"),
            _ => a.prompts.push(arg),
        }
    }
    anyhow::ensure!(!a.prompts.is_empty(), "live: give at least one prompt");
    Ok(a)
}

fn row_type(row: &serde_json::Value) -> &str {
    row.get("type").and_then(|t| t.as_str()).unwrap_or("")
}

/// Whether the newest turn in the log has ended. Rows written after a
/// `turn_end` that open no turn — the titler, the memory keeper — do not
/// reopen it.
fn turn_ended(rows: &[serde_json::Value]) -> bool {
    rows.iter()
        .rev()
        .map(row_type)
        .find(|t| matches!(*t, "turn_end" | "turn_start"))
        == Some("turn_end")
}

fn clip(s: &str, max: usize, full: bool) -> String {
    let s = s.trim_end();
    if full || s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max).collect();
    format!("{head}… [{} chars]", s.chars().count())
}

fn indent(s: &str) -> String {
    s.lines().map(|l| format!("      {l}")).collect::<Vec<_>>().join("\n")
}

/// Print session-log rows, one readable block each.
fn print_rows(rows: &[serde_json::Value], full: bool) {
    for v in rows {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
        match row_type(v) {
            "user_message" => println!("[{seq}] USER\n{}", indent(&clip(&s("content"), 400, full))),
            "assistant_message" => {
                println!("[{seq}] ASSISTANT\n{}", indent(&clip(&s("content"), 900, full)))
            }
            "tool_call" => println!(
                "[{seq}] CALL  {}  (expectation: {:?})",
                clip(&s("args_preview"), 300, full),
                s("expectation")
            ),
            "tool_result" => println!(
                "[{seq}] RESULT {} ok={}\n{}",
                s("skill"),
                v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false),
                indent(&clip(&s("summary"), 500, full))
            ),
            "context_injected" => {
                let kind = v
                    .get("source")
                    .and_then(|x| x.get("kind"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                if kind == "tool_notice" {
                    println!("[{seq}] NOTICE\n{}", indent(&clip(&s("content"), 260, full)));
                }
            }
            "request_envelope" => {
                let sys = s("system");
                let format = sys
                    .lines()
                    .find(|l| l.starts_with("## Tool-call format"))
                    .unwrap_or("(no dialect section: native tools)");
                println!("[{seq}] REQUEST prompt {} chars, {format}", sys.len());
            }
            "llm_retry" => println!("[{seq}] RETRY {}", clip(&s("reason"), 200, full)),
            "turn_end" => println!(
                "[{seq}] TURN END finish={} hops={}",
                s("finish_reason"),
                v.get("hops").and_then(|x| x.as_u64()).unwrap_or(0)
            ),
            _ => {}
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let exe = support::backend_exe("debug")?;

    let scratch = std::env::temp_dir().join(format!("sica-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let work = scratch.join("work");
    std::fs::create_dir_all(&work)?;
    match &args.workspace {
        Some(dir) => support::copy_tree(dir, &work)?,
        None => std::fs::write(
            work.join("notes.txt"),
            "The launch code word is PELICAN.\nThe meeting moved to Thursday at 14:30.\n",
        )?,
    }

    let pipe_name = format!(r"\\.\pipe\sica-rust-live-{}", std::process::id());
    let mut child = support::backend(&exe, &pipe_name, &scratch, &work).spawn()?;
    let (mut reader, mut writer) = support::connect(&pipe_name).await?;

    // Connect the provider and wait until it is ready (or says why not).
    let options = LlmOptions {
        tool_mode:    if args.native { ToolMode::Native } else { ToolMode::Text },
        tool_dialect: args.dialect,
        thinking:     args.thinking,
        max_tokens:   args.max_tokens,
        ..LlmOptions::default()
    };
    let connect = Request::ConnectLlm {
        base_url: args.base_url.clone(),
        model:    args.model.clone(),
        api_key:  None,
        options,
    };
    send(&mut writer, 1, connect).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let frame = tokio::time::timeout_at(deadline, read_frame(&mut reader))
            .await
            .map_err(|_| anyhow::anyhow!("live: the provider did not become ready in 30 s"))??;
        match frame.payload {
            Payload::Event(Event::LlmStateChanged { state: LlmState::Ready { model, context_window } }) => {
                println!(
                    "live: connected to {} (model {model}, window {context_window}, tools {}, dialect {}, thinking {})",
                    args.base_url,
                    if args.native { "native" } else { "text" },
                    args.dialect.label(),
                    if args.thinking { "on" } else { "off" },
                );
                break;
            }
            Payload::Event(Event::LlmStateChanged { state: LlmState::Error { message } }) => {
                bail!("live: could not connect to {}: {message}", args.base_url)
            }
            _ => {}
        }
    }

    send(&mut writer, 2, Request::NewSession { workspace_id: None }).await?;
    let session_id = loop {
        let frame = read_frame(&mut reader).await?;
        if let Payload::Response(Response::SessionCreated { id }) = frame.payload {
            break id;
        }
    };
    let log = scratch.join("sessions").join(format!("{session_id}.jsonl"));
    println!("live: session log {}", log.display());

    let mut next_id = 3u64;
    let mut printed = 0usize;
    for prompt in &args.prompts {
        let message =
            Request::SendUserMessage { session_id, text: prompt.clone(), images: Vec::new() };
        send(&mut writer, next_id, message).await?;
        next_id += 1;
        let hard = tokio::time::Instant::now() + TURN_TIMEOUT;
        let mut ended_at: Option<tokio::time::Instant> = None;
        loop {
            if tokio::time::Instant::now() >= hard {
                println!("live: the turn did not finish within {TURN_TIMEOUT:?}");
                break;
            }
            // Drain what the backend has to say, without blocking on it:
            // the log, not the event stream, says when the turn is over.
            match tokio::time::timeout(Duration::from_millis(400), read_frame(&mut reader)).await {
                Ok(Ok(frame)) => match frame.payload {
                    Payload::Event(Event::LogLine { level, message })
                        if level == "WARN" || level == "ERROR" =>
                    {
                        println!("      ({level}) {}", clip(&message, 300, args.full));
                    }
                    Payload::Event(Event::ToolDialectChanged { dialect }) => {
                        println!("      (event) ToolDialectChanged -> {}", dialect.label());
                    }
                    _ => {}
                },
                Ok(Err(e)) => bail!("live: {e}"),
                Err(_) => {}
            }
            let rows = read_rows(&log);
            if rows.len() > printed {
                print_rows(&rows[printed..], args.full);
                printed = rows.len();
            }
            if !turn_ended(&rows) {
                ended_at = None;
            } else if ended_at.get_or_insert_with(tokio::time::Instant::now).elapsed() >= SETTLE {
                break;
            }
        }
    }

    send(&mut writer, next_id, Request::Shutdown).await?;
    let _ = writer.get_mut().shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    println!("live: done — scratch tree kept at {}", scratch.display());
    Ok(())
}
