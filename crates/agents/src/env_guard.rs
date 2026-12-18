//! What a command the app starts may see of the environment (dsh port plan
//! 7.2, decision D3).
//!
//! The app's own environment holds provider keys, and a command the model
//! writes could print them into the conversation. Variables whose name
//! contains `KEY`, `PASSWORD`, `SECRET` or `TOKEN` are therefore withheld
//! from every shell command, background job and user hook, unless
//! `sica-settings/shell.toml` names them. An MCP server is not a shell
//! command: the person configured it, and it keeps what it inherits.

use std::path::PathBuf;

use tokio::process::Command;

const SENSITIVE: [&str; 4] = ["KEY", "PASSWORD", "SECRET", "TOKEN"];

/// `sica-settings/shell.toml`. An absent file is the defaults.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShellConfig {
    /// Withhold variables that look like secrets.
    pub scrub_env: bool,
    /// Names that are passed on all the same, such as `GH_TOKEN`.
    pub allow_env: Vec<String>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self { scrub_env: true, allow_env: Vec::new() }
    }
}

impl ShellConfig {
    pub fn path() -> PathBuf {
        sica_core::paths::settings_dir().join("shell.toml")
    }

    /// The file as it is now, read per command so a change applies at once.
    /// One that cannot be read withholds everything: a typo must not be what
    /// hands the keys out. The second value says what was wrong.
    pub fn load() -> (Self, Option<String>) {
        let path = Self::path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => return (Self::default(), Some(format!("{} unreadable: {e}", path.display()))),
        };
        match toml::from_str(&text) {
            Ok(cfg) => (cfg, None),
            Err(e) => (
                Self::default(),
                Some(format!(
                    "{} is not valid — secrets stay hidden from commands and its allow-list is \
                     ignored ({})",
                    path.display(),
                    e.to_string().lines().next().unwrap_or("parse error")
                )),
            ),
        }
    }

    fn withholds(&self, name: &str) -> bool {
        let upper = name.to_ascii_uppercase();
        self.scrub_env
            && SENSITIVE.iter().any(|s| upper.contains(s))
            && !self.allow_env.iter().any(|a| a.trim().eq_ignore_ascii_case(name))
    }

    /// The variables of this process a command does not get, by name.
    pub fn withheld(&self) -> Vec<String> {
        std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .filter(|name| self.withholds(name))
            .collect()
    }
}

/// [`ShellConfig::withheld`] for the settings as they are on disk now.
fn withheld() -> Vec<String> {
    ShellConfig::load().0.withheld()
}

pub fn scrub(cmd: &mut Command) {
    for name in withheld() {
        cmd.env_remove(name);
    }
}

/// Why a failed command may have missed a variable: `text` is the command
/// with what it printed. `None` when it mentions none that was withheld.
pub fn hint(text: &str) -> Option<String> {
    hint_for(&withheld(), text)
}

fn hint_for(withheld: &[String], text: &str) -> Option<String> {
    let mut named: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter_map(|word| withheld.iter().find(|n| n.eq_ignore_ascii_case(word)))
        .map(String::as_str)
        .collect();
    named.sort_unstable();
    named.dedup();
    (!named.is_empty()).then(|| {
        format!(
            "{} is set, but commands do not get variables that look like secrets. Do not look \
             for the value elsewhere: tell the user they can allow it in Settings › Integrations, \
             or with `allow_env` in sica-settings/shell.toml.",
            named.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_look_like_secrets_are_withheld_unless_allowed() {
        let cfg = ShellConfig { allow_env: vec!["gh_token".into()], ..Default::default() };
        for name in ["OPENAI_API_KEY", "aws_secret_access", "DB_PASSWORD", "NPM_TOKEN"] {
            assert!(cfg.withholds(name), "{name}");
        }
        for name in ["PATH", "GH_TOKEN", "TEMP", "SICA_SESSION_ID"] {
            assert!(!cfg.withholds(name), "{name}");
        }
        assert!(!ShellConfig { scrub_env: false, ..Default::default() }.withholds("X_KEY"));
    }

    #[test]
    fn the_hint_names_only_what_the_command_mentions() {
        let withheld = vec!["GH_TOKEN".to_string(), "X_KEY".to_string()];
        let hint = hint_for(&withheld, "gh: set the GH_TOKEN environment variable").unwrap();
        assert!(hint.starts_with("GH_TOKEN is set"), "{hint}");
        assert_eq!(hint_for(&withheld, "echo MY_GH_TOKENS"), None);
    }

    /// The whole path: a command run the way the tools run it cannot print a
    /// key the app holds.
    #[tokio::test]
    async fn a_command_cannot_print_a_key_the_app_holds() {
        const NAME: &str = "SICA_ENV_GUARD_TEST_API_KEY";
        std::env::set_var(NAME, "hunter2");
        let line = if cfg!(windows) { format!("echo [%{NAME}%]") } else { format!("echo [${NAME}]") };
        let out = crate::shell::shell_command(&line).output().await.unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(text.contains('[') && !text.contains("hunter2"), "{text}");
        std::env::remove_var(NAME);
    }
}
