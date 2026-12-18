//! Scheduled tasks (dsh port plan, Wave 5; dsh `dsh-schedule`).
//!
//! A task sends its prompt as a message at each occurrence of a recurrence
//! rule, to the session it was made in, to one new session it keeps, or to a
//! new session every time. Unlike the reminders in [`crate::schedule`],
//! which belong to one session's log, tasks live in a store of their own
//! (`sica-settings/scheduled-tasks.json`) and survive both restarts and the
//! session that made them.
//!
//! The rules:
//!
//! - **The store is the authority**, and every change is one atomic write of
//!   the whole document: a write that fails changes nothing.
//! - **An edit names the revision it read.** If the task changed since, the
//!   edit is refused rather than laid over the other one.
//! - **A backlog is never replayed.** However many occurrences passed while
//!   the app was closed, only the latest is delivered.
//! - **An occurrence is claimed before it is delivered**, so a crash in
//!   between loses that one delivery instead of repeating it.
//!
//! Delivery itself is `backend::chat`'s, which owns the sessions.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use protocol::{ScheduledTask, TaskAction, TaskDelivery, TaskStatus, TaskTarget};
use rrule::RRuleSet;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::schedule::MIN_EVERY_SECONDS;
use crate::skill::{Skill, SkillContext, SkillOutcome};

/// `skills/scheduled-tasks.md` turns the three tools on. Tasks that exist
/// are delivered, and managed in Settings, either way.
pub const TASKS_DOC_STEM: &str = "scheduled-tasks";

pub const TASKS_SEED_MD: &str = "\
---
name: scheduled-tasks
description: Tasks that send a message on a schedule and survive restarts (opt-in).
disable-model-invocation: true
---
# Scheduled tasks

While this file is `skills/scheduled-tasks.md` the agent has three tools:

- `scheduled-task-create '<title>' '<prompt>' '<rrule>' '<target>'`
- `scheduled-task-list` (with an id: that task in full)
- `scheduled-task-edit '<id>' '<action>'`, where the action is `update`,
  `pause`, `resume` or `delete`.

Ask for one in words: \"every weekday at nine, in a new session, summarise
yesterday's tickets\". The target is `this_session`, `new_once` (one new
session, used again every time) or `new` (a new session every time).

A task is delivered only while the app is running with a model connected. If
its time passed while the app was closed, the latest missed run goes out once
at the next start. A session that is busy is waited for, and a task that
opens a new session waits until no session is working.

Settings › Scheduled tasks lists every task, with pause, resume, run now and
delete. Rename this file to `scheduled-tasks.md.off` (or use Settings ›
Integrations) to take the tools away; the backend reads it at startup.
";

/// Seed `skills/scheduled-tasks.md.off` when neither it nor the enabled doc
/// exists. Off by default, never overwritten.
pub fn seed_default(dir: &Path) -> std::io::Result<()> {
    let on = dir.join(format!("{TASKS_DOC_STEM}.md"));
    let off = dir.join(format!("{TASKS_DOC_STEM}.md.off"));
    if !on.exists() && !off.exists() {
        std::fs::create_dir_all(dir)?;
        std::fs::write(&off, TASKS_SEED_MD)?;
    }
    Ok(())
}

const MAX_TITLE: usize = 120;
/// How many occurrences of a new rule are looked at for the minimum
/// distance between two. A rule that is slow for this long and fast later
/// gets through.
const SPACING_SAMPLE: usize = 64;

// ---------------------------------------------------------------------------
// Recurrence
// ---------------------------------------------------------------------------

/// A rule as it is stored: `DTSTART…` and `RRULE:…` on a line each, the
/// start with an explicit zone. A start that names none is the user's own
/// clock, so `zone` (this computer's) is written into it.
fn normalize_rule(text: &str, zone: &str) -> Result<String, String> {
    // Neither line holds a space, so any separator a model puts between
    // them will do, a written-out `\n` included.
    let text = text.replace("\\n", " ");
    let parts: Vec<&str> = text.split_whitespace().collect();
    let [start, rule] = parts[..] else {
        return Err(format!(
            "invalid_rule: `rrule` is one DTSTART and one RRULE, like {RULE_EXAMPLE}"
        ));
    };
    let Some((head, value)) = start.split_once(':').filter(|(h, _)| h.starts_with("DTSTART")) else {
        return Err(format!("invalid_rule: the first line is DTSTART, like {RULE_EXAMPLE}"));
    };
    let Some(rule) = rule.strip_prefix("RRULE:") else {
        return Err(format!("invalid_rule: the second line is RRULE:, like {RULE_EXAMPLE}"));
    };
    let digits = value.strip_suffix('Z').unwrap_or(value);
    let is_time = digits.len() == 15
        && digits.char_indices().all(|(i, c)| if i == 8 { c == 'T' } else { c.is_ascii_digit() });
    if !is_time {
        return Err(format!(
            "invalid_rule: DTSTART is a date and time as YYYYMMDDTHHMMSS, got `{value}`"
        ));
    }
    let head = if head == "DTSTART" && !value.ends_with('Z') {
        format!("DTSTART;TZID={zone}")
    } else {
        head.to_string()
    };
    Ok(format!("{head}:{value}\nRRULE:{}", rule.trim_end_matches(';')))
}

