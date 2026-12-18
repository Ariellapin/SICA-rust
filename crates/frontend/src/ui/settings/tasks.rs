//! Settings › Scheduled tasks (dsh port plan, Wave 5): every task, what it
//! sends and where, with pause, resume, run now and delete. Making one is
//! the agent's job, at the person's request.

use protocol::{Request, ScheduledTask, TaskAction, TaskStatus};

use crate::app::App;
use crate::supervisor::UiCommand;
use crate::ui::kit::{self, Level, Weight};

use super::section;

pub fn draw(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    section(ui, "Scheduled tasks");
    ui.add(
        egui::Label::new(kit::txt(
            "A task sends its message on a schedule, to one session or to a new one. It runs \
             only while the app is open with a model connected; if its time passed while the app \
             was closed, the latest missed run goes out once. A busy session is waited for.",
            12.0,
            Weight::Regular,
            kit::col(t.alias.label[2]),
        ))
        .wrap(),
    );
    ui.add_space(10.0);

    let mut tasks = app.scheduled_tasks.clone();
    if tasks.is_empty() {
        let on = sica_core::paths::skills_dir()
            .join(format!("{}.md", agents::tasks::TASKS_DOC_STEM))
            .exists();
        kit::footnote(
            ui,
            if on {
                "No tasks yet. Ask for one in a session, for example: every weekday at 9, in a \
                 new session, summarise yesterday's commits."
            } else {
                "No tasks yet. Turn on scheduled-tasks under Integrations, then ask for one in a \
                 session."
            },
        );
        return;
    }
    tasks.sort_by_key(|t| (t.status, t.next_at, t.id));
    let mut asked: Option<(u64, u64, TaskAction)> = None;
    let mut open = None;
    for task in &tasks {
        let sure = app.task_to_delete == Some(task.id);
        match card(ui, task, sure, app.be_state.running) {
            Some(Click::Act(TaskAction::Delete)) if !sure => app.task_to_delete = Some(task.id),
            Some(Click::Act(a)) => {
                app.task_to_delete = None;
                asked = Some((task.id, task.rev, a));
            }
            Some(Click::Keep) => app.task_to_delete = None,
            Some(Click::Open(id)) => open = Some(id),
            None => {}
        }
        kit::hairline(ui, Level::L2);
    }
    if let Some((id, rev, action)) = asked {
        app.send(UiCommand::SendRequest(Request::ScheduledTaskAction { id, rev, action }));
    }
    if let Some(id) = open {
        app.switch_session(id);
        app.settings_open = false;
    }
}

enum Click {
    Act(TaskAction),
    /// Not deleted after all.
    Keep,
    Open(u64),
}

fn card(ui: &mut egui::Ui, task: &ScheduledTask, sure: bool, live: bool) -> Option<Click> {
    let t = kit::theme(ui);
    let now = chrono::Utc::now().timestamp();
    let mut click = None;
    let waiting = task.run_now || task.next_at.is_some_and(|at| at <= now);
    let (state, fill, fg) = match task.status {
        _ if waiting => ("Waiting", t.alias.business_tertiary, t.alias.business),
        TaskStatus::Active => ("Active", t.alias.business_tertiary, t.alias.business),
        TaskStatus::Paused => ("Paused", t.alias.bg_layer[2], t.alias.label[1]),
        TaskStatus::Ended => ("Ended", t.alias.bg_layer[2], t.alias.label[2]),
    };
    let line = |ui: &mut egui::Ui, text: &str, color| {
        ui.add(egui::Label::new(kit::txt(text, 12.0, Weight::Regular, color)).wrap())
    };
    ui.add_space(14.0);
    ui.horizontal(|ui| {
        kit::label(ui, kit::txt(&task.title, 14.0, Weight::Medium, kit::col(t.alias.label[0])));
        ui.add_space(6.0);
        kit::tinted_pill(ui, state, kit::col(fill), kit::col(fg), 11.0);
    });
    line(
        ui,
        &format!(
            "{} · to {}",
            agents::tasks::describe_rule(&task.rrule),
            agents::tasks::describe_target(&task.target)
        ),
        kit::col(t.alias.label[1]),
    );
    line(ui, &kit::one_line(&task.prompt, 160), kit::col(t.alias.label[2]))
        .on_hover_text(&task.prompt);
    let mut when = Vec::new();
    if let Some(at) = task.next_at {
        let at = agents::tasks::local_time(at);
        when.push(if waiting { format!("Due {at}") } else { format!("Next {at}") });
    }
    if let Some(d) = &task.last {
        when.push(format!("Last sent {}", agents::tasks::local_time(d.delivered_at)));
    }
    if !when.is_empty() {
        line(ui, &when.join(" · "), kit::col(t.alias.label[2]));
    }
    if let Some(p) = &task.problem {
        line(ui, &format!("Paused: {p}"), kit::col(t.alias.warn_label));
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let mut button = |ui: &mut egui::Ui, text: &str, on: bool, then: Click| {
            if kit::button_enabled(ui, text, kit::Variant::Outline, kit::Size::Sm, on).clicked() {
                click = Some(then);
            }
        };
        if sure {
            button(ui, "Delete this task", live, Click::Act(TaskAction::Delete));
            button(ui, "Keep it", true, Click::Keep);
            return;
        }
        match task.status {
            TaskStatus::Active => button(ui, "Pause", live, Click::Act(TaskAction::Pause)),
            TaskStatus::Paused => button(ui, "Resume", live, Click::Act(TaskAction::Resume)),
            TaskStatus::Ended => {}
        }
        button(ui, "Run now", live && !task.run_now, Click::Act(TaskAction::RunNow));
        if let Some(d) = &task.last {
            button(ui, "Open session", true, Click::Open(d.session_id));
        }
        button(ui, "Delete", live, Click::Act(TaskAction::Delete));
    });
    ui.add_space(12.0);
    click
}
