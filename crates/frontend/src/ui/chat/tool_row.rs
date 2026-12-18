//! Tool calls as **rows, not cards** (§3.4).
//!
//! `[16 px icon] 6 [title 13] 8 [2×2 dot] 8 [summary, ellipsized] [suffix]`,
//! one `kit::disclosure_row` each. A running row carries the 2.6 s sweep; a
//! failed one swaps its leading icon for a red state dot and its summary for
//! the failure's first line. Children (`parent_id`) are drawn recursively in
//! a 22 px-indented column behind a 0.5 px guide line — parallel calls get no
//! grouping chrome at all, exactly like dsh: they are consecutive siblings.
//!
//! The expanded body picks the first renderer that fits: a **diff block** for
//! `edit-file` / `write-file` / `apply-patch` (their arguments are literal,
//! so the change is the arguments), a **terminal block** for shells (the
//! `exit=… --- stdout --- …` framing `builtins::run_shell` writes), a **read
//! block** for line-numbered file reads, a **search block** for glob/grep,
//! otherwise the generic **IN/OUT card**.
//!
//! Bodies render `ToolChip::output` — the tool's own text as the model
//! received it — not `summary`, which for a large result is the expectation
//! summariser's paraphrase. When the two differ the paraphrase is shown under
//! the body, because that is what actually entered the context.

use egui::{Sense, Vec2};

use crate::app::{App, ToolChip};
use crate::ui::icons::Icon;
use crate::ui::kit::{self, DotState, Leading, Level, Weight};

/// Row title per variant, mirroring dsh's `tool-call-model.ts`.
pub fn title_of(skill: &str) -> &'static str {
    match skill {
        "glob" | "grep" => "Search",
        "read-file" => "Read",
        "run-cli" => "Bash",
        "run-pwsh" => "Pwsh",
        "write-file" => "Write",
        "edit-file" | "apply-patch" => "Edit",
        "skill-creator" | "model-eval" => "Code",
        "subagent" | "subagent-fork" | "ralph" | "agent-team" | "workflow" => "Delegate",
        "todo-write" => "To-dos",
        "ask-user" => "Ask",
        "exit-plan-mode" => "Plan review",
        _ => "Tool call",
    }
}

/// Draw every top-level chip of a turn, recursing into children.
pub fn draw(app: &mut App, ui: &mut egui::Ui, turn_idx: usize) {
    let chips = app.chat.turns[turn_idx].tool_chips.clone();
    if chips.is_empty() {
        return;
    }
    let roots: Vec<usize> = (0..chips.len())
        .filter(|&i| {
            chips[i].parent_id.is_none()
                || !chips.iter().any(|c| Some(c.id) == chips[i].parent_id)
        })
        .collect();
    for i in roots {
        draw_one(app, ui, turn_idx, &chips, i, 0);
    }
}

fn draw_one(
    app: &mut App,
    ui: &mut egui::Ui,
    turn_idx: usize,
    chips: &[ToolChip],
    idx: usize,
    depth: u8,
) {
    let chip = &chips[idx];
    let t = app.theme;
    let state = state_of(chip, app.chat.interrupt_requested);
    // A delegate's report that no successful tool call backed (UI §6.10):
    // the harness marks it `UNVERIFIED`, which dsh has no equivalent of, so
    // the row carries an amber dot and says so instead of reading as a
    // plain success.
    let unverified = state == ToolState::Ok
        && matches!(chip.name.as_str(), "subagent" | "subagent-fork" | "ralph" | "agent-team")
        && (chip.output.contains("UNVERIFIED") || chip.summary.contains("UNVERIFIED"));
    let leading = match state {
        ToolState::Error => Leading::Dot(DotState::Error),
        ToolState::Stopped => Leading::Dot(DotState::Warning),
        _ if unverified => Leading::Dot(DotState::Warning),
        _ => Leading::Icon(Icon::for_skill(&chip.name)),
    };
    let summary = if unverified {
        "unverified — no successful tool call backed this report".to_string()
    } else {
        summary_of(chip, state)
    };
    let title = title_of(&chip.name);
    // A diff is long and its count says the gist, so it opens only on a
    // click, whatever the mode.
    let expanded = chip
        .expanded
        .unwrap_or(chip.finished && app.work_details.bodies_open() && !shows_diff(chip));
    // Edit rows carry `+A -R` in mono, like dsh's `.diffStat`; a command
    // that failed carries its exit code.
    let suffix: Vec<(String, egui::Color32)> = if let Some(code) = failed_exit(chip) {
        vec![(format!("exit {code}"), kit::col(t.alias.error))]
    } else if let Some((added, removed)) = diff_stat(chip) {
        vec![
            (format!("+{added}"), kit::col(t.alias.lines_added)),
            (format!("-{removed}"), kit::col(t.alias.lines_removed)),
        ]
    } else {
        Vec::new()
    };
    let suffix: Vec<_> = suffix.iter().map(|(s, ink)| (s.as_str(), *ink)).collect();

    let out = kit::disclosure_row(
        ui,
        leading,
        title,
        &summary,
        expanded,
        state == ToolState::Running,
        &suffix,
    );
    let resp = out.response.on_hover_text(hover_of(chip));
    // Asked first: finding the file parses the call's whole arguments.
    if resp.secondary_clicked() {
        if let Some(path) = file_of(chip) {
            let full = app.session_workspace().1.join(path);
            super::file_menu::on_secondary(app, &resp, full, true);
        }
    }
    if out.clicked || resp.clicked() {
        if let Some(c) = app.chat.turns[turn_idx]
            .tool_chips
            .iter_mut()
            .find(|c| c.id == chip.id)
        {
            c.expanded = Some(!expanded);
        }
    }

    if expanded {
        // The body is a sibling of the row, so clicks inside it never toggle.
        let chip = chip.clone();
        // The run this row is, when it is one (§6.11). Keyed by the
        // durable `ToolCall` seq, which is what the backend stamps on
        // every row of the run. A nested row has seq 0, and so do the
        // rows of a run no logged call owns (logs written before
        // `ToolSubAgent::run_seq`) — which is no reason to pair them.
        let run = (chip.log_seq != 0)
            .then(|| app.runs.get(&chip.log_seq).cloned())
            .flatten();
        let mut action = None;
        // The agent this call started, whose conversation is a session of
        // its own (port plan 4.1).
        let agent = (chip.log_seq != 0)
            .then(|| {
                app.chat.sessions.iter().find_map(|s| {
                    let c = s.child_of.as_ref()?;
                    (c.session_id == app.chat.session_id && c.call_seq == chip.log_seq)
                        .then(|| (s.id, c.name.clone()))
                })
            })
            .flatten();
        let mut open_agent = None;
        indented(ui, 22.0, &t, |ui| {
            body(ui, &chip, state, run.as_ref());
            if let Some(job) = job_of(&chip) {
                job_tail(app, ui, job);
            }
            if let Some((id, name)) = &agent {
                let label = format!("Open {name}");
                if kit::button(ui, &label, kit::Variant::Outline, kit::Size::Sm)
                    .on_hover_text("The agent's own conversation")
                    .clicked()
                {
                    open_agent = Some(*id);
                }
            }
            action = row_actions(ui, &chip, &t);
        });
        if let Some(id) = open_agent {
            app.switch_session(id);
        }
        match action {
            Some(RowAction::Inspect(seq)) => app.inspect_event(seq),
            Some(RowAction::Details) => {
                app.details_call = Some(chip.id);
                app.trajectory.selected = None;
                if app.layout.details_w <= 0.0 {
                    app.layout.details_w = sica_core::theme::tokens::DETAILS_DEFAULT;
                }
            }
            None => {}
        }
    }

    // Children: 22 px indent + a guide line, recursive.
    let kids: Vec<usize> = (0..chips.len())
        .filter(|&j| chips[j].parent_id == Some(chip.id))
        .collect();
    if !kids.is_empty() && depth < 4 {
        indented(ui, 22.0, &t, |ui| {
            let mut rest = &kids[..];
            while let Some(&first) = rest.first() {
                let n = alike(chips, rest);
                if n > 1 {
                    draw_alike(app, ui, turn_idx, chips, &rest[..n], depth + 1);
                } else {
                    draw_one(app, ui, turn_idx, chips, first, depth + 1);
                }
                rest = &rest[n.max(1)..];
            }
        });
    }
}

