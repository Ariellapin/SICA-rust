//! Settings › Integrations (§7.2) — the optional, opt-in files.
//!
//! Every integration this app has is **a file that is absent by default**:
//! an MCP server per TOML, `.sica/hooks.json`, `web.toml`, and the two
//! skills that only register when their markdown exists. That is the whole
//! organising idea of the section, and dsh's "Overridden / Reset to default"
//! pair has no meaning here — a card *is* its file, so the card reads it,
//! writes it, and can open it.
//!
//! Status is derived rather than asked for. The frontend and backend always
//! share a machine, so the file half is read straight from disk; the *live*
//! half comes from the catalogue the backend already sends — an MCP server
//! that started has its tools in it, under `mcp__<server>__<tool>`. That
//! saves a request, and it cannot disagree with what the model can actually
//! call, because it is the same list.
//!
//! Almost everything here needs the backend restarted to take effect: the
//! registry is built once at startup. Rows say so rather than pretending
//! otherwise (dsh's `applies: restart` badge).

use std::path::{Path, PathBuf};

use egui::Layout;

use sica_core::creds;
use sica_core::paths::{skills_dir, workspace_root};

use crate::app::App;
use crate::ui::icons::Icon;
use crate::ui::kit::{self, Level, Weight};

use super::{open_path, row, section, set_toml_key};

pub fn draw(app: &mut App, ui: &mut egui::Ui) {
    mcp_servers(app, ui);
    hooks(app, ui);
    web_search(app, ui);
    commands(app, ui);
    optional_skills(app, ui);
    ui.add_space(24.0);
}

/// A short "restart the backend" note, for the rows where it is true.
fn restart_note(ui: &mut egui::Ui, t: &sica_core::theme::Theme) {
    kit::label(
        ui,
        kit::txt(
            "Takes effect when the backend restarts",
            11.0,
            Weight::Regular,
            kit::col(t.alias.label[3]),
        ),
    );
}

// ---------------------------------------------------------------------------
// MCP
// ---------------------------------------------------------------------------

struct McpRow {
    name:    String,
    path:    PathBuf,
    command: String,
    enabled: bool,
    /// Tools this server contributed to the catalogue. `0` with `enabled`
    /// means it did not start, or started with nothing to offer.
    tools:   usize,
    /// The file could not be parsed; the reason is the card's whole story.
    error:   Option<String>,
    /// Its file, parsed.
    config:  Option<agents::mcp::ServerConfig>,
    /// What the backend said about this server at startup — the `Failed`
    /// reason (§7.2), kept from the WARN log line that named it.
    note:    Option<String>,
}

fn mcp_rows(app: &App) -> Vec<McpRow> {
    let dir = agents::mcp::config_dir();
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else { return out };
    let mut paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("toml"))
        .collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        let prefix = format!("mcp__{name}__");
        let tools = app
            .chat
            .slash
            .entries
            .iter()
            .filter(|e| e.name.starts_with(&prefix) && !e.name.ends_with("__load_tools"))
            .count();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        // The newest backend warning that names this server — the reason
        // a Failed card can give instead of "see the log".
        let note = app
            .mcp_notes
            .iter()
            .rev()
            .find(|m| m.contains(&format!("{name}:")) || m.contains(&format!("`{name}`")) || m.contains(&format!(" {name} ")))
            .cloned();
        match toml::from_str::<agents::mcp::ServerConfig>(&text) {
            Ok(cfg) => out.push(McpRow {
                name,
                path,
                command: format!("{} {}", cfg.command, cfg.args.join(" ")).trim().to_string(),
                enabled: cfg.enabled,
                tools,
                error: None,
                config: Some(cfg),
                note,
            }),
            Err(e) => out.push(McpRow {
                name,
                path,
                command: String::new(),
                enabled: false,
                tools,
                error: Some(e.to_string()),
                config: None,
                note,
            }),
        }
    }
    out
}