const RULE_EXAMPLE: &str = "`DTSTART:20270104T090000 RRULE:FREQ=WEEKLY;BYDAY=MO`";

/// This computer's IANA zone.
fn local_zone() -> String {
    iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into())
}

fn rule_set(rrule: &str) -> Result<RRuleSet, String> {
    rrule
        .parse::<RRuleSet>()
        .map(RRuleSet::limit)
        .map_err(|e| format!("invalid_rule: {e}"))
}

/// Validate a rule a person or a model wrote, and return its stored form.
pub fn parse_rule(text: &str) -> Result<String, String> {
    let rrule = normalize_rule(text, &local_zone())?;
    if rrule.contains("FREQ=SECONDLY") {
        return Err("invalid_rule: FREQ=SECONDLY is too often".into());
    }
    let times: Vec<i64> =
        rule_set(&rrule)?.into_iter().take(SPACING_SAMPLE).map(|t| t.timestamp()).collect();
    if times.is_empty() {
        return Err("invalid_rule: this rule has no occurrence".into());
    }
    if times.windows(2).any(|w| w[1] - w[0] < MIN_EVERY_SECONDS as i64) {
        return Err(format!(
            "frequency_too_high: two runs are at least {} minutes apart",
            MIN_EVERY_SECONDS / 60
        ));
    }
    Ok(rrule)
}

/// The rule's latest occurrence at or before `now`, and its first after.
fn around(rrule: &str, now: i64) -> Result<(Option<i64>, Option<i64>), String> {
    let mut latest = None;
    for t in &rule_set(rrule)? {
        let t = t.timestamp();
        if t > now {
            return Ok((latest, Some(t)));
        }
        latest = Some(t);
    }
    Ok((latest, None))
}

/// A stored rule in words: `Weekdays at 09:00 (Europe/Berlin)`. A part with
/// no words here is shown as it is written, never dropped.
pub fn describe_rule(rrule: &str) -> String {
    let Some((start, rule)) = rrule.split_once('\n') else { return rrule.to_string() };
    let (head, value) = start.split_once(':').unwrap_or((start, ""));
    let zone = head.split_once("TZID=").map(|(_, z)| z).unwrap_or("UTC");
    let clock = match (value.get(9..11), value.get(11..13)) {
        (Some(h), Some(m)) => format!("{h}:{m}"),
        _ => value.to_string(),
    };
    let (mut freq, mut every, mut days, mut rest) = ("", 1u32, "", Vec::new());
    for part in rule.trim_start_matches("RRULE:").split(';') {
        match part.split_once('=') {
            Some(("FREQ", v)) => freq = v,
            Some(("INTERVAL", v)) => every = v.parse().unwrap_or(1),
            Some(("BYDAY", v)) => days = v,
            Some(("COUNT", "1")) => {
                let date = match (value.get(0..4), value.get(4..6), value.get(6..8)) {
                    (Some(y), Some(m), Some(d)) => format!("{y}-{m}-{d}"),
                    _ => String::new(),
                };
                return format!("Once, {date} at {clock} ({zone})");
            }
            Some(("COUNT", v)) => rest.push(format!("{v} times")),
            _ => rest.push(part.to_string()),
        }
    }
    let unit = match freq {
        "MINUTELY" => "minute",
        "HOURLY" => "hour",
        "DAILY" => "day",
        "WEEKLY" => "week",
        "MONTHLY" => "month",
        "YEARLY" => "year",
        other => other,
    };
    let mut out = match (freq, every, days) {
        ("WEEKLY" | "DAILY", 1, "MO,TU,WE,TH,FR") => "Weekdays".to_string(),
        (_, 1, _) => format!("Every {unit}"),
        (_, n, _) => format!("Every {n} {unit}s"),
    };
    if !days.is_empty() && out != "Weekdays" {
        out.push_str(&format!(" on {}", day_names(days)));
    }
    if matches!(freq, "MINUTELY" | "HOURLY") {
        out.push_str(&format!(" from {clock} ({zone})"));
    } else if rest.iter().any(|r| r.starts_with("BYHOUR") || r.starts_with("BYMINUTE")) {
        out.push_str(&format!(" ({zone})"));
    } else {
        out.push_str(&format!(" at {clock} ({zone})"));
    }
    if !rest.is_empty() {
        out.push_str(&format!(", {}", rest.join(", ")));
    }
    out
}

/// `MO,TH` as `Mon, Thu`; `1MO` (the first Monday) keeps its number.
fn day_names(days: &str) -> String {
    let name = |d: &str| {
        let (n, day) = d.split_at(d.len().saturating_sub(2));
        let day = match day {
            "MO" => "Mon",
            "TU" => "Tue",
            "WE" => "Wed",
            "TH" => "Thu",
            "FR" => "Fri",
            "SA" => "Sat",
            "SU" => "Sun",
            other => other,
        };
        if n.is_empty() { day.to_string() } else { format!("{n} {day}") }
    };
    days.split(',').map(name).collect::<Vec<_>>().join(", ")
}

