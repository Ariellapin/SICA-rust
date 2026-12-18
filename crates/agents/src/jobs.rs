//! Background work with a stable handle (guide §12.4).
//!
//! A tool call is synchronous: the turn waits for it, and `run-cli` caps
//! that wait at 30 s. That is the right shape for `git status` and the
//! wrong one for `cargo build` — which is exactly the command an agent most
//! wants to start and then get on with something else.
//!
//! A job is that second shape. `run-cli 'cargo build' 'background=true'`
//! returns a handle immediately (`started job cli-3`); a foreground command
//! still running at its timeout is handed over the same way
//! ([`JobRegistry::adopt`]) instead of being killed. The child keeps
//! running under the registry, and three generic tools cover it from then
//! on: [`JobOutput`] returns everything printed since the last read and
//! ends with `[status: …]`, [`JobList`] shows what is running, [`JobKill`]
//! stops one. The same three would serve a PTY or a detached subagent, so
//! nothing here is shell-specific beyond the spawner.
//!
//! Two properties are load-bearing:
//!
//! - **Jobs are per session.** Ids are only meaningful, and only visible,
//!   inside the session that started them. One agent cannot read or kill
//!   another's work.
//! - **Completion is pushed, not polled.** A finished job calls the
//!   [`JobNotifier`] the backend installs, which puts a note in the
//!   session's inbox; the model reads it at its next step whether or not
//!   it thought to ask. An agent that has to remember to poll will forget,
//!   and then report on a build it never saw the end of.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::skill::{Skill, SkillContext, SkillOutcome};

/// Jobs one session may have at once. A model that starts an eleventh has
/// almost certainly lost track of the ten already running. The default of
/// `limits::jobs_per_session`.
pub const MAX_JOBS_PER_SESSION: usize = 10;

/// Output retained per job. Older bytes are dropped from the front; a read
/// that lost some says so rather than silently skipping it. The default of
/// `limits::job_window_kib`.
pub const OUTPUT_CAP: usize = 256 * 1024;

/// Most output handed back in one `job-output` call. The rest stays for
/// the next read.
pub const READ_CAP: usize = 32 * 1024;

pub const JOB_OUTPUT_NAME: &str = "job-output";
pub const JOB_LIST_NAME: &str = "job-list";
pub const JOB_KILL_NAME: &str = "job-kill";

/// A completion notice no longer than this carries the job's unread output
/// itself, so a job that printed two lines costs no `job-output` hop
/// (dsh's `inlineOutputBytes`).
pub const NOTICE_INLINE_BYTES: usize = 2048;

/// How long `job-output 'wait=true'` waits when the call names no
/// `timeout_secs`, and the most it may name.
pub const WAIT_DEFAULT_SECS: u64 = 30;
pub const WAIT_MAX_SECS: u64 = 600;

/// Where a job is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Exited { code: i32 },
    /// The model stopped it with `job-kill`.
    Killed,
    /// The person stopped it. Said in words, so that a killed process's
    /// exit status is not read as the command failing.
    Stopped,
    Failed { error: String },
}

impl JobStatus {
    pub fn label(&self) -> String {
        match self {
            JobStatus::Running => "running".into(),
            JobStatus::Exited { code } => format!("exited {code}"),
            JobStatus::Killed => "killed".into(),
            JobStatus::Stopped => "stopped by the user".into(),
            JobStatus::Failed { error } => format!("failed: {error}"),
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, JobStatus::Running)
    }

    pub fn exit_code(&self) -> Option<i32> {
        match self {
            JobStatus::Exited { code } => Some(*code),
            _ => None,
        }
    }
}

/// One background job. `produced` counts every byte the child has written;
/// `read_mark` is how far the model has been shown. Keeping both as
/// absolute counters means a read can tell "nothing new" from "output
/// scrolled past the cap before you asked".
struct Job {
    id:        String,
    session_id: u64,
    kind:      String,
    command:   String,
    status:    JobStatus,
    buf:       Vec<u8>,
    produced:  u64,
    read_mark: u64,
    cancel:    CancellationToken,
    /// Unix milliseconds when the child was spawned.
    started_at: i64,
    /// Where the bytes that scrolled out of the window went (guide §12.4):
    /// `spill/<session>/job-<id>.txt`, created on the first overflow. The
    /// window is a window, not a cap — nothing the job printed is lost.
    spill:     Option<std::path::PathBuf>,
    /// Set by a kill the person asked for, so the job settles as
    /// [`JobStatus::Stopped`] rather than [`JobStatus::Killed`].
    by_person: bool,
    /// Flips to `true` when the job settles; `job-output 'wait=true'`
    /// waits on it.
    done:      tokio::sync::watch::Sender<bool>,
    /// The model has seen this job's end through `job-output`, so a
    /// completion notice still on its way would only repeat it.
    collected: bool,
}