fn mcp_servers(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    section(ui, "MCP servers");
    let dir = agents::mcp::config_dir();
    let rows = mcp_rows(app);

    if rows.is_empty() {
        ui.add_space(8.0);
        kit::label(
            ui,
            kit::txt(
                format!(
                    "None configured. One TOML per server under {} — `command`, \
                     `args`, `env`, `cwd`, `enabled` — each bridged as \
                     mcp__<server>__<tool>.",
                    dir.display()
                ),
                12.0,
                Weight::Regular,
                kit::col(t.alias.label[2]),
            ),
        );
    }

    let mut change: Option<(PathBuf, &str, String)> = None;
    let mut test = None;
    for r in &rows {
        let detail = match &r.error {
            Some(e) => format!("unreadable — {e}"),
            None if !r.enabled => format!("{} · disabled", r.command),
            None if r.tools > 0 => format!(
                "{} · started, {} tool{}",
                r.command,
                r.tools,
                if r.tools == 1 { "" } else { "s" }
            ),
            None => match &r.note {
                Some(note) => format!("{} · failed: {}", r.command, kit::one_line(note, 120)),
                None => format!("{} · no tools registered — see the log for why", r.command),
            },
        };
        let probe = app.mcp_probes.get(&r.name);
        let detail = match probe {
            None => detail,
            Some(None) => format!("{detail}\nTesting…"),
            Some(Some(Err(e))) => format!("{detail}\nTest failed: {}", kit::one_line(e, 200)),
            Some(Some(Ok(names))) => {
                format!("{detail}\nTest passed: {} tools — {}", names.len(), kit::one_line(&names.join(", "), 200))
            }
        };
        let mut enabled = r.enabled;
        let path = r.path.clone();
        let broken = r.error.is_some();
        row(ui, &r.name, &detail, |ui| {
            if kit::button(ui, "Open", kit::Variant::Ghost, kit::Size::Sm).clicked() {
                let _ = open_path(&path);
            }
            if !broken && ui.checkbox(&mut enabled, "").changed() {
                change = Some((path.clone(), "enabled", enabled.to_string()));
            }
            let Some(config) = &r.config else { return };
            let idle = !matches!(probe, Some(None));
            if kit::button_enabled(ui, "Test", kit::Variant::Ghost, kit::Size::Sm, idle)
                .on_hover_text("Start it, list its tools and stop it")
                .clicked()
            {
                test = Some((r.name.clone(), config.clone()));
            }
            let on_demand = config.tool_loading == agents::mcp::ToolLoading::OnDemand;
            if kit::pill(ui, "On demand", on_demand)
                .on_hover_text(
                    "List its tools by name only and let the model read the details when it needs \
                     them. For a server with many tools.",
                )
                .clicked()
            {
                let to = if on_demand { "full" } else { "on-demand" };
                change = Some((path.clone(), "tool_loading", format!("{to:?}")));
            }
        });
    }
    if let Some((name, config)) = test {
        app.mcp_probes.insert(name.clone(), None);
        app.send(crate::supervisor::UiCommand::ProbeMcp { name, config });
    }
    import_servers(app, ui, &dir);
    if let Some((path, key, value)) = change {
        match set_toml_key::<agents::mcp::ServerConfig>(&path, key, &value) {
            // The file is the source of truth, so the toggle rewrites it
            // rather than keeping a second copy of the answer in the UI.
            Ok(()) => app.show_toast(
                crate::ui::icons::Icon::Check,
                "Saved — restart the backend to apply",
                3000,
            ),
            Err(e) => app.show_toast(crate::ui::icons::Icon::Warning, e, 6000),
        }
    }
    if !rows.is_empty() {
        ui.add_space(6.0);
        restart_note(ui, &t);
    }
    ui.add_space(10.0);
    kit::hairline(ui, Level::L1);
}

