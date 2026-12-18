//! The shared task board of a session and its agents (dsh port plan 4.4).
//!
//! Four tools over one list: the root agent and every agent it delegated to
//! see the same tasks, claim them, and say what is done. Each change names
//! the revision it read, so of two agents claiming one task only one gets
//! it. Nothing here starts anybody: a message does that
//! ([`crate::delegate::SendMessage`]).
//!
//! The rows live in the root session's log
//! ([`sica_core::event::EventKind::TeamTask`], folded by
//! `sica_core::project::team_tasks`); this module is the rules and the
//! tools, and [`crate::subagent::ChildSessions::change_board`] is the one
//! door to the log.
//!
//! Opt-in on `skills/team-tasks.md`: four catalogue entries are a cost every
//! request pays, and a plan one agent works through alone is what
//! `todo-write` is for.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use sica_core::project::{TaskStatus, TeamTask};

use crate::delegate::LEAD;
use crate::skill::{Skill, SkillContext, SkillOutcome};
use crate::subagent::ChildSessions;

pub const TASK_CREATE_NAME: &str = "task-create";
pub const TASK_LIST_NAME: &str = "task-list";
pub const TASK_GET_NAME: &str = "task-get";
pub const TASK_UPDATE_NAME: &str = "task-update";

/// `skills/team-tasks.md` turns the four tools on.
pub const BOARD_DOC_STEM: &str = "team-tasks";

pub const BOARD_SEED_MD: &str = "\
---
name: team-tasks
description: A task board shared by the main agent and the agents it delegates to (opt-in).
disable-model-invocation: true
---
# Shared tasks

While this file is `skills/team-tasks.md` the agent, and every agent it
starts with `subagent`, has four tools over one list of tasks:

- `task-create '<subject>' '<description>'`, optionally with
  `blocked_by=1,2` and `write_scopes=src/a,docs`
- `task-list`, optionally with `status=`, `owner=` or `ready=true`
- `task-get '<task_id>'`
- `task-update '<task_id>' '<revision>' '<action>'`, where the action is
  claim, release, edit, set_dependencies, complete, reopen, reassign or
  delete

A task is ready when everything in its `blocked_by` is completed. Every
change names the revision it was based on and is refused when the task has
moved on. Only the main agent may reassign. A task completed by an agent
that made no successful tool call since claiming it is marked unverified.

Changing a task starts nobody; `send-message` does that.

Rename this file to `team-tasks.md.off` (or use Settings › Integrations) to
turn the tools off; the backend reads it at startup.
";

/// Seed `skills/team-tasks.md.off` when neither it nor the live doc exists.
pub fn seed_default(dir: &std::path::Path) -> std::io::Result<()> {
    let on = dir.join(format!("{BOARD_DOC_STEM}.md"));
    let off = dir.join(format!("{BOARD_DOC_STEM}.md.off"));
    if on.exists() || off.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(off, BOARD_SEED_MD)
}

/// Live tasks on one board. Enough for any plan two agents can carry, and a
/// bound on what `task-list` prints.
const MAX_TASKS: usize = 100;

/// What a change may alter. Fields an action has no use for are ignored.
#[derive(Debug, Default, Clone)]
pub struct Fields {
    pub subject:      Option<String>,
    pub description:  Option<String>,
    pub blocked_by:   Option<Vec<u32>>,
    pub write_scopes: Option<Vec<String>>,
    pub owner:        Option<String>,
}

/// Who asks.
#[derive(Debug, Clone)]
pub struct Caller {
    pub name:    String,
    /// Every name a task may be assigned to.
    pub members: Vec<String>,
    /// The caller made a successful tool call since it claimed the task.
    pub worked:  bool,
    pub now_ms:  i64,
}

/// Whether nothing holds `task` back.
pub fn ready(task: &TeamTask, tasks: &[TeamTask]) -> bool {
    task.status == TaskStatus::Pending && open_blockers(task, tasks).is_empty()
}

fn open_blockers(task: &TeamTask, tasks: &[TeamTask]) -> Vec<u32> {
    task.blocked_by
        .iter()
        .copied()
        .filter(|id| {
            tasks.iter().any(|t| t.id == *id && t.status != TaskStatus::Completed)
        })
        .collect()
}

