//! `/command` and `@path` decoration inside a user message (§3.1).
//!
//! dsh renders these as inline chips in a contenteditable; `TextEdit` cannot
//! embed widgets, so — as the guide's §13 concedes — they are painted as
//! coloured runs, which is what dsh itself does once the message is sent.

use egui::{text::LayoutJob, Color32, FontId, TextFormat};

/// Lay out `text` with `/name` (leading token only, as `agents::invoke`
/// resolves it) and `@path` runs in `accent`.
pub fn job(text: &str, base: Color32, accent: Color32, font: FontId) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let plain = TextFormat {
        font_id: font.clone(),
        color: base,
        ..Default::default()
    };
    let marked = TextFormat {
        font_id: font,
        color: accent,
        ..Default::default()
    };
    let mut first_token = true;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            job.append("\n", 0.0, plain.clone());
        }
        for (j, word) in line.split(' ').enumerate() {
            if j > 0 {
                job.append(" ", 0.0, plain.clone());
            }
            let is_command = first_token && word.starts_with('/') && word.len() > 1;
            let is_path = word.starts_with('@') && word.len() > 1;
            job.append(
                word,
                0.0,
                if is_command || is_path {
                    marked.clone()
                } else {
                    plain.clone()
                },
            );
            if !word.is_empty() {
                first_token = false;
            }
        }
    }
    job
}

/// Openings of well-known credentials.
const SECRET_PREFIXES: [&str; 11] = [
    "sk-", "sk_live_", "sk_test_", "ghp_", "gho_", "ghs_", "github_pat_", "glpat-", "xoxb-",
    "xoxp-", "AKIA",
];
/// How much of a secret stays visible — enough to tell two keys apart.
const SECRET_SHOWN: usize = 8;

/// `text` with the secrets in it cut to their first characters, for the
/// sent-message bubble only (dsh port plan 6.11). What was sent, what is
/// stored and what the editor opens are unchanged: this keeps a key off a
/// shared screen, not out of the session.
pub fn mask_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_key = false;
    for (i, line) in text.split('\n').enumerate() {
        if line.contains("-----END") {
            in_key = false;
        }
        if in_key {
            if !out.ends_with('…') {
                out.push_str("\n…");
            }
            continue;
        }
        if i > 0 {
            out.push('\n');
        }
        mask_line(line, &mut out);
        in_key = line.contains("-----BEGIN") && line.contains("PRIVATE KEY");
    }
    out
}

fn mask_line(line: &str, out: &mut String) {
    let in_token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut rest = line;
    while let Some(start) = rest.find(in_token) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(|c| !in_token(c)).unwrap_or(rest.len());
        let token = &rest[..end];
        if is_secret(token) {
            // All ASCII, so a byte index is a character index.
            out.push_str(&token[..SECRET_SHOWN]);
            out.push('…');
        } else {
            out.push_str(token);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
}

fn is_secret(token: &str) -> bool {
    let jwt = token.starts_with("eyJ") && token.len() > 40 && token.matches('.').count() == 2;
    // The digit keeps a long hyphenated name ("sk-learn-…") readable.
    let key = token.len() >= 20
        && token.contains(|c: char| c.is_ascii_digit())
        && SECRET_PREFIXES.iter().any(|p| token.starts_with(p));
    jwt || key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn colors(text: &str) -> Vec<(String, Color32)> {
        let j = job(
            text,
            Color32::BLACK,
            Color32::BLUE,
            FontId::proportional(14.0),
        );
        j.sections
            .iter()
            .map(|s| (j.text[s.byte_range.clone()].to_string(), s.format.color))
            .collect()
    }

    #[test]
    fn marks_a_leading_command_and_any_at_path() {
        let runs = colors("/plan add @src/main.rs now");
        assert_eq!(runs[0], ("/plan".into(), Color32::BLUE));
        assert!(runs
            .iter()
            .any(|(t, c)| t == "@src/main.rs" && *c == Color32::BLUE));
        assert!(runs.iter().any(|(t, c)| t == "now" && *c == Color32::BLACK));
    }

    #[test]
    fn secrets_show_their_first_characters_only() {
        assert_eq!(
            mask_secrets("use sk-abcdef0123456789abcdef, ok?\nkey=\"ghp_0123456789abcdefABCDEF01\""),
            "use sk-abcde…, ok?\nkey=\"ghp_0123…\"",
        );
        let jwt = format!("eyJhbGciOiJI.{}.{}", "a".repeat(30), "b".repeat(30));
        assert_eq!(mask_secrets(&format!("Bearer {jwt}")), "Bearer eyJhbGci…");
        assert_eq!(
            mask_secrets("-----BEGIN RSA PRIVATE KEY-----\nMIIE\nabcd\n-----END RSA PRIVATE KEY-----\nend"),
            "-----BEGIN RSA PRIVATE KEY-----\n…\n-----END RSA PRIVATE KEY-----\nend",
        );
    }

    #[test]
    fn ordinary_text_is_untouched() {
        for text in [
            "install sk-learn-contrib-something-long",
            "@src/main.rs é — 1.2.3\n\n  indented",
            "-----BEGIN CERTIFICATE-----\nMIIE\n-----END CERTIFICATE-----",
            "",
        ] {
            assert_eq!(mask_secrets(text), text);
        }
    }

    #[test]
    fn a_slash_mid_message_is_not_a_command() {
        let runs = colors("use a/b and /nope");
        assert!(runs
            .iter()
            .all(|(t, c)| t != "/nope" || *c == Color32::BLACK));
    }
}
