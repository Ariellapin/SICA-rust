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

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Result};
use futures::{SinkExt, StreamExt};
use interprocess::local_socket::{
    tokio::{prelude::*, Stream as IpcStream},
    GenericNamespaced, ToNsName,
};
use protocol::{Event, Frame, LlmOptions, LlmState, Payload, Request, Response, ToolDialect, ToolMode};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};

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

fn backend_exe() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().unwrap().parent().unwrap();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    root.join("target").join("debug").join(format!("backend{ext}"))
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)?.flatten() {
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if src.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

async fn read_frame<R>(reader: &mut FramedRead<R, LengthDelimitedCodec>) -> Result<Frame>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let bytes = reader
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("backend closed the pipe"))??;
    Ok(Frame::decode(&bytes)?)
}

/// Whether the newest turn in the session log has ended, and how many rows
/// the log has. Rows written after a `turn_end` that open no turn — the
/// titler, the memory keeper — do not reopen it.
fn log_tail(path: &Path) -> (String, usize) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let rows: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let last = rows
        .iter()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string))
        .find(|t| t == "turn_end" || t == "turn_start")
        .unwrap_or_default();
    (last, rows.len())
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

/// Print the rows of the log from `from` on, one readable block each.
fn print_rows(path: &Path, from: usize, full: bool) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    for line in text.lines().filter(|l| !l.trim().is_empty()).skip(from) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
        match s("type").as_str() {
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
                    .unwrap_or("(no dialect section: line)");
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
    let exe = backend_exe();
    anyhow::ensure!(exe.exists(), "backend not built: {}", exe.display());

    let scratch = std::env::temp_dir().join(format!("sica-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let work = scratch.join("work");
    std::fs::create_dir_all(&work)?;
    match &args.workspace {
        Some(dir) => copy_tree(dir, &work)?,
        None => std::fs::write(
            work.join("notes.txt"),
            "The launch code word is PELICAN.\nThe meeting moved to Thursday at 14:30.\n",
        )?,
    }

    let pipe_name = format!(r"\\.\pipe\sica-rust-live-{}", std::process::id());
    let mut child = Command::new(&exe)
        .arg("--ipc")
        .arg(&pipe_name)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .env(sica_core::paths::WORKSPACE_ROOT_ENV, &scratch)
        .env(sica_core::paths::WORKING_DIR_ENV, &work)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let raw = pipe_name.strip_prefix(r"\\.\pipe\").unwrap();
    let mut stream: Option<IpcStream> = None;
    for _ in 0..100 {
        let ns = raw.to_ns_name::<GenericNamespaced>()?;
        match IpcStream::connect(ns).await {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let Some(stream) = stream else { bail!("live: could not connect to the backend") };
    let (r, w) = tokio::io::split(stream);
    let mut reader = FramedRead::new(r, LengthDelimitedCodec::new());
    let mut writer = FramedWrite::new(w, LengthDelimitedCodec::new());
    writer
        .send(
            Frame {
                id:      0,
                payload: Payload::ClientHello { protocol_version: protocol::PROTOCOL_VERSION },
            }
            .encode()?
            .into(),
        )
        .await?;

    // Connect the provider and wait until it is ready (or says why not).
    let options = LlmOptions {
        tool_mode:    if args.native { ToolMode::Native } else { ToolMode::Text },
        tool_dialect: args.dialect,
        thinking:     args.thinking,
        max_tokens:   args.max_tokens,
        ..LlmOptions::default()
    };
    writer
        .send(
            Frame::request(1, Request::ConnectLlm {
                base_url: args.base_url.clone(),
                model:    args.model.clone(),
                api_key:  None,
                options,
            })
            .encode()?
            .into(),
        )
        .await?;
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

    writer
        .send(Frame::request(2, Request::NewSession { workspace_id: None }).encode()?.into())
        .await?;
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
        writer
            .send(
                Frame::request(next_id, Request::SendUserMessage {
                    session_id,
                    text: prompt.clone(),
                    images: Vec::new(),
                })
                .encode()?
                .into(),
            )
            .await?;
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
            let (last, rows) = log_tail(&log);
            if rows > printed {
                print_rows(&log, printed, args.full);
                printed = rows;
            }
            if last == "turn_end" {
                match ended_at {
                    Some(at) if at.elapsed() >= SETTLE => break,
                    Some(_) => {}
                    None => ended_at = Some(tokio::time::Instant::now()),
                }
            } else {
                ended_at = None;
            }
        }
    }

    writer
        .send(Frame::request(next_id, Request::Shutdown).encode()?.into())
        .await?;
    let _ = writer.get_mut().shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    println!("live: done — scratch tree kept at {}", scratch.display());
    Ok(())
}