fn find(tasks: &[TeamTask], id: u32) -> Result<&TeamTask, String> {
    tasks.iter().find(|t| t.id == id).ok_or_else(|| format!("no task {id} on the board"))
}

/// The blocker list of `id`, checked: every entry exists, none is the task
/// itself, and following them never leads back to it.
fn checked_blockers(tasks: &[TeamTask], id: u32, wanted: Vec<u32>) -> Result<Vec<u32>, String> {
    let mut out: Vec<u32> = Vec::new();
    for b in wanted {
        if b == id {
            return Err(format!("task {id} cannot wait for itself"));
        }
        find(tasks, b)?;
        if !out.contains(&b) {
            out.push(b);
        }
    }
    let mut queue = out.clone();
    let mut seen = Vec::new();
    while let Some(at) = queue.pop() {
        if at == id {
            return Err(format!("that would make task {id} wait for itself through its blockers"));
        }
        if !seen.contains(&at) {
            seen.push(at);
            queue.extend(tasks.iter().filter(|t| t.id == at).flat_map(|t| t.blocked_by.clone()));
        }
    }
    Ok(out)
}

fn checked_scopes(scopes: Vec<String>) -> Result<Vec<String>, String> {
    for s in &scopes {
        let p = std::path::Path::new(s);
        let outside = p.is_absolute()
            || s.starts_with(['/', '\\'])
            || p.components().any(|c| matches!(c, std::path::Component::ParentDir));
        if outside {
            return Err(format!("write scope `{s}` must be relative to the workspace, without `..`"));
        }
    }
    Ok(scopes)
}

fn nonempty(field: &str, value: Option<String>) -> Result<Option<String>, String> {
    match value.map(|v| v.trim().to_string()) {
        Some(v) if v.is_empty() => Err(format!("`{field}` is empty")),
        v => Ok(v),
    }
}

pub fn create(tasks: &[TeamTask], next_id: u32, fields: Fields) -> Result<TeamTask, String> {
    if tasks.len() >= MAX_TASKS {
        return Err(format!("the board is full ({MAX_TASKS} tasks) — delete finished ones first"));
    }
    let subject = nonempty("subject", fields.subject)?.ok_or("`subject` is required")?;
    let description =
        nonempty("description", fields.description)?.ok_or("`description` is required")?;
    Ok(TeamTask {
        id: next_id,
        revision: 1,
        subject,
        description,
        status: TaskStatus::Pending,
        owner: None,
        blocked_by: checked_blockers(tasks, next_id, fields.blocked_by.unwrap_or_default())?,
        write_scopes: checked_scopes(fields.write_scopes.unwrap_or_default())?,
        claimed_at: None,
        unverified: false,
    })
}