impl Job {
    fn append(&mut self, chunk: &[u8]) {
        self.produced += chunk.len() as u64;
        self.buf.extend_from_slice(chunk);
        let cap = crate::limits::get().job_window();
        if self.buf.len() > cap {
            let excess = self.buf.len() - cap;
            let dropped: Vec<u8> = self.buf.drain(..excess).collect();
            self.spill_bytes(&dropped);
        }
    }

    /// Append bytes that left the window to the job's spill file. Best
    /// effort: a disk that refuses the write leaves the old behaviour (the
    /// read reports how much scrolled past) rather than failing the job.
    fn spill_bytes(&mut self, bytes: &[u8]) {
        use std::io::Write as _;
        let dir = sica_core::paths::spill_dir().join(self.session_id.to_string());
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let path = self
            .spill
            .get_or_insert_with(|| dir.join(format!("job-{}.txt", self.id)))
            .clone();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(bytes);
        }
    }

    /// Everything not yet handed back, plus how many bytes were lost to the
    /// cap before the caller got to them, and where those bytes went.
    fn take_unread(&mut self) -> (String, u64, Option<std::path::PathBuf>) {
        let buf_start = self.produced - self.buf.len() as u64;
        let lost = buf_start.saturating_sub(self.read_mark);
        let from = self.read_mark.max(buf_start);
        let slice = &self.buf[(from - buf_start) as usize..];
        let text = String::from_utf8_lossy(slice).to_string();
        self.read_mark = self.produced;
        (text, lost, if lost > 0 { self.spill.clone() } else { None })
    }

    fn summary(&self) -> JobSummary {
        JobSummary {
            id:      self.id.clone(),
            kind:    self.kind.clone(),
            command: self.command.clone(),
            status:  self.status.clone(),
            // Bytes the model has not read yet.
            unread:  self.produced - self.read_mark,
            started_at: self.started_at,
        }
    }
}

/// A job as the backend and the FE see it.
#[derive(Debug, Clone)]
pub struct JobSummary {
    pub id:      String,
    pub kind:    String,
    pub command: String,
    pub status:  JobStatus,
    /// Bytes produced but not yet handed to the model.
    pub unread:  u64,
    /// Unix milliseconds when the job started.
    pub started_at: i64,
}

/// How the registry tells the rest of the app that something happened.
///
/// The `agents` crate cannot reach the backend's session inbox, so the
/// backend installs one of these at startup: `finished` puts a note in the
/// owning session's inbox (the model reads it at its next step), `changed`
/// refreshes the frontend's list.
pub trait JobNotifier: Send + Sync {
    /// A job settled. `notice` is the sentence for the session's inbox, or
    /// `None` when the model needs none (it killed the job itself).
    fn finished(&self, session_id: u64, job: &JobSummary, notice: Option<String>);
    fn changed(&self, session_id: u64);
    /// A job started: the durable record that lets a restart say which
    /// jobs died with the process (port plan 3.5).
    fn started(&self, _session_id: u64, _id: &str, _kind: &str, _command: &str) {}
    /// `job-output` handed the model this settled job's end, so a notice
    /// for it that has not reached the model yet should not.
    fn withdraw(&self, _session_id: u64, _job_id: &str) {}
}

/// How a `job-output 'wait=true'` wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEnd {
    Settled,
    TimedOut,
    /// The person sent a message; the model should read it rather than go
    /// on waiting. The job keeps running.
    Steered,
    Unknown,
}

/// Every session's background work.
#[derive(Default)]
pub struct JobRegistry {
    by_session: Mutex<HashMap<u64, Vec<Job>>>,
    next:       AtomicU64,
    notifier:   OnceLock<Arc<dyn JobNotifier>>,
    /// Bumped whenever the person sends a session a message, so a waiting
    /// `job-output` returns to let the model read it.
    spoke:      Mutex<HashMap<u64, tokio::sync::watch::Sender<u64>>>,
}

/// What a command printed before its foreground wait ran out, and the
/// process still printing: everything [`JobRegistry::adopt`] needs to carry
/// on as a job.
pub struct Handover {
    pub child:      tokio::process::Child,
    pub guard:      crate::proc::JobGuard,
    pub stdout:     Option<tokio::process::ChildStdout>,
    pub stderr:     Option<tokio::process::ChildStderr>,
    /// Bytes the call already returned; the job's first read starts after.
    pub shown:      u64,
    pub started_at: i64,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install the backend's bridge. Calling twice is a no-op — the first
    /// wins, which is what a startup-time wiring wants.
    pub fn attach_notifier(&self, notifier: Arc<dyn JobNotifier>) {
        let _ = self.notifier.set(notifier);
    }

