//! End-to-end smoke test: spawn backend, exchange a few frames, exit cleanly.
//! Run with: .\run.ps1 run -p frontend --bin smoke

use std::time::Duration;

use anyhow::Result;
use futures::{SinkExt, StreamExt};
use interprocess::local_socket::{
    tokio::{prelude::*, Stream as IpcStream},
    GenericNamespaced, ToNsName,
};
use protocol::{Frame, Payload, Request, Response};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::codec::{FramedRead, FramedWrite, LengthDelimitedCodec};

fn backend_exe() -> std::path::PathBuf {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().unwrap().parent().unwrap();
    let ext = if cfg!(windows) { ".exe" } else { "" };
    root.join("target").join("debug").join(format!("backend{ext}"))
}

/// Send `steps` in one go, the way the GUI sends a batch, and collect the
/// answers in the order they arrive.
async fn exchange<W, R>(
    writer: &mut FramedWrite<W, LengthDelimitedCodec>,
    reader: &mut FramedRead<R, LengthDelimitedCodec>,
    steps: Vec<(u64, Request)>,
) -> Result<Vec<(u64, Response)>>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
{
    let expected = steps.len();
    for (id, req) in steps {
        writer.send(Frame::request(id, req).encode()?.into()).await?;
    }
    let mut answers = Vec::with_capacity(expected);
    while answers.len() < expected {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        if let Payload::Response(r) = frame.payload {
            answers.push((frame.id, r));
        }
    }
    Ok(answers)
}

