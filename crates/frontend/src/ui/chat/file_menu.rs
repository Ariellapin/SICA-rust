//! The right-click menu of a file (dsh port plan 6.5): produced-file chips,
//! tool rows that name a path, and images in a sent message.

use std::path::PathBuf;

use egui::{Rect, Vec2};

use crate::app::{App, LogKind};
use crate::ui::kit;

/// An open menu: the file, and where the pointer was.
#[derive(Clone)]
pub struct FileMenu {
    pub path:   PathBuf,
    pub anchor: Rect,
    /// Offer `@path` for the next message. An attachment is already in the
    /// conversation, and its path names nothing the person would type.
    pub mention: bool,
}

/// Open the menu when `resp` was right-clicked.
pub fn on_secondary(app: &mut App, resp: &egui::Response, path: PathBuf, mention: bool) {
    if resp.secondary_clicked() {
        app.file_menu = Some(FileMenu { path, anchor: pointer_anchor(resp), mention });
    }
}

/// A menu opened by a right-click hangs from the pointer, not from the row.
pub fn pointer_anchor(resp: &egui::Response) -> Rect {
    let at = resp.interact_pointer_pos().unwrap_or(resp.rect.left_bottom());
    Rect::from_min_size(at, Vec2::ZERO)
}

pub fn draw(app: &mut App, ctx: &egui::Context) {
    let Some(m) = app.file_menu.clone() else { return };
    let mut items = vec![
        kit::MenuItem::new("Open"),
        kit::MenuItem::new("Show in folder"),
        kit::MenuItem::new("Copy path"),
    ];
    if m.mention {
        items.push(kit::MenuItem::new("Mention in message").sep_above(true));
    }
    let mut open = true;
    let picked = kit::menu(
        ctx,
        egui::Id::new("file_menu"),
        m.anchor,
        kit::MenuSide::Below,
        200.0,
        &items,
        &mut open,
    );
    let outcome = match picked {
        Some(0) => crate::ui::open_path_public(&m.path),
        Some(1) => crate::ui::settings::reveal_path(&m.path),
        Some(2) => {
            ctx.output_mut(|o| o.copied_text = m.path.display().to_string());
            Ok(())
        }
        Some(3) => {
            app.mention_path(&m.path);
            Ok(())
        }
        _ => Ok(()),
    };
    if let Err(e) = outcome {
        app.push_log(LogKind::Warn, format!("could not open {}: {e}", m.path.display()));
    }
    if !open {
        app.file_menu = None;
    }
}