/// A time on the user's own clock, with its offset.
pub fn local_time(secs: i64) -> String {
    Utc.timestamp_opt(secs, 0)
        .single()
        .map(|t| t.with_timezone(&chrono::Local).format("%a %Y-%m-%d %H:%M %:z").to_string())
        .unwrap_or_else(|| secs.to_string())
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

const STORE_VERSION: u16 = 1;

#[derive(Clone, Serialize, Deserialize)]
struct Document {
    version: u16,
    next_id: u64,
    tasks:   Vec<ScheduledTask>,
}

impl Default for Document {
    fn default() -> Self {
        Self { version: STORE_VERSION, next_id: 1, tasks: Vec::new() }
    }
}

/// What `scheduled-task-create` validated.
#[derive(Debug, Clone)]
pub struct NewTask {
    pub title:  String,
    pub prompt: String,
    /// The stored form, from [`parse_rule`].
    pub rrule:  String,
    pub target: TaskTarget,
    /// Where a session this task creates works.
    pub cwd:    PathBuf,
}

/// An update's fields; `None` keeps what is there.
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub title:  Option<String>,
    pub prompt: Option<String>,
    pub rrule:  Option<String>,
    pub target: Option<TaskTarget>,
    pub cwd:    Option<PathBuf>,
}

/// One occurrence that was claimed for delivery.
#[derive(Debug, Clone)]
pub struct Claim {
    pub task:          ScheduledTask,
    pub occurrence_at: i64,
}

pub struct Store {
    path: PathBuf,
    doc:  Mutex<Document>,
    /// Why the document on disk could not be used. It is left alone, and
    /// nothing can be changed until a person has looked at it.
    refused: Option<String>,
    /// Held for one delivery pass, so "run now" and the timer do not both
    /// find the model free and open a session each.
    pub pass: tokio::sync::Mutex<()>,
}

impl Store {
    pub fn open_default() -> Self {
        Self::at(sica_core::paths::scheduled_tasks_file())
    }

