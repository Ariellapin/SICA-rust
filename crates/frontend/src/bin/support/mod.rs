//! What the headless drivers (`replay`, `bench`, `live`, `livecheck`) share:
//! finding the backend, starting it on a scratch tree, and talking to it.
//! A module and not a binary, because the folder holds no `main.rs`.
#![allow(dead_code)] // each driver uses its own part

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Result};
use futures::{SinkExt, StreamExt};
use interprocess::local_socket::{
    tokio::{prelude::*, Stream as IpcStream},
    GenericNamespaced, ToNsName,
};
use protocol::{Frame, Payload, Request};
use sica_core::event::{EventKind, SessionEvent};
use tokio::process::Command;
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};

pub type Reader = FramedRead<tokio::io::ReadHalf<IpcStream>, LengthDelimitedCodec>;
pub type Writer = FramedWrite<tokio::io::WriteHalf<IpcStream>, LengthDelimitedCodec>;

/// The profile this driver was built with.
pub const PROFILE: &str = if cfg!(debug_assertions) { "debug" } else { "release" };

pub fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().parent().unwrap().to_path_buf()
}

/// The backend built with `profile`. An error when there is none.
pub fn backend_exe(profile: &str) -> Result<PathBuf> {
    let name = format!("backend{}", std::env::consts::EXE_SUFFIX);
    let exe = repo_root().join("target").join(profile).join(name);
    anyhow::ensure!(exe.exists(), "backend not built: {}", exe.display());
    Ok(exe)
}

/// A backend that keeps everything under `root`, works in `work` and dies
/// with this process. The caller adds its own arguments, and pipes the
/// output if it wants to read it.
pub fn backend(exe: &Path, pipe: &str, root: &Path, work: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("--ipc")
        .arg(pipe)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .env(sica_core::paths::WORKSPACE_ROOT_ENV, root)
        .env(sica_core::paths::WORKING_DIR_ENV, work)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    cmd
}

/// Connect to a backend that is starting up, and say hello.
pub async fn connect(pipe: &str) -> Result<(Reader, Writer)> {
    let raw = pipe.strip_prefix(r"\\.\pipe\").unwrap_or(pipe);
    let mut stream = None;
    for _ in 0..200 {
        match IpcStream::connect(raw.to_ns_name::<GenericNamespaced>()?).await {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let Some(stream) = stream else { bail!("could not connect to the backend") };
    let (r, w) = tokio::io::split(stream);
    let reader = FramedRead::new(r, LengthDelimitedCodec::new());
    let mut writer = FramedWrite::new(w, LengthDelimitedCodec::new());
    let payload = Payload::ClientHello { protocol_version: protocol::PROTOCOL_VERSION };
    writer.send(Frame { id: 0, payload }.encode()?.into()).await?;
    Ok((reader, writer))
}

pub async fn send(writer: &mut Writer, id: u64, request: Request) -> Result<()> {
    writer.send(Frame::request(id, request).encode()?.into()).await?;
    Ok(())
}

pub async fn read_frame(reader: &mut Reader) -> Result<Frame> {
    let bytes = reader
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("backend closed the pipe"))??;
    Ok(Frame::decode(&bytes)?)
}

pub fn copy_tree(from: &Path, to: &Path) -> Result<()> {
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

/// The rows of a session log, one JSON value each.
pub fn read_rows(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Append one made-up event to the text of a log.
pub fn push_event(log: &mut String, seq: u64, kind: EventKind) {
    let ev = SessionEvent { seq, ts: 1_797_000_000_000 + seq as i64, kind };
    log.push_str(&serde_json::to_string(&ev).expect("serialises"));
    log.push('\n');
}