/// What a row of its kind is called; a tool without a title of its own goes
/// by its name.
fn kind_name(skill: &str) -> &str {
    match title_of(skill) {
        "Tool call" => skill,
        title => title,
    }
}

/// How many of the leading `rows` are finished, successful calls of one
/// kind. An agent's twenty reads are one fact until someone asks.
fn alike(chips: &[ToolChip], rows: &[usize]) -> usize {
    let Some(first) = rows.first().map(|&i| &chips[i]) else { return 0 };
    rows.iter()
        .map(|&i| &chips[i])
        .take_while(|c| c.finished && c.ok && kind_name(&c.name) == kind_name(&first.name))
        .count()
}

/// `Read ×3 · a.rs, b.rs, c.rs`, opening into the rows themselves.
fn draw_alike(
    app: &mut App,
    ui: &mut egui::Ui,
    turn_idx: usize,
    chips: &[ToolChip],
    rows: &[usize],
    depth: u8,
) {
    let first = &chips[rows[0]];
    let id = egui::Id::new(("alike", app.chat.session_id, turn_idx, first.id));
    let open = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(id))
        .unwrap_or(app.work_details.bodies_open());
    let names: Vec<String> =
        rows.iter().map(|&i| summary_of(&chips[i], ToolState::Ok)).collect();
    let out = kit::disclosure_row(
        ui,
        Leading::Icon(Icon::for_skill(&first.name)),
        &format!("{} ×{}", kind_name(&first.name), rows.len()),
        &kit::one_line(&names.join(", "), 200),
        open,
        false,
        &[],
    );
    if out.clicked {
        ui.ctx().data_mut(|d| d.insert_temp(id, !open));
    }
    if open {
        for &i in rows {
            draw_one(app, ui, turn_idx, chips, i, depth);
        }
    }
}

/// `Read src/main.rs` — a call in a few words, for the header its row is
/// folded behind.
pub fn headline(chip: &ToolChip, stopping: bool) -> String {
    let summary = summary_of(chip, state_of(chip, stopping));
    format!("{} {}", kind_name(&chip.name), kit::one_line(&summary, 60))
}

/// The tool's own text, or the outcome where that is all there is.
fn result_of(chip: &ToolChip) -> &str {
    if chip.output.is_empty() { &chip.summary } else { &chip.output }
}

/// The exit code of a command that failed.
fn failed_exit(chip: &ToolChip) -> Option<i32> {
    if !chip.finished || !matches!(chip.name.as_str(), "run-cli" | "run-pwsh") {
        return None;
    }
    shell_head(result_of(chip)).map(|(exit, _)| exit).filter(|code| *code != 0)
}

/// The file a call was about, as the model named it.
fn file_of(chip: &ToolChip) -> Option<String> {
    if !matches!(chip.name.as_str(), "read-file" | "write-file" | "edit-file") {
        return None;
    }
    let path = args_of(chip).get("path")?.as_str()?.trim().to_string();
    (!path.is_empty()).then_some(path)
}