    /// Start `cmd` in the background and return its handle.
    ///
    /// The child is `kill_on_drop` and, on Windows, in a kill-on-close Job
    /// Object, exactly like a foreground shell call — a background
    /// `npm install` that is killed must still take `node` with it.
    pub fn start_shell(
        self: &Arc<Self>,
        session_id: u64,
        kind: &str,
        command: &str,
        mut cmd: Command,
    ) -> Result<String, String> {
        self.room_for_one(session_id)?;
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.stdin(Stdio::null());
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| format!("spawn {kind}: {e}"))?;
        let guard = crate::proc::JobGuard::attach(&child);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let handover = Handover {
            child,
            guard,
            stdout,
            stderr,
            shown: 0,
            started_at: chrono::Utc::now().timestamp_millis(),
        };
        Ok(self.watch(session_id, kind, command, handover))
    }

    /// Take over a foreground command that outlived its wait (dsh's
    /// `promoteOnTimeout`): it keeps running as a job, and the first
    /// `job-output` read starts after what the call already returned.
    /// Refused only by the per-session limit; the caller then kills it.
    pub fn adopt(
        self: &Arc<Self>,
        session_id: u64,
        kind: &str,
        command: &str,
        handover: Handover,
    ) -> Result<String, (String, Handover)> {
        if let Err(e) = self.room_for_one(session_id) {
            return Err((e, handover));
        }
        Ok(self.watch(session_id, kind, command, handover))
    }

    fn room_for_one(&self, session_id: u64) -> Result<(), String> {
        let g = self.by_session.lock().expect("jobs mutex");
        let running = g
            .get(&session_id)
            .map(|v| v.iter().filter(|j| j.status.is_running()).count())
            .unwrap_or(0);
        let limit = crate::limits::get().jobs_per_session as usize;
        if running >= limit {
            return Err(format!(
                "this session already has {running} background job(s) running \
                 (limit {limit}) — read or kill one first"
            ));
        }
        Ok(())
    }

    /// Register a running process and watch it until it settles.
    fn watch(self: &Arc<Self>, session_id: u64, kind: &str, command: &str, h: Handover) -> String {
        let Handover { mut child, guard, mut stdout, mut stderr, shown, started_at } = h;
        let n = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let id = format!("{kind}-{n}");
        let cancel = CancellationToken::new();
        {
            let mut g = self.by_session.lock().expect("jobs mutex");
            g.entry(session_id).or_default().push(Job {
                id:        id.clone(),
                session_id,
                kind:      kind.to_string(),
                command:   command.to_string(),
                status:    JobStatus::Running,
                buf:       Vec::new(),
                produced:  shown,
                read_mark: shown,
                cancel:    cancel.clone(),
                started_at,
                spill:     None,
                by_person: false,
                done:      tokio::sync::watch::Sender::new(false),
                collected: false,
            });
        }

        // Before the watcher exists, so the start is always told before the
        // finish: a command that exits at once settles inside the task.
        if let Some(n) = self.notifier.get() {
            n.started(session_id, &id, kind, command);
        }
        let registry = Arc::clone(self);
        let job_id = id.clone();
        tokio::spawn(async move {
            // Holding the guard inside the task ties the Job Object's
            // lifetime to the child's, not to the call that started it.
            let _guard = guard;
            let mut out_buf = [0u8; 8192];
            let mut err_buf = [0u8; 8192];
            let status = loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = child.kill().await;
                        break JobStatus::Killed;
                    }
                    n = read_some(&mut stdout, &mut out_buf) => {
                        match n {
                            Some(0) | None => { stdout = None; }
                            Some(n) => registry.append(session_id, &job_id, &out_buf[..n]),
                        }
                    }
                    n = read_some(&mut stderr, &mut err_buf) => {
                        match n {
                            Some(0) | None => { stderr = None; }
                            Some(n) => registry.append(session_id, &job_id, &err_buf[..n]),
                        }
                    }
                    res = child.wait(), if stdout.is_none() && stderr.is_none() => {
                        break match res {
                            Ok(st) => JobStatus::Exited { code: st.code().unwrap_or(-1) },
                            Err(e) => JobStatus::Failed { error: e.to_string() },
                        };
                    }
                }
            };
            registry.settle(session_id, &job_id, status);
        });

        info!(session_id, job = %id, %command, "job started");
        self.notify_changed(session_id);
        id
    }

    fn append(&self, session_id: u64, id: &str, chunk: &[u8]) {
        let mut g = self.by_session.lock().expect("jobs mutex");
        if let Some(job) = g.get_mut(&session_id).and_then(|v| find(v, id)) {
            job.append(chunk);
        }
    }

    /// Record a job's final status and push the completion notice.
    fn settle(&self, session_id: u64, id: &str, status: JobStatus) {
        let (summary, notice) = {
            let mut g = self.by_session.lock().expect("jobs mutex");
            let Some(job) = g.get_mut(&session_id).and_then(|v| find(v, id)) else {
                return;
            };
            job.status = match status {
                JobStatus::Killed if job.by_person => JobStatus::Stopped,
                s => s,
            };
            // The model that killed a job knows it ended; telling it again
            // would only spend a hop. With no notifier there is nobody to
            // tell, and the output must stay unread for `job-output`.
            let announce = self.notifier.get().is_some() && job.status != JobStatus::Killed;
            let notice = announce.then(|| {
                let summary = job.summary();
                let unread = summary.unread;
                // Short output travels in the notice itself, and then counts
                // as read: a later `job-output` would only repeat it.
                if unread > 0 && (unread as usize) < NOTICE_INLINE_BYTES {
                    let buf_start = job.produced - job.buf.len() as u64;
                    if job.read_mark >= buf_start {
                        let from = (job.read_mark - buf_start) as usize;
                        let text = String::from_utf8_lossy(&job.buf[from..]).to_string();
                        let inline = completion_notice(&summary, Some(&text));
                        if inline.len() <= NOTICE_INLINE_BYTES {
                            job.read_mark = job.produced;
                            return inline;
                        }
                    }
                }
                completion_notice(&summary, None)
            });
            let _ = job.done.send(true);
            (job.summary(), notice)
        };
        info!(session_id, job = %id, status = %summary.status.label(), "job finished");
        if let Some(n) = self.notifier.get() {
            n.finished(session_id, &summary, notice);
            n.changed(session_id);
        }
    }

    fn notify_changed(&self, session_id: u64) {
        if let Some(n) = self.notifier.get() {
            n.changed(session_id);
        }
    }

    /// Everything this session has started, oldest first.
    pub fn list(&self, session_id: u64) -> Vec<JobSummary> {
        let g = self.by_session.lock().expect("jobs mutex");
        g.get(&session_id)
            .map(|v| v.iter().map(Job::summary).collect())
            .unwrap_or_default()
    }

    /// Output since the last read, its status line, how much scrolled out
    /// of the window before this read, and the spill file holding it.
    ///
    /// A read that shows the model a settled job's end withdraws that job's
    /// completion notice if it has not reached the model yet.
    pub fn read(
        &self,
        session_id: u64,
        id: &str,
    ) -> Option<(String, u64, JobStatus, Option<std::path::PathBuf>)> {
        let (read, withdraw) = {
            let mut g = self.by_session.lock().expect("jobs mutex");
            let job = g.get_mut(&session_id).and_then(|v| find(v, id))?;
            let (text, lost, spill) = job.take_unread();
            let withdraw = !job.status.is_running() && !job.collected;
            job.collected |= withdraw;
            ((text, lost, job.status.clone(), spill), withdraw)
        };
        if withdraw {
            if let Some(n) = self.notifier.get() {
                n.withdraw(session_id, id);
            }
        }
        Some(read)
    }

    /// Whether [`read`](Self::read) has shown the model that the job ended.
    pub fn collected(&self, session_id: u64, id: &str) -> bool {
        let g = self.by_session.lock().expect("jobs mutex");
        g.get(&session_id).is_some_and(|v| v.iter().any(|j| j.id == id && j.collected))
    }

    /// The last `max` bytes a job printed and how it stands, for a person
    /// watching. Nothing is marked read, so the model misses none of it.
    pub fn tail(&self, session_id: u64, id: &str, max: usize) -> Option<(String, JobStatus)> {
        let g = self.by_session.lock().expect("jobs mutex");
        let job = g.get(&session_id)?.iter().find(|j| j.id == id)?;
        let from = job.buf.len().saturating_sub(max);
        Some((String::from_utf8_lossy(&job.buf[from..]).into_owned(), job.status.clone()))
    }

    /// Wait for a job to settle, for `limit`, or for the person to speak,
    /// whichever comes first.
    pub async fn wait(&self, session_id: u64, id: &str, limit: std::time::Duration) -> WaitEnd {
        let mut done = {
            let g = self.by_session.lock().expect("jobs mutex");
            match g.get(&session_id).and_then(|v| v.iter().find(|j| j.id == id)) {
                Some(job) => job.done.subscribe(),
                None => return WaitEnd::Unknown,
            }
        };
        let mut spoke = self.spoke_channel(session_id).subscribe();
        tokio::select! {
            r = done.wait_for(|d| *d) => match r {
                Ok(_) => WaitEnd::Settled,
                Err(_) => WaitEnd::Unknown,
            },
            _ = spoke.changed() => WaitEnd::Steered,
            _ = tokio::time::sleep(limit) => WaitEnd::TimedOut,
        }
    }

    /// The person sent this session a message: a waiting `job-output`
    /// returns so the model can read it.
    pub fn user_spoke(&self, session_id: u64) {
        self.spoke_channel(session_id).send_modify(|n| *n += 1);
    }

    fn spoke_channel(&self, session_id: u64) -> tokio::sync::watch::Sender<u64> {
        self.spoke
            .lock()
            .expect("jobs mutex")
            .entry(session_id)
            .or_insert_with(|| tokio::sync::watch::Sender::new(0))
            .clone()
    }

    /// Ask a running job to stop. The watcher task kills the child and
    /// settles the status, so the notice goes out the usual way. A stop the
    /// person asked for settles as [`JobStatus::Stopped`] and is announced;
    /// one the model asked for settles as [`JobStatus::Killed`] and is not.
    pub fn kill(&self, session_id: u64, id: &str, by_person: bool) -> Result<(), String> {
        let mut g = self.by_session.lock().expect("jobs mutex");
        let job = g
            .get_mut(&session_id)
            .and_then(|v| find(v, id))
            .ok_or_else(|| format!("no job `{id}` in this session"))?;
        if !job.status.is_running() {
            return Err(format!("job `{id}` already {}", job.status.label()));
        }
        job.by_person = by_person;
        job.cancel.cancel();
        Ok(())
    }

    /// Stop everything a session started and forget it (the session was
    /// deleted). Jobs also die with the process.
    pub fn clear(&self, session_id: u64) {
        let mut g = self.by_session.lock().expect("jobs mutex");
        if let Some(jobs) = g.remove(&session_id) {
            for job in jobs {
                job.cancel.cancel();
            }
        }
    }
}

