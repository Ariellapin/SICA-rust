//! Bridge from `agents::jobs` back into the session (guide §12.4).
//!
//! The `agents` crate owns the job registry but knows nothing about session
//! logs, inboxes or the wire — it only knows how to call a
//! [`JobNotifier`]. This is that notifier: a finished job becomes a durable
//! `JobFinished` audit line, a `ContextInjected { source: JobNotice }` in
//! the session's inbox, and a pushed `JobsChanged` for the frontend.
//!
//! Delivery is pull-free. A running turn picks the notice up at its next
//! hop. An idle session is woken to read it ([`ChatHub::wake_if_idle`], dsh
//! port plan D1): the model started that job and ended its turn while it
//! ran, and the alternative is a model that polls because nothing would
//! tell it. Each wake spends one of the request's auto-continues. A job the
//! person stopped wakes nobody.

use std::sync::Arc;

use agents::jobs::{JobNotifier, JobSummary};
use protocol::{Event, JobDump};
use sica_core::event::{ContextSource, EventKind};

use crate::chat::{append_event, ChatHub};
use crate::inbox::Inbound;

pub struct JobsBridge {
    hub:      ChatHub,
    /// Orders a notice's delivery against its withdrawal.
    order:    Arc<tokio::sync::Mutex<()>>,
    /// The durable `JobStarted` / `JobFinished` rows, appended by one task
    /// in the order the registry reported them: a job that ends at once
    /// must not log its finish before its start.
    audit:    tokio::sync::mpsc::UnboundedSender<(u64, EventKind)>,
}

impl JobsBridge {
    pub fn new(hub: &ChatHub) -> Self {
        Self {
            hub:      hub.clone(),
            order:    Arc::default(),
            audit:    {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(u64, EventKind)>();
                let sessions = hub.sessions.clone();
                tokio::spawn(async move {
                    while let Some((session_id, kind)) = rx.recv().await {
                        append_event(&sessions, session_id, kind).await;
                    }
                });
                tx
            },
        }
    }

    fn dump(&self, session_id: u64) -> Vec<JobDump> {
        self.hub
            .jobs
            .list(session_id)
            .into_iter()
            .map(|j| JobDump {
                id:      j.id,
                kind:    j.kind,
                command: j.command,
                status:  j.status.label(),
                running: j.status.is_running(),
                unread:  j.unread,
                started_at: j.started_at,
            })
            .collect()
    }
}

impl JobNotifier for JobsBridge {
    fn finished(&self, session_id: u64, job: &JobSummary, notice: Option<String>) {
        let audit = EventKind::JobFinished {
            id:        job.id.clone(),
            status:    job.status.label(),
            exit_code: job.status.exit_code(),
        };
        let label = job.status.label();
        let wake = job.status != agents::jobs::JobStatus::Stopped;
        let hub = self.hub.clone();
        let id = job.id.clone();
        let order = self.order.clone();
        let _ = self.audit.send((session_id, audit));
        // The notifier is called from the job's watcher task and must not
        // block it; the inbox push is async.
        tokio::spawn(async move {
            if let Some(content) = notice {
                // Under the same lock as `withdraw`: an end the model has
                // read already is seen here, and a read that comes later
                // finds the notice to take back.
                let _order = order.lock().await;
                if !hub.jobs.collected(session_id, &id) {
                    hub.inbox
                        .push(session_id, Inbound::Inject { content, source: ContextSource::JobNotice, wake })
                        .await;
                }
            }
            hub.event_sink.emit(Event::LogLine {
                level:   "INFO".into(),
                message: format!("job {id} {label}"),
            });
            hub.wake_if_idle(session_id).await;
        });
    }

    fn started(&self, session_id: u64, id: &str, kind: &str, command: &str) {
        let _ = self.audit.send((session_id, EventKind::JobStarted {
            id:      id.into(),
            kind:    kind.into(),
            command: command.into(),
        }));
    }

    fn changed(&self, session_id: u64) {
        self.hub.event_sink.emit(Event::JobsChanged {
            session_id,
            jobs: self.dump(session_id),
        });
    }

    fn withdraw(&self, session_id: u64, job_id: &str) {
        let inbox = self.hub.inbox.clone();
        let order = self.order.clone();
        let id = job_id.to_string();
        tokio::spawn(async move {
            let _order = order.lock().await;
            inbox
                .withdraw_inject(session_id, |content, source| {
                    matches!(source, ContextSource::JobNotice) && agents::jobs::is_notice_for(content, &id)
                })
                .await;
        });
    }
}