/// The job a command became: it was started in the background, or it outran
/// its time limit and went on there. Both results name it in backticks.
fn job_of(chip: &ToolChip) -> Option<&str> {
    if !chip.finished || !chip.ok || !matches!(chip.name.as_str(), "run-cli" | "run-pwsh") {
        return None;
    }
    agents::jobs::job_id_in(result_of(chip))
}

/// What a job printed last, read again every second while it runs (port
/// plan 6.6). Reading it here takes nothing from the model.
fn job_tail(app: &mut App, ui: &mut egui::Ui, id: &str) {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(1);
    let session_id = app.chat.session_id;
    let key = (session_id, id.to_string());
    let due = match app.job_tails.get(&key) {
        None => true,
        Some(tail) => tail.running && tail.asked_at.elapsed() >= EVERY,
    };
    if due && app.ipc_state.connected {
        app.job_tails
            .entry(key.clone())
            .and_modify(|tail| tail.asked_at = std::time::Instant::now())
            .or_insert_with(|| crate::app::JobTail {
                text: None,
                status: String::new(),
                running: true,
                asked_at: std::time::Instant::now(),
            });
        app.send(crate::supervisor::UiCommand::SendRequest(protocol::Request::JobTail {
            session_id,
            id: id.to_string(),
        }));
    }
    let Some(tail) = app.job_tails.get(&key) else { return };
    if tail.running {
        ui.ctx().request_repaint_after(EVERY);
    }
    let Some(text) = &tail.text else { return };
    if tail.status == "gone" {
        kit::footnote(ui, &format!("{id} belonged to an earlier run of the app; its output is gone."));
        return;
    }
    kit::footnote(ui, &format!("{id} · {}", tail.status));
    ui.add_space(2.0);
    job_card(ui, id, if text.trim().is_empty() { "No output yet" } else { text.trim_end() });
    ui.add_space(4.0);
}

/// A job's output, capped at 224 px and kept at its end, where a running
/// command writes.
fn job_card(ui: &mut egui::Ui, id: &str, text: &str) {
    let t = kit::theme(ui);
    egui::Frame::none()
        .fill(kit::col(t.alias.code_block))
        .stroke(egui::Stroke::new(
            sica_core::theme::tokens::HAIRLINE,
            Level::L1.color(&t),
        ))
        .rounding(egui::Rounding::same(sica_core::theme::tokens::RADIUS_CARD))
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::vertical()
                .id_source(ui.id().with(("job", id)))
                .max_height(224.0)
                .auto_shrink([false, true])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let text = kit::mono(text, t.terminal_px as f32, kit::col(t.alias.label[0]));
                    ui.add(egui::Label::new(text).wrap());
                });
        });
}

/// What `ask-user` asked and what the person said, from the call's own
/// arguments and result — so a reload shows it as well.
struct Answered {
    question: String,
    detail:   String,
    options:  Vec<String>,
    answer:   String,
}

impl Answered {
    fn of(chip: &ToolChip) -> Option<Self> {
        if chip.name != "ask-user" || !chip.finished || !chip.ok {
            return None;
        }
        let answer = result_of(chip).strip_prefix("User answered: ")?.trim().to_string();
        let args = args_of(chip);
        let text = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        Some(Self {
            question: text("question"),
            detail: text("detail"),
            options: args
                .get("options")
                .and_then(agents::control::array_arg)
                .unwrap_or_default()
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            answer,
        })
    }

    /// Several picks come back joined by `; `, as `control::joined_answer`
    /// wrote them.
    fn chose(&self, option: &str) -> bool {
        self.answer == option || self.answer.split("; ").any(|part| part == option)
    }
}

/// The question and the answer under it, right-aligned like any other thing
/// the person said. Draws nothing for any other call.
pub fn answered(ui: &mut egui::Ui, chip: &ToolChip) {
    let Some(q) = Answered::of(chip) else { return };
    let t = kit::theme(ui);
    ui.add_space(6.0);
    let avail = ui.available_width();
    let width = (avail * 0.70 - 32.0).max(148.0);
    ui.allocate_ui_with_layout(
        Vec2::new(avail, 0.0),
        egui::Layout::right_to_left(egui::Align::Min),
        |ui| {
            egui::Frame::none()
                .fill(kit::col(t.alias.bubble))
                .rounding(egui::Rounding::same(sica_core::theme::tokens::RADIUS_BUBBLE))
                .inner_margin(egui::Margin::symmetric(16.0, 10.0))
                .show(ui, |ui| {
                    // Laid out here for the reason `draw_user` gives: a
                    // label in this right-to-left row would not wrap.
                    let galleys = [
                        (&q.question, 12.0, t.alias.label[2]),
                        (&q.answer, t.content_px as f32, t.alias.label[0]),
                    ]
                    .map(|(text, size, ink)| {
                        let font = kit::font(size, Weight::Regular);
                        ui.fonts(|f| f.layout(text.clone(), font, kit::col(ink), width))
                    });
                    let w = galleys.iter().fold(0.0f32, |w, g| w.max(g.size().x));
                    ui.allocate_ui_with_layout(
                        Vec2::new(w, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            for galley in galleys {
                                ui.add(egui::Label::new(galley));
                            }
                        },
                    );
                });
        },
    );
    ui.add_space(4.0);
}