/// Offer the servers Claude Code and Codex already have (port plan 7.3).
/// Their files are read only once the person asks, and the dialog names
/// every command that would run.
fn import_servers(app: &mut App, ui: &mut egui::Ui, dir: &Path) {
    type Found = Option<Vec<agents::mcp_import::Candidate>>;
    let id = egui::Id::new("mcp_import");
    row(
        ui,
        "Import servers",
        "Copy the MCP servers set up for Claude Code or Codex. Names, commands and arguments are \
         copied; keys and other variables are not.",
        |ui| {
            if kit::button(ui, "Import…", kit::Variant::Outline, kit::Size::Sm).clicked() {
                let found: Found = Some(agents::mcp_import::scan(dir));
                ui.ctx().data_mut(|d| d.insert_temp(id, found));
            }
        },
    );
    let Some(found) = ui.ctx().data(|d| d.get_temp::<Found>(id)).flatten() else { return };
    let t = app.theme;
    let usable: Vec<_> = found.iter().filter(|c| c.problem.is_none()).collect();
    let mut go = false;
    let mut cancel = false;
    let out = kit::modal(ui.ctx(), id.with("modal"), "Import MCP servers", 620.0, true, |ui| {
        let note = |ui: &mut egui::Ui, text: &str| {
            let text = kit::txt(text, 12.0, Weight::Regular, kit::col(t.alias.label[2]));
            ui.add(egui::Label::new(text).wrap());
        };
        match usable.len() {
            0 if found.is_empty() => note(ui, "Neither Claude Code nor Codex has an MCP server set up."),
            0 => note(ui, "None of these can be imported."),
            _ => note(ui, "These commands will run every time the backend starts:"),
        }
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for c in &found {
                ui.add_space(6.0);
                kit::label(
                    ui,
                    kit::txt(
                        format!("{} · {}", c.name, c.from),
                        13.0,
                        Weight::Medium,
                        kit::col(t.alias.label[0]),
                    ),
                );
                match &c.problem {
                    Some(p) => note(ui, &format!("Skipped: it {p}.")),
                    None => {
                        let line = kit::mono(c.command_line(), 12.0, kit::col(t.alias.label[1]));
                        ui.add(egui::Label::new(line).wrap());
                        if !c.env.is_empty() {
                            note(ui, &format!("Needs values you fill in: {}", c.env.join(", ")));
                        }
                    }
                }
            }
        });
        ui.add_space(8.0);
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            let label = format!("Import {}", usable.len());
            go = !usable.is_empty()
                && kit::button(ui, &label, kit::Variant::Primary, kit::Size::Md).clicked();
            cancel = kit::button(ui, "Cancel", kit::Variant::Ghost, kit::Size::Md).clicked();
        });
    });
    if go {
        let failed: Vec<String> = usable.iter().filter_map(|c| c.write(dir).err()).collect();
        if failed.is_empty() {
            app.show_toast(Icon::Check, "Imported — restart the backend to start them", 3500);
        } else {
            app.show_toast(Icon::Warning, failed.join("; "), 6000);
        }
    }
    if go || cancel || out.dismissed {
        ui.ctx().data_mut(|d| d.insert_temp::<Found>(id, None));
    }
}

// ---------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------

fn hooks(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    section(ui, "Hooks");
    // Discovered under the *working* directory, so a project brings its own.
    let path = sica_core::paths::working_dir().join(".sica").join("hooks.json");
    let summary = match std::fs::read_to_string(&path) {
        Ok(body) => hook_summary(&body),
        Err(_) => format!("No file at {}", path.display()),
    };
    let open_path_buf = path.clone();
    row(
        ui,
        ".sica/hooks.json",
        &summary,
        |ui| {
            if kit::button(ui, "Open", kit::Variant::Outline, kit::Size::Sm).clicked() {
                let _ = open_path(&open_path_buf);
            }
        },
    );
    ui.add_space(6.0);
    kit::label(
        ui,
        kit::txt(
            "Read once at backend start, in Claude Code's schema. A hook that \
             fails to spawn, times out or writes non-JSON abstains — a broken \
             script must not become a permission decision.",
            11.0,
            Weight::Regular,
            kit::col(t.alias.label[3]),
        ),
    );
    ui.add_space(10.0);
    kit::hairline(ui, Level::L1);
    let _ = app;
}

// ---------------------------------------------------------------------------
// Web search
// ---------------------------------------------------------------------------

const PROVIDERS: [&str; 3] = ["brave", "exa", "tavily"];

