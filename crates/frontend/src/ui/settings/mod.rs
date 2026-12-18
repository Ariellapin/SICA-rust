//! Settings as a **modal** (§7): a full-window mask, an 800 × min(800, h−48)
//! panel at r=32, a 188 px nav rail on the left and a scrolling content
//! column on the right with a 54 px header.
//!
//! Sections: **General** (applies live — dsh has no Apply button there),
//! **Models** (one card per provider, Connect / Apply per card), **Skills**
//! (the catalogue the `/` palette lists, plus the folders behind it) and
//! **Issues** (the idealist's improvement tickets: what failed, why, and the
//! fix — `tickets`) and **Diagnostics** (the old Communication tab:
//! connection, demo requests and the log panel, which now keeps its level).

mod diagnostics;
mod general;
mod llm;
mod agents;
mod integrations;
mod memory;
mod skills;
mod tasks;
mod tickets;

use egui::{Align, Align2, Layout, Rect, Rounding, Sense, Vec2};

use sica_core::theme::tokens::{RADIUS_CARD, RADIUS_SETTINGS};

use crate::app::{App, SettingsTab};
use crate::ui::icons::{self, Icon};
use crate::ui::kit::{self, Elevation, Level, Weight};

const NAV_W: f32 = 188.0;
const PANEL_W: f32 = 800.0;

const SECTIONS: [(SettingsTab, &str, Icon); 9] = [
    (SettingsTab::General, "General", Icon::Gear),
    (SettingsTab::Models, "Models", Icon::Model),
    (SettingsTab::Skills, "Skills", Icon::Sparkle),
    (SettingsTab::Agents, "Agents", Icon::Think),
    (SettingsTab::Memory, "Memory", Icon::Memory),
    (SettingsTab::Integrations, "Integrations", Icon::Shield),
    (SettingsTab::Tasks, "Scheduled tasks", Icon::Clock),
    (SettingsTab::Issues, "Issues", Icon::Warning),
    (SettingsTab::Diagnostics, "Diagnostics", Icon::Job),
];

pub fn draw(app: &mut App, ctx: &egui::Context) {
    if !app.settings_open {
        return;
    }
    let t = app.theme;
    let screen = ctx.screen_rect();
    let w = PANEL_W.min(screen.width() - 48.0);
    let h = 800.0_f32.min(screen.height() - 48.0);

    // Mask: painted straight onto a layer above the panels. An `Area` would
    // shrink to its content and (being movable) fight the pointer; the dialog
    // below owns the clicks it needs, and everything outside it closes.
    kit::mask(ctx, egui::Id::new("settings_mask"));
    let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));

    egui::Area::new(egui::Id::new("settings_panel"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(
            screen.center().x - w / 2.0,
            screen.center().y - h / 2.0,
        ))
        .show(ctx, |ui| {
            ui.set_width(w);
            ui.set_height(h);
            kit::elevated_frame(
                &t,
                Elevation::Prominent,
                Level::L1,
                kit::col(t.alias.bg_layer[1]),
                RADIUS_SETTINGS,
            )
            .inner_margin(egui::Margin::ZERO)
            .show(ui, |ui| {
                ui.set_width(w);
                ui.set_height(h);
                ui.horizontal_top(|ui| {
                    // Nav rail.
                    ui.allocate_ui_with_layout(
                        Vec2::new(NAV_W, h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.add_space(22.0);
                            ui.horizontal(|ui| {
                                ui.add_space(12.0);
                                kit::label(
                                    ui,
                                    kit::txt(
                                        "Settings",
                                        16.0,
                                        Weight::Medium,
                                        kit::col(t.alias.label[0]),
                                    ),
                                );
                            });
                            ui.add_space(12.0);
                            for (tab, label, icon) in SECTIONS {
                                nav_cell(app, ui, tab, label, icon);
                            }
                        },
                    );
                    // Content.
                    ui.allocate_ui_with_layout(
                        Vec2::new(w - NAV_W, h),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(w - NAV_W);
                            header(app, ui, &mut close);
                            egui::Frame::none()
                                .inner_margin(egui::Margin {
                                    left: 24.0,
                                    right: 24.0,
                                    top: 0.0,
                                    bottom: 24.0,
                                })
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| match app.settings_tab {
                                            SettingsTab::General => general::draw(app, ui),
                                            SettingsTab::Models => llm::draw(app, ui),
                                            SettingsTab::Skills => skills::draw(app, ui),
                                            SettingsTab::Agents => agents::draw(app, ui),
                                            SettingsTab::Memory => memory::draw(app, ui),
                                            SettingsTab::Integrations => integrations::draw(app, ui),
                                            SettingsTab::Tasks => tasks::draw(app, ui),
                                            SettingsTab::Issues => tickets::draw(app, ui),
                                            SettingsTab::Diagnostics => diagnostics::draw(app, ui),
                                        });
                                });
                        },
                    );
                });
            });
        });

    // A press anywhere off the panel closes, which is the mask's whole job.
    let panel_rect = ctx
        .memory(|m| m.area_rect(egui::Id::new("settings_panel")))
        .unwrap_or(screen);
    // An open menu owns its own clicks — its card can extend past the panel,
    // and a pick there must not take the whole dialog down with it.
    if !app.menu_open.working_dir
        && ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .map(|p| !panel_rect.contains(p))
                    .unwrap_or(false)
        })
    {
        close = true;
    }

    if close {
        app.settings_open = false;
        app.menu_open.working_dir = false;
    }
}