/// The card as it was asked, read-only: every option, the picked ones
/// ticked, and the answer when it was typed instead.
fn answered_card(ui: &mut egui::Ui, q: &Answered) {
    let t = kit::theme(ui);
    let line = |ui: &mut egui::Ui, text: &str, size: f32, weight, ink| {
        ui.add(egui::Label::new(kit::txt(text, size, weight, kit::col(ink))).wrap());
    };
    line(ui, &q.question, 14.0, Weight::Medium, t.alias.label[0]);
    if !q.detail.is_empty() {
        line(ui, &q.detail, 12.0, Weight::Regular, t.alias.label[2]);
    }
    ui.add_space(4.0);
    for option in &q.options {
        let chosen = q.chose(option);
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
            if chosen {
                crate::ui::icons::paint(ui.painter(), rect, Icon::Check, kit::col(t.alias.business));
            }
            let ink = if chosen { t.alias.label[0] } else { t.alias.label[2] };
            line(ui, option, 13.0, Weight::Regular, ink);
        });
    }
    if !q.options.iter().any(|o| q.chose(o)) {
        line(ui, &format!("Answer: {}", q.answer), 13.0, Weight::Regular, t.alias.label[0]);
    }
}

/// The run → phase → member tree of an orchestrated run (§6.11), rebuilt
/// from the four durable rows the backend writes.
///
/// It replaces the phase list whenever it is there: the list is a
/// transcript of what was printed, the tree is the run's actual shape, and
/// the tree survives a reload. dsh's open/close rule is kept — a phase that
/// is running or has anything abnormal in it stays open, a wholly finished
/// one closes — because a completed run should collapse to a single line and
/// a broken one should not make the reader go looking.
///
/// Returns `true` when it drew anything.
fn run_tree(ui: &mut egui::Ui, run: Option<&protocol::WorkflowRunDump>) -> bool {
    let Some(run) = run else { return false };
    // A run that has started but has no member yet has nothing to draw as
    // a tree; the live phase list (`progress`) is what explains it then.
    if run.phases.is_empty() {
        return false;
    }
    let t = kit::theme(ui);
    // A run that started and never ended is *interrupted* once nothing is
    // running any more — that is the whole reason its start is a row of its
    // own rather than part of a summary written at the end.
    let interrupted = run.open && run.state == "running" && !any_running(run);
    let headline = if interrupted {
        "interrupted".to_string()
    } else {
        run.state.clone()
    };
    kit::footnote(ui, &format!("run · {headline}"));
    for phase in &run.phases {
        let failed = phase.members.iter().any(|m| m.state == "failed");
        let running = phase.members.iter().any(|m| m.state == "running");
        let open = failed || running || interrupted;
        let title = if phase.title.is_empty() { "members" } else { &phase.title };
        let counts = format!(
            "{}/{} done{}",
            phase.members.iter().filter(|m| m.state == "done").count(),
            phase.members.len(),
            if failed { " · failed" } else { "" },
        );
        kit::footnote(ui, &format!("  {title} — {counts}"));
        if !open {
            continue;
        }
        for m in &phase.members {
            let mark = match m.state.as_str() {
                "done" => "✓",
                "failed" => "✕",
                // Still running when the run is over means it never got to
                // report — the member half of "interrupted".
                _ if interrupted => "⋯",
                _ => "•",
            };
            let colour = match m.state.as_str() {
                "failed" => t.alias.error,
                "done" => t.alias.label[2],
                _ => t.alias.business,
            };
            ui.horizontal(|ui| {
                ui.add_space(16.0);
                kit::label(
                    ui,
                    kit::txt(
                        format!("{mark} {}", kit::one_line(&m.label, 120)),
                        11.0,
                        Weight::Regular,
                        kit::col(colour),
                    ),
                );
            });
        }
    }
    ui.add_space(4.0);
    true
}

fn any_running(run: &protocol::WorkflowRunDump) -> bool {
    run.phases
        .iter()
        .flat_map(|p| p.members.iter())
        .any(|m| m.state == "running")
}

/// The phase list of an orchestrating run (§6.11): what `workflow`'s
/// `phase()` and `log()` printed, and `agent-team`'s equivalents.
///
/// This is the interim the UI guide asks for while the durable
/// `WorkflowRun` events do not exist. It makes a long run legible *as it
/// runs* — which is when a run that spends thirty child conversations most
/// needs explaining — and it is live only: a reload rebuilds the row with
/// its result and no phases, because nothing about the run reached the log.
///
/// Returns `true` when it drew anything.
fn progress(ui: &mut egui::Ui, chip: &ToolChip) -> bool {
    if chip.notes.is_empty() {
        return false;
    }
    // Newest last, capped: the tail is where a running job is.
    const SHOWN: usize = 12;
    let skipped = chip.notes.len().saturating_sub(SHOWN);
    if skipped > 0 {
        kit::footnote(ui, &format!("… {skipped} earlier line(s)"));
    }
    for line in chip.notes.iter().skip(skipped) {
        kit::footnote(ui, &kit::one_line(line, 160));
    }
    ui.add_space(4.0);
    true
}

/// What the hover-revealed pills under an expanded body asked for.
enum RowAction {
    /// Open the Trajectory view focused on this call's durable event.
    Inspect(u64),
    /// Put this call's full payload in the details column.
    Details,
}

/// The pill row under an expanded body (§3.4): 0.5 px `border-l3`, r=999,
/// 11/16.
///
/// **Inspect** needs the call's durable `ToolCall` seq. A nested
/// `SkillContext::sub` call is a live event only — it never reaches the
/// session log — so on those the pill says why instead of jumping somewhere
/// arbitrary.
fn row_actions(
    ui: &mut egui::Ui,
    chip: &ToolChip,
    t: &sica_core::theme::Theme,
) -> Option<RowAction> {
    let mut action = None;
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if chip.log_seq > 0 {
            if kit::pill(ui, "Inspect", false).clicked() {
                action = Some(RowAction::Inspect(chip.log_seq));
            }
        } else {
            kit::label(
                ui,
                kit::txt("Inspect", 11.0, kit::Weight::Regular, kit::col(t.alias.label[3])),
            )
            .on_hover_text("A nested call is a live event only — it is not in the session log.");
        }
        if kit::pill(ui, "Details", false).clicked() {
            action = Some(RowAction::Details);
        }
    });
    ui.add_space(2.0);
    action
}