    pub fn at(path: PathBuf) -> Self {
        let (doc, refused) = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Document::default(), None),
            Err(e) => (Document::default(), Some(e.to_string())),
            Ok(text) => match serde_json::from_str::<Document>(&text) {
                Ok(d) if d.version <= STORE_VERSION => (d, None),
                Ok(d) => (
                    Document::default(),
                    Some(format!("it was written by a newer version (format {})", d.version)),
                ),
                Err(e) => (Document::default(), Some(e.to_string())),
            },
        };
        Self { path, doc: Mutex::new(doc), refused, pass: tokio::sync::Mutex::new(()) }
    }

    /// What is wrong with the document on disk, for the operator.
    pub fn problem(&self) -> Option<String> {
        self.refused.as_ref().map(|why| {
            format!("scheduled tasks are off: {} could not be read ({why})", self.path.display())
        })
    }

    pub fn list(&self) -> Vec<ScheduledTask> {
        self.doc.lock().expect("tasks").tasks.clone()
    }

    pub fn get(&self, id: u64) -> Option<ScheduledTask> {
        self.doc.lock().expect("tasks").tasks.iter().find(|t| t.id == id).cloned()
    }

    /// Change the document: all of it reaches the disk, or none of it
    /// happened.
    fn change<T>(&self, f: impl FnOnce(&mut Document) -> Result<T, String>) -> Result<T, String> {
        if let Some(p) = self.problem() {
            return Err(p);
        }
        let mut doc = self.doc.lock().expect("tasks");
        let mut next = doc.clone();
        let out = f(&mut next)?;
        sica_core::atomic::atomic_write_json(&self.path, &next)
            .map_err(|e| format!("not saved: {e}"))?;
        *doc = next;
        Ok(out)
    }

    /// One task, changed. `rev` is the revision the caller read; without one
    /// the change is made to whatever is there.
    fn change_task(
        &self,
        id: u64,
        rev: Option<u64>,
        f: impl FnOnce(&mut ScheduledTask) -> Result<(), String>,
    ) -> Result<ScheduledTask, String> {
        self.change(|doc| {
            let task = find(doc, id, rev)?;
            f(task)?;
            task.rev += 1;
            Ok(task.clone())
        })
    }

    pub fn create(&self, new: NewTask, now: i64) -> Result<ScheduledTask, String> {
        let next_at = next_run(&new.rrule, now)?;
        self.change(|doc| {
            let task = ScheduledTask {
                id:      doc.next_id,
                rev:     1,
                title:   new.title,
                prompt:  new.prompt,
                rrule:   new.rrule,
                target:  new.target,
                cwd:     new.cwd,
                status:  TaskStatus::Active,
                next_at: Some(next_at),
                run_now: false,
                last:    None,
                problem: None,
            };
            doc.next_id += 1;
            doc.tasks.push(task.clone());
            Ok(task)
        })
    }

    pub fn update(&self, id: u64, rev: Option<u64>, p: Patch, now: i64) -> Result<ScheduledTask, String> {
        self.change_task(id, rev, |t| {
            if let Some(v) = p.title {
                t.title = v;
            }
            if let Some(v) = p.prompt {
                t.prompt = v;
            }
            if let Some(v) = p.target {
                t.target = v;
                t.problem = None;
            }
            if let Some(v) = p.cwd {
                t.cwd = v;
            }
            // The same rule keeps the occurrence that is already set.
            if let Some(rule) = p.rrule.filter(|r| *r != t.rrule) {
                let next = next_run(&rule, now)?;
                t.rrule = rule;
                // A finished task that is given a new time runs again; a
                // paused one stays paused.
                if t.status != TaskStatus::Paused {
                    t.status = TaskStatus::Active;
                    t.next_at = Some(next);
                }
            }
            Ok(())
        })
    }

    /// What the buttons do. `None` after a delete.
    pub fn act(
        &self,
        id: u64,
        rev: Option<u64>,
        action: TaskAction,
        now: i64,
    ) -> Result<Option<ScheduledTask>, String> {
        if action == TaskAction::Delete {
            return self.change(|doc| {
                find(doc, id, rev)?;
                doc.tasks.retain(|t| t.id != id);
                Ok(None)
            });
        }
        self.change_task(id, rev, |t| {
            match action {
                TaskAction::Pause => pause(t, None),
                TaskAction::Resume => {
                    t.next_at = Some(next_run(&t.rrule, now)?);
                    t.status = TaskStatus::Active;
                    t.problem = None;
                }
                TaskAction::RunNow => t.run_now = true,
                TaskAction::Delete => unreachable!("handled above"),
            }
            Ok(())
        })
        .map(Some)
    }

    /// Pause a task that cannot be delivered, saying why.
    pub fn stop_for(&self, id: u64, problem: String) -> Result<ScheduledTask, String> {
        self.change_task(id, None, |t| {
            pause(t, Some(problem));
            Ok(())
        })
    }

    /// The tasks with something to deliver, longest waiting first.
    pub fn due(&self, now: i64) -> Vec<ScheduledTask> {
        let mut out: Vec<_> = self.list().into_iter().filter(|t| is_due(t, now)).collect();
        out.sort_by_key(|t| (t.next_at.unwrap_or(now).min(now), t.id));
        out
    }

    /// The tasks that go on delivering to `session_id`.
    pub fn bound_to(&self, session_id: u64) -> Vec<ScheduledTask> {
        self.list()
            .into_iter()
            .filter(|t| t.status == TaskStatus::Active && t.target.session() == Some(session_id))
            .collect()
    }

    /// Take what is due of one task: its latest occurrence, with every
    /// earlier one skipped. `None` when an edit got there first.
    pub fn claim(&self, id: u64, now: i64) -> Result<Option<Claim>, String> {
        self.change(|doc| {
            let Some(t) = doc.tasks.iter_mut().find(|t| t.id == id && is_due(t, now)) else {
                return Ok(None);
            };
            let mut occurrence_at = now;
            if t.status == TaskStatus::Active && t.next_at.is_some_and(|at| at <= now) {
                let (latest, next) = around(&t.rrule, now)?;
                occurrence_at = latest.or(t.next_at).unwrap_or(now);
                t.next_at = next;
                if next.is_none() {
                    t.status = TaskStatus::Ended;
                }
            }
            // A run asked for while one was due is that one.
            t.run_now = false;
            Ok(Some(Claim { task: t.clone(), occurrence_at }))
        })
    }

    /// Record where a claimed occurrence went. Not a new revision: a person
    /// editing the prompt meanwhile has not lost anything.
    pub fn delivered(&self, id: u64, d: TaskDelivery) -> Result<(), String> {
        self.change(|doc| {
            if let Some(t) = doc.tasks.iter_mut().find(|t| t.id == id) {
                if let TaskTarget::NewOnce { session_id } = &mut t.target {
                    *session_id = Some(d.session_id);
                }
                t.last = Some(d);
                t.problem = None;
            }
            Ok(())
        })
    }
}

fn find(doc: &mut Document, id: u64, rev: Option<u64>) -> Result<&mut ScheduledTask, String> {
    let task = doc
        .tasks
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or_else(|| format!("schedule_not_found: there is no scheduled task {id}"))?;
    match rev {
        Some(rev) if rev != task.rev => Err(format!(
            "schedule_conflict: task {id} changed since it was read (revision {}, not {rev}); \
             nothing was changed. Read it again first",
            task.rev
        )),
        _ => Ok(task),
    }
}

fn pause(t: &mut ScheduledTask, problem: Option<String>) {
    if t.status == TaskStatus::Active {
        t.status = TaskStatus::Paused;
    }
    t.next_at = None;
    t.run_now = false;
    t.problem = problem;
}

fn is_due(t: &ScheduledTask, now: i64) -> bool {
    t.run_now || (t.status == TaskStatus::Active && t.next_at.is_some_and(|at| at <= now))
}

fn next_run(rrule: &str, now: i64) -> Result<i64, String> {
    around(rrule, now)?.1.ok_or_else(|| {
        format!(
            "not_future: this rule has no run after now ({}); give it a later DTSTART",
            local_time(now)
        )
    })
}

/// The message a delivery sends.
pub fn framing(c: &Claim) -> String {
    format!(
        "[SCHEDULE REMINDER]\n\
         This is a scheduled message from the user, who may not be here to answer a question.\n\
         Task {}: {}\n\
         Scheduled for: {}\n\n\
         {}",
        c.task.id,
        c.task.title,
        local_time(c.occurrence_at),
        c.task.prompt
    )
}