fn header(app: &mut App, ui: &mut egui::Ui, close: &mut bool) {
    let t = app.theme;
    let title = SECTIONS
        .iter()
        .find(|(tab, _, _)| *tab == app.settings_tab)
        .map(|(_, l, _)| *l)
        .unwrap_or("Settings");
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 54.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.add_space(24.0);
            kit::label(
                ui,
                kit::txt(title, 16.0, Weight::Medium, kit::col(t.alias.label[0])),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                if kit::icon_button(ui, Icon::Close, 28.0).clicked() {
                    *close = true;
                }
                if kit::button(
                    ui,
                    "Open configuration file",
                    kit::Variant::Outline,
                    kit::Size::Sm,
                )
                .clicked()
                {
                    let _ = open_path(&sica_core::paths::settings_file());
                }
            });
        },
    );
    kit::hairline(ui, Level::L2);
}

fn nav_cell(app: &mut App, ui: &mut egui::Ui, tab: SettingsTab, label: &str, icon: Icon) {
    let t = app.theme;
    let active = app.settings_tab == tab;
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(NAV_W - 24.0, 40.0), Sense::click());
        if active {
            ui.painter().rect_filled(
                rect,
                Rounding::same(RADIUS_CARD),
                kit::col(t.alias.sidebar_active),
            );
        } else if resp.hovered() {
            ui.painter().rect_filled(
                rect,
                Rounding::same(RADIUS_CARD),
                kit::col(t.alias.sidebar_hover),
            );
        }
        icons::paint(
            ui.painter(),
            Rect::from_center_size(
                egui::pos2(rect.min.x + 14.0, rect.center().y),
                Vec2::splat(15.0),
            ),
            icon,
            kit::col(t.alias.label[1]),
        );
        ui.painter().text(
            egui::pos2(rect.min.x + 32.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            kit::font(14.0, Weight::Regular),
            kit::col(if active {
                t.alias.label[0]
            } else {
                t.alias.label[1]
            }),
        );
        // Issues carries its open count, so the tab says there is
        // something to look at before it is opened.
        let open = if tab == SettingsTab::Issues {
            crate::ui::issues::active(app).len()
        } else {
            0
        };
        if open > 0 {
            let text = open.to_string();
            let font = kit::font(11.0, Weight::Medium);
            let galley = ui.fonts(|f| f.layout_no_wrap(text.clone(), font.clone(), kit::col(t.alias.error)));
            let w = (galley.size().x + 12.0).max(20.0);
            let badge = Rect::from_center_size(
                egui::pos2(rect.max.x - 10.0 - w / 2.0, rect.center().y),
                Vec2::new(w, 18.0),
            );
            ui.painter().rect_filled(
                badge,
                Rounding::same(9.0),
                kit::col(t.alias.error).linear_multiply(if t.dark { 0.35 } else { 0.14 }),
            );
            ui.painter()
                .text(badge.center(), Align2::CENTER_CENTER, text, font, kit::col(t.alias.error));
        }
        if resp.clicked() {
            app.settings_tab = tab;
        }
    });
}

// ---------------------------------------------------------------------------
// Shared row chrome — every settings row is `pad 16 0`, a 0.5 px bottom rule,
// title 14/22, description 12/18, control on the right.
// ---------------------------------------------------------------------------

pub fn row<R>(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
    control: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let t = kit::theme(ui);
    ui.add_space(16.0);
    // The text gives way to a wide control, as wide as it was last frame:
    // a row that overflows widens the whole panel.
    let width_id = egui::Id::new(("settings_row", title));
    let control_w: f32 = ui.ctx().data(|d| d.get_temp(width_id)).unwrap_or(0.0);
    let out = ui
        .horizontal(|ui| {
            let room = ui.available_width();
            let text_w = (room * 0.52).min(room - control_w - 24.0).max(120.0);
            let inner = ui
                .allocate_ui_with_layout(
                    Vec2::new(text_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_max_width(text_w);
                        kit::label(
                            ui,
                            kit::txt(title, 14.0, Weight::Medium, kit::col(t.alias.label[0])),
                        );
                        if !description.is_empty() {
                            ui.add(
                                egui::Label::new(kit::txt(
                                    description,
                                    12.0,
                                    Weight::Regular,
                                    kit::col(t.alias.label[2]),
                                ))
                                .wrap(),
                            );
                        }
                    },
                )
                .response;
            let _ = inner;
            let slot = ui.with_layout(Layout::right_to_left(Align::Center), control);
            let used = slot.response.rect.width();
            if (used - control_w).abs() > 0.5 {
                ui.ctx().data_mut(|d| d.insert_temp(width_id, used));
                ui.ctx().request_repaint();
            }
            slot.inner
        })
        .inner;
    ui.add_space(12.0);
    kit::hairline(ui, Level::L2);
    out
}