fn find<'a>(jobs: &'a mut [Job], id: &str) -> Option<&'a mut Job> {
    jobs.iter_mut().find(|j| j.id == id)
}

/// Read from a pipe that may already be closed. `None` means "this stream
/// is done"; the select arm then stops polling it.
pub(crate) async fn read_some<R>(stream: &mut Option<R>, buf: &mut [u8]) -> Option<usize>
where
    R: AsyncReadExt + Unpin,
{
    match stream {
        Some(s) => s.read(buf).await.ok(),
        // Nothing left to read: park this arm forever so `select!` falls
        // through to the wait arm instead of spinning on a ready `None`.
        None => std::future::pending().await,
    }
}

/// How a result names the job a command became: started in the background,
/// or moved there when it outlived its wait. The id follows, then a
/// backtick; [`job_id_in`] reads it back.
pub const STARTED_JOB: &str = "started job `";
pub const MOVED_JOB: &str = "moved to background job `";

/// The job a `run-cli` / `run-pwsh` result says its command became.
pub fn job_id_in(result: &str) -> Option<&str> {
    let (_, named) = [STARTED_JOB, MOVED_JOB].iter().find_map(|lead| result.split_once(lead))?;
    named.split_once('`').map(|(id, _)| id)
}

/// How every completion notice for job `id` begins.
fn notice_lead(id: &str) -> String {
    format!("Background job `{id}` ")
}

