//! The harness limits a person may change (dsh port plan 6.8):
//! `sica-settings/harness.toml`, edited in Settings › Skills › Harness.
//!
//! The backend reads the file once, at its first use, so a limit never
//! changes under a running turn and the tool descriptions that quote one
//! agree with it for as long as the process lives. A change applies at the
//! next start. An absent file, key or usable value is the default, and the
//! defaults are what these limits were as constants.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub tool_hops:          u32,
    pub command_seconds:    u32,
    pub command_output_kib: u32,
    pub jobs_per_session:   u32,
    pub job_window_kib:     u32,
    pub agents_running:     u32,
    pub spill_kib:          u32,
    pub prune_kib:          u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            tool_hops:          12,
            command_seconds:    30,
            command_output_kib: 32,
            jobs_per_session:   crate::jobs::MAX_JOBS_PER_SESSION as u32,
            job_window_kib:     (crate::jobs::OUTPUT_CAP / 1024) as u32,
            agents_running:     crate::crew::MAX_RUNNING as u32,
            spill_kib:          (crate::spill::SPILL_THRESHOLD / 1024) as u32,
            prune_kib:          (crate::compact::PRUNE_THRESHOLD / 1024) as u32,
        }
    }
}

/// One limit as the settings page shows it.
pub struct Knob {
    /// The key in the file.
    pub key:   &'static str,
    pub title: &'static str,
    pub help:  &'static str,
    pub unit:  &'static str,
    pub min:   u32,
    pub max:   u32,
    slot:      fn(&mut Limits) -> &mut u32,
}

impl Knob {
    pub fn of(&self, limits: &Limits) -> u32 {
        let mut l = *limits;
        *(self.slot)(&mut l)
    }

    /// `text` as a value for this limit, or what is wrong with it.
    pub fn parse(&self, text: &str) -> Result<u32, String> {
        text.trim()
            .parse::<u32>()
            .ok()
            .filter(|v| (self.min..=self.max).contains(v))
            .ok_or_else(|| format!("{} to {}", self.min, self.max))
    }
}

pub const KNOBS: [Knob; 8] = [
    Knob {
        key: "tool_hops",
        title: "Tool steps per turn",
        help: "How many times the model may call tools before the turn is ended for it.",
        unit: "steps",
        min: 1,
        max: 200,
        slot: |l| &mut l.tool_hops,
    },
    Knob {
        key: "command_seconds",
        title: "Command wait",
        help: "How long a command is waited for before it goes on as a background job. The \
               model can ask for longer, up to two minutes.",
        unit: "seconds",
        min: 5,
        max: 120,
        slot: |l| &mut l.command_seconds,
    },
    Knob {
        key: "command_output_kib",
        title: "Command output",
        help: "How much of each output stream the model is given. The rest is saved to a file \
               it can read.",
        unit: "KiB",
        min: 1,
        max: 256,
        slot: |l| &mut l.command_output_kib,
    },
    Knob {
        key: "jobs_per_session",
        title: "Background jobs",
        help: "Jobs one session may have running at once.",
        unit: "jobs",
        min: 1,
        max: 50,
        slot: |l| &mut l.jobs_per_session,
    },
    Knob {
        key: "job_window_kib",
        title: "Job output in memory",
        help: "Older output of a job moves to a file.",
        unit: "KiB",
        min: 16,
        max: 4096,
        slot: |l| &mut l.job_window_kib,
    },
    Knob {
        key: "agents_running",
        title: "Agents at once",
        help: "Background agents one session may have running. They share the model server, so \
               more of them does not mean faster.",
        unit: "agents",
        min: 1,
        max: 8,
        slot: |l| &mut l.agents_running,
    },
    Knob {
        key: "spill_kib",
        title: "Large result",
        help: "A tool result over this is saved to a file, and the model gets its beginning and \
               end.",
        unit: "KiB",
        min: 8,
        max: 512,
        slot: |l| &mut l.spill_kib,
    },
    Knob {
        key: "prune_kib",
        title: "Old tool result",
        help: "Results longer than this are shortened when the context runs low, before the \
               history is summarised.",
        unit: "KiB",
        min: 6,
        max: 256,
        slot: |l| &mut l.prune_kib,
    },
];

