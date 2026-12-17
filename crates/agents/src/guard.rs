//! Loop guards that watch the tool-call stream and *advise* the model.
//!
//! [`RepeatTracker`] is the repeat-tool reminder: a per-session chain of
//! `(skill, canonical args)` counting consecutive identical calls. At each
//! of [`THRESHOLDS`] it hands back a notice for the caller to inject as
//! context — never a block. A model that hammers the same failing call is
//! exactly the loop worth breaking, so failed and denied calls count too.
//! A new user message clears the chain.
//!
//! The key canonicalises the JSON arguments with object keys sorted
//! recursively, so `{"path":"a","cwd":"."}` and `{"cwd":".","path":"a"}`
//! are one call.

use serde_json::Value;

/// Consecutive-call counts at which a notice is issued. The first is a
/// gentle heads-up; the later ones repeat it with the count.
pub const THRESHOLDS: [u32; 3] = [3, 5, 8];
/// Longest argument preview quoted in a notice.
pub const PREVIEW_CHARS: usize = 500;

/// Skills whose *successful* call ends the chain without counting: asking
/// the person the same question twice is not a loop when the first one was
/// answered, and waiting on the same job twice is not one while the job
/// is still running — the time passing is what changes. A failed call
/// counts like any other. (dsh's `restartCountAfter`.)
///
/// The harness controls (`todo-write`, the goal and memory skills) need no
/// entry: they never reach the tracker, so a `todo-write` between two
/// identical calls neither counts nor breaks the chain — dsh's `exclude`.
pub const RESTART_AFTER: &[&str] = &[crate::control::ASK_USER_NAME, crate::jobs::JOB_OUTPUT_NAME];

/// State for one session.
#[derive(Debug, Default, Clone)]
pub struct RepeatTracker {
    key: String,
    count: u32,
}

impl RepeatTracker {
    /// Record one dispatched call and return the advisory notice when the
    /// run of identical calls hits a threshold.
    pub fn observe(&mut self, skill: &str, args: &Value) -> Option<String> {
        let key = format!("{skill}\u{0}{}", canonical_json(args));
        if key == self.key {
            self.count += 1;
        } else {
            self.key = key;
            self.count = 1;
        }
        if !THRESHOLDS.contains(&self.count) {
            return None;
        }
        let full_preview = args_preview(args);
        let preview = sica_core::retain::utf8_head(&full_preview, PREVIEW_CHARS);
        let advice = if self.count == THRESHOLDS[0] {
            "Repeating the same call has produced the same result each time. Change the \
             arguments, use a different tool, or explain to the user why you are stuck."
        } else {
            // The heads-up did not change anything: say it as a rule.
            "The repeated calls are not making progress. Do not call this tool with these \
             exact arguments again. Inspect the latest result and choose a different action, \
             different arguments, or finish the task if enough evidence has been gathered."
        };
        Some(format!(
            "You have now called `{skill}` {} times in a row with identical arguments: \
             `{preview}`. {advice}",
            self.count
        ))
    }

    /// [`observe`](Self::observe) for a call whose outcome is known: a
    /// successful call to a [`RESTART_AFTER`] skill clears the chain
    /// instead of counting.
    pub fn observe_outcome(&mut self, skill: &str, args: &Value, ok: bool) -> Option<String> {
        if ok && RESTART_AFTER.contains(&skill) {
            self.reset();
            return None;
        }
        self.observe(skill, args)
    }