/// Whether `content` is the completion notice of job `id`.
pub fn is_notice_for(content: &str, id: &str) -> bool {
    content.starts_with(&notice_lead(id))
}

/// The sentence a finished job puts into its session's inbox. `inline` is
/// its unread output when that is short enough to travel with it.
pub fn completion_notice(job: &JobSummary, inline: Option<&str>) -> String {
    let head = format!(
        "{}({}) {}. Command: {}",
        notice_lead(&job.id),
        job.kind,
        job.status.label(),
        job.command,
    );
    match inline {
        Some(text) => format!("{head}\nOutput:\n{}", text.trim_end()),
        None if job.unread > 0 => format!(
            "{head}\n{} byte(s) of output are unread — read it with `{JOB_OUTPUT_NAME} '{}' > what it printed`.",
            job.unread, job.id,
        ),
        None => format!("{head}\nNo new output."),
    }
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

/// Shared handle every job skill needs. Held as an `Arc` by the registry
/// entry itself, so no `Weak` dance is required — `JobRegistry` does not
/// own any skill.
pub struct JobOutput(pub Arc<JobRegistry>);
pub struct JobList(pub Arc<JobRegistry>);
pub struct JobKill(pub Arc<JobRegistry>);

/// Jobs belong to a session; a call with no session (a teammate, an eval)
/// has nothing it could legitimately address.
fn session_of(ctx: &SkillContext) -> Result<u64, SkillOutcome> {
    ctx.sub.session_id.ok_or_else(|| SkillOutcome {
        ok:      false,
        summary: "background jobs are per session and this call has none".into(),
    })
}

#[async_trait]
impl Skill for JobOutput {
    fn name(&self) -> &str { JOB_OUTPUT_NAME }
    fn description(&self) -> &str {
        "Read a background job's output since your last read. Positional args: \
         <id> (e.g. `cli-3`). Ends with the job's status line. To wait for a \
         job, pass `wait=true` (and `timeout_secs`, default 30, up to 600) \
         instead of sleeping in a shell: the call returns when the job ends, \
         when the wait runs out, or when the user sends a message."
    }
    fn positional_args(&self) -> Vec<String> { vec!["id".into()] }
    fn optional_args(&self) -> Vec<String> { vec!["wait".into(), "timeout_secs".into()] }
    fn timeout(&self) -> std::time::Duration {
        // Past the longest wait the call may ask for, so the pipeline's own
        // limit never cuts a wait short.
        std::time::Duration::from_secs(WAIT_MAX_SECS + 30)
    }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let session_id = match session_of(&ctx) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let Some(id) = args.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return fail("missing `id` arg — pass a job id like `cli-3`");
        };
        let mut waited = None;
        if crate::control::flag_arg(args.get("wait")) {
            let secs = match args.get("timeout_secs") {
                Some(Value::Number(n)) => n.as_u64(),
                Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
                _ => None,
            }
            .filter(|&s| s > 0)
            .unwrap_or(WAIT_DEFAULT_SECS)
            .min(WAIT_MAX_SECS);
            waited = Some(self.0.wait(session_id, id, std::time::Duration::from_secs(secs)).await);
        }
        let Some((text, lost, status, spill)) = self.0.read(session_id, id) else {
            return fail(&format!("no job `{id}` in this session"));
        };
        let mut out = String::new();
        if lost > 0 {
            match spill {
                Some(path) => out.push_str(&format!(
                    "[{lost} byte(s) of earlier output scrolled out of the \
                     {}-byte window — they are saved in {}; read-file it \
                     if you need them]\n",
                    crate::limits::get().job_window(),
                    path.display()
                )),
                None => out.push_str(&format!(
                    "[{lost} byte(s) of earlier output were dropped — the job \
                     out-ran the {}-byte retention window]\n",
                    crate::limits::get().job_window()
                )),
            }
        }
        let window = sica_core::retain::head_tail(&text, READ_CAP * 3 / 4, READ_CAP / 4);
        out.push_str(&window.render("output"));
        if text.is_empty() {
            out.push_str("(no new output)");
        }
        let why = match waited {
            Some(WaitEnd::Steered) if status.is_running() => ", user steered",
            Some(WaitEnd::TimedOut) if status.is_running() => ", wait ran out",
            _ => "",
        };
        out.push_str(&format!("\n[status: {}{why}]", status.label()));
        SkillOutcome { ok: true, summary: out }
    }
}