#[tokio::main]
async fn main() -> Result<()> {
    let exe = backend_exe();
    anyhow::ensure!(exe.exists(), "backend not built: {}", exe.display());

    let pipe_name = format!(r"\\.\pipe\sica-rust-smoke-{}", std::process::id());
    println!("smoke: spawning BE with pipe={pipe_name}");

    let mut child = Command::new(&exe)
        .arg("--ipc")
        .arg(&pipe_name)
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    // Connect (with brief retry — BE may take a moment to bind)
    let raw = pipe_name.strip_prefix(r"\\.\pipe\").unwrap();
    let mut stream: Option<IpcStream> = None;
    for _ in 0..40 {
        let ns = raw.to_ns_name::<GenericNamespaced>()?;
        match IpcStream::connect(ns).await {
            Ok(s) => { stream = Some(s); break; }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let stream = stream.ok_or_else(|| anyhow::anyhow!("could not connect to BE"))?;
    println!("smoke: connected");

    let (r, w) = tokio::io::split(stream);
    let mut reader = FramedRead::new(r, LengthDelimitedCodec::new());
    let mut writer = FramedWrite::new(w, LengthDelimitedCodec::new());

    // ClientHello
    let hello = Frame { id: 0, payload: Payload::ClientHello { protocol_version: protocol::PROTOCOL_VERSION } };
    writer.send(hello.encode()?.into()).await?;

    // Read server hello
    let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("no server hello"))??;
    let frame = Frame::decode(&bytes)?;
    println!("smoke: <- {:?}", frame.payload);

    // Send IncrementCounter by 3, expect CounterValue { 3 }
    writer.send(Frame::request(1, Request::IncrementCounter { by: 3 }).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 1 => break r,
            Payload::Event(e) => println!("smoke: event {:?}", e),
            other => println!("smoke: other {:?}", other),
        }
    };
    println!("smoke: increment(3) -> {:?}", resp);
    assert!(matches!(resp, Response::CounterValue { value: 3 }), "expected CounterValue=3, got {:?}", resp);

    // Fib(10)
    writer.send(Frame::request(2, Request::ComputeFib { n: 10 }).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 2 => break r,
            _ => {}
        }
    };
    println!("smoke: fib(10) -> {:?}", resp);
    assert!(matches!(resp, Response::FibResult { n: 10, value: 55 }), "expected fib(10)=55, got {:?}", resp);

    // ListCatalog — the "/" palette's source of truth. The built-in skills are
    // always registered, so a healthy BE can never answer with an empty list.
    writer.send(Frame::request(3, Request::ListCatalog).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 3 => break r,
            _ => {}
        }
    };
    let Response::Catalog { entries } = resp else {
        anyhow::bail!("expected Catalog, got {resp:?}");
    };
    println!("smoke: catalog -> {} entries", entries.len());
    for e in &entries {
        println!("smoke:   {:?} /{} — {}", e.kind, e.name, e.description);
    }
    assert!(
        entries.iter().any(|e| e.name == "read-file"),
        "catalog missing the built-in read-file skill: {entries:?}"
    );
    // The memory tools are seeded on (`skills/memory.md`), unlike the
    // reminders — unless someone switched them off in this workspace.
    let memory_doc = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("skills")
        .join("memory.md");
    if memory_doc.exists() {
        assert!(
            entries.iter().any(|e| e.name == "remember"),
            "skills/memory.md is on but `remember` is not in the catalog"
        );
    }

    // Session round-trip through the event-log store. A fresh session lives
    // in memory only (nothing is written until its first user message), so
    // this leaves no file behind in `sessions/`.
    writer.send(Frame::request(5, Request::NewSession { workspace_id: None }).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 5 => break r,
            _ => {}
        }
    };
    let Response::SessionCreated { id: new_id } = resp else {
        anyhow::bail!("expected SessionCreated, got {resp:?}");
    };
    println!("smoke: new session -> {new_id}");

    writer.send(Frame::request(6, Request::ListSessions).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 6 => break r,
            _ => {}
        }
    };
    let Response::SessionList { sessions } = resp else {
        anyhow::bail!("expected SessionList, got {resp:?}");
    };
    println!("smoke: sessions -> {} listed", sessions.len());
    assert!(
        sessions.iter().any(|s| s.id == new_id),
        "fresh session {new_id} missing from list: {sessions:?}"
    );

    writer.send(Frame::request(7, Request::LoadSession { session_id: new_id }).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 7 => break r,
            _ => {}
        }
    };
    let Response::SessionLoaded { session } = resp else {
        anyhow::bail!("expected SessionLoaded, got {resp:?}");
    };
    println!("smoke: load session -> id={} title={:?} messages={}", session.id, session.title, session.messages.len());
    assert_eq!(session.id, new_id);
    assert!(session.messages.is_empty(), "fresh session should have no messages");
    assert!(session.memory.is_none(), "a fresh session has no memory yet");

    // The Trajectory view's ledger (guide §10). A fresh session derives no
    // messages but its log already holds the `SessionCreated` line, which is
    // exactly the difference between the two requests: one answers with the
    // model's view, the other with the log.
    writer
        .send(Frame::request(8, Request::LoadSessionEvents { session_id: new_id, from_seq: 0, limit: 0 }).encode()?.into())
        .await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 8 => break r,
            _ => {}
        }
    };
    let Response::SessionEvents { session_id, events, envelopes, total, next_seq } = resp else {
        anyhow::bail!("expected SessionEvents, got {resp:?}");
    };
    println!(
        "smoke: load events -> session={session_id} events={} envelopes={} total={total}",
        events.len(),
        envelopes.len()
    );
    assert_eq!(session_id, new_id);
    assert_eq!(next_seq, None, "one page should cover a fresh session");
    assert!(!events.is_empty(), "a session's log always opens with SessionCreated");
    assert_eq!(events[0].seq, 1);
    assert!(!events[0].raw.is_empty(), "the inspector's Raw tab has no source");
    // A session with no request behind it has no envelope, and every row
    // must say so rather than pointing at one that is not there.
    assert!(envelopes.is_empty(), "nothing has been sent in this session yet");
    assert!(events.iter().all(|e| e.envelope.is_none()));

    // Session projections (guide §3.3). A fresh session has no turn, so
    // every counter is zero and the outline is empty — the assertion that
    // matters is that the fold answered for *this* session and covered the
    // whole log, which is what `through_seq` says.
    writer
        .send(Frame::request(9, Request::SessionStats { session_id: new_id }).encode()?.into())
        .await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 9 => break r,
            _ => {}
        }
    };
    let Response::SessionStats { session_id, stats, outline, through_seq } = resp else {
        anyhow::bail!("expected SessionStats, got {resp:?}");
    };
    println!(
        "smoke: session stats -> session={session_id} turns={} msgs={} through_seq={through_seq}",
        stats.turns,
        stats.user_msgs + stats.assistant_msgs
    );
    assert_eq!(session_id, new_id);
    assert_eq!(stats.turns, 0, "a fresh session has taken no turn");
    assert!(outline.is_empty());
    assert!(through_seq >= 1, "the fold must have seen SessionCreated");


    // Workspaces (guide §3.9): register a directory, open a session in it,
    // see the session grouped under it, then delete the *registration* and
    // watch the session survive as Ungrouped. Every mutation answers with
    // the whole projection.
    let ws_dir = std::env::temp_dir().join(format!("sica-smoke-ws-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws_dir);
    std::fs::create_dir_all(&ws_dir)?;
    let ws_path = ws_dir.display().to_string();

    writer
        .send(Frame::request(10, Request::CreateWorkspace { path: ws_path.clone(), title: None })
            .encode()?.into())
        .await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 10 => break r,
            _ => {}
        }
    };
    let Response::Workspaces { rows, .. } = resp else {
        anyhow::bail!("expected Workspaces, got {resp:?}");
    };
    let ws = rows
        .iter()
        .find(|w| w.path.file_name() == ws_dir.file_name())
        .unwrap_or_else(|| panic!("created workspace missing from {rows:?}"))
        .clone();
    println!("smoke: workspace -> id={} title={:?} missing={}", ws.id, ws.title, ws.missing);
    assert!(!ws.missing, "the directory was just created");
    assert!(ws.sessions.is_empty(), "a fresh workspace holds no sessions");

    // A session created in it takes its directory — that stamped header is
    // what makes the grouping true rather than bookkeeping.
    writer
        .send(Frame::request(11, Request::NewSession { workspace_id: Some(ws.id) })
            .encode()?.into())
        .await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 11 => break r,
            _ => {}
        }
    };
    let Response::SessionCreated { id: ws_session } = resp else {
        anyhow::bail!("expected SessionCreated, got {resp:?}");
    };

    writer.send(Frame::request(12, Request::ListWorkspaces).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 12 => break r,
            _ => {}
        }
    };
    let Response::Workspaces { rows, ungrouped } = resp else {
        anyhow::bail!("expected Workspaces, got {resp:?}");
    };
    let ws_row = rows.iter().find(|w| w.id == ws.id).expect("workspace still listed");
    println!("smoke: workspace sessions -> {:?} (ungrouped {})", ws_row.sessions, ungrouped.len());
    assert_eq!(ws_row.sessions, vec![ws_session], "the new session groups under it");
    assert!(!ungrouped.contains(&ws_session));

    // Deleting the registration keeps the session and its log.
    writer
        .send(Frame::request(13, Request::DeleteWorkspace { id: ws.id }).encode()?.into())
        .await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 13 => break r,
            _ => {}
        }
    };
    let Response::Workspaces { rows, ungrouped } = resp else {
        anyhow::bail!("expected Workspaces, got {resp:?}");
    };
    assert!(!rows.iter().any(|w| w.id == ws.id), "the registration is gone");
    assert!(ungrouped.contains(&ws_session), "its session is Ungrouped, not lost");

    writer
        .send(Frame::request(14, Request::LoadSession { session_id: ws_session }).encode()?.into())
        .await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 14 => break r,
            _ => {}
        }
    };
    let Response::SessionLoaded { session } = resp else {
        anyhow::bail!("expected SessionLoaded, got {resp:?}");
    };
    assert_eq!(session.id, ws_session, "the session still loads after its workspace is gone");
    println!("smoke: workspace delete -> session {ws_session} still loads");
    let _ = std::fs::remove_dir_all(&ws_dir);

    // Idealist tickets (v30/v31/v33). The list answers whatever is on disk;
    // the requests about things that do not exist — and an id that tries to
    // walk out of the ticket folder — must be refused with a reason, not
    // crash the dispatcher or hang. A ticket that is on disk reads back
    // whole (v33).
    let mut idealist_steps: std::collections::VecDeque<(u64, Request)> = vec![
        (15, Request::ListTickets),
        (16, Request::StartFixSession { ticket_id: "000000000000".into() }),
        (17, Request::InvestigateSession { session_id: ws_session }),
        (24, Request::GetTicket { ticket_id: "000000000000".into() }),
        (25, Request::GetTicket { ticket_id: "../sica-settings".into() }),
    ]
    .into();
    while let Some((id, req)) = idealist_steps.pop_front() {
        writer.send(Frame::request(id, req).encode()?.into()).await?;
        let resp = loop {
            let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
            let frame = Frame::decode(&bytes)?;
            match frame.payload {
                Payload::Response(r) if frame.id == id => break r,
                _ => {}
            }
        };
        match (id, &resp) {
            (15, Response::Tickets { tickets }) => {
                println!("smoke: tickets -> {} on disk", tickets.len());
                if let Some(t) = tickets.first() {
                    idealist_steps.push_back((26, Request::GetTicket { ticket_id: t.id.clone() }));
                }
            }
            (16 | 17 | 24 | 25, Response::Error { message }) => {
                println!("smoke: idealist request {id} refused -> {message}");
            }
            (26, Response::TicketDetail { ticket, body }) => {
                anyhow::ensure!(!body.trim().is_empty(), "ticket {} read back empty", ticket.id);
                anyhow::ensure!(!body.starts_with("+++"), "ticket {} body kept its front-matter", ticket.id);
                println!("smoke: ticket {} -> {} bytes, \"{}\"", ticket.id, body.len(), ticket.title);
            }
            _ => anyhow::bail!("idealist request {id}: unexpected {resp:?}"),
        }
    }

    // Memory (v32). Long-term memory round-trips — add, refuse the repeat,
    // delete — and the smoke leaves the store as it found it, since it runs
    // against the real workspace. The session-memory requests have nothing
    // real to act on here (no model, no such session) and must say so.
    let fact = format!("smoke test fact {}", std::process::id());
    let mut before = 0usize;
    let mut added: Option<String> = None;
    let memory_steps: Vec<(u64, Request)> = vec![
        (18, Request::ListMemories),
        (19, Request::SaveMemory { id: None, text: fact.clone(), project: None }),
        (20, Request::SaveMemory { id: None, text: fact.to_uppercase(), project: None }),
        (22, Request::SetSessionMemory { session_id: 999_999_999, summary: "x".into(), facts: Vec::new() }),
        (23, Request::RefreshSessionMemory { session_id: new_id }),
    ];
    for (id, req) in memory_steps {
        writer.send(Frame::request(id, req).encode()?.into()).await?;
        let resp = loop {
            let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
            let frame = Frame::decode(&bytes)?;
            match frame.payload {
                Payload::Response(r) if frame.id == id => break r,
                _ => {}
            }
        };
        match (id, &resp) {
            (18, Response::Memories { memories }) => {
                before = memories.len();
                println!("smoke: memories -> {before} on disk");
            }
            (19, Response::Memories { memories }) => {
                let m = memories.iter().find(|m| m.text == fact).expect("the new memory is listed");
                assert!(m.project.is_none() && m.source == "user", "{m:?}");
                assert_eq!(memories.len(), before + 1);
                added = Some(m.id.clone());
                println!("smoke: memory added -> {}", m.id);
            }
            (20 | 22 | 23, Response::Error { message }) => {
                println!("smoke: memory request {id} refused -> {message}");
            }
            _ => anyhow::bail!("memory request {id}: unexpected {resp:?}"),
        }
    }
    let added = added.expect("step 19 added a memory");
    writer.send(Frame::request(21, Request::DeleteMemory { id: added.clone() }).encode()?.into()).await?;
    let resp = loop {
        let bytes = reader.next().await.ok_or_else(|| anyhow::anyhow!("eof"))??;
        let frame = Frame::decode(&bytes)?;
        match frame.payload {
            Payload::Response(r) if frame.id == 21 => break r,
            _ => {}
        }
    };
    let Response::Memories { memories } = resp else {
        anyhow::bail!("expected Memories, got {resp:?}");
    };
    assert!(!memories.iter().any(|m| m.id == added), "the deleted memory is gone");
    assert_eq!(memories.len(), before);
    println!("smoke: memory deleted -> {added}");

    // The sidebar's selection bar: what it sends when it takes every row, in
    // one go — the replacement first, then one request per row. Answered in
    // order, so the backend's list is never empty. An archived session still
    // loads; a deleted one does not.
    let new_session = || Request::NewSession { workspace_id: None };
    let made = exchange(&mut writer, &mut reader, vec![(900, new_session()), (901, new_session())]).await?;
    let [(_, Response::SessionCreated { id: archived }), (_, Response::SessionCreated { id: deleted })] = made[..]
    else {
        anyhow::bail!("expected two SessionCreated, got {made:?}");
    };
    let bar = exchange(
        &mut writer,
        &mut reader,
        vec![
            (902, new_session()),
            (903, Request::ArchiveSession { session_id: archived, stop: false }),
            (904, Request::DeleteSession { session_id: deleted }),
        ],
    )
    .await?;
    let [(902, Response::SessionCreated { id: fresh }), (903, Response::Ok), (904, Response::Ok)] = bar[..] else {
        anyhow::bail!("expected the bar's requests answered in order, got {bar:?}");
    };
    let after = exchange(
        &mut writer,
        &mut reader,
        vec![
            (905, Request::ListSessions),
            (906, Request::LoadSession { session_id: archived }),
            (907, Request::LoadSession { session_id: deleted }),
            // Leave nothing behind.
            (908, Request::DeleteSession { session_id: archived }),
            (909, Request::DeleteSession { session_id: fresh }),
        ],
    )
    .await?;
    let Response::SessionList { sessions } = &after[0].1 else {
        anyhow::bail!("expected SessionList, got {after:?}");
    };
    assert!(sessions.iter().any(|s| s.id == fresh), "the replacement is listed");
    assert!(
        !sessions.iter().any(|s| s.id == archived || s.id == deleted),
        "archived and deleted sessions leave the list: {sessions:?}"
    );
    assert!(matches!(after[1].1, Response::SessionLoaded { .. }), "an archived session still loads");
    assert!(matches!(after[2].1, Response::Error { .. }), "a deleted session does not");
    println!("smoke: selection bar -> archived {archived}, deleted {deleted}, replaced by {fresh}");

    // Shutdown
    writer.send(Frame::request(4, Request::Shutdown).encode()?.into()).await?;
    let _ = writer.get_mut().shutdown().await;

    // Wait for BE to exit
    let status = tokio::time::timeout(Duration::from_secs(3), child.wait()).await??;
    println!("smoke: BE exited code={:?}", status.code());

    println!("smoke: ALL OK");
    Ok(())
}