/// Set `key = value` (TOML source) in a config file of shape `T`, keeping every other line — comments
/// included — as the person wrote it. Creates the file when it is absent.
pub fn set_toml_key<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut out = String::with_capacity(text.len() + 32);
    let mut written = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        // From the first table on, a key belongs to that table.
        if trimmed.starts_with('[') && !written {
            out.push_str(&format!("{key} = {value}\n"));
            written = true;
        }
        let is_key = trimmed
            .strip_prefix(key)
            .is_some_and(|rest| rest.trim_start().starts_with('='));
        if is_key && !written {
            out.push_str(&format!("{key} = {value}"));
            written = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !written {
        out.push_str(&format!("{key} = {value}\n"));
    }
    // A write that would leave the file unreadable is refused: the backend
    // would fall back to the defaults and the switch would lie.
    toml::from_str::<T>(&out).map_err(|e| format!("{} would not parse: {e}", path.display()))?;
    sica_core::atomic::atomic_write(path, out.as_bytes()).map_err(|e| e.to_string())
}

/// Take `key` out of a config file, keeping every other line. A key that is
/// not there is already what was asked for.
pub fn remove_toml_key(path: &std::path::Path, key: &str) -> Result<(), String> {
    let Ok(text) = std::fs::read_to_string(path) else { return Ok(()) };
    let is_key = |line: &str| {
        line.trim_start().strip_prefix(key).is_some_and(|r| r.trim_start().starts_with('='))
    };
    let out: String =
        text.lines().filter(|l| !is_key(l)).map(|l| format!("{l}\n")).collect();
    toml::from_str::<toml::Table>(&out)
        .map_err(|e| format!("{} would not parse: {e}", path.display()))?;
    sica_core::atomic::atomic_write(path, out.as_bytes()).map_err(|e| e.to_string())
}

/// A section title inside a content column.
pub fn section(ui: &mut egui::Ui, title: &str) {
    let t = kit::theme(ui);
    ui.add_space(18.0);
    kit::label(
        ui,
        kit::txt(title, 14.0, Weight::Semibold, kit::col(t.alias.label[0])),
    );
}

/// Segmented control — the shape dsh uses for Normal/Compact, Queue/Steer.
pub fn segmented(ui: &mut egui::Ui, options: &[&str], selected: usize) -> Option<usize> {
    let t = kit::theme(ui);
    let mut picked = None;
    let font = kit::font(13.0, Weight::Medium);
    let sizes: Vec<Vec2> = options
        .iter()
        .map(|label| {
            let galley = ui
                .fonts(|f| f.layout_no_wrap((*label).to_owned(), font.clone(), egui::Color32::WHITE));
            galley.size() + Vec2::new(24.0, 14.0)
        })
        .collect();
    let total = Vec2::new(
        sizes.iter().map(|s| s.x).sum::<f32>()
            + ui.spacing().item_spacing.x * options.len().saturating_sub(1) as f32,
        sizes.iter().map(|s| s.y).fold(0.0, f32::max),
    );
    // `ui.horizontal` inherits the parent's right-to-left preference, and the
    // control slot of a settings row *is* right-to-left — so the direction is
    // stated explicitly here or the options render reversed. So is the size:
    // left to itself the layout takes the height of the page it is on.
    ui.allocate_ui_with_layout(total, Layout::left_to_right(Align::Center), |ui| {
        for (i, label) in options.iter().enumerate() {
            let (rect, resp) = ui.allocate_exact_size(sizes[i], Sense::click());
            let active = i == selected;
            ui.painter().rect(
                rect,
                Rounding::same(sica_core::theme::tokens::RADIUS_PILL),
                if active {
                    kit::cola(t.alias.active)
                } else if resp.hovered() {
                    kit::cola(t.alias.hover)
                } else {
                    egui::Color32::TRANSPARENT
                },
                egui::Stroke::new(
                    sica_core::theme::tokens::HAIRLINE,
                    if active {
                        kit::col(t.alias.business)
                    } else {
                        Level::L3.color(&t)
                    },
                ),
            );
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                *label,
                font.clone(),
                kit::col(if active {
                    t.alias.label[0]
                } else {
                    t.alias.label[2]
                }),
            );
            if resp.clicked() {
                picked = Some(i);
            }
        }
    });
    picked
}

/// Show a file *in* the OS file browser, selected, rather than opening it
/// in whatever application claims its extension. Only Explorer takes a
/// select flag, so elsewhere this opens the containing folder.
pub fn reveal_path(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn()
            .map(|_| ())
    }
    #[cfg(not(target_os = "windows"))]
    {
        open_path(path.parent().unwrap_or(path))
    }
}

/// Open a path in the OS file browser.
pub fn open_path(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";

    std::process::Command::new(program)
        .arg(path.as_os_str())
        .spawn()
        .map(|_| ())
}