/// What the commands the agent runs may see of the environment (port plan
/// 7.2). Read per command, so nothing here waits for a restart.
fn commands(app: &mut App, ui: &mut egui::Ui) {
    use agents::env_guard::{withheld, ShellConfig};
    section(ui, "Commands");
    let path = ShellConfig::path();
    let (cfg, problem) = ShellConfig::load();
    let mut change: Option<(&str, String)> = None;

    let hidden = withheld();
    let detail = match (&problem, hidden.is_empty()) {
        (Some(p), _) => p.clone(),
        (None, false) => format!(
            "Commands run without variables whose name contains KEY, PASSWORD, SECRET or TOKEN. \
             Hidden now: {}",
            hidden.join(", ")
        ),
        (None, true) => "Commands run without variables whose name contains KEY, PASSWORD, \
                         SECRET or TOKEN. None is hidden now."
            .into(),
    };
    let mut on = cfg.scrub_env;
    row(ui, "Hide secrets from commands", &detail, |ui| {
        if ui.checkbox(&mut on, "").changed() {
            change = Some(("scrub_env", on.to_string()));
        }
    });

    let draft_id = ui.id().with("allow_env_draft");
    let stored = cfg.allow_env.join(", ");
    let mut draft: String =
        ui.ctx().data(|d| d.get_temp(draft_id)).unwrap_or_else(|| stored.clone());
    row(
        ui,
        "Allowed anyway",
        "Variable names commands may still see, separated by commas, such as GH_TOKEN.",
        |ui| {
            let save = kit::button_enabled(
                ui,
                "Save",
                kit::Variant::Outline,
                kit::Size::Sm,
                draft != stored,
            );
            if save.clicked() {
                let names: Vec<&str> =
                    draft.split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
                change = Some(("allow_env", format!("{names:?}")));
            }
            let field = egui::TextEdit::singleline(&mut draft).hint_text("none").desired_width(200.0);
            if ui.add(field).changed() {
                ui.ctx().data_mut(|d| d.insert_temp(draft_id, draft.clone()));
            }
        },
    );
    if let Some((key, value)) = change {
        match set_toml_key::<ShellConfig>(&path, key, &value) {
            Ok(()) => {
                ui.ctx().data_mut(|d| d.remove::<String>(draft_id));
                app.show_toast(crate::ui::icons::Icon::Check, "Saved — applies from the next command", 2500);
            }
            Err(e) => app.show_toast(crate::ui::icons::Icon::Warning, e, 6000),
        }
    }
    ui.add_space(10.0);
    kit::hairline(ui, Level::L1);
}

fn web_search(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    section(ui, "Web search");
    let path = agents::web::config_path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let cfg: toml::Value = toml::from_str(&text).unwrap_or(toml::Value::Table(Default::default()));
    let provider = cfg
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("brave")
        .to_string();
    let stored_key = cfg.get("api_key").and_then(|v| v.as_str()).unwrap_or("");

    // The key is **write-only** (§14.6): the card says whether one is
    // configured and where it came from, never what it is. A value like
    // `${BRAVE_API_KEY}` is a reference resolved per request, so "not set"
    // here means the variable is unset, not that the file is empty.
    let status = key_status(stored_key);

    let mut picked: Option<&str> = None;
    let current = provider.clone();
    row(ui, "Provider", &status, |ui| {
        ui.with_layout(Layout::left_to_right(egui::Align::Center), |ui| {
            for p in PROVIDERS {
                if kit::pill(ui, p, p == current).clicked() {
                    picked = Some(p);
                }
            }
        });
    });

    let draft_id = ui.id().with("web_key_draft");
    let mut draft: String = ui.ctx().data(|d| d.get_temp(draft_id).unwrap_or_default());
    let mut save = false;
    row(
        ui,
        "API key",
        "Stored in sica-settings/web.toml. Enter ${VAR} to keep the secret in \
         the environment instead — it is re-read on every search, so rotating \
         it needs no restart.",
        |ui| {
            if kit::button(ui, "Save", kit::Variant::Outline, kit::Size::Sm).clicked() {
                save = true;
            }
            // A `${VAR}` reference is a name, not a secret, so it stays
            // readable while it is typed.
            let masked = !draft.starts_with("${");
            let field = egui::TextEdit::singleline(&mut draft)
                .password(masked)
                .hint_text("key or ${VAR}")
                .desired_width(200.0);
            if ui.add(field).changed() {
                ui.ctx().data_mut(|d| d.insert_temp(draft_id, draft.clone()));
            }
        },
    );

    if picked.is_some() || save {
        let provider = picked.unwrap_or(&provider).to_string();
        let key = if save && !draft.trim().is_empty() {
            draft.trim().to_string()
        } else {
            stored_key.to_string()
        };
        let endpoint = cfg.get("endpoint").and_then(|v| v.as_str()).unwrap_or("");
        let mut body = format!("provider = {provider:?}\napi_key  = {key:?}\n");
        if !endpoint.is_empty() {
            body.push_str(&format!("endpoint = {endpoint:?}\n"));
        }
        match sica_core::atomic::atomic_write(&path, body.as_bytes()) {
            Ok(()) => {
                if save {
                    ui.ctx().data_mut(|d| d.insert_temp(draft_id, String::new()));
                }
                app.show_toast(crate::ui::icons::Icon::Check, "web.toml saved", 2500);
            }
            Err(e) => app.show_toast(crate::ui::icons::Icon::Warning, e.to_string(), 6000),
        }
    }

    let open = path.clone();
    row(ui, "Configuration file", &path.display().to_string(), move |ui| {
        if kit::button(ui, "Open", kit::Variant::Ghost, kit::Size::Sm).clicked() {
            let _ = open_path(&open);
        }
    });
    ui.add_space(10.0);
    kit::hairline(ui, Level::L1);
    let _ = t;
}