/// Apply one action, returning the task as it is afterwards.
pub fn update(
    tasks: &[TeamTask],
    id: u32,
    revision: u32,
    action: &str,
    fields: Fields,
    caller: &Caller,
) -> Result<TeamTask, String> {
    let task = find(tasks, id)?;
    if task.revision != revision {
        return Err(format!(
            "task {id} is at revision {}, not {revision} — it changed since you read it:\n{}",
            task.revision,
            line(task, tasks)
        ));
    }
    let lead = caller.name == LEAD;
    let mine = task.owner.as_deref() == Some(caller.name.as_str());
    let owned_by = |t: &TeamTask| t.owner.clone().unwrap_or_else(|| "nobody".into());
    // The owner decides about its task; the root about any.
    let may = || {
        if mine || lead {
            Ok(())
        } else {
            Err(format!("task {id} belongs to {}", owned_by(task)))
        }
    };
    let mut next = task.clone();
    next.revision += 1;
    match action.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "claim" => {
            let blockers = open_blockers(task, tasks);
            if !blockers.is_empty() {
                let list: Vec<String> = blockers.iter().map(u32::to_string).collect();
                return Err(format!("task {id} still waits for task(s) {}", list.join(", ")));
            }
            match (task.status, &task.owner) {
                (TaskStatus::Completed, _) => return Err(format!("task {id} is already completed")),
                (_, Some(owner)) if *owner != caller.name => {
                    return Err(format!("task {id} belongs to {owner}"))
                }
                _ => {}
            }
            next.owner = Some(caller.name.clone());
            next.status = TaskStatus::InProgress;
            next.claimed_at = Some(caller.now_ms);
        }
        "release" => {
            may()?;
            if task.status == TaskStatus::Completed {
                return Err(format!("task {id} is completed — reopen it instead"));
            }
            next.owner = None;
            next.status = TaskStatus::Pending;
            next.claimed_at = None;
        }
        "edit" => {
            if task.owner.is_some() {
                may()?;
            }
            let (subject, description) =
                (nonempty("subject", fields.subject)?, nonempty("description", fields.description)?);
            if subject.is_none() && description.is_none() && fields.write_scopes.is_none() {
                return Err("edit needs `subject`, `description` or `write_scopes`".into());
            }
            next.subject = subject.unwrap_or(next.subject);
            next.description = description.unwrap_or(next.description);
            if let Some(scopes) = fields.write_scopes {
                next.write_scopes = checked_scopes(scopes)?;
            }
        }
        "set_dependencies" => {
            if task.owner.is_some() {
                may()?;
            }
            let wanted = fields.blocked_by.ok_or("set_dependencies needs `blocked_by`")?;
            next.blocked_by = checked_blockers(tasks, id, wanted)?;
        }
        "complete" => {
            if task.status != TaskStatus::InProgress {
                return Err(format!("task {id} is not in progress — claim it first"));
            }
            may()?;
            next.status = TaskStatus::Completed;
            next.unverified = !caller.worked;
        }
        "reopen" => {
            if task.status != TaskStatus::Completed {
                return Err(format!("task {id} is not completed"));
            }
            next.status = TaskStatus::Pending;
            next.owner = None;
            next.claimed_at = None;
            next.unverified = false;
        }
        "reassign" => {
            if !lead {
                return Err(format!("only {LEAD} may reassign a task"));
            }
            if task.status == TaskStatus::Completed {
                return Err(format!("task {id} is completed — reopen it instead"));
            }
            let owner = fields.owner.map(|o| o.trim().to_string()).filter(|o| !o.is_empty());
            if let Some(o) = &owner {
                if !caller.members.contains(o) {
                    return Err(format!("no agent `{o}` — there is {}", caller.members.join(", ")));
                }
            }
            next.status = TaskStatus::Pending;
            next.owner = owner;
            next.claimed_at = None;
        }
        "delete" => {
            may()?;
            if let Some(t) = tasks.iter().find(|t| t.blocked_by.contains(&id)) {
                return Err(format!("task {} waits for task {id} — change that first", t.id));
            }
            next.status = TaskStatus::Deleted;
        }
        other => {
            return Err(format!(
                "unknown action `{other}` — use claim, release, edit, set_dependencies, \
                 complete, reopen, reassign or delete"
            ))
        }
    }
    Ok(next)
}

/// Tasks in progress whose write scopes touch this one's. Advice, not a
/// lock: everyone works in the same folder.
fn overlaps(task: &TeamTask, tasks: &[TeamTask]) -> Vec<u32> {
    let norm = |s: &str| s.replace('\\', "/").trim_matches('/').to_ascii_lowercase();
    let touches = |a: &str, b: &str| {
        let (a, b) = (norm(a), norm(b));
        a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
    };
    tasks
        .iter()
        .filter(|t| t.id != task.id && t.status == TaskStatus::InProgress)
        .filter(|t| t.write_scopes.iter().any(|a| task.write_scopes.iter().any(|b| touches(a, b))))
        .map(|t| t.id)
        .collect()
}

/// One task on one line, as every tool prints it.
pub fn line(task: &TeamTask, tasks: &[TeamTask]) -> String {
    let ids = |v: &[u32]| v.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
    let state = match task.status {
        TaskStatus::Pending if ready(task, tasks) => "ready".to_string(),
        TaskStatus::Pending => format!("waits for {}", ids(&open_blockers(task, tasks))),
        s => s.label().to_string(),
    };
    let mut out = format!("{} [{state}] {}", task.id, task.subject);
    if let Some(owner) = &task.owner {
        out.push_str(&format!(" · {owner}"));
    }
    out.push_str(&format!(" · revision {}", task.revision));
    if task.unverified {
        out.push_str(" · UNVERIFIED: no successful tool call backs its completion");
    }
    let clash = overlaps(task, tasks);
    if !clash.is_empty() && task.status != TaskStatus::Completed {
        out.push_str(&format!(" · writes where task(s) {} also write", ids(&clash)));
    }
    out
}

