//! Settings › Skills (§7.2 — replaces dsh's Plugins section).
//!
//! Tab **Catalogue**: what the `/` palette lists, grouped Commands / Skills /
//! Agents, with the source path of each entry and a filter. Tab **Folders**:
//! the three directories those entries come from, plus the skill-creator
//! template. Tab **Harness**: the limits in `sica-settings/harness.toml`.

use egui::{Sense, Vec2};

use agents::limits::{Limits, KNOBS};
use protocol::CatalogKind;
use sica_core::paths::{agents_dir, commands_dir, skills_dir};

use crate::app::App;
use crate::supervisor::UiCommand;
use crate::ui::icons::Icon;
use crate::ui::kit::{self, Level, Weight};

use super::{open_path, row, section};

pub fn draw(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    let tab_id = ui.id().with("skills_tab");
    let mut tab: usize = ui.ctx().data(|d| d.get_temp(tab_id).unwrap_or(0));
    ui.add_space(12.0);
    if let Some(i) = super::segmented(ui, &["Catalogue", "Folders", "Harness"], tab) {
        tab = i;
        ui.ctx().data_mut(|d| d.insert_temp(tab_id, i));
    }
    ui.add_space(8.0);

    match tab {
        0 => catalogue(app, ui),
        1 => folders(app, ui),
        _ => harness(app, ui),
    }
    let _ = t;
    ui.add_space(24.0);
}

fn catalogue(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    let filter_id = ui.id().with("skills_filter");
    let mut filter: String = ui.ctx().data(|d| d.get_temp(filter_id).unwrap_or_default());
    let resp = ui.add(
        egui::TextEdit::singleline(&mut filter)
            .hint_text("Filter by name or description")
            .desired_width(ui.available_width()),
    );
    if resp.changed() {
        ui.ctx()
            .data_mut(|d| d.insert_temp(filter_id, filter.clone()));
    }
    let q = filter.to_lowercase();

    if app.chat.slash.entries.is_empty() {
        ui.add_space(12.0);
        kit::label(
            ui,
            kit::txt(
                "The catalogue arrives with the backend connection.",
                13.0,
                Weight::Regular,
                kit::col(t.alias.label[2]),
            ),
        );
        return;
    }

    for (kind, title) in [
        (CatalogKind::Command, "Commands"),
        (CatalogKind::Skill, "Skills"),
        (CatalogKind::Agent, "Agents"),
    ] {
        let entries: Vec<_> = app
            .chat
            .slash
            .entries
            .iter()
            .filter(|e| e.kind == kind)
            .filter(|e| {
                q.is_empty()
                    || e.name.to_lowercase().contains(&q)
                    || e.description.to_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        if entries.is_empty() {
            continue;
        }
        section(ui, &format!("{title} · {}", entries.len()));
        for e in entries {
            ui.add_space(6.0);
            ui.horizontal_top(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::new(160.0, 20.0), Sense::hover());
                ui.painter().text(
                    rect.left_center(),
                    egui::Align2::LEFT_CENTER,
                    format!("/{}", e.name),
                    kit::mono_font(13.0),
                    kit::col(t.alias.label[0]),
                );
                ui.vertical(|ui| {
                    ui.add(egui::Label::new(kit::txt(
                        &e.description,
                        13.0,
                        Weight::Regular,
                        kit::col(t.alias.label[1]),
                    )));
                    if let Some(src) = &e.source {
                        let src = src.clone();
                        let resp = kit::label(
                            ui,
                            kit::txt(&src, 11.0, Weight::Regular, kit::col(t.alias.label[3])),
                        )
                        .interact(Sense::click());
                        if resp.on_hover_text("Open in the file browser").clicked() {
                            let _ = open_path(std::path::Path::new(&src));
                        }
                    }
                });
            });
            kit::hairline(ui, Level::L1);
        }
    }
}

fn folders(app: &mut App, ui: &mut egui::Ui) {
    for (label, dir, hint) in [
        (
            "Skills",
            skills_dir(),
            "*.md files here register as skills the agent can call. Each needs \
             YAML frontmatter with `name:` and `description:`. Scanned at \
             backend start — adding one needs a restart.",
        ),
        (
            "Commands",
            commands_dir(),
            "Typed as /name in the composer; {{args}} is substituted. Read per \
             message, so edits need no restart.",
        ),
        (
            "Agents",
            agents_dir(),
            "Markdown agents the / palette lists and a typed /name injects.",
        ),
    ] {
        let path = dir.clone();
        row(ui, label, hint, move |ui| {
            if kit::button(ui, "Open", kit::Variant::Outline, kit::Size::Sm).clicked() {
                let _ = std::fs::create_dir_all(&path);
                let _ = open_path(&path);
            }
        });
    }
    let dir = skills_dir();
    row(
        ui,
        "skill-creator template",
        "Seeds skills/skill-creator.md and opens it",
        |ui| {
            if kit::button(ui, "Reveal", kit::Variant::Outline, kit::Size::Sm).clicked() {
                let _ = agents::skill_creator::seed_default(&dir);
                let _ = open_path(&dir.join("skill-creator.md"));
            }
        },
    );
    let _ = app;
}

