//! The keyboard reference (dsh port plan 6.1): one table of every binding
//! the app answers, and a dialog on `Ctrl+/` that searches it.
//!
//! The table is the documentation, not the dispatcher: each binding is still
//! read where it acts, because egui hands keys to whoever consumes them first
//! and the order of those consumers is the behaviour. A binding added to the
//! code without a row here is a bug in this file.

use crate::app::App;
use crate::ui::kit::{self, Weight};

/// One binding as the reference shows it.
pub struct Shortcut {
    pub keys:   &'static str,
    pub action: &'static str,
    /// Where it applies.
    pub scope:  &'static str,
}

pub const TABLE: &[Shortcut] = &[
    Shortcut { keys: "Enter", action: "Send the message (queue or steer it while a turn runs, per Settings)", scope: "Composer" },
    Shortcut { keys: "Shift+Enter", action: "New line", scope: "Composer" },
    Shortcut { keys: "Ctrl+Enter", action: "The other of queue / steer while a turn runs; with an empty draft, steer every queued message", scope: "Composer" },
    Shortcut { keys: "Esc Esc", action: "Stop the running turn (twice within half a second)", scope: "Composer" },
    Shortcut { keys: "Up / Down", action: "Recall earlier prompts of this session into an empty draft", scope: "Composer" },
    Shortcut { keys: "/", action: "Commands and skills", scope: "Composer" },
    Shortcut { keys: "@", action: "Attach a file or session", scope: "Composer" },
    Shortcut { keys: "Ctrl+V", action: "Paste an image", scope: "Composer" },
    Shortcut { keys: "Up / Down / PageUp / PageDown", action: "Scroll the transcript", scope: "Transcript, nothing focused" },
    Shortcut { keys: "Ctrl+A, Ctrl+C", action: "Select and copy the transcript", scope: "Transcript, nothing focused" },
    Shortcut { keys: "Ctrl+click / Shift+click", action: "Select sessions; a range with Shift", scope: "Sidebar" },
    Shortcut { keys: "Esc", action: "Clear the session selection, close a menu or dialog", scope: "Anywhere" },
    Shortcut { keys: "Ctrl+Plus / Ctrl+Minus / Ctrl+0", action: "Larger, smaller or default conversation text", scope: "Anywhere" },
    Shortcut { keys: "Right-click", action: "The menu of a session, a workspace, or a file the agent touched", scope: "Sidebar, transcript" },
    Shortcut { keys: "Ctrl+/", action: "This reference", scope: "Anywhere" },
];

/// The rows whose keys, action or scope contain `query`, case ignored.
pub fn matching(query: &str) -> Vec<&'static Shortcut> {
    let q = query.trim().to_lowercase();
    TABLE
        .iter()
        .filter(|s| {
            q.is_empty()
                || s.keys.to_lowercase().contains(&q)
                || s.action.to_lowercase().contains(&q)
                || s.scope.to_lowercase().contains(&q)
        })
        .collect()
}

pub fn draw(app: &mut App, ctx: &egui::Context) {
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Slash)) {
        app.shortcuts_open = !app.shortcuts_open;
        app.shortcuts_query.clear();
    }
    app.text_size_keys(ctx);
    if !app.shortcuts_open {
        return;
    }
    let t = app.theme;
    let out = kit::modal(ctx, egui::Id::new("shortcuts"), "Keyboard shortcuts", 620.0, true, |ui| {
        let field = ui.add(
            egui::TextEdit::singleline(&mut app.shortcuts_query)
                .hint_text("Search shortcuts")
                .desired_width(f32::INFINITY),
        );
        field.request_focus();
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| {
            let rows = matching(&app.shortcuts_query);
            if rows.is_empty() {
                kit::label(ui, kit::txt("No shortcut matches.", 13.0, Weight::Regular, kit::col(t.alias.label[2])));
            }
            for s in rows {
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [190.0, 18.0],
                        egui::Label::new(kit::txt(s.keys, 13.0, Weight::Medium, kit::col(t.alias.label[0]))),
                    );
                    ui.vertical(|ui| {
                        kit::label(ui, kit::txt(s.action, 13.0, Weight::Regular, kit::col(t.alias.label[1])));
                        kit::label(ui, kit::txt(s.scope, 12.0, Weight::Regular, kit::col(t.alias.label[3])));
                    });
                });
            }
        });
    });
    if out.dismissed {
        app.shortcuts_open = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_reads_keys_actions_and_scopes() {
        assert_eq!(matching("").len(), TABLE.len());
        assert!(matching("esc esc").iter().any(|s| s.action.starts_with("Stop")));
        assert!(matching("SIDEBAR").iter().all(|s| s.scope.contains("Sidebar") || s.action.contains("sidebar")));
        assert!(matching("no such binding").is_empty());
    }
}