fn full(task: &TeamTask, tasks: &[TeamTask]) -> String {
    let mut out = line(task, tasks);
    if !task.blocked_by.is_empty() {
        let ids: Vec<String> = task.blocked_by.iter().map(u32::to_string).collect();
        out.push_str(&format!("\nblocked by: {}", ids.join(", ")));
    }
    if !task.write_scopes.is_empty() {
        out.push_str(&format!("\nwrite scopes: {}", task.write_scopes.join(", ")));
    }
    out.push_str(&format!("\n\n{}", task.description));
    out
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// Which of the four.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BoardTool {
    Create,
    List,
    Get,
    Update,
}

impl BoardTool {
    pub const ALL: [BoardTool; 4] =
        [BoardTool::Create, BoardTool::List, BoardTool::Get, BoardTool::Update];
}

fn text(args: &Value, key: &str) -> Option<String> {
    match args.get(key)? {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Null => None,
        v => Some(v.to_string()),
    }
}

fn number(args: &Value, key: &str) -> Result<u32, String> {
    let raw = text(args, key).ok_or_else(|| format!("`{key}` is required"))?;
    raw.trim_start_matches('#').parse().map_err(|_| format!("`{key}` must be a number, not `{raw}`"))
}

/// A list written as JSON, or with commas.
fn list(args: &Value, key: &str) -> Option<Vec<String>> {
    let value = args.get(key).filter(|v| !v.is_null())?;
    if let Some(items) = crate::control::array_arg(value) {
        return Some(
            items.iter().map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).collect(),
        );
    }
    let raw = value.as_str()?;
    Some(raw.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
}

fn fields(args: &Value) -> Result<Fields, String> {
    let blocked_by = list(args, "blocked_by")
        .map(|ids| {
            ids.iter()
                .map(|s| {
                    s.trim_start_matches('#').parse().map_err(|_| format!("`{s}` is not a task id"))
                })
                .collect::<Result<Vec<u32>, String>>()
        })
        .transpose()?;
    Ok(Fields {
        subject: text(args, "subject"),
        description: text(args, "description"),
        blocked_by,
        write_scopes: list(args, "write_scopes"),
        owner: text(args, "owner"),
    })
}

impl BoardTool {
    async fn call(
        self,
        args: &Value,
        sink: Arc<dyn ChildSessions>,
        root: u64,
        agent: &str,
    ) -> Result<String, String> {
        match self {
            BoardTool::List => {
                let tasks = sink.board(root).await;
                let (status, owner) = (text(args, "status"), text(args, "owner"));
                let only_ready = crate::control::flag_arg(args.get("ready"));
                let shown: Vec<String> = tasks
                    .iter()
                    .filter(|t| status.as_deref().is_none_or(|s| t.status.label() == s.replace('-', "_")))
                    .filter(|t| owner.is_none() || t.owner == owner)
                    .filter(|t| !only_ready || ready(t, &tasks))
                    .map(|t| line(t, &tasks))
                    .collect();
                Ok(match (tasks.is_empty(), shown.is_empty()) {
                    (true, _) => "The board is empty.".into(),
                    (_, true) => format!("None of the {} task(s) match.", tasks.len()),
                    _ => shown.join("\n"),
                })
            }
            BoardTool::Get => {
                let tasks = sink.board(root).await;
                Ok(full(find(&tasks, number(args, "task_id")?)?, &tasks))
            }
            BoardTool::Create => {
                let fields = fields(args)?;
                sink.change_board(
                    root,
                    agent,
                    None,
                    Box::new(move |tasks, next_id, _| create(tasks, next_id, fields)),
                )
                .await
                .map(|(task, tasks)| line(&task, &tasks))
            }
            BoardTool::Update => {
                let (id, revision) = (number(args, "task_id")?, number(args, "revision")?);
                let action = text(args, "action").ok_or("`action` is required")?;
                let fields = fields(args)?;
                sink.change_board(
                    root,
                    agent,
                    Some(id),
                    Box::new(move |tasks, _, caller| {
                        update(tasks, id, revision, &action, fields, caller)
                    }),
                )
                .await
                .map(|(task, tasks)| line(&task, &tasks))
            }
        }
    }
}