/// A left-guided, indented column — the nesting chrome for child calls and
/// expanded bodies.
fn indented(
    ui: &mut egui::Ui,
    indent: f32,
    t: &sica_core::theme::Theme,
    body: impl FnOnce(&mut egui::Ui),
) {
    let resp = ui.horizontal(|ui| {
        ui.add_space(indent);
        ui.vertical(|ui| {
            ui.set_max_width((ui.available_width() - 4.0).max(80.0));
            body(ui);
        });
    });
    let rect = resp.response.rect;
    ui.painter().vline(
        rect.min.x + indent - 8.0,
        rect.y_range(),
        egui::Stroke::new(sica_core::theme::tokens::HAIRLINE, Level::L2.color(t)),
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Ok,
    Error,
    Stopped,
}

fn state_of(chip: &ToolChip, stopping: bool) -> ToolState {
    if !chip.finished {
        if stopping {
            ToolState::Stopped
        } else {
            ToolState::Running
        }
    } else if chip.ok {
        ToolState::Ok
    } else {
        ToolState::Error
    }
}

/// Summary column: the failure's first line when the call failed, otherwise
/// the most identifying argument — a path, a pattern, a command — taken from
/// the rendered call text.
fn summary_of(chip: &ToolChip, state: ToolState) -> String {
    // A failed command is named by the command: its first output line is
    // `exit=1`, and the capsule at the end of the row says that.
    if state == ToolState::Error && failed_exit(chip).is_none() {
        let first = chip
            .summary
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("failed");
        return kit::one_line(first, 140);
    }
    if let Some(files) = patched_files(chip) {
        return kit::one_line(&files, 140);
    }
    if let Some(arg) = first_quoted(&chip.args_preview) {
        return kit::one_line(&arg, 140);
    }
    let rest = chip
        .args_preview
        .strip_prefix(&chip.name)
        .unwrap_or(&chip.args_preview)
        .trim();
    if rest.is_empty() {
        // The `others` variant reads `{tool} · {base}` in dsh; with no args
        // to show, the tool name is the whole story.
        chip.name.clone()
    } else {
        kit::one_line(rest, 140)
    }
}

/// The files a patch is about, in its own order: its only argument is the
/// whole patch, which names nothing at a glance. `None` for any other tool,
/// and for a patch that does not parse.
fn patched_files(chip: &ToolChip) -> Option<String> {
    if chip.name != agents::patch::APPLY_PATCH_NAME {
        return None;
    }
    let files: Vec<String> = edits_of(chip, &args_of(chip)).into_iter().map(|e| e.path).collect();
    (!files.is_empty()).then(|| files.join(", "))
}

/// First `'…'` run of the rendered call, which is where the parser puts the
/// leading positional (path / pattern / command).
fn first_quoted(text: &str) -> Option<String> {
    let start = text.find('\'')? + 1;
    let end = text[start..].find('\'')? + start;
    let arg = text[start..end].trim();
    if arg.is_empty() {
        None
    } else {
        Some(arg.to_string())
    }
}

fn hover_of(chip: &ToolChip) -> String {
    let mut parts = vec![chip.args_preview.clone()];
    if !chip.expectation.is_empty() {
        parts.push(format!("expect: {}", chip.expectation));
    }
    parts.push(if chip.finished {
        let state = if chip.ok { "ok" } else { "failed" };
        if chip.duration_ms > 0 {
            format!("{state} · {}", fmt_ms(chip.duration_ms))
        } else {
            state.to_string()
        }
    } else {
        "running…".to_string()
    });
    parts.join("\n")
}

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

fn body(
    ui: &mut egui::Ui,
    chip: &ToolChip,
    state: ToolState,
    run: Option<&protocol::WorkflowRunDump>,
) {
    ui.add_space(4.0);
    if state == ToolState::Running {
        // A running orchestrator has something to say: its own progress.
        // Everything else has only "running…", which is what the chip's dot
        // already says.
        if run_tree(ui, run) || progress(ui, chip) {
            ui.add_space(4.0);
            return;
        }
        kit::footnote(ui, "running…");
        ui.add_space(4.0);
        return;
    }
    if !run_tree(ui, run) {
        progress(ui, chip);
    }
    // What the tool itself produced. Older sessions (and harness controls)
    // carry only the outcome, which is then the same text.
    let out = result_of(chip);
    let args = args_of(chip);
    let edits = if shows_diff(chip) { edits_of(chip, &args) } else { Vec::new() };
    if let Some(q) = Answered::of(chip) {
        answered_card(ui, &q);
    } else if !edits.is_empty() {
        for (i, edit) in edits.iter().enumerate() {
            if i > 0 {
                ui.add_space(4.0);
            }
            diff_block(ui, (chip.id, i), edit);
        }
    } else if let Some(term) = parse_shell(out) {
        terminal_block(ui, chip, &term);
    } else if chip.name == "read-file" && looks_line_numbered(out) {
        read_block(ui, out);
    } else if matches!(chip.name.as_str(), "glob" | "grep") && chip.ok {
        search_block(ui, chip, out);
    } else {
        kit::io_card(ui, &pretty_args(chip, &args), out, !chip.ok);
    }
    // The model read the paraphrase, not the text above — say so rather than
    // leaving the difference invisible.
    if !chip.output.is_empty() && chip.summary != chip.output {
        ui.add_space(4.0);
        kit::footnote(ui, "summarised for the model:");
        kit::footnote(ui, &kit::one_line(&chip.summary, 400));
    }
    if !chip.expectation.is_empty() {
        ui.add_space(4.0);
        kit::footnote(ui, &format!("expected: {}", chip.expectation));
    }
    if chip.duration_ms > 0 {
        kit::footnote(ui, &format!("took {}", fmt_ms(chip.duration_ms)));
    }
    ui.add_space(6.0);
}

fn fmt_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f32 / 1000.0)
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// The call's resolved arguments. Absent for a chip rebuilt from a log
/// written before `args_json` existed.
fn args_of(chip: &ToolChip) -> serde_json::Value {
    serde_json::from_str(&chip.args_json).unwrap_or(serde_json::Value::Null)
}

