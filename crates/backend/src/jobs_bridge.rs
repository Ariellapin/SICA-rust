//! Bridge from `agents::jobs` back into the session (guide §12.4).
//!
//! The `agents` crate owns the job registry but knows nothing about session
//! logs, inboxes or the wire — it only knows how to call a
//! [`JobNotifier`]. This is that notifier: a finished job becomes a durable
//! `JobFinished` audit line, a `ContextInjected { source: JobNotice }` in
//! the session's inbox, and a pushed `JobsChanged` for the frontend.
//!
//! Delivery is deliberately pull-free but *not* autonomous. A running turn
//! picks the notice up at its next hop; an idle session picks it up at the
//! start of its next turn. Nothing here wakes an idle agent to start a turn
//! of its own — that is the goal driver's job (§12.3), where autonomous
//! continuation is the whole point and is bounded by a round cap. A build
//! finishing is not, by itself, a reason to spend a turn.

use std::collections::HashSet;
use std::sync::Arc;

use agents::jobs::{JobNotifier, JobRegistry, JobSummary};
use agents::EventSink;
use protocol::{Event, JobDump};
use sica_core::event::{ContextSource, EventKind};

use crate::chat::{append_event, ChatHub, Sessions};
use crate::inbox::{Inbound, Inbox};

pub struct JobsBridge {
    sessions: Sessions,
    inbox:    Arc<Inbox>,
    events:   Arc<dyn EventSink>,
    jobs:     Arc<JobRegistry>,
    /// Orders a notice's delivery against its withdrawal, and holds the
    /// withdrawals that arrived before their notice did.
    order:    Arc<tokio::sync::Mutex<HashSet<(u64, String)>>>,
}

impl JobsBridge {
    pub fn new(hub: &ChatHub) -> Self {
        Self {
            sessions: hub.sessions.clone(),
            inbox:    hub.inbox.clone(),
            events:   hub.event_sink.clone(),
            jobs:     hub.jobs.clone(),
            order:    Arc::default(),
        }
    }

    fn dump(&self, session_id: u64) -> Vec<JobDump> {
        self.jobs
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
        let id = job.id.clone();
        let sessions = self.sessions.clone();
        let inbox = self.inbox.clone();
        let events = self.events.clone();
        let order = self.order.clone();
        // The notifier is called from the job's watcher task and must not
        // block it; the log append and the inbox push are both async.
        tokio::spawn(async move {
            append_event(&sessions, session_id, audit).await;
            if let Some(content) = notice {
                // Under the same lock as `withdraw`, so a withdrawal that
                // got here first is seen and one that comes later finds
                // the notice to take back.
                let mut withdrawn = order.lock().await;
                if !withdrawn.remove(&(session_id, id.clone())) {
                    inbox
                        .push(session_id, Inbound::Inject { content, source: ContextSource::JobNotice })
                        .await;
                }
            }
            events.emit(Event::LogLine {
                level:   "INFO".into(),
                message: format!("job {id} {label}"),
            });
        });
    }

    fn changed(&self, session_id: u64) {
        self.events.emit(Event::JobsChanged {
            session_id,
            jobs: self.dump(session_id),
        });
    }

    fn withdraw(&self, session_id: u64, job_id: &str) {
        let inbox = self.inbox.clone();
        let order = self.order.clone();
        let prefix = notice_prefix(job_id);
        let key = (session_id, job_id.to_string());
        tokio::spawn(async move {
            let mut withdrawn = order.lock().await;
            let taken = inbox
                .withdraw_inject(session_id, |content, source| {
                    matches!(source, ContextSource::JobNotice) && content.starts_with(&prefix)
                })
                .await;
            // Not in the inbox yet: the notice is still on its way.
            if taken == 0 {
                withdrawn.insert(key);
            }
        });
    }
}

/// How every completion notice for `job_id` begins.
fn notice_prefix(job_id: &str) -> String {
    format!("Background job `{job_id}` ")
}
