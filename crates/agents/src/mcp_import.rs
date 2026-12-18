//! Copy MCP servers the person already set up for Claude Code or Codex (dsh
//! port plan 7.3).
//!
//! What is taken is the name, the command and its arguments. Environment
//! values and headers stay where they are, because that is where keys are;
//! a server that had some is imported with their names, so the person knows
//! what to fill in. Only servers started as a command can be used here: the
//! client speaks stdio.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// One server found in another tool's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub name:    String,
    /// `Claude Code` or `Codex`.
    pub from:    &'static str,
    pub command: String,
    pub args:    Vec<String>,
    /// Variables it was given there, by name.
    pub env:     Vec<String>,
    /// Why it cannot be imported.
    pub problem: Option<String>,
}

impl Candidate {
    fn read(name: &str, from: &'static str, server: &Value) -> Self {
        let text = |key: &str| server.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let command = text("command");
        let args = server
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let env = server
            .get("env")
            .and_then(Value::as_object)
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        let problem = command.is_empty().then(|| match text("url").is_empty() {
            true => "names no command".to_string(),
            false => "is reached by URL, which this app cannot do yet".to_string(),
        });
        let name = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        Self { name, from, command, args, env, problem }
    }

    pub fn command_line(&self) -> String {
        format!("{} {}", self.command, self.args.join(" ")).trim().to_string()
    }

    fn file(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.toml", self.name))
    }

    /// Write it as `<dir>/<name>.toml`. Never over a file that is there.
    pub fn write(&self, dir: &Path) -> Result<PathBuf, String> {
        if let Some(p) = &self.problem {
            return Err(format!("{} {p}", self.name));
        }
        #[derive(serde::Serialize)]
        struct File<'a> {
            command: &'a str,
            args:    &'a [String],
            enabled: bool,
        }
        let path = self.file(dir);
        if path.exists() {
            return Err(format!("{} is already configured", self.name));
        }
        let mut body = format!("# Imported from {}.\n", self.from);
        body += &toml::to_string(&File { command: &self.command, args: &self.args, enabled: true })
            .map_err(|e| e.to_string())?;
        if !self.env.is_empty() {
            body += "\n# It had these variables there. Their values were not copied.\n[env]\n";
            for name in &self.env {
                body += &format!("# {name:?} = \"\"\n");
            }
        }
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(path)
    }
}

/// Claude Code's `.claude.json`: servers for every folder, then each
/// project's own.
fn from_claude(text: &str) -> Vec<Candidate> {
    let Ok(doc) = serde_json::from_str::<Value>(text) else { return Vec::new() };
    let projects = doc.get("projects").and_then(Value::as_object);
    std::iter::once(&doc)
        .chain(projects.into_iter().flat_map(|p| p.values()))
        .filter_map(|scope| scope.get("mcpServers")?.as_object())
        .flatten()
        .map(|(name, server)| Candidate::read(name, "Claude Code", server))
        .collect()
}

/// Codex's `config.toml`.
fn from_codex(text: &str) -> Vec<Candidate> {
    let Ok(doc) = toml::from_str::<Value>(text) else { return Vec::new() };
    doc.get("mcp_servers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, server)| Candidate::read(name, "Codex", server))
        .collect()
}

/// Every server the two tools know, one per name, and what `dir` already
/// has marked as such.
pub fn scan(dir: &Path) -> Vec<Candidate> {
    let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) else {
        return Vec::new();
    };
    let read = |rel: &str| std::fs::read_to_string(Path::new(&home).join(rel)).unwrap_or_default();
    let mut found = from_claude(&read(".claude.json"));
    found.extend(from_codex(&read(".codex/config.toml")));
    merge(found, dir)
}

fn merge(found: Vec<Candidate>, dir: &Path) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for mut c in found {
        if out.iter().any(|o| o.name.eq_ignore_ascii_case(&c.name)) {
            continue;
        }
        if c.file(dir).exists() {
            c.problem = Some("is already configured".into());
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_files_are_read_and_no_value_of_a_variable_is_kept() {
        let claude = r#"{
            "mcpServers": {
                "files": {"type":"stdio","command":"npx","args":["-y","srv","."],"env":{"API_KEY":"sk-1"}},
                "remote": {"type":"http","url":"https://example.test/mcp","headers":{"Authorization":"sk-2"}}
            },
            "projects": {"C:/a": {"mcpServers": {"local db": {"command":"db"}, "files": {"command":"other"}}}}
        }"#;
        let codex = "model = \"x\"\n[mcp_servers.repl]\ncommand = \"node\"\nargs = [\"r.js\"]\n\
                     [mcp_servers.repl.env]\nTOKEN = \"sk-3\"\n";
        let dir = std::env::temp_dir().join(format!("sica-mcp-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut found = from_claude(claude);
        found.extend(from_codex(codex));
        let found = merge(found, &dir);
        let names: Vec<&str> = found.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["files", "remote", "local_db", "repl"], "one per name, the first wins");
        assert!(found[1].problem.as_deref().unwrap().contains("URL"));
        assert!(!format!("{found:?}").contains("sk-"), "{found:?}");

        let path = found[0].write(&dir).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("API_KEY") && !text.contains("sk-"), "{text}");
        let cfg: crate::mcp::ServerConfig = toml::from_str(&text).unwrap();
        assert_eq!((cfg.command.as_str(), cfg.args.len(), cfg.enabled), ("npx", 3, true));
        assert!(cfg.env.is_empty());
        assert!(found[0].write(&dir).unwrap_err().contains("already"));
        assert!(merge(found, &dir)[0].problem.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