/// `key: value` lines for the IN half of the generic card — the arguments as
/// they were resolved, not the truncated one-line preview.
fn pretty_args(chip: &ToolChip, args: &serde_json::Value) -> String {
    match args.as_object() {
        Some(map) if !map.is_empty() => map
            .iter()
            .map(|(k, v)| {
                let text = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                format!("{k}: {text}")
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => chip.args_preview.clone(),
    }
}

/// What a call changes in one file. `edit-file` replaces `old` with `new` at
/// one site, `write-file` writes `content` whole, and a patch spells its
/// lines out. All are exact, so the change is the arguments — no diff
/// algorithm involved.
struct Edit {
    path:  String,
    /// Each line behind its mark: `-`, `+`, a space for context, or `@` for
    /// the heading of a patch's hunk.
    lines: Vec<(char, String)>,
}

fn edits_of(chip: &ToolChip, args: &serde_json::Value) -> Vec<Edit> {
    let get = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let marked = |mark: char, text: &str| -> Vec<(char, String)> {
        text.lines().map(|l| (mark, l.to_string())).collect()
    };
    match chip.name.as_str() {
        "edit-file" | "write-file" => {
            let (old, new) = match chip.name.as_str() {
                "edit-file" => (get("old"), get("new")),
                _ => ("", get("content")),
            };
            if old.is_empty() && new.is_empty() {
                return Vec::new();
            }
            let mut lines = marked('-', old);
            lines.extend(marked('+', new));
            vec![Edit { path: get("path").to_string(), lines }]
        }
        agents::patch::APPLY_PATCH_NAME => {
            use agents::patch::Op;
            let ops = agents::patch::input_arg(args).map(agents::patch::parse);
            let edit = |op| match op {
                Op::Add { path, content } => Edit { path, lines: marked('+', &content) },
                Op::Delete { path } => {
                    Edit { path: format!("{path} (deleted)"), lines: Vec::new() }
                }
                Op::Update { path, move_to, hunks } => {
                    let mut lines = Vec::new();
                    for (i, h) in hunks.iter().enumerate() {
                        if i > 0 || h.anchor.is_some() {
                            lines.push(('@', h.anchor.clone().unwrap_or_default()));
                        }
                        lines.extend(h.rows().into_iter().map(|(m, l)| (m, l.to_string())));
                    }
                    let path = match move_to {
                        Some(to) => format!("{path} → {to}"),
                        None => path,
                    };
                    Edit { path, lines }
                }
            };
            ops.and_then(Result::ok).unwrap_or_default().into_iter().map(edit).collect()
        }
        _ => Vec::new(),
    }
}

/// Whether a call's body is its diff. A patch that failed changed nothing,
/// and its message names each file and line at fault, so that is shown.
fn shows_diff(chip: &ToolChip) -> bool {
    match chip.name.as_str() {
        "edit-file" | "write-file" => true,
        agents::patch::APPLY_PATCH_NAME => chip.ok || !chip.finished,
        _ => false,
    }
}

/// Lines added and removed, for the row.
fn diff_stat(chip: &ToolChip) -> Option<(usize, usize)> {
    if !shows_diff(chip) {
        return None;
    }
    let edits = edits_of(chip, &args_of(chip));
    let count = |mark| edits.iter().flat_map(|e| &e.lines).filter(|(m, _)| *m == mark).count();
    let stat = (count('+'), count('-'));
    (stat != (0, 0)).then_some(stat)
}

/// One file's change, tinted by line, capped at 224 px.
fn diff_block(ui: &mut egui::Ui, id: (u64, usize), edit: &Edit) {
    let t = kit::theme(ui);
    egui::Frame::none()
        .fill(kit::col(t.alias.code_block))
        .stroke(egui::Stroke::new(
            sica_core::theme::tokens::HAIRLINE,
            Level::L1.color(&t),
        ))
        .rounding(egui::Rounding::same(sica_core::theme::tokens::RADIUS_CARD))
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if !edit.path.is_empty() {
                kit::label(ui, kit::mono(&edit.path, 11.0, kit::col(t.alias.label[2])));
            }
            // A deleted file, or one that was only moved.
            if edit.lines.is_empty() {
                return;
            }
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_source(ui.id().with(("diff", id)))
                .max_height(224.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (mark, line) in &edit.lines {
                        let (text, ink) = match mark {
                            '-' => (format!("- {line}"), t.alias.error),
                            '+' => (format!("+ {line}"), t.alias.success),
                            '@' => (format!("@@ {line}"), t.alias.label[3]),
                            _ => (format!("  {line}"), t.alias.label[2]),
                        };
                        let text = kit::mono(text, t.code_px as f32, kit::col(ink));
                        ui.add(egui::Label::new(text).wrap());
                    }
                });
        });
}

/// `{n} matches` over the first 8 result lines (§3.4).
fn search_block(ui: &mut egui::Ui, chip: &ToolChip, text: &str) {
    const CAP: usize = 8;
    let t = kit::theme(ui);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let id = ui.id().with(("search_all", chip.id));
    let all: bool = ui.ctx().data(|d| d.get_temp(id).unwrap_or(false));
    let shown = if all { lines.len() } else { lines.len().min(CAP) };
    kit::code_block(ui, "matches", &lines[..shown].join("\n"));
    if lines.len() > CAP {
        let label = if all {
            "Show less".to_string()
        } else {
            format!("Showing {shown} of {} lines", lines.len())
        };
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::click());
        ui.painter().text(
            rect.left_center(),
            egui::Align2::LEFT_CENTER,
            label,
            kit::font(11.0, Weight::Regular),
            kit::col(t.alias.label[2]),
        );
        if resp.clicked() {
            ui.ctx().data_mut(|d| d.insert_temp(id, !all));
        }
    }
}

