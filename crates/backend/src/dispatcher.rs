use std::sync::Arc;

use tokio::sync::mpsc;

use protocol::{Event, Frame, Request, Response};

use crate::be_core::{fib, BeState};
use crate::chat::ChatHub;

pub async fn handle(
    req: Request,
    state: &Arc<BeState>,
    chat: &ChatHub,
    idealist_bus: &idealist::TriggerBus,
    shutdown_tx: &mpsc::Sender<()>,
) -> Response {
    match req {
        Request::GetCounter => Response::CounterValue { value: state.counter.get() },
        Request::IncrementCounter { by } => {
            Response::CounterValue { value: state.counter.add(by) }
        }
        Request::ResetCounter => {
            state.counter.set(0);
            Response::Ok
        }
        Request::ComputeFib { n } => {
            match tokio::task::spawn_blocking(move || fib::compute(n)).await {
                Ok(Ok(value)) => Response::FibResult { n, value },
                Ok(Err(e)) => Response::Error { message: e.to_string() },
                Err(e) => Response::Error { message: format!("join: {e}") },
            }
        }
        Request::EchoText { text } => Response::Echoed { text },
        Request::Shutdown => {
            let _ = shutdown_tx.send(()).await;
            Response::Ok
        }
        Request::NewSession { workspace_id } => {
            let id = chat.create_session(workspace_id).await;
            Response::SessionCreated { id }
        }
        Request::ListSessions => {
            let sessions = chat.list_sessions().await;
            Response::SessionList { sessions }
        }
        Request::LoadSession { session_id } => match chat.dump_session(session_id).await {
            Some(session) => Response::SessionLoaded { session },
            None => Response::Error {
                message: format!("session {session_id} not found"),
            },
        },
        Request::LoadSessionEvents { session_id, from_seq, limit } => {
            match chat.dump_events(session_id, from_seq, limit).await {
                Some((events, envelopes, total, next_seq)) => {
                    Response::SessionEvents {
                        session_id,
                        events,
                        envelopes,
                        total,
                        next_seq,
                    }
                }
                None => Response::Error {
                    message: format!("session {session_id} not found"),
                },
            }
        }
        Request::ListCatalog => Response::Catalog {
            entries: crate::catalog::build_from_workspace(&chat.skills),
        },
        Request::DeleteSession { session_id } => {
            chat.delete_session(session_id).await;
            Response::Ok
        }
        Request::SetSessionFolder { session_id, cwd } => match chat.set_session_folder(session_id, cwd).await {
            Ok(()) => Response::Ok,
            Err(message) => Response::Error { message },
        },
        Request::RenameSession { session_id, title } => {
            if chat.rename_session(session_id, &title).await {
                Response::Ok
            } else {
                Response::Error {
                    message: format!("session {session_id} could not be renamed"),
                }
            }
        }
        Request::ForkSession { session_id, before_seq } => {
            match chat.fork_session(session_id, before_seq).await {
                Some(id) => Response::SessionCreated { id },
                None => Response::Error {
                    message: match before_seq {
                        Some(seq) => format!("session {session_id} has no user message at seq {seq} to fork before"),
                        None => format!("session {session_id} has no completed turn to fork"),
                    },
                },
            }
        }
        Request::ArchiveSession { session_id, stop } => match chat.archive_session(session_id, stop).await {
            Ok(()) => {
                // Archived is ended: investigate what went wrong in it now
                // rather than waiting out the idle timer.
                crate::investigate::session_archived(session_id);
                Response::Ok
            }
            Err(message) => Response::Error { message },
        },
        Request::UnarchiveSession { session_id } => {
            if chat.unarchive_session(session_id).await {
                Response::Ok
            } else {
                Response::Error { message: format!("session {session_id} not found") }
            }
        }
        Request::ListArchivedSessions => Response::ArchivedSessions { sessions: chat.list_archived().await },
        Request::SearchSessions { query } => Response::SessionSearch {
            hits: chat.search_sessions(&query).await,
        },

        // Workspaces (guide §3.9). Every mutation answers with the whole
        // projection *and* pushes it, so a second frontend surface — the
        // sidebar and an open picker, say — never disagree.
        Request::ListWorkspaces => {
            let (rows, ungrouped) = chat.workspace_projection().await;
            Response::Workspaces { rows, ungrouped }
        }
        Request::CreateWorkspace { path, title } => {
            let id = chat.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match chat.workspaces.create(id, std::path::Path::new(&path), title) {
                Ok(_) => {
                    chat.publish_workspaces().await;
                    let (rows, ungrouped) = chat.workspace_projection().await;
                    Response::Workspaces { rows, ungrouped }
                }
                Err(message) => Response::Error { message },
            }
        }
        Request::RenameWorkspace { id, title } => {
            workspace_result(chat, chat.workspaces.rename(id, &title), id).await
        }
        Request::DeleteWorkspace { id } => {
            workspace_result(chat, chat.workspaces.delete(id), id).await
        }
        Request::MoveWorkspace { id, before } => {
            workspace_result(chat, chat.workspaces.move_workspace(id, before), id).await
        }
        Request::MoveSession { workspace_id, session_id, before } => {
            let ok = chat.workspaces.move_session(workspace_id, session_id, before);
            workspace_result(chat, ok, workspace_id).await
        }
        Request::ConnectLlm { base_url, model, api_key, options } => {
            // Spawn so the dispatcher can keep handling other requests while
            // the HTTP round-trip completes. State changes flow back via
            // `LlmStateChanged` events.
            chat.spawn_connect_llm(base_url, model, api_key, options);
            Response::Ok
        }
        Request::ListModels { base_url, api_key } => {
            chat.spawn_list_models(base_url, api_key);
            Response::Ok
        }
        Request::DisconnectLlm => {
            chat.disconnect_llm().await;
            Response::Ok
        }
        Request::SendUserMessage { session_id, text, images } => {
            if let Some(message) = chat.read_only_reason(session_id).await {
                return Response::Error { message };
            }
            chat.send_user_message(session_id, text, images).await;
            Response::Ok
        }
        Request::EditUserMessage { session_id, seq, text } => {
            match chat.edit_user_message(session_id, seq, text).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        Request::InterruptTurn { session_id } => {
            chat.interrupt_session(session_id).await;
            Response::Ok
        }
        Request::RunCommand { session_id, name, input } => {
            let text = chat.run_command(session_id, &name, &input).await;
            Response::CommandResult { text }
        }
        Request::SetPermissionMode { session_id, mode } => {
            chat.set_permission_mode(session_id, mode).await;
            Response::Ok
        }
        Request::SetSessionAgent { session_id, name } => {
            // The outcome is a `LogLine` either way (`set_session_agent`
            // emits it), so a refusal is visible without a reply shape of
            // its own — same contract as `SetPlanMode`.
            if let Err(e) = chat.set_session_agent(session_id, name).await {
                chat.event_sink.emit(protocol::Event::LogLine {
                    level:   "WARN".into(),
                    message: format!("agent not changed: {e}"),
                });
            }
            Response::Ok
        }
        Request::SetPlanMode { session_id, active } => {
            chat.set_plan_mode(session_id, active).await;
            Response::Ok
        }
        Request::ResolveApproval { id, allow } => {
            if chat.resolve_approval(id, allow).await {
                Response::Ok
            } else {
                Response::Error { message: format!("approval {id} is no longer pending") }
            }
        }
        Request::AnswerQuestion { id, answer } => {
            if chat.answer_question(id, answer).await {
                Response::Ok
            } else {
                Response::Error { message: format!("question {id} is no longer pending") }
            }
        }
        Request::SteerTurn { session_id, text } => {
            chat.steer_turn(session_id, text).await;
            Response::Ok
        }
        Request::InjectContext { session_id, text } => {
            chat.inject_context(session_id, text).await;
            Response::Ok
        }
        // The default folder for sessions created from now on (guide §3.9,
        // UI §7.2). Live: no restart, and no effect on any session that
        // already has its directory in its header.
        Request::SetWorkingDir { path } => {
            let dir = path.map(std::path::PathBuf::from);
            if let Some(d) = &dir {
                if !d.is_dir() {
                    return Response::Error { message: format!("{} is not a directory", d.display()) };
                }
            }
            sica_core::paths::set_working_dir(dir.as_deref());
            let _ = chat.out_tx.send(Frame::event(Event::LogLine {
                level:   "INFO".into(),
                message: format!(
                    "default folder for new sessions → {}",
                    sica_core::paths::working_dir().display()
                ),
            }));
            Response::Ok
        }
        Request::RateMessage { session_id, seq, rating, category, note } => {
            match chat.rate_message(session_id, seq, rating, category, note).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        // The queue verbs report a row that is already gone as an error
        // rather than as success: the loop claims rows on its own schedule,
        // so "it was not there" is a normal outcome the user has to see.
        Request::EditQueued { session_id, id, text } => {
            match chat.edit_queued(session_id, id, text).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        Request::RemoveQueued { session_id, id } => {
            match chat.remove_queued(session_id, id).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        Request::SteerQueued { session_id, id } => {
            match chat.steer_queued(session_id, id).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        Request::ListScheduledTasks => {
            chat.publish_tasks();
            Response::Ok
        }
        Request::ScheduledTaskAction { id, rev, action } => {
            match chat.task_action(id, rev, action).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        Request::JobTail { session_id, id } => {
            // What an open row shows; the whole output stays with the job.
            const TAIL_BYTES: usize = 16 * 1024;
            let (text, status, running) = match chat.jobs.tail(session_id, &id, TAIL_BYTES) {
                Some((text, status)) => (text, status.label(), status.is_running()),
                None => (String::new(), "gone".into(), false),
            };
            Response::JobTail { session_id, id, status, running, text }
        }
        Request::SessionStats { session_id } => {
            match chat.session_stats(session_id).await {
                Some((stats, outline, through_seq)) => Response::SessionStats {
                    session_id,
                    stats,
                    outline,
                    through_seq,
                },
                None => Response::Error {
                    message: format!("session {session_id} not found"),
                },
            }
        }
        Request::ReportFrontendError { module, message, traceback } => {
            // Straight to the bus: the FE has no session context to give,
            // and `incident` is for failures the backend itself observed.
            // A panic is reported as `frontend::panic::<file>`; anything else
            // the FE saw (a backend that would not start) is an error.
            let kind = if module.starts_with("frontend::panic") { "fe_panic" } else { "fe_error" };
            idealist_bus.publish(idealist::Trigger {
                kind: kind.into(),
                module,
                message,
                traceback,
                origin: idealist::TriggerOrigin::Frontend,
                ..Default::default()
            });
            Response::Ok
        }
        Request::InvestigateSession { session_id } => match crate::investigate::request(session_id) {
            Ok(()) => Response::Ok,
            Err(message) => Response::Error { message },
        },
        Request::ListTickets => tickets_response(),
        Request::GetTicket { ticket_id } => {
            // `load` refuses an id that is not one of ours before it
            // becomes a path, for this request and every other.
            let store = idealist::TicketStore::open_default();
            match store.load(&ticket_id) {
                Ok(t) => Response::TicketDetail {
                    ticket: idealist::summary(&t, &store),
                    body:   t.body,
                },
                Err(e) => Response::Error { message: format!("ticket {ticket_id}: {e}") },
            }
        }
        Request::StartFixSession { ticket_id } => {
            match crate::investigate::start_fix_session(chat, &ticket_id).await {
                Ok((session_id, draft)) => Response::FixSession { session_id, ticket_id, draft },
                Err(message) => Response::Error { message },
            }
        }
        // Memory (v32). Long-term mutations answer with the whole store and
        // push it too, so Settings and any other open surface agree.
        Request::ListMemories => Response::Memories { memories: chat.memory_dumps() },
        Request::SaveMemory { id, text, project } => {
            match chat.save_memory(id.as_deref(), &text, project.as_deref()) {
                Ok(()) => Response::Memories { memories: chat.memory_dumps() },
                Err(message) => Response::Error { message },
            }
        }
        Request::DeleteMemory { id } => match chat.delete_memory(&id) {
            Ok(()) => Response::Memories { memories: chat.memory_dumps() },
            Err(message) => Response::Error { message },
        },
        Request::SetSessionMemory { session_id, summary, facts } => {
            match chat.set_session_memory(session_id, &summary, &facts).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        Request::RefreshSessionMemory { session_id } => {
            match crate::memory_keeper::request(session_id).await {
                Ok(()) => Response::Ok,
                Err(message) => Response::Error { message },
            }
        }
        Request::SetTicketStatus { ticket_id, status } => {
            // Only the states a person decides. `investigating` and
            // `diagnosed` belong to the investigator.
            let parsed = idealist::TicketStatus::parse(&status).filter(|s| {
                matches!(
                    s,
                    idealist::TicketStatus::Open
                        | idealist::TicketStatus::Resolved
                        | idealist::TicketStatus::Wontfix
                        | idealist::TicketStatus::Noise
                )
            });
            let Some(parsed) = parsed else {
                return Response::Error {
                    message: format!(
                        "`{status}` is not a status you can set — use open, resolved, wontfix or noise"
                    ),
                };
            };
            match idealist::TicketStore::open_default().set_status(&ticket_id, parsed) {
                Ok(_) => tickets_response(),
                Err(e) => Response::Error { message: format!("ticket {ticket_id}: {e}") },
            }
        }
    }
}

/// Every ticket, newest first (`Response::Tickets`).
fn tickets_response() -> Response {
    let store = idealist::TicketStore::open_default();
    let tickets = store.list().iter().map(|t| idealist::summary(t, &store)).collect();
    Response::Tickets { tickets }
}


/// Answer a workspace mutation: the whole projection on success, a
/// reason on a workspace that is not there. Success also pushes the
/// projection so every open surface updates without asking.
async fn workspace_result(
    chat: &crate::chat::ChatHub,
    ok: bool,
    id: u64,
) -> Response {
    if !ok {
        return Response::Error { message: format!("workspace {id} not found") };
    }
    chat.publish_workspaces().await;
    let (rows, ungrouped) = chat.workspace_projection().await;
    Response::Workspaces { rows, ungrouped }
}