#[async_trait]
impl Skill for JobList {
    fn name(&self) -> &str { JOB_LIST_NAME }
    fn description(&self) -> &str {
        "List this session's background jobs with their status and how much \
         output is unread. No arguments."
    }

    async fn run(&self, _args: Value, ctx: SkillContext) -> SkillOutcome {
        let session_id = match session_of(&ctx) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let jobs = self.0.list(session_id);
        if jobs.is_empty() {
            return SkillOutcome { ok: true, summary: "no background jobs".into() };
        }
        let mut out = String::new();
        for j in &jobs {
            out.push_str(&format!(
                "{} [{}] {} — {} unread byte(s)\n",
                j.id,
                j.status.label(),
                j.command,
                j.unread
            ));
        }
        SkillOutcome { ok: true, summary: out.trim_end().to_string() }
    }
}

#[async_trait]
impl Skill for JobKill {
    fn name(&self) -> &str { JOB_KILL_NAME }
    fn description(&self) -> &str {
        "Stop a running background job. Positional args: <id> (e.g. `cli-3`). \
         The job's own process tree dies with it."
    }
    fn positional_args(&self) -> Vec<String> { vec!["id".into()] }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let session_id = match session_of(&ctx) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let Some(id) = args.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return fail("missing `id` arg — pass a job id like `cli-3`");
        };
        match self.0.kill(session_id, id, false) {
            Ok(()) => SkillOutcome {
                ok:      true,
                summary: format!("asked job `{id}` to stop"),
            },
            Err(e) => {
                warn!(session_id, job = %id, error = %e, "job kill refused");
                fail(&e)
            }
        }
    }
}