struct Shell {
    exit: i32,
    stdout: String,
    stderr: String,
}

/// `exit={code}\n--- stdout ---\n…\n--- stderr ---\n…` — the shape
/// `agents::builtins::run_shell` writes.
fn parse_shell(text: &str) -> Option<Shell> {
    let (exit, rest) = shell_head(text)?;
    let (stdout, stderr) = match rest.split_once("--- stderr ---\n") {
        Some((o, e)) => (o.trim_end().to_string(), e.trim_end().to_string()),
        None => (rest.trim_end().to_string(), String::new()),
    };
    Some(Shell { exit, stdout, stderr })
}

/// The exit code of a shell result, and what follows its stdout marker.
/// Copies nothing: a collapsed row asks for the code on every frame.
fn shell_head(text: &str) -> Option<(i32, &str)> {
    let (code, rest) = text.strip_prefix("exit=")?.split_once('\n')?;
    Some((code.trim().parse().ok()?, rest.strip_prefix("--- stdout ---\n")?))
}

/// Prompt row + output, capped at 224 px like dsh's terminal block.
fn terminal_block(ui: &mut egui::Ui, chip: &ToolChip, sh: &Shell) {
    let t = kit::theme(ui);
    let size = t.terminal_px as f32;
    let command = args_of(chip)
        .get("command")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| first_quoted(&chip.args_preview))
        .unwrap_or_else(|| chip.name.clone());
    egui::Frame::none()
        .fill(kit::col(t.alias.code_block))
        .stroke(egui::Stroke::new(
            sica_core::theme::tokens::HAIRLINE,
            Level::L1.color(&t),
        ))
        .rounding(egui::Rounding::same(sica_core::theme::tokens::RADIUS_CARD))
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                kit::state_dot(
                    ui,
                    if sh.exit == 0 { DotState::Done } else { DotState::Error },
                    10.0,
                );
                ui.add_space(6.0);
                kit::label(ui, kit::mono("$", size, kit::col(t.alias.label[3])));
                ui.add(
                    egui::Label::new(kit::mono(&command, size, kit::col(t.alias.label[0])))
                        .wrap(),
                );
            });
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .id_source(ui.id().with(("term", chip.id)))
                .max_height(224.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if sh.stdout.is_empty() && sh.stderr.is_empty() {
                        kit::label(ui, kit::mono("No output", size, kit::col(t.alias.label[3])));
                    }
                    if !sh.stdout.is_empty() {
                        ui.add(
                            egui::Label::new(kit::mono(&sh.stdout, size, kit::col(t.alias.label[0])))
                                .wrap(),
                        );
                    }
                    if !sh.stderr.is_empty() {
                        ui.add(
                            egui::Label::new(kit::mono(&sh.stderr, size, kit::col(t.alias.error)))
                                .wrap(),
                        );
                    }
                });
            ui.add_space(4.0);
            let (label, color) = if sh.exit == 0 {
                ("exit code 0".to_string(), kit::col(t.alias.label[2]))
            } else {
                (format!("exit code {}", sh.exit), kit::col(t.alias.error))
            };
            kit::label(ui, kit::txt(label, 11.0, Weight::Regular, color));
        });
}

fn looks_line_numbered(text: &str) -> bool {
    text.lines()
        .take(3)
        .any(|l| l.split_once('\t').map(|(n, _)| n.trim().parse::<u32>().is_ok()).unwrap_or(false))
}