// ---------------------------------------------------------------------------
// Opt-in skills
// ---------------------------------------------------------------------------

/// The skills a doc switches on. The first four are off until one does:
/// they spend many LLM conversations per call, or catalogue tokens on every
/// request. `memory` is the other way round — seeded on, because remembering
/// is the point — but the switch is the same: the presence of the file, and
/// turning it off renames rather than deletes.
const OPTIONAL: [(&str, &str); 7] = [
    (
        "workflow",
        "Model-written orchestration scripts (harness §12.5). One call can \
         spend 32 child conversations, and the scripting reference costs \
         ~575 tokens on every request while it is on.",
    ),
    (
        "agent-team",
        "A named team of children answering one brief (harness §12.7). Each \
         call is several full conversations.",
    ),
    (
        "team-tasks",
        "A task board shared with the agents a session starts: task-create / \
         -list / -get / -update. Four catalogue entries on every request \
         while on; worth it when several agents split one job.",
    ),
    (
        "schedule",
        "Reminders that return as follow-up messages (harness §12.8): \
         schedule-create / -list / -delete. Three catalogue entries cost \
         every request ~250 tokens while on; reminders already in a log \
         are delivered either way.",
    ),
    (
        "scheduled-tasks",
        "Tasks that send a message on a schedule, to this session or a new \
         one, and survive restarts: scheduled-task-create / -list / -edit. \
         Three catalogue entries on every request while on; tasks that exist \
         run either way, and Settings › Scheduled tasks lists them.",
    ),
    (
        "apply-patch",
        "Several file changes in one call, as a Codex-style patch that is \
         written only if all of it applies. Off until model-eval shows the \
         model writes the format reliably; one catalogue entry while on.",
    ),
    (
        "memory",
        "The model's memory tools: remember / recall / forget. On by \
         default. Turning them off keeps what is already remembered in the \
         prompt — Settings › Memory has that switch.",
    ),
];

fn optional_skills(app: &mut App, ui: &mut egui::Ui) {
    let t = app.theme;
    section(ui, "Optional skills");
    let dir = skills_dir();
    let mut change: Option<(PathBuf, PathBuf)> = None;
    for (name, detail) in OPTIONAL {
        let on_path = dir.join(format!("{name}.md"));
        let off_path = dir.join(format!("{name}.md.off"));
        let present = on_path.exists();
        let available = present || off_path.exists();
        let mut enabled = present;
        let detail = if available {
            detail.to_string()
        } else {
            format!("{detail} No skills/{name}.md in this workspace.")
        };
        row(ui, name, &detail, |ui| {
            if !available {
                kit::label(
                    ui,
                    kit::txt("not installed", 12.0, Weight::Regular, kit::col(t.alias.label[3])),
                );
                return;
            }
            if ui.checkbox(&mut enabled, "").changed() {
                change = Some(if enabled {
                    (off_path.clone(), on_path.clone())
                } else {
                    (on_path.clone(), off_path.clone())
                });
            }
        });
    }
    if let Some((from, to)) = change {
        match std::fs::rename(&from, &to) {
            Ok(()) => app.show_toast(
                crate::ui::icons::Icon::Check,
                "Saved — restart the backend to apply",
                3000,
            ),
            Err(e) => app.show_toast(crate::ui::icons::Icon::Warning, e.to_string(), 6000),
        }
    }
    ui.add_space(6.0);
    restart_note(ui, &t);
    ui.add_space(4.0);
    kit::label(
        ui,
        kit::txt(
            format!("Files live in {}", workspace_root().join("skills").display()),
            11.0,
            Weight::Regular,
            kit::col(t.alias.label[3]),
        ),
    );
}