/// The title of a session a task opens. One that opens a session per run
/// puts the time in it.
pub fn session_title(c: &Claim) -> String {
    if c.task.target != TaskTarget::New {
        return c.task.title.clone();
    }
    let at = DateTime::from_timestamp(c.occurrence_at, 0)
        .map(|t| t.with_timezone(&chrono::Local).format("%d %b %H:%M").to_string())
        .unwrap_or_default();
    format!("{} · {at}", c.task.title)
}

/// Where a task delivers, in words.
pub fn describe_target(t: &TaskTarget) -> String {
    match t {
        TaskTarget::ThisSession { session_id } => format!("session {session_id}"),
        TaskTarget::NewOnce { session_id: Some(id) } => format!("its own session {id}"),
        TaskTarget::NewOnce { session_id: None } => "one new session, reused".into(),
        TaskTarget::New => "a new session each time".into(),
    }
}

/// One task as a tool result.
fn view(t: &ScheduledTask, full: bool) -> String {
    let status = match t.status {
        TaskStatus::Active => "active",
        TaskStatus::Paused => "paused",
        TaskStatus::Ended => "ended",
    };
    let mut out = format!(
        "- id={} · rev={} · {status} · {} · {} · to {}",
        t.id,
        t.rev,
        t.title,
        describe_rule(&t.rrule),
        describe_target(&t.target)
    );
    if let Some(at) = t.next_at {
        out.push_str(&format!(" · next {}", local_time(at)));
    }
    if let Some(d) = &t.last {
        out.push_str(&format!(" · last {} to session {}", local_time(d.delivered_at), d.session_id));
    }
    if let Some(p) = &t.problem {
        out.push_str(&format!(" · {p}"));
    }
    if full {
        out.push_str(&format!("\nrrule: {}\nprompt: {}", t.rrule.replace('\n', " "), t.prompt));
    }
    out
}

// ---------------------------------------------------------------------------
// The tools
// ---------------------------------------------------------------------------

pub const TASK_CREATE_NAME: &str = "scheduled-task-create";
pub const TASK_LIST_NAME: &str = "scheduled-task-list";
pub const TASK_EDIT_NAME: &str = "scheduled-task-edit";

pub fn is_task_skill(name: &str) -> bool {
    matches!(name, TASK_CREATE_NAME | TASK_LIST_NAME | TASK_EDIT_NAME)
}

/// The session a tool call came from.
pub struct Caller<'a> {
    pub session_id: u64,
    pub cwd:        &'a Path,
    pub source:     sica_core::event::TurnSource,
}

fn text_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn number_arg(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .or_else(|| v.as_str()?.trim().trim_start_matches('#').parse().ok())
            .map(Some)
            .ok_or_else(|| format!("invalid_input: `{key}` is a number, got {v}")),
    }
}

fn title_arg(args: &Value) -> Result<Option<String>, String> {
    match text_arg(args, "title") {
        Some(t) if t.chars().count() > MAX_TITLE => {
            Err(format!("invalid_input: `title` is at most {MAX_TITLE} characters"))
        }
        t => Ok(t.map(str::to_string)),
    }
}

fn target_arg(args: &Value, session_id: u64) -> Result<Option<TaskTarget>, String> {
    match text_arg(args, "target") {
        None => Ok(None),
        Some("this_session") => Ok(Some(TaskTarget::ThisSession { session_id })),
        Some("new_once") => Ok(Some(TaskTarget::NewOnce { session_id: None })),
        Some("new") => Ok(Some(TaskTarget::New)),
        Some(other) => Err(format!(
            "invalid_input: `target` is this_session, new_once or new, got `{other}`"
        )),
    }
}