fn fail(msg: &str) -> SkillOutcome {
    SkillOutcome { ok: false, summary: msg.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(command: &str) -> Command {
        let mut c = crate::shell::shell_command(command);
        c.kill_on_drop(true);
        c
    }

    async fn wait_until_done(reg: &JobRegistry, session: u64, id: &str) -> JobStatus {
        for _ in 0..200 {
            let jobs = reg.list(session);
            let job = jobs.iter().find(|j| j.id == id).expect("job listed");
            if !job.status.is_running() {
                return job.status.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("job {id} never finished");
    }

    #[tokio::test]
    async fn a_job_runs_to_completion_and_its_output_is_read_once() {
        let reg = Arc::new(JobRegistry::new());
        let id = reg.start_shell(1, "cli", "echo hello", shell("echo hello")).unwrap();
        assert_eq!(id, "cli-1", "ids are `<kind>-N`");
        let status = wait_until_done(&reg, 1, &id).await;
        assert_eq!(status, JobStatus::Exited { code: 0 });

        let (text, lost, _, _) = reg.read(1, &id).unwrap();
        assert!(text.contains("hello"), "read: {text:?}");
        assert_eq!(lost, 0);
        // Output is handed back once; a second read sees only what is new.
        let (again, _, _, _) = reg.read(1, &id).unwrap();
        assert!(again.is_empty(), "read twice: {again:?}");
    }

    #[tokio::test]
    async fn a_failing_command_reports_its_exit_code() {
        let reg = Arc::new(JobRegistry::new());
        let id = reg.start_shell(1, "cli", "exit 3", shell("exit 3")).unwrap();
        assert_eq!(wait_until_done(&reg, 1, &id).await, JobStatus::Exited { code: 3 });
    }

    #[tokio::test]
    async fn jobs_are_invisible_to_other_sessions() {
        let reg = Arc::new(JobRegistry::new());
        let id = reg.start_shell(1, "cli", "echo x", shell("echo x")).unwrap();
        wait_until_done(&reg, 1, &id).await;
        assert!(reg.list(2).is_empty());
        assert!(reg.read(2, &id).is_none(), "another session cannot read it");
        assert!(reg.kill(2, &id, false).is_err(), "another session cannot kill it");
    }

    #[tokio::test]
    async fn the_per_session_limit_refuses_the_eleventh_running_job() {
        let reg = Arc::new(JobRegistry::new());
        let sleep = if cfg!(windows) {
            "ping -n 20 127.0.0.1 > NUL"
        } else {
            "sleep 20"
        };
        for _ in 0..MAX_JOBS_PER_SESSION {
            reg.start_shell(1, "cli", sleep, shell(sleep)).unwrap();
        }
        let refused = reg.start_shell(1, "cli", sleep, shell(sleep)).unwrap_err();
        assert!(refused.contains("limit"), "{refused}");
        // A different session is unaffected by another's crowd.
        assert!(reg.start_shell(2, "cli", sleep, shell(sleep)).is_ok());
        reg.clear(1);
        reg.clear(2);
    }

    #[tokio::test]
    async fn killing_a_job_settles_it_as_killed() {
        let reg = Arc::new(JobRegistry::new());
        let sleep = if cfg!(windows) {
            "ping -n 30 127.0.0.1 > NUL"
        } else {
            "sleep 30"
        };
        let id = reg.start_shell(1, "cli", sleep, shell(sleep)).unwrap();
        reg.kill(1, &id, false).unwrap();
        assert_eq!(wait_until_done(&reg, 1, &id).await, JobStatus::Killed);
        // Killing it twice is refused rather than silently ignored.
        assert!(reg.kill(1, &id, false).is_err());
    }

    #[test]
    fn output_over_the_cap_drops_the_oldest_and_the_read_says_so() {
        let mut job = Job {
            id: "cli-1".into(),
            session_id: 0,
            kind: "cli".into(),
            command: "x".into(),
            status: JobStatus::Running,
            buf: Vec::new(),
            produced: 0,
            read_mark: 0,
            cancel: CancellationToken::new(),
            started_at: 0,
            spill: None,
            by_person: false,
            done: tokio::sync::watch::Sender::new(false),
            collected: false,
        };
        job.append(&vec![b'a'; OUTPUT_CAP]);
        job.append(&vec![b'b'; 100]);
        let (text, lost, _spill) = job.take_unread();
        assert_eq!(lost, 100, "the oldest 100 bytes fell out of the window");
        assert_eq!(text.len(), OUTPUT_CAP);
        assert!(text.ends_with("bbbb"));
        // Nothing new since: no output, and nothing reported as lost.
        job.append(b"c");
        let (text, lost, _) = job.take_unread();
        assert_eq!((text.as_str(), lost), ("c", 0));
    }

    #[tokio::test]
    async fn watching_a_job_takes_nothing_from_the_model() {
        let reg = Arc::new(JobRegistry::new());
        let id = reg.start_shell(1, "cli", "echo hello", shell("echo hello")).unwrap();
        wait_until_done(&reg, 1, &id).await;
        let (text, status) = reg.tail(1, &id, 1024).unwrap();
        assert!(text.contains("hello"), "{text}");
        assert!(!status.is_running());
        assert!(reg.tail(1, &id, 3).unwrap().0.len() <= 3);
        assert!(reg.read(1, &id).unwrap().0.contains("hello"), "the model still reads it");
        assert!(reg.tail(2, &id, 1024).is_none(), "another session's job");
    }

    #[test]
    fn the_completion_notice_names_the_job_status_and_how_to_read_it() {
        let notice = completion_notice(&JobSummary {
            started_at: 0,
            id:      "cli-2".into(),
            kind:    "cli".into(),
            command: "cargo build".into(),
            status:  JobStatus::Exited { code: 1 },
            unread:  4096,
        }, None);
        assert!(notice.contains("cli-2"));
        assert!(notice.contains("exited 1"));
        assert!(notice.contains("cargo build"));
        assert!(notice.contains("4096 byte(s) of output are unread"));
        assert!(notice.contains(JOB_OUTPUT_NAME));
    }

    /// Records what the registry tells the session.
    #[derive(Default)]
    struct Heard {
        notices:   Mutex<Vec<(String, Option<String>)>>,
        withdrawn: Mutex<Vec<String>>,
    }
    impl JobNotifier for Heard {
        fn finished(&self, _s: u64, job: &JobSummary, notice: Option<String>) {
            self.notices.lock().unwrap().push((job.id.clone(), notice));
        }
        fn changed(&self, _s: u64) {}
        fn withdraw(&self, _s: u64, id: &str) {
            self.withdrawn.lock().unwrap().push(id.to_string());
        }
    }

    fn heard_registry() -> (Arc<JobRegistry>, Arc<Heard>) {
        let reg = Arc::new(JobRegistry::new());
        let heard = Arc::new(Heard::default());
        reg.attach_notifier(heard.clone());
        (reg, heard)
    }

    fn long_sleep() -> &'static str {
        if cfg!(windows) { "ping -n 30 127.0.0.1 > NUL" } else { "sleep 30" }
    }

    #[tokio::test]
    async fn short_output_travels_in_the_notice_and_counts_as_read() {
        let (reg, heard) = heard_registry();
        let id = reg.start_shell(1, "cli", "echo hello", shell("echo hello")).unwrap();
        wait_until_done(&reg, 1, &id).await;
        let notices = heard.notices.lock().unwrap().clone();
        let notice = notices[0].1.clone().expect("a notice");
        assert!(notice.contains("exited 0") && notice.ends_with("Output:\nhello"), "{notice}");
        let (text, _, _, _) = reg.read(1, &id).unwrap();
        assert!(text.is_empty(), "already shown in the notice: {text:?}");

        // Nothing printed: the notice says so instead of sending it to read.
        let quiet = if cfg!(windows) { "ver > NUL" } else { "true" };
        let id = reg.start_shell(1, "cli", quiet, shell(quiet)).unwrap();
        wait_until_done(&reg, 1, &id).await;
        let notice = heard.notices.lock().unwrap()[1].1.clone().unwrap();
        assert!(notice.ends_with("No new output."), "{notice}");

        // Too long to inline: the notice points at job-output.
        let mut long = JobSummary {
            started_at: 0,
            id: "cli-9".into(),
            kind: "cli".into(),
            command: "x".into(),
            status: JobStatus::Exited { code: 0 },
            unread: 5000,
        };
        assert!(completion_notice(&long, None).contains("5000 byte(s) of output are unread"));
        long.unread = 0;
        assert!(completion_notice(&long, None).ends_with("No new output."));
    }

    #[tokio::test]
    async fn a_kill_by_the_model_is_not_announced_and_a_stop_by_the_person_is() {
        let (reg, heard) = heard_registry();
        let a = reg.start_shell(1, "cli", long_sleep(), shell(long_sleep())).unwrap();
        let b = reg.start_shell(1, "cli", long_sleep(), shell(long_sleep())).unwrap();
        reg.kill(1, &a, false).unwrap();
        reg.kill(1, &b, true).unwrap();
        assert_eq!(wait_until_done(&reg, 1, &a).await, JobStatus::Killed);
        assert_eq!(wait_until_done(&reg, 1, &b).await, JobStatus::Stopped);
        let notices = heard.notices.lock().unwrap().clone();
        let of = |id: &str| notices.iter().find(|(j, _)| j == id).unwrap().1.clone();
        assert_eq!(of(&a), None);
        assert!(of(&b).unwrap().contains("stopped by the user"));
    }

    #[tokio::test]
    async fn a_wait_ends_when_the_job_does_when_time_runs_out_or_when_the_user_speaks() {
        let (reg, heard) = heard_registry();
        let secs = std::time::Duration::from_secs;
        let quick = if cfg!(windows) { "ping -n 2 127.0.0.1 > NUL & echo done" } else { "sleep 1; echo done" };
        let id = reg.start_shell(1, "cli", quick, shell(quick)).unwrap();
        assert_eq!(reg.wait(1, &id, secs(20)).await, WaitEnd::Settled);
        // Collecting a settled job withdraws its notice, once.
        reg.read(1, &id).unwrap();
        reg.read(1, &id).unwrap();
        assert_eq!(heard.withdrawn.lock().unwrap().clone(), vec![id.clone()]);
        // Already settled: no wait at all.
        assert_eq!(reg.wait(1, &id, secs(20)).await, WaitEnd::Settled);

        let slow = reg.start_shell(1, "cli", long_sleep(), shell(long_sleep())).unwrap();
        let started = std::time::Instant::now();
        assert_eq!(reg.wait(1, &slow, std::time::Duration::from_millis(200)).await, WaitEnd::TimedOut);
        assert!(started.elapsed() < secs(5));

        let waiter = {
            let reg = reg.clone();
            let slow = slow.clone();
            tokio::spawn(async move { reg.wait(1, &slow, secs(20)).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        reg.user_spoke(2); // another session's message is not this one's
        reg.user_spoke(1);
        assert_eq!(waiter.await.unwrap(), WaitEnd::Steered);
        assert!(reg.list(1).iter().any(|j| j.id == slow && j.status.is_running()), "the job keeps running");
        assert_eq!(reg.wait(1, "cli-404", secs(1)).await, WaitEnd::Unknown);
        reg.clear(1);
    }
}