    /// A new user message starts a fresh chain.
    pub fn reset(&mut self) {
        self.key.clear();
        self.count = 0;
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

/// Deterministic JSON text: object keys sorted at every level.
pub fn canonical_json(v: &Value) -> String {
    fn sort(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                let mut out = serde_json::Map::new();
                for k in keys {
                    out.insert(k.clone(), sort(&m[k]));
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(sort).collect()),
            other => other.clone(),
        }
    }
    sort(v).to_string()
}

/// One-line rendering of the arguments for the notice: an object's values
/// in key order, quoted — the same shape the model itself writes.
fn args_preview(args: &Value) -> String {
    match args {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            keys.iter()
                .map(|k| match &m[*k] {
                    Value::String(s) => format!("'{}'", s.replace('\n', "\\n")),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(" ")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identical_args_in_different_key_order_collide() {
        let mut t = RepeatTracker::default();
        assert!(t.observe("read-file", &json!({"path": "a", "cwd": "."})).is_none());
        assert!(t.observe("read-file", &json!({"cwd": ".", "path": "a"})).is_none());
        let n = t.observe("read-file", &json!({"path": "a", "cwd": "."})).expect("third call");
        assert!(n.contains("`read-file` 3 times"), "{n}");
        assert!(n.contains("'.' 'a'"), "{n}");
        assert_eq!(t.count(), 3);
    }

    #[test]
    fn different_args_or_skill_restart_the_chain() {
        let mut t = RepeatTracker::default();
        for _ in 0..2 {
            t.observe("run-cli", &json!({"command": "dir"}));
        }
        assert!(t.observe("run-cli", &json!({"command": "dir /w"})).is_none());
        assert_eq!(t.count(), 1);
        t.observe("run-pwsh", &json!({"command": "dir /w"}));
        assert_eq!(t.count(), 1);
    }

    #[test]
    fn notices_fire_exactly_at_thresholds_and_reset_clears() {
        let mut t = RepeatTracker::default();
        let mut fired = Vec::new();
        for i in 1..=10 {
            if t.observe("x", &Value::Null).is_some() {
                fired.push(i);
            }
        }
        assert_eq!(fired, THRESHOLDS.to_vec());
        t.reset();
        assert_eq!(t.count(), 0);
        assert!(t.observe("x", &Value::Null).is_none());
        assert_eq!(t.count(), 1);
    }

    #[test]
    fn later_notices_say_it_as_a_rule() {
        let mut t = RepeatTracker::default();
        let notices: Vec<String> = (0..8).filter_map(|_| t.observe("grep", &json!({"pattern": "x"}))).collect();
        assert_eq!(notices.len(), 3);
        assert!(notices[0].contains("explain to the user why you are stuck"), "{}", notices[0]);
        assert!(!notices[0].contains("Do not call"), "{}", notices[0]);
        for n in &notices[1..] {
            assert!(n.contains("Do not call this tool with these exact arguments again"), "{n}");
        }
        assert!(notices[2].contains("`grep` 8 times"), "{}", notices[2]);
    }

    #[test]
    fn an_answered_question_ends_the_chain() {
        let mut t = RepeatTracker::default();
        let q = json!({"question": "Which file?"});
        for _ in 0..5 {
            assert!(t.observe_outcome("ask-user", &q, true).is_none());
        }
        assert_eq!(t.count(), 0);
        // Unanswered ones count, and so does any other skill that succeeds.
        t.observe_outcome("ask-user", &q, false);
        t.observe_outcome("ask-user", &q, false);
        assert!(t.observe_outcome("ask-user", &q, false).is_some());
        let mut t = RepeatTracker::default();
        t.observe_outcome("read-file", &q, true);
        t.observe_outcome("read-file", &q, true);
        assert!(t.observe_outcome("read-file", &q, true).is_some());
        // A successful ask in between breaks another skill's chain.
        let mut t = RepeatTracker::default();
        t.observe_outcome("read-file", &q, true);
        t.observe_outcome("read-file", &q, true);
        t.observe_outcome("ask-user", &q, true);
        assert!(t.observe_outcome("read-file", &q, true).is_none());
        assert_eq!(t.count(), 1);
    }

    #[test]
    fn preview_is_capped() {
        let mut t = RepeatTracker::default();
        let long = json!({"content": "y".repeat(5000)});
        for _ in 0..2 {
            t.observe("write-file", &long);
        }
        let n = t.observe("write-file", &long).unwrap();
        assert!(n.len() < 5000);
    }

    #[test]
    fn canonical_json_sorts_nested_keys() {
        let v = json!({"b": {"z": 1, "a": [ {"y": 2, "x": 1} ]}, "a": 0});
        assert_eq!(canonical_json(&v), r#"{"a":0,"b":{"a":[{"x":1,"y":2}],"z":1}}"#);
    }
}