/// Run one of the three tools.
pub fn control(store: &Store, name: &str, args: &Value, by: &Caller, now: i64) -> Result<String, String> {
    use sica_core::event::TurnSource;
    if name == TASK_LIST_NAME {
        let head = format!("now: {} ({})", local_time(now), local_zone());
        if let Some(id) = number_arg(args, "id")? {
            let t = store.get(id).ok_or_else(|| {
                format!("schedule_not_found: there is no scheduled task {id}")
            })?;
            return Ok(format!("{head}\n{}", view(&t, true)));
        }
        let mut tasks = store.list();
        tasks.sort_by_key(|t| (t.status as u8, t.next_at, t.id));
        if tasks.is_empty() {
            return Ok(format!("{head}\nno scheduled tasks"));
        }
        let lines: Vec<String> = tasks.iter().map(|t| view(t, false)).collect();
        return Ok(format!("{head}\n{}", lines.join("\n")));
    }

    // "Only at the user's explicit request", as far as it can be checked: a
    // turn that opened itself has no request behind it. A running task may
    // change tasks (pause itself when its work is done) but not add any.
    let human = crate::goal::human_turn(by.source);
    if !human && (name == TASK_CREATE_NAME || by.source != TurnSource::Schedule) {
        return Err("not_authorized: only the user can ask for a scheduled task or a change to \
                    one, and no user message opened this turn"
            .into());
    }

    if name == TASK_CREATE_NAME {
        let need = |key: &str| {
            text_arg(args, key).ok_or_else(|| format!("invalid_input: `{key}` is required"))
        };
        need("title")?;
        need("target")?;
        let new = NewTask {
            title:  title_arg(args)?.unwrap_or_default(),
            prompt: need("prompt")?.to_string(),
            rrule:  parse_rule(need("rrule")?)?,
            target: target_arg(args, by.session_id)?.unwrap_or(TaskTarget::New),
            cwd:    by.cwd.to_path_buf(),
        };
        let t = store.create(new, now)?;
        return Ok(format!("created:\n{}", view(&t, true)));
    }

    let id = number_arg(args, "id")?
        .ok_or_else(|| "invalid_input: `id` is required; scheduled-task-list has it".to_string())?;
    let rev = number_arg(args, "rev")?;
    let action = match text_arg(args, "action") {
        Some("pause") => TaskAction::Pause,
        Some("resume") => TaskAction::Resume,
        Some("delete") => TaskAction::Delete,
        Some("update") => {
            let target = target_arg(args, by.session_id)?;
            let patch = Patch {
                title: title_arg(args)?,
                prompt: text_arg(args, "prompt").map(str::to_string),
                rrule: text_arg(args, "rrule").map(parse_rule).transpose()?,
                cwd: target.is_some().then(|| by.cwd.to_path_buf()),
                target,
            };
            if patch.title.is_none()
                && patch.prompt.is_none()
                && patch.rrule.is_none()
                && patch.target.is_none()
            {
                return Err("invalid_input: an update needs `title`, `prompt`, `rrule` or \
                            `target`"
                    .into());
            }
            let t = store.update(id, rev, patch, now)?;
            return Ok(format!("updated:\n{}", view(&t, true)));
        }
        _ => {
            return Err("invalid_input: `action` is update, pause, resume or delete".into());
        }
    };
    Ok(match store.act(id, rev, action, now)? {
        Some(t) => format!("done:\n{}", view(&t, false)),
        None => format!("deleted scheduled task {id}"),
    })
}

fn unreachable(name: &str) -> SkillOutcome {
    SkillOutcome {
        ok:      false,
        summary: format!("`{name}` runs in the session loop, not through a sub-agent"),
    }
}

pub struct TaskCreate;

#[async_trait]
impl Skill for TaskCreate {
    fn name(&self) -> &str { TASK_CREATE_NAME }
    fn description(&self) -> &str {
        "Create a task that sends its prompt as a message on a schedule and survives \
         restarts. Args: <title> (short), <prompt> (the whole instruction: a new session \
         knows nothing of this one), <rrule> (RFC 5545, e.g. `DTSTART:20270104T090000 \
         RRULE:FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR`; the start is the user's local time \
         unless it has ;TZID=Area/City or ends in Z; COUNT=1 for once), <target>: \
         this_session, new_once (one new session, reused) or new (a new session each time)."
    }
    fn positional_args(&self) -> Vec<String> {
        vec!["title".into(), "prompt".into(), "rrule".into(), "target".into()]
    }
    fn prompt_guidance(&self) -> Option<&'static str> {
        Some(
            "Only create or modify scheduled tasks at the user's explicit request; prior \
             explicit user authorization for the running scheduled task remains valid.",
        )
    }
    async fn run(&self, _args: Value, _ctx: SkillContext) -> SkillOutcome {
        unreachable(TASK_CREATE_NAME)
    }
}

pub struct TaskList;

#[async_trait]
impl Skill for TaskList {
    fn name(&self) -> &str { TASK_LIST_NAME }
    fn description(&self) -> &str {
        "List every scheduled task, also those other sessions made, and the time now. With \
         the optional arg id: that task in full, with its prompt."
    }
    fn optional_args(&self) -> Vec<String> { vec!["id".into()] }
    async fn run(&self, _args: Value, _ctx: SkillContext) -> SkillOutcome {
        unreachable(TASK_LIST_NAME)
    }
}

pub struct TaskEdit;