impl Limits {
    pub fn path() -> PathBuf {
        sica_core::paths::settings_dir().join("harness.toml")
    }

    /// What the file says, with a warning for each thing in it that could
    /// not be used.
    pub fn load_from(path: &Path) -> (Self, Vec<String>) {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(_) => (Self::default(), Vec::new()),
        }
    }

    fn parse(text: &str) -> (Self, Vec<String>) {
        let mut limits = Self::default();
        let table = match text.parse::<toml::Table>() {
            Ok(t) => t,
            Err(e) => {
                let why = e.to_string();
                let why = why.lines().next().unwrap_or("parse error").to_string();
                return (limits, vec![format!("harness.toml is not valid, using the defaults ({why})")]);
            }
        };
        let mut warnings = Vec::new();
        for (key, value) in &table {
            let Some(knob) = KNOBS.iter().find(|k| k.key == key) else {
                warnings.push(format!("harness.toml: no limit is called `{key}`"));
                continue;
            };
            match knob.parse(&value.to_string()) {
                Ok(v) => *(knob.slot)(&mut limits) = v,
                Err(range) => warnings
                    .push(format!("harness.toml: `{key}` must be {range}, using the default")),
            }
        }
        (limits, warnings)
    }

    pub fn command_wait(&self) -> Duration {
        Duration::from_secs(self.command_seconds.into())
    }
    pub fn command_output(&self) -> usize {
        self.command_output_kib as usize * 1024
    }
    pub fn job_window(&self) -> usize {
        self.job_window_kib as usize * 1024
    }
    pub fn spill(&self) -> usize {
        self.spill_kib as usize * 1024
    }
    pub fn prune(&self) -> usize {
        self.prune_kib as usize * 1024
    }
}

/// This process's limits.
pub fn get() -> &'static Limits {
    static LIMITS: OnceLock<Limits> = OnceLock::new();
    LIMITS.get_or_init(|| Limits::load_from(&Limits::path()).0)
}

/// `text` with the default command limits it quotes replaced by this
/// process's.
pub fn quoted(text: &'static str) -> String {
    let l = get();
    text.replace("30 s timeout", &format!("{} s timeout", l.command_seconds))
        .replace("32 KiB output", &format!("{} KiB output", l.command_output_kib))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The numbers every recording, doc and test was made with.
    #[test]
    fn the_defaults_are_what_the_constants_were() {
        let d = Limits::default();
        assert_eq!(d.tool_hops, 12);
        assert_eq!(d.command_wait(), Duration::from_secs(30));
        assert_eq!(d.command_output(), 32 * 1024);
        assert_eq!(d.jobs_per_session, 10);
        assert_eq!(d.job_window(), 256 * 1024);
        assert_eq!(d.agents_running, 2);
        assert_eq!(d.spill(), 48 * 1024);
        assert_eq!(d.prune(), 8 * 1024);
        for k in &KNOBS {
            assert!(k.parse(&k.of(&d).to_string()).is_ok(), "{} default out of range", k.key);
        }
    }

    #[test]
    fn a_bad_value_costs_only_itself() {
        let (l, w) = Limits::parse("tool_hops = 40\nprune_kib = 1\nspill_kib = \"x\"\nwhat = 3\n");
        assert_eq!(l, Limits { tool_hops: 40, ..Limits::default() });
        assert_eq!(w.len(), 3, "{w:?}");
        let (l, w) = Limits::parse("tool_hops = ");
        assert_eq!((l, w.len()), (Limits::default(), 1));
    }

    #[test]
    fn the_descriptions_quote_the_limits_they_describe() {
        for d in [crate::builtins::RUN_CLI_DESCRIPTION, crate::builtins::RUN_PWSH_DESCRIPTION] {
            assert!(d.contains("30 s timeout") && d.contains("32 KiB output"), "{d}");
            assert_eq!(quoted(d), d, "the defaults leave the text as it is");
        }
    }
}