#[async_trait]
impl Skill for BoardTool {
    fn name(&self) -> &str {
        match self {
            BoardTool::Create => TASK_CREATE_NAME,
            BoardTool::List => TASK_LIST_NAME,
            BoardTool::Get => TASK_GET_NAME,
            BoardTool::Update => TASK_UPDATE_NAME,
        }
    }

    fn description(&self) -> &str {
        match self {
            BoardTool::Create => {
                "Add an unowned task to the board you share with your agents. `blocked_by` takes \
                 task ids, `write_scopes` the paths it will change."
            }
            BoardTool::List => {
                "List the shared tasks: state, owner and revision. Filter with `status` (pending, \
                 in_progress, completed), `owner` or `ready=true`."
            }
            BoardTool::Get => "Read one shared task in full before you start or change it.",
            BoardTool::Update => {
                "Change a shared task at the revision you last read. Actions: claim, release, \
                 edit, set_dependencies, complete, reopen, reassign, delete. Claim a ready task, \
                 do the work, then complete it."
            }
        }
    }

    fn positional_args(&self) -> Vec<String> {
        let names: &[&str] = match self {
            BoardTool::Create => &["subject", "description"],
            BoardTool::List => &[],
            BoardTool::Get => &["task_id"],
            BoardTool::Update => &["task_id", "revision", "action"],
        };
        names.iter().map(|s| s.to_string()).collect()
    }

    fn optional_args(&self) -> Vec<String> {
        let names: &[&str] = match self {
            BoardTool::Create => &["blocked_by", "write_scopes"],
            BoardTool::List => &["status", "owner", "ready"],
            BoardTool::Get => &[],
            BoardTool::Update => &["subject", "description", "blocked_by", "write_scopes", "owner"],
        };
        names.iter().map(|s| s.to_string()).collect()
    }