#[async_trait]
impl Skill for TaskEdit {
    fn name(&self) -> &str { TASK_EDIT_NAME }
    fn description(&self) -> &str {
        "Change a scheduled task. Args: <id> <action>: update (with title, prompt, rrule or \
         target as named args), pause, resume or delete. Optional rev: the revision you \
         read, so a task that changed since is left alone."
    }
    fn positional_args(&self) -> Vec<String> { vec!["id".into(), "action".into()] }
    fn optional_args(&self) -> Vec<String> {
        ["title", "prompt", "rrule", "target", "rev"].map(String::from).to_vec()
    }
    async fn run(&self, _args: Value, _ctx: SkillContext) -> SkillOutcome {
        unreachable(TASK_EDIT_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sica_core::event::TurnSource;

    const DAILY: &str = "DTSTART;TZID=Europe/Berlin:20260105T090000\nRRULE:FREQ=DAILY";

    fn at(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s).unwrap().timestamp()
    }

    fn store(name: &str) -> Store {
        let p = std::env::temp_dir().join(format!("sica-tasks-{}-{name}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        Store::at(p)
    }

    fn new(rrule: &str, target: TaskTarget) -> NewTask {
        NewTask {
            title: "Tickets".into(),
            prompt: "Summarise them.".into(),
            rrule: rrule.into(),
            target,
            cwd: "C:/w".into(),
        }
    }

    #[test]
    fn a_rule_is_taken_in_the_shapes_models_write_and_stored_in_one() {
        for text in [
            "DTSTART:20270104T090000\nRRULE:FREQ=DAILY",
            "DTSTART:20270104T090000 RRULE:FREQ=DAILY;",
            "DTSTART:20270104T090000\\nRRULE:FREQ=DAILY",
        ] {
            assert_eq!(
                normalize_rule(text, "Europe/Berlin").unwrap(),
                "DTSTART;TZID=Europe/Berlin:20270104T090000\nRRULE:FREQ=DAILY"
            );
        }
        // A zone that is there is kept.
        for start in ["DTSTART:20270104T090000Z", "DTSTART;TZID=Asia/Tokyo:20270104T090000"] {
            let rule = format!("{start}\nRRULE:FREQ=DAILY");
            assert_eq!(normalize_rule(&rule, "Europe/Berlin").unwrap(), rule);
        }
        for (bad, code) in [
            ("FREQ=DAILY", "invalid_rule"),
            ("DTSTART:20270104 RRULE:FREQ=DAILY", "invalid_rule"),
            ("DTSTART:20270104T090000Z RRULE:FREQ=SOMETIMES", "invalid_rule"),
            ("DTSTART:20270104T090000Z RRULE:FREQ=SECONDLY;INTERVAL=600", "invalid_rule"),
            ("DTSTART:20270104T090000Z RRULE:FREQ=MINUTELY", "frequency_too_high"),
            ("DTSTART:20270104T090000Z RRULE:FREQ=DAILY;BYMINUTE=0,1", "frequency_too_high"),
            ("DTSTART;TZID=Mars/Base:20270104T090000 RRULE:FREQ=DAILY", "invalid_rule"),
        ] {
            let e = parse_rule(bad).unwrap_err();
            assert!(e.starts_with(code), "{bad}: {e}");
        }
        assert!(parse_rule("DTSTART:20270104T090000Z RRULE:FREQ=MINUTELY;INTERVAL=5").is_ok());
    }

    /// The text protocol's line carries a rule whole: neither its `;` nor
    /// its `=` may read as syntax.
    #[test]
    fn a_written_call_keeps_the_rule_in_one_piece() {
        let call = crate::parse_tool_call::extract(
            "scheduled-task-create 'Tickets' 'Summarise them.' 'DTSTART:20270104T090000 \
             RRULE:FREQ=WEEKLY;BYDAY=MO,TU' 'new' > a task every week",
        )
        .unwrap();
        assert_eq!(call.raw_args.len(), 4, "{:?}", call.raw_args);
        assert_eq!(call.raw_args[2], "DTSTART:20270104T090000 RRULE:FREQ=WEEKLY;BYDAY=MO,TU");
        assert!(parse_rule(&call.raw_args[2]).is_ok());
    }

    /// Nine in the morning stays nine when the clocks change.
    #[test]
    fn occurrences_follow_the_zone() {
        let (latest, next) = around(DAILY, at("2026-03-28T12:00:00Z")).unwrap();
        assert_eq!(latest, Some(at("2026-03-28T08:00:00Z")));
        assert_eq!(next, Some(at("2026-03-29T07:00:00Z")));
    }

    #[test]
    fn a_backlog_becomes_its_latest_occurrence() {
        let s = store("backlog");
        let now = at("2026-02-01T00:00:00Z");
        let t = s.create(new(DAILY, TaskTarget::New), now).unwrap();
        assert_eq!(t.next_at, Some(at("2026-02-01T08:00:00Z")));
        assert!(s.due(now).is_empty());

        // Ten days with the app closed, then a start.
        let back = Store::at(s.path.clone());
        let now = at("2026-02-11T12:00:00Z");
        assert_eq!(back.due(now).len(), 1);
        let c = back.claim(t.id, now).unwrap().unwrap();
        assert_eq!(c.occurrence_at, at("2026-02-11T08:00:00Z"));
        assert!(back.due(now).is_empty() && back.claim(t.id, now).unwrap().is_none());
        assert_eq!(back.get(t.id).unwrap().next_at, Some(at("2026-02-12T08:00:00Z")));
    }

    #[test]
    fn a_task_ends_after_its_last_run_and_can_be_given_another() {
        let s = store("ends");
        let now = at("2026-02-01T00:00:00Z");
        let once = "DTSTART:20260201T090000Z\nRRULE:FREQ=DAILY;COUNT=1";
        let t = s.create(new(once, TaskTarget::New), now).unwrap();
        let later = at("2026-02-01T10:00:00Z");
        s.claim(t.id, later).unwrap().unwrap();
        let t = s.get(t.id).unwrap();
        assert_eq!((t.status, t.next_at), (TaskStatus::Ended, None));
        let e = s.act(t.id, None, TaskAction::Resume, later).unwrap_err();
        assert!(e.starts_with("not_future"), "{e}");
        assert!(s.create(new(once, TaskTarget::New), later).unwrap_err().starts_with("not_future"));
        let patch = Patch { rrule: Some(DAILY.into()), ..Default::default() };
        let t = s.update(t.id, None, patch, later).unwrap();
        assert_eq!((t.status, t.next_at), (TaskStatus::Active, Some(at("2026-02-02T08:00:00Z"))));
    }

    #[test]
    fn an_edit_of_a_task_that_changed_since_is_refused() {
        let s = store("conflict");
        let now = at("2026-02-01T00:00:00Z");
        let t = s.create(new(DAILY, TaskTarget::New), now).unwrap();
        s.act(t.id, Some(t.rev), TaskAction::Pause, now).unwrap();
        let patch = Patch { title: Some("Mine".into()), ..Default::default() };
        let e = s.update(t.id, Some(t.rev), patch, now).unwrap_err();
        assert!(e.starts_with("schedule_conflict"), "{e}");
        let e = s.act(t.id, Some(t.rev), TaskAction::Delete, now).unwrap_err();
        assert!(e.starts_with("schedule_conflict"), "{e}");
        let t = s.get(t.id).unwrap();
        assert_eq!((t.title.as_str(), t.status), ("Tickets", TaskStatus::Paused));
        assert!(s.due(i64::MAX / 2).is_empty(), "a paused task is never due");
    }

    #[test]
    fn run_now_leaves_the_schedule_alone() {
        let s = store("now");
        let now = at("2026-02-01T00:00:00Z");
        let t = s.create(new(DAILY, TaskTarget::NewOnce { session_id: None }), now).unwrap();
        s.act(t.id, None, TaskAction::Pause, now).unwrap();
        s.act(t.id, None, TaskAction::RunNow, now).unwrap();
        let c = s.claim(t.id, now).unwrap().unwrap();
        assert_eq!(c.occurrence_at, now);
        s.delivered(t.id, TaskDelivery { occurrence_at: now, delivered_at: now, session_id: 7 })
            .unwrap();
        let t = s.get(t.id).unwrap();
        assert_eq!((t.status, t.run_now), (TaskStatus::Paused, false));
        assert_eq!(t.target, TaskTarget::NewOnce { session_id: Some(7) }, "its session is kept");
    }

    #[test]
    fn a_document_that_cannot_be_read_is_left_alone() {
        let s = store("bad");
        std::fs::write(&s.path, "{ not json").unwrap();
        let s = Store::at(s.path.clone());
        assert!(s.problem().is_some());
        assert!(s.create(new(DAILY, TaskTarget::New), 0).is_err());
        assert_eq!(std::fs::read_to_string(&s.path).unwrap(), "{ not json");
    }

    #[test]
    fn the_tools_need_a_persons_turn_except_to_tidy_up() {
        let s = store("tools");
        let now = at("2026-02-01T00:00:00Z");
        let by = |source| Caller { session_id: 4, cwd: Path::new("C:/w"), source };
        let create = json!({
            "title": "Tickets", "prompt": "Go", "target": "this_session",
            "rrule": "DTSTART:20260105T090000Z RRULE:FREQ=DAILY",
        });
        for source in [TurnSource::GoalRound, TurnSource::Schedule, TurnSource::Wake] {
            let e = control(&s, TASK_CREATE_NAME, &create, &by(source), now).unwrap_err();
            assert!(e.starts_with("not_authorized"), "{e}");
        }
        let out = control(&s, TASK_CREATE_NAME, &create, &by(TurnSource::Human), now).unwrap();
        assert!(out.contains("id=1 · rev=1 · active"), "{out}");
        assert_eq!(s.get(1).unwrap().target, TaskTarget::ThisSession { session_id: 4 });

        let pause = json!({"id": "1", "action": "pause"});
        assert!(control(&s, TASK_EDIT_NAME, &pause, &by(TurnSource::GoalRound), now).is_err());
        control(&s, TASK_EDIT_NAME, &pause, &by(TurnSource::Schedule), now).unwrap();
        let out = control(&s, TASK_LIST_NAME, &json!({"id": 1}), &by(TurnSource::Wake), now).unwrap();
        assert!(out.contains("paused") && out.contains("prompt: Go"), "{out}");

        let empty = json!({"id": 1, "action": "update"});
        assert!(control(&s, TASK_EDIT_NAME, &empty, &by(TurnSource::Human), now).is_err());
        let del = json!({"id": 1, "action": "delete", "rev": "2"});
        control(&s, TASK_EDIT_NAME, &del, &by(TurnSource::Human), now).unwrap();
        assert!(s.list().is_empty());
    }

    #[test]
    fn a_rule_reads_as_words() {
        let d = |start: &str, rule: &str| describe_rule(&format!("{start}\nRRULE:{rule}"));
        let berlin = "DTSTART;TZID=Europe/Berlin:20270104T090000";
        assert_eq!(d(berlin, "FREQ=DAILY"), "Every day at 09:00 (Europe/Berlin)");
        assert_eq!(
            d(berlin, "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"),
            "Weekdays at 09:00 (Europe/Berlin)"
        );
        assert_eq!(
            d("DTSTART:20270104T183000Z", "FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,TH"),
            "Every 2 weeks on Mon, Thu at 18:30 (UTC)"
        );
        assert_eq!(
            d("DTSTART:20270104T183000Z", "FREQ=DAILY;COUNT=1"),
            "Once, 2027-01-04 at 18:30 (UTC)"
        );
        assert_eq!(
            d("DTSTART:20270104T183000Z", "FREQ=MONTHLY;BYDAY=1MO;UNTIL=20280101T000000Z"),
            "Every month on 1 Mon at 18:30 (UTC), UNTIL=20280101T000000Z"
        );
    }
}