/// Line-numbered read, capped at 8 lines with `Showing {shown} of {total}`.
fn read_block(ui: &mut egui::Ui, text: &str) {
    const CAP: usize = 8;
    let t = kit::theme(ui);
    let lines: Vec<&str> = text.lines().collect();
    let shown = lines.len().min(CAP);
    let id = ui.id().with(("read_all", text.len()));
    let all: bool = ui.ctx().data(|d| d.get_temp(id).unwrap_or(false));
    let body = if all || lines.len() <= CAP {
        text.to_string()
    } else {
        lines[..shown].join("\n")
    };
    kit::code_block(ui, "file", &body);
    if lines.len() > CAP {
        let label = if all {
            "Show less".to_string()
        } else {
            format!("Showing {shown} of {} lines", lines.len())
        };
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 20.0), Sense::click());
        ui.painter().text(
            rect.left_center(),
            egui::Align2::LEFT_CENTER,
            label,
            kit::font(11.0, Weight::Regular),
            kit::col(t.alias.label[2]),
        );
        if resp.clicked() {
            ui.ctx().data_mut(|d| d.insert_temp(id, !all));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_shell_result_framing() {
        let sh = parse_shell("exit=1\n--- stdout ---\nhello\n--- stderr ---\nboom\n").unwrap();
        assert_eq!(sh.exit, 1);
        assert_eq!(sh.stdout, "hello");
        assert_eq!(sh.stderr, "boom");
        // A summarised result (the >2 KB path) is not shell-shaped and must
        // fall through to the IN/OUT card rather than render as a terminal.
        assert!(parse_shell("The build succeeded.").is_none());
    }

    #[test]
    fn summary_prefers_the_leading_positional() {
        assert_eq!(
            first_quoted("read-file 'crates/frontend/src/app.rs' > the App struct"),
            Some("crates/frontend/src/app.rs".to_string())
        );
        assert_eq!(first_quoted("job-list"), None);
    }

    fn done(name: &str, args: &str, output: &str) -> ToolChip {
        ToolChip {
            finished: true,
            args_json: args.into(),
            output: output.into(),
            ..ToolChip::named(name)
        }
    }

    #[test]
    fn a_failed_command_is_named_by_the_command_and_its_exit_code() {
        let mut chip = done("run-cli", "{}", "exit=3\n--- stdout ---\n\n--- stderr ---\nno\n");
        chip.ok = false;
        chip.args_preview = "run-cli 'cargo test'".into();
        assert_eq!(failed_exit(&chip), Some(3));
        assert_eq!(summary_of(&chip, ToolState::Error), "cargo test");
        chip.output = "exit=0\n--- stdout ---\nok\n".into();
        assert_eq!(failed_exit(&chip), None);
    }

    #[test]
    fn a_command_that_became_a_job_names_it() {
        let started = done("run-cli", "{}", "started job `cli-3` in the background: cargo build");
        assert_eq!(job_of(&started), Some("cli-3"));
        let moved = done(
            "run-pwsh",
            "{}",
            "exit=running\n[still running after 30s; moved to background job `pwsh-1`]",
        );
        assert_eq!(job_of(&moved), Some("pwsh-1"));
        assert_eq!(job_of(&done("run-cli", "{}", "exit=0\n")), None);
    }

    #[test]
    fn an_answered_question_reads_back_from_its_call() {
        let chip = done(
            "ask-user",
            r#"{"question":"Which?","options":"[\"Red\",\"Blue\",\"Green\"]","multi":"true"}"#,
            "User answered: Red; Green; and a bit of grey",
        );
        let q = Answered::of(&chip).expect("answered");
        assert_eq!(q.question, "Which?");
        let chosen: Vec<_> = q.options.iter().filter(|o| q.chose(o)).collect();
        assert_eq!(chosen, ["Red", "Green"]);
        // Asked and never answered is a failed call, and shows as one.
        let failed = ToolChip { ok: false, ..done("ask-user", "{}", "no answer — timed out") };
        assert!(Answered::of(&failed).is_none());
    }

    #[test]
    fn like_calls_in_a_row_count_together() {
        let chips = [
            done("read-file", "{}", ""),
            done("read-file", "{}", ""),
            done("grep", "{}", ""),
            done("glob", "{}", ""),
            ToolChip::named("glob"),
        ];
        assert_eq!(alike(&chips, &[0, 1, 2, 3, 4]), 2);
        assert_eq!(alike(&chips, &[2, 3, 4]), 2, "both searches; the running one stands alone");
        assert_eq!(alike(&chips, &[4]), 0);
    }

    #[test]
    fn a_patch_is_named_by_the_files_it_is_about() {
        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n\
                     *** Add File: b.rs\n+z\n*** Delete File: c.rs\n\
                     *** Update File: d.rs\n*** Move to: e.rs\n@@\n-x\n+y\n*** End Patch";
        let mut chip = done("apply-patch", &serde_json::json!({"input": patch}).to_string(), "");
        chip.args_preview = format!("apply-patch '{patch}'");
        let files = "a.rs, b.rs, c.rs (deleted), d.rs → e.rs";
        assert_eq!(summary_of(&chip, ToolState::Ok), files);
        assert_eq!(headline(&chip, false), format!("Edit {files}"));
        // A failure says what went wrong, like any other row's.
        chip.summary = "a.rs: no match".into();
        assert_eq!(summary_of(&chip, ToolState::Error), "a.rs: no match");
        // Not a patch at all: the argument as it was sent.
        chip.args_json = r#"{"input":"nonsense"}"#.into();
        chip.args_preview = "apply-patch 'nonsense'".into();
        assert_eq!(summary_of(&chip, ToolState::Ok), "nonsense");
    }

    #[test]
    fn edits_and_patches_count_and_list_their_lines() {
        let edit = done("edit-file", r#"{"path":"a.rs","old":"x\ny","new":"z"}"#, "");
        assert_eq!(diff_stat(&edit), Some((1, 2)));
        let write = done("write-file", r#"{"path":"a.rs","content":"1\n2\n"}"#, "");
        assert_eq!(diff_stat(&write), Some((2, 0)));

        let patch = "*** Begin Patch\n*** Update File: a.rs\n@@ fn a\n one\n-x\n+y\n@@\n+z\n\
                     *** Add File: b.rs\n+b\n*** Delete File: c.rs\n*** End Patch";
        let mut chip = done("apply-patch", &serde_json::json!({"input": patch}).to_string(), "");
        assert_eq!(diff_stat(&chip), Some((3, 1)));
        let edits = edits_of(&chip, &args_of(&chip));
        let marks = |e: &Edit| e.lines.iter().map(|(m, l)| format!("{m}{l}")).collect::<Vec<_>>();
        assert_eq!(marks(&edits[0]), ["@fn a", " one", "-x", "+y", "@", "+z"]);
        assert_eq!(marks(&edits[1]), ["+b"]);
        assert!(edits[2].lines.is_empty());
        // Refused as a whole: nothing changed, and the message is the body.
        chip.ok = false;
        assert!(!shows_diff(&chip) && diff_stat(&chip).is_none());
        // Only deletes: the call does not say how many lines went.
        let gone = "*** Begin Patch\n*** Delete File: c.rs\n*** End Patch";
        let gone = done("apply-patch", &serde_json::json!({"input": gone}).to_string(), "");
        assert_eq!(diff_stat(&gone), None);
    }

    #[test]
    fn titles_follow_the_variant_map() {
        assert_eq!(title_of("run-pwsh"), "Pwsh");
        assert_eq!(title_of("grep"), "Search");
        assert_eq!(title_of("some-markdown-skill"), "Tool call");
    }
}