/// One line describing what a hooks file holds: the events it matches and
/// how many commands each has. Never the commands themselves — this card is
/// a status, and the file is one click away.
fn hook_summary(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return "unreadable — not valid JSON".to_string();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(map) = v.get("hooks").and_then(|h| h.as_object()) {
        for (event, entries) in map {
            let n = entries
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|m| {
                            m.get("hooks").and_then(|h| h.as_array()).map(Vec::len).unwrap_or(1)
                        })
                        .sum::<usize>()
                })
                .unwrap_or(0);
            parts.push(format!("{event} ({n})"));
        }
    }
    if parts.is_empty() {
        "The file has no hooks in it".to_string()
    } else {
        parts.join(" · ")
    }
}

/// What the card says about a configured key — **never the key** (§14.6).
/// A `${VAR}` reference reports where the value came from, or names the
/// variable that still has to be set.
fn key_status(stored: &str) -> String {
    match creds::describe(stored) {
        creds::Status::Absent => "Not set".to_string(),
        creds::Status::Configured(creds::Source::Literal) => "Configured · in file".to_string(),
        creds::Status::Configured(creds::Source::Env(name)) => {
            format!("Configured · environment ({name})")
        }
        creds::Status::Configured(creds::Source::File(name)) => {
            format!("Configured · sica-settings/.env ({name})")
        }
        creds::Status::Unresolved(name) => format!("{name} is not set"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sica-int-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The card writes the file the user hand-wrote, so the toggle has to
    /// leave everything it did not change alone — comments included.
    #[test]
    fn toggling_a_server_preserves_the_rest_of_its_file() {
        let dir = temp_dir("toggle");
        let path = dir.join("fs.toml");
        let original = "# my notes
command = \"npx\"
args = [\"-y\", \"pkg\"]
enabled = true
";
        std::fs::write(&path, original).unwrap();

        set_toml_key::<agents::mcp::ServerConfig>(&path, "enabled", "false").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my notes"), "a comment was lost: {text}");
        assert!(text.contains("args = [\"-y\", \"pkg\"]"));
        assert!(text.contains("enabled = false"));
        assert_eq!(text.matches("enabled").count(), 1, "no duplicate key");

        // And back, which is what the checkbox does.
        set_toml_key::<agents::mcp::ServerConfig>(&path, "enabled", "true").unwrap();
        let cfg: agents::mcp::ServerConfig =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.command, "npx");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that never mentioned `enabled` relied on the default; writing
    /// the key is the only way to say "off".
    #[test]
    fn toggling_a_file_without_the_key_appends_it() {
        let dir = temp_dir("append");
        let path = dir.join("fs.toml");
        std::fs::write(&path, "command = \"npx\"
").unwrap();
        set_toml_key::<agents::mcp::ServerConfig>(&path, "enabled", "false").unwrap();
        let cfg: agents::mcp::ServerConfig =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!cfg.enabled);

        // Above the first table: at the end of the file it would be a
        // variable of the server's.
        std::fs::write(&path, "command = \"npx\"\n[env]\nA = \"1\"\n").unwrap();
        set_toml_key::<agents::mcp::ServerConfig>(&path, "enabled", "false").unwrap();
        let cfg: agents::mcp::ServerConfig =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.env.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_hooks_card_counts_commands_per_event() {
        let body = r#"{"hooks":{"PreToolUse":[{"matcher":"write-file","hooks":[
            {"type":"command","command":"a"},{"type":"command","command":"b"}]}]}}"#;
        assert_eq!(hook_summary(body), "PreToolUse (2)");
        assert_eq!(hook_summary("{}"), "The file has no hooks in it");
        assert!(hook_summary("{not json").starts_with("unreadable"));
        // The commands themselves are never in the summary — the file is one
        // click away and this is a status line.
        assert!(!hook_summary(body).contains('a'));
    }

    /// The card must never be able to print the key. Every branch answers
    /// with a state, and the reference branch names only the variable.
    #[test]
    fn the_key_status_never_reveals_the_key() {
        assert_eq!(key_status(""), "Not set");
        assert_eq!(key_status("   "), "Not set");
        let secret = "sk-do-not-print-me";
        assert_eq!(key_status(secret), "Configured · in file");
        assert!(!key_status(secret).contains(secret));

        let name = format!("SICA_INT_TEST_{}", std::process::id());
        assert_eq!(key_status(&format!("${{{name}}}")), format!("{name} is not set"));
        std::env::set_var(&name, "value");
        let status = key_status(&format!("${{{name}}}"));
        assert_eq!(status, format!("Configured · environment ({name})"));
        assert!(!status.contains("value"));
        std::env::remove_var(&name);
    }
}