    fn prompt_guidance(&self) -> Option<&'static str> {
        (*self == BoardTool::Create).then_some(
            "You and the agents you start share one folder and one task board. Split write work \
             into tasks with separate write scopes, and order what depends on each other with \
             blocked_by. Changing a task starts nobody: use send-message when an agent has to act \
             on it. Wait for the tasks you need before the final answer.",
        )
    }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let Some((sink, root)) = ctx.sub.children.clone().zip(ctx.sub.session_id) else {
            return SkillOutcome { ok: false, summary: "there is no board outside a session".into() };
        };
        let agent = ctx.sub.agent.as_deref().unwrap_or(LEAD).to_string();
        match self.call(&args, sink, root, &agent).await {
            Ok(summary) => SkillOutcome { ok: true, summary },
            Err(summary) => SkillOutcome { ok: false, summary },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(name: &str, worked: bool) -> Caller {
        Caller {
            name: name.into(),
            members: vec![LEAD.into(), "scout".into(), "smith".into()],
            worked,
            now_ms: 50,
        }
    }

    fn task(tasks: &[TeamTask], subject: &str, blocked_by: &[u32]) -> TeamTask {
        let fields = Fields {
            subject: Some(subject.into()),
            description: Some("do it".into()),
            blocked_by: Some(blocked_by.to_vec()),
            ..Default::default()
        };
        create(tasks, tasks.len() as u32 + 1, fields).unwrap()
    }

    fn act(tasks: &mut [TeamTask], id: u32, action: &str, by: &Caller) -> Result<(), String> {
        let at = tasks.iter().position(|t| t.id == id).unwrap();
        let revision = tasks[at].revision;
        tasks[at] = update(tasks, id, revision, action, Fields::default(), by)?;
        Ok(())
    }

    #[test]
    fn a_task_is_claimed_once_worked_and_completed() {
        let mut tasks = vec![task(&[], "first", &[])];
        tasks.push(task(&tasks, "second", &[1]));
        assert!(line(&tasks[1], &tasks).contains("waits for 1"));
        assert!(act(&mut tasks, 2, "claim", &who("scout", false)).unwrap_err().contains("waits for"));

        let stale = tasks[0].revision;
        act(&mut tasks, 1, "claim", &who("scout", false)).unwrap();
        let late = update(&tasks, 1, stale, "claim", Fields::default(), &who("smith", false));
        assert!(late.unwrap_err().contains("changed since you read it"));
        assert!(act(&mut tasks, 1, "complete", &who("smith", true)).unwrap_err().contains("scout"));
        act(&mut tasks, 1, "complete", &who("scout", true)).unwrap();
        assert!(!tasks[0].unverified);
        assert!(ready(&tasks[1], &tasks), "its blocker is done");

        act(&mut tasks, 2, "claim", &who("smith", false)).unwrap();
        act(&mut tasks, 2, "complete", &who("smith", false)).unwrap();
        assert!(line(&tasks[1], &tasks).contains("UNVERIFIED"));
    }

    #[test]
    fn dependencies_never_form_a_circle() {
        let mut tasks = vec![task(&[], "a", &[])];
        tasks.push(task(&tasks, "b", &[1]));
        tasks.push(task(&tasks, "c", &[2]));
        let wait_for = |ids: &[u32]| Fields { blocked_by: Some(ids.to_vec()), ..Default::default() };
        let circle = update(&tasks, 1, 1, "set_dependencies", wait_for(&[3]), &who(LEAD, false));
        assert!(circle.unwrap_err().contains("through its blockers"));
        assert!(update(&tasks, 1, 1, "set_dependencies", wait_for(&[1]), &who(LEAD, false)).is_err());
        assert!(update(&tasks, 1, 1, "set_dependencies", wait_for(&[9]), &who(LEAD, false)).is_err());
        assert!(act(&mut tasks, 1, "delete", &who(LEAD, false)).unwrap_err().contains("task 2 waits"));
    }

    #[test]
    fn only_the_lead_hands_a_task_to_somebody() {
        let tasks = vec![task(&[], "a", &[])];
        let to = |name: &str| Fields { owner: Some(name.into()), ..Default::default() };
        assert!(update(&tasks, 1, 1, "reassign", to("smith"), &who("scout", false)).is_err());
        assert!(update(&tasks, 1, 1, "reassign", to("ghost"), &who(LEAD, false)).is_err());
        let given = update(&tasks, 1, 1, "reassign", to("smith"), &who(LEAD, false)).unwrap();
        assert_eq!((given.owner.as_deref(), given.status), (Some("smith"), TaskStatus::Pending));
        // Handed to smith, so smith can claim it and scout cannot.
        let tasks = vec![given];
        assert!(update(&tasks, 1, 2, "claim", Fields::default(), &who("scout", false)).is_err());
        assert!(update(&tasks, 1, 2, "claim", Fields::default(), &who("smith", false)).is_ok());
    }

    #[test]
    fn overlapping_write_scopes_are_pointed_out_and_outside_paths_refused() {
        let scoped = |tasks: &[TeamTask], scope: &str| {
            create(tasks, tasks.len() as u32 + 1, Fields {
                subject: Some("s".into()),
                description: Some("d".into()),
                write_scopes: Some(vec![scope.into()]),
                ..Default::default()
            })
        };
        let mut tasks = vec![scoped(&[], "src/ui").unwrap()];
        act(&mut tasks, 1, "claim", &who("scout", false)).unwrap();
        tasks.push(scoped(&tasks, "src\\ui\\row.rs").unwrap());
        tasks.push(scoped(&tasks, "src/uinput").unwrap());
        assert!(line(&tasks[1], &tasks).contains("writes where task(s) 1"));
        assert!(!line(&tasks[2], &tasks).contains("writes where"));
        for bad in ["../x", "C:\\x", "/etc"] {
            assert!(scoped(&[], bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn lists_are_read_as_json_or_with_commas() {
        let read = |v: Value| fields(&serde_json::json!({ "blocked_by": v })).map(|f| f.blocked_by);
        assert_eq!(read("1, #2".into()).unwrap(), Some(vec![1, 2]));
        assert_eq!(read(serde_json::json!([1, 2])).unwrap(), Some(vec![1, 2]));
        assert_eq!(read("[\"1\"]".into()).unwrap(), Some(vec![1]));
        assert_eq!(read("".into()).unwrap(), Some(vec![]));
        assert!(read("one".into()).is_err());
    }
}
