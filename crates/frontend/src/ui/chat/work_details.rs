//! Work details (dsh port plan 6.4): how much of a turn's work the
//! transcript shows. Four modes, set in Settings › General.
//!
//! | Mode | While it runs | Once it is done |
//! | --- | --- | --- |
//! | Compact | a header naming the latest step | the header |
//! | Standard | every row | the header |
//! | Detailed | every row | every row |
//! | Verbose | every row | every row, bodies open except diffs |
//!
//! The header counts what the calls did ("2 reads, 1 command") and opens the
//! rows on a click. A reply is never folded, and a turn that failed starts
//! open: what went wrong is in those rows.

use crate::app::ToolChip;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkDetails {
    Compact,
    Standard,
    #[default]
    Detailed,
    Verbose,
}

impl WorkDetails {
    pub const ALL: [Self; 4] = [Self::Compact, Self::Standard, Self::Detailed, Self::Verbose];
    pub const LABELS: [&'static str; 4] = ["Compact", "Standard", "Detailed", "Verbose"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Standard => "standard",
            Self::Detailed => "detailed",
            Self::Verbose => "verbose",
        }
    }

    /// The stored mode. A settings file from before the modes has only the
    /// old switch: its Compact folded finished turns, which is Standard now.
    pub fn from_settings(stored: Option<&str>, old_compact: bool) -> Self {
        stored
            .and_then(|s| Self::ALL.into_iter().find(|m| m.as_str() == s))
            .unwrap_or(if old_compact { Self::Standard } else { Self::Detailed })
    }

    /// The rows sit behind a header.
    pub fn has_header(self, finished: bool) -> bool {
        match self {
            Self::Compact => true,
            Self::Standard => finished,
            Self::Detailed | Self::Verbose => false,
        }
    }

    /// A finished row starts with its body open.
    pub fn bodies_open(self) -> bool {
        self == Self::Verbose
    }
}

/// `(one, several)` for the kind of work a call is.
fn kind_of(skill: &str) -> (&'static str, &'static str) {
    match skill {
        "read-file" => ("read", "reads"),
        "glob" | "grep" => ("search", "searches"),
        "run-cli" | "run-pwsh" => ("command", "commands"),
        "write-file" | "edit-file" | "apply-patch" => ("edit", "edits"),
        "subagent" | "subagent-fork" | "ralph" | "agent-team" | "workflow" => ("agent", "agents"),
        "web-search" | "web-fetch" => ("web lookup", "web lookups"),
        _ => ("other call", "other calls"),
    }
}

/// "2 reads, 1 command", most frequent first. Calls made inside a call are
/// that call's own business and are not counted.
pub fn counts(chips: &[ToolChip]) -> String {
    let mut kinds: Vec<((&str, &str), usize)> = Vec::new();
    for chip in chips.iter().filter(|c| c.parent_id.is_none()) {
        let kind = kind_of(&chip.name);
        match kinds.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, n)) => *n += 1,
            None => kinds.push((kind, 1)),
        }
    }
    kinds.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    kinds
        .iter()
        .map(|((one, several), n)| format!("{n} {}", if *n == 1 { one } else { several }))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chip(name: &str, parent_id: Option<u64>) -> ToolChip {
        ToolChip { parent_id, finished: true, ..ToolChip::named(name) }
    }

    #[test]
    fn counts_the_turns_own_calls_by_kind() {
        let chips = [
            chip("run-cli", None),
            chip("read-file", None),
            chip("read-file", None),
            chip("subagent", None),
            chip("read-file", Some(3)),
        ];
        assert_eq!(counts(&chips), "2 reads, 1 command, 1 agent");
        assert_eq!(counts(&[]), "");
    }

    #[test]
    fn an_old_settings_file_keeps_its_display() {
        assert_eq!(WorkDetails::from_settings(None, false), WorkDetails::Detailed);
        assert_eq!(WorkDetails::from_settings(None, true), WorkDetails::Standard);
        assert_eq!(WorkDetails::from_settings(Some("verbose"), true), WorkDetails::Verbose);
        assert_eq!(WorkDetails::from_settings(Some("nonsense"), false), WorkDetails::Detailed);
        for m in WorkDetails::ALL {
            assert_eq!(WorkDetails::from_settings(Some(m.as_str()), false), m);
        }
    }
}