/// The harness limits (port plan 6.8). A field shows the value in force;
/// nothing is written until Save, and an emptied field saves as a reset.
fn harness(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    let path = Limits::path();
    let (limits, warnings) = Limits::load_from(&path);
    let defaults = Limits::default();
    ui.add_space(8.0);
    ui.add(
        egui::Label::new(kit::txt(
            "The bounds the model works inside. The defaults suit a small local model; a \
             change applies when the backend next starts.",
            12.0,
            Weight::Regular,
            kit::col(t.alias.label[2]),
        ))
        .wrap(),
    );
    for w in &warnings {
        kit::label(ui, kit::txt(w, 12.0, Weight::Regular, kit::col(t.alias.warn_label)));
    }

    let mut changes: Vec<(&'static str, Option<u32>)> = Vec::new();
    let mut wrong = false;
    for knob in &KNOBS {
        let (value, default) = (knob.of(&limits), knob.of(&defaults));
        let mut text = app
            .harness_drafts
            .get(knob.key)
            .cloned()
            .unwrap_or_else(|| value.to_string());
        let draft = match text.trim() {
            "" => Ok(default),
            typed => knob.parse(typed),
        };
        let help = match &draft {
            Err(range) => format!("{} Must be {range}.", knob.help),
            Ok(_) => knob.help.to_string(),
        };
        let edited = row(ui, knob.title, &help, |ui| {
            // Right to left: unit, field, then what can be undone.
            kit::label(ui, kit::txt(knob.unit, 12.0, Weight::Regular, kit::col(t.alias.label[2])));
            let mut edited = ui
                .add(
                    egui::TextEdit::singleline(&mut text)
                        .hint_text(default.to_string())
                        .text_color_opt(draft.is_err().then(|| kit::col(t.alias.error)))
                        .desired_width(56.0),
                )
                .changed();
            if draft != Ok(default) {
                let tip = format!("Back to {default} {}", knob.unit);
                if kit::button(ui, "Reset to default", kit::Variant::Ghost, kit::Size::Sm)
                    .on_hover_text(tip)
                    .clicked()
                {
                    text = default.to_string();
                    edited = true;
                }
            }
            if value != default {
                kit::tinted_pill(
                    ui,
                    "Overridden",
                    kit::col(t.alias.business_tertiary),
                    kit::col(t.alias.business),
                    11.0,
                )
                .on_hover_text(format!("The default is {default} {}", knob.unit));
            }
            edited
        });
        if edited {
            app.harness_drafts.insert(knob.key, text);
        }
        match draft {
            Ok(v) if v != value => changes.push((knob.key, (v != default).then_some(v))),
            Ok(_) => {}
            Err(_) => wrong = true,
        }
    }

    ui.add_space(12.0);
    ui.horizontal(|ui| {
        let ready = !changes.is_empty() && !wrong;
        if kit::button_enabled(ui, "Save", kit::Variant::Primary, kit::Size::Md, ready).clicked() {
            let saved: Result<(), String> = changes.iter().try_for_each(|(key, v)| match v {
                Some(v) => super::set_toml_key::<toml::Table>(&path, key, &v.to_string()),
                None => super::remove_toml_key(&path, key),
            });
            match saved {
                Ok(()) => {
                    app.harness_drafts.clear();
                    app.harness_stale = app.be_state.running;
                }
                Err(e) => app.show_toast(Icon::Warning, format!("Not saved: {e}"), 6000),
            }
        }
        if !app.harness_drafts.is_empty()
            && kit::button(ui, "Discard", kit::Variant::Ghost, kit::Size::Md).clicked()
        {
            app.harness_drafts.clear();
        }
        if app.harness_stale {
            // A restart ends whatever is running, so it waits for a click.
            let busy = !app.chat.running_sessions.is_empty();
            let tip = if busy {
                "A turn is running; restarting stops it"
            } else {
                "The backend still runs with the old limits"
            };
            if kit::button(ui, "Restart backend", kit::Variant::Outline, kit::Size::Md)
                .on_hover_text(tip)
                .clicked()
            {
                app.send(UiCommand::StopBe);
                app.send(UiCommand::StartBe);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::settings::{remove_toml_key, set_toml_key};

    #[test]
    fn a_saved_limit_and_its_reset_leave_the_rest_of_the_file() {
        let dir = std::env::temp_dir().join(format!("sica-harness-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("harness.toml");
        remove_toml_key(&path, "tool_hops").unwrap();
        assert!(!path.exists(), "resetting what was never set writes nothing");
        std::fs::write(&path, "# mine\nspill_kib = 64\n").unwrap();
        set_toml_key::<toml::Table>(&path, "tool_hops", "30").unwrap();
        let (l, w) = Limits::load_from(&path);
        assert_eq!((l.tool_hops, l.spill_kib, w.len()), (30, 64, 0));
        remove_toml_key(&path, "tool_hops").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# mine\nspill_kib = 64\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
