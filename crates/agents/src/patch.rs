//! `apply-patch`: several file changes in one call, every one of them
//! checked before any is written (port plan item 1.12, after dsh's
//! `packages/fs/fs-patch`).
//!
//! The envelope is the Codex one:
//!
//! ```text
//! *** Begin Patch
//! *** Add File: notes/new.md
//! +first line
//! *** Update File: src/lib.rs
//! *** Move to: src/core.rs
//! @@ fn main() {
//!      let a = 1;
//! -    let b = 2;
//! +    let b = 3;
//! *** Delete File: old.txt
//! *** End Patch
//! ```
//!
//! What makes it forgiving, each from a recorded failure in dsh:
//!
//! - A hunk is looked for four ways: exactly, with trailing whitespace
//!   ignored, with both ends' whitespace ignored, and with Unicode dashes,
//!   quotes and spaces read as their ASCII forms.
//! - CRLF input, indented headers and a heredoc wrapper around the
//!   envelope all parse.
//! - **A rejected patch changes nothing.** Every operation is worked out in
//!   memory first; only a patch whose every operation applies is written,
//!   one operation at a time, and the report says which ones completed.
//!
//! Files keep their own line endings, byte-order mark and final-newline
//! state; added lines take the endings of the lines they replace.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::Value;

use crate::skill::{Concurrency, Skill, SkillContext, SkillOutcome};

pub const APPLY_PATCH_NAME: &str = "apply-patch";

/// `skills/apply-patch.md` turns the tool on; it is seeded as
/// `apply-patch.md.off` (port plan decision D4: on by default only once
/// `model-eval` shows the local model writes the format reliably).
pub const APPLY_PATCH_DOC_STEM: &str = "apply-patch";

pub const APPLY_PATCH_DESCRIPTION: &str =
    "Change several files in one call with a patch. Positional args: \
     <input>, the whole patch from `*** Begin Patch` to `*** End Patch`. \
     Operations: `*** Add File: <path>` (every line `+`), `*** Delete File: \
     <path>`, `*** Update File: <path>` (optional `*** Move to: <path>`) \
     with `@@` hunks of ` ` context, `-` removed and `+` added lines. Give \
     each hunk 3 lines of context. Nothing is written unless every \
     operation applies; read a file before updating or deleting it.";

pub const APPLY_PATCH_SEED_MD: &str = r#"---
name: apply-patch
description: Change several files in one call with a Codex-style patch; nothing is written unless all of it applies.
---
While this file is `skills/apply-patch.md` the agent has `apply-patch`.
Rename it to `apply-patch.md.off` (or use Settings › Integrations) to take
the tool away at the next backend start.

One argument, `input`: the whole patch.

```
*** Begin Patch
*** Add File: notes/todo.md
+# To do
+- write the tests
*** Update File: src/app.rs
@@ fn start() {
     let port = 8080;
-    let host = "localhost";
+    let host = "0.0.0.0";
     serve(host, port);
*** Delete File: src/old.rs
*** End Patch
```

Behaviour:
- `*** Add File:` creates a file; every content line starts with `+`. The
  file must not exist yet.
- `*** Update File:` changes an existing file. `*** Move to:` on the next
  line renames it too. Each `@@` starts a hunk; the text after `@@` may
  name a line just above the change (a function's first line) to find
  it by. In a hunk, ` ` lines are context, `-` lines are removed and `+`
  lines are added. Give three lines of context above and below.
- `*** Delete File:` removes a file.
- A hunk is matched exactly first, then ignoring trailing whitespace,
  then ignoring whitespace at both ends, then reading Unicode dashes,
  quotes and spaces as ASCII.
- Nothing is written unless every operation applies. Then they are
  written in order and the result lists each as Completed, Failed or Not
  executed.
- Read a file before updating or deleting it, as for `edit-file`.
- Files keep their line endings, byte-order mark and final newline.
"#;

/// One operation of a patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Add { path: String, content: String },
    Delete { path: String },
    Update { path: String, move_to: Option<String>, hunks: Vec<Hunk> },
}

impl Op {
    fn path(&self) -> &str {
        match self {
            Op::Add { path, .. } | Op::Delete { path } | Op::Update { path, .. } => path,
        }
    }

    fn verb(&self) -> &'static str {
        match self {
            Op::Add { .. } => "add",
            Op::Delete { .. } => "delete",
            Op::Update { move_to: Some(_), .. } => "update and move",
            Op::Update { .. } => "update",
        }
    }
}

/// One `@@` hunk: the lines to find (`old`: context and removed) and what
/// they become (`new`: context and added).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hunk {
    /// The text after `@@`: a line at or above the change to find it by.
    pub anchor: Option<String>,
    pub old:    Vec<String>,
    pub new:    Vec<String>,
    /// Where each context line sits in `old` and in `new`.
    pub context: Vec<(usize, usize)>,
    /// `*** End of File`: the hunk sits at the end of the file.
    pub at_end: bool,
}

impl Hunk {
    /// The hunk as a diff reads: `' '`, `'-'` or `'+'` with each line, the
    /// removed ones of a change before the added ones.
    pub fn rows(&self) -> Vec<(char, &str)> {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::with_capacity(self.old.len() + self.new.len());
        let ends = (self.old.len(), self.new.len());
        // `parse` drops blank context from the end, so the last entries may
        // point past it.
        let context = self.context.iter().copied().filter(|&(a, b)| a < ends.0 && b < ends.1);
        for (a, b) in context.chain([ends]) {
            out.extend(self.old[i..a].iter().map(|l| ('-', l.as_str())));
            out.extend(self.new[j..b].iter().map(|l| ('+', l.as_str())));
            if let Some(line) = self.old.get(a) {
                out.push((' ', line.as_str()));
            }
            (i, j) = (a + 1, b + 1);
        }
        out
    }
}

fn header<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    line.trim().strip_prefix(tag).map(str::trim)
}

fn is_op_header(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("*** Add File:")
        || t.starts_with("*** Delete File:")
        || t.starts_with("*** Update File:")
        || t == "*** End Patch"
}

/// Read a patch. Everything outside `*** Begin Patch` … `*** End Patch` is
/// ignored, which is what makes a heredoc wrapper harmless.
pub fn parse(input: &str) -> Result<Vec<Op>, String> {
    let text = input.replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let begin = lines
        .iter()
        .position(|l| l.trim() == "*** Begin Patch")
        .ok_or("the patch has no `*** Begin Patch` line")?;
    let end = lines
        .iter()
        .rposition(|l| l.trim() == "*** End Patch")
        .filter(|&e| e > begin)
        .ok_or("the patch has no `*** End Patch` line after `*** Begin Patch`")?;
    let body = &lines[begin + 1..end];

    let mut ops = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let line = body[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some(path) = header(line, "*** Add File:") {
            i += 1;
            let mut rows: Vec<Option<&str>> = Vec::new();
            while i < body.len() && !is_op_header(body[i]) {
                match body[i].strip_prefix('+') {
                    Some(rest) => rows.push(Some(rest)),
                    None if body[i].trim().is_empty() => rows.push(None),
                    None => {
                        return Err(format!(
                            "in `*** Add File: {path}`, every line must start with `+`: {:?}",
                            body[i]
                        ))
                    }
                }
                i += 1;
            }
            // Blank lines before the next header separate; they are not content.
            while rows.last() == Some(&None) {
                rows.pop();
            }
            let mut content = String::new();
            for row in rows {
                content.push_str(row.unwrap_or(""));
                content.push('\n');
            }
            ops.push(Op::Add { path: nonempty(path, "Add File")?, content });
        } else if let Some(path) = header(line, "*** Delete File:") {
            ops.push(Op::Delete { path: nonempty(path, "Delete File")? });
            i += 1;
        } else if let Some(path) = header(line, "*** Update File:") {
            let path = nonempty(path, "Update File")?;
            i += 1;
            let mut move_to = None;
            if let Some(to) = body.get(i).and_then(|l| header(l, "*** Move to:")) {
                move_to = Some(nonempty(to, "Move to")?);
                i += 1;
            }
            let mut hunks: Vec<Hunk> = Vec::new();
            while i < body.len() && !is_op_header(body[i]) {
                let l = body[i];
                let t = l.trim();
                if let Some(anchor) = t.strip_prefix("@@") {
                    let anchor = anchor.trim().trim_end_matches("@@").trim();
                    hunks.push(Hunk {
                        anchor: (!anchor.is_empty()).then(|| anchor.to_string()),
                        ..Hunk::default()
                    });
                } else if t == "*** End of File" {
                    if let Some(h) = hunks.last_mut() {
                        h.at_end = true;
                    }
                } else {
                    if hunks.is_empty() {
                        hunks.push(Hunk::default());
                    }
                    let h = hunks.last_mut().expect("a hunk");
                    match l.chars().next() {
                        Some(' ') => {
                            h.context.push((h.old.len(), h.new.len()));
                            h.old.push(l[1..].to_string());
                            h.new.push(l[1..].to_string());
                        }
                        Some('-') => h.old.push(l[1..].to_string()),
                        Some('+') => h.new.push(l[1..].to_string()),
                        // An empty line inside a hunk is an empty context line.
                        None => {
                            h.context.push((h.old.len(), h.new.len()));
                            h.old.push(String::new());
                            h.new.push(String::new());
                        }
                        Some(_) => {
                            return Err(format!(
                                "in `*** Update File: {path}`, a hunk line must start with \
                                 ` `, `-` or `+`: {l:?}"
                            ))
                        }
                    }
                }
                i += 1;
            }
            // A blank line between two operations is read as context; it is not.
            for h in &mut hunks {
                while h.old.last().is_some_and(String::is_empty)
                    && h.new.last().is_some_and(String::is_empty)
                    && h.old.len() > 1
                {
                    h.old.pop();
                    h.new.pop();
                }
            }
            hunks.retain(|h| h.old != h.new);
            if hunks.is_empty() && move_to.is_none() {
                return Err(format!("`*** Update File: {path}` has no change in it"));
            }
            ops.push(Op::Update { path, move_to, hunks });
        } else {
            return Err(format!(
                "expected `*** Add File:`, `*** Update File:` or `*** Delete File:`, found {line:?}"
            ));
        }
    }
    if ops.is_empty() {
        return Err("the patch has no operations".into());
    }
    Ok(ops)
}

fn nonempty(path: &str, what: &str) -> Result<String, String> {
    if path.is_empty() {
        Err(format!("`*** {what}:` names no path"))
    } else {
        Ok(path.to_string())
    }
}

/// Every path a patch reads or writes, and whether the patch changes a
/// file that must already exist there (update, delete) rather than create
/// one (add, a move's target). The policies check these before the call.
pub fn touched(input: &str) -> Vec<(String, bool)> {
    let Ok(ops) = parse(input) else { return Vec::new() };
    let mut out = Vec::new();
    for op in ops {
        match op {
            Op::Add { path, .. } => out.push((path, false)),
            Op::Delete { path } => out.push((path, true)),
            Op::Update { path, move_to, .. } => {
                out.push((path, true));
                if let Some(to) = move_to {
                    out.push((to, false));
                }
            }
        }
    }
    out
}

/// The files a patch creates or changes, where they are afterwards: a moved
/// one under its new name, a deleted one not at all.
pub fn produced(input: &str) -> Vec<String> {
    let Ok(ops) = parse(input) else { return Vec::new() };
    ops.into_iter()
        .filter_map(|op| match op {
            Op::Add { path, .. } => Some(path),
            Op::Delete { .. } => None,
            Op::Update { path, move_to, .. } => Some(move_to.unwrap_or(path)),
        })
        .collect()
}

/// The patch text of a call: `input`, or `patch`, the name the argument
/// had first and that models still send.
pub fn input_arg(args: &Value) -> Option<&str> {
    args.get("input").or_else(|| args.get("patch")).and_then(Value::as_str)
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

/// Unicode punctuation and spaces read as their ASCII forms (the fourth
/// pass): what a model's tokenizer or a copied web page makes of `-`, `'`,
/// `"` and the space.
fn ascii_ish(s: &str) -> String {
    s.trim()
        .chars()
        .map(|c| match c {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect()
}

type Norm = fn(&str) -> std::borrow::Cow<'_, str>;

const PASSES: [Norm; 4] = [
    |s| std::borrow::Cow::Borrowed(s),
    |s| std::borrow::Cow::Borrowed(s.trim_end()),
    |s| std::borrow::Cow::Borrowed(s.trim()),
    |s| std::borrow::Cow::Owned(ascii_ish(s)),
];

/// Where `pat` starts in `lines`, at or after `from`, by the first pass
/// that finds it. `at_end` looks only at the end of the file.
fn find(lines: &[String], pat: &[String], from: usize, at_end: bool) -> Option<usize> {
    if pat.len() > lines.len() {
        return None;
    }
    let last = lines.len() - pat.len();
    for norm in PASSES {
        let fits = |at: usize| pat.iter().enumerate().all(|(k, p)| norm(&lines[at + k]) == norm(p));
        if at_end {
            if fits(last) {
                return Some(last);
            }
            continue;
        }
        if let Some(at) = (from.min(last + 1)..=last).find(|&at| fits(at)) {
            return Some(at);
        }
    }
    None
}

/// A file as lines, each with the ending it had.
struct Lines {
    bom:      bool,
    text:     Vec<String>,
    ends:     Vec<&'static str>,
    /// The ending most of the file's lines use, for lines a hunk adds.
    majority: &'static str,
}

impl Lines {
    fn read(file: &str) -> Self {
        let bom = file.starts_with('\u{feff}');
        let body = file.strip_prefix('\u{feff}').unwrap_or(file);
        let (mut text, mut ends) = (Vec::new(), Vec::new());
        let mut rest = body;
        while !rest.is_empty() {
            match rest.find('\n') {
                Some(n) => {
                    let (line, crlf) = match rest[..n].strip_suffix('\r') {
                        Some(l) => (l, true),
                        None => (&rest[..n], false),
                    };
                    text.push(line.to_string());
                    ends.push(if crlf { "\r\n" } else { "\n" });
                    rest = &rest[n + 1..];
                }
                None => {
                    text.push(rest.to_string());
                    ends.push("");
                    rest = "";
                }
            }
        }
        let crlf = ends.iter().filter(|e| **e == "\r\n").count();
        let lf = ends.iter().filter(|e| **e == "\n").count();
        Self { bom, text, ends, majority: if crlf > lf { "\r\n" } else { "\n" } }
    }

    fn write(&self) -> String {
        let mut out = String::from(if self.bom { "\u{feff}" } else { "" });
        for (line, end) in self.text.iter().zip(&self.ends) {
            out.push_str(line);
            out.push_str(end);
        }
        out
    }

    /// Replace `len` lines at `at` with `new`. Added lines take the ending
    /// of the lines they replace; the file's last line keeps having none
    /// if it had none.
    fn splice(&mut self, at: usize, len: usize, new: &[String]) {
        let replaced = &self.ends[at..at + len];
        let style = replaced
            .iter()
            .copied()
            .find(|e| !e.is_empty())
            .unwrap_or(self.majority);
        let was_last = at + len == self.text.len();
        let final_end = if was_last {
            if len > 0 { self.ends[at + len - 1] } else { self.ends.last().copied().unwrap_or(style) }
        } else {
            style
        };
        // Lines added after a last line that had no newline: it gets one.
        if was_last && len == 0 && at > 0 && self.ends[at - 1].is_empty() {
            self.ends[at - 1] = style;
        }
        let mut ends: Vec<&'static str> = vec![style; new.len()];
        if was_last {
            if let Some(e) = ends.last_mut() {
                *e = if len == 0 && at == 0 { style } else { final_end };
            }
        }
        self.text.splice(at..at + len, new.iter().cloned());
        self.ends.splice(at..at + len, ends);
    }
}

/// Apply `hunks` to a file's text, in order.
pub fn apply_hunks(file: &str, hunks: &[Hunk]) -> Result<String, String> {
    let mut lines = Lines::read(file);
    let mut cursor = 0;
    for (k, h) in hunks.iter().enumerate() {
        let mut from = cursor;
        if let Some(anchor) = &h.anchor {
            if let Some(at) = find(&lines.text, std::slice::from_ref(anchor), cursor, false)
                .or_else(|| find(&lines.text, std::slice::from_ref(anchor), 0, false))
            {
                from = at;
            }
        }
        let at = if h.old.is_empty() {
            // Nothing to find: after the anchor line, or at the end.
            match &h.anchor {
                Some(_) if !h.at_end && from < lines.text.len() => from + 1,
                _ => lines.text.len(),
            }
        } else {
            find(&lines.text, &h.old, from, h.at_end)
                .or_else(|| find(&lines.text, &h.old, 0, h.at_end))
                .ok_or_else(|| {
                    format!(
                        "hunk {} does not match the file. Its lines to find start with {:?}; \
                         read the file again and copy the context exactly",
                        k + 1,
                        h.old[0]
                    )
                })?
        };
        lines.splice(at, h.old.len(), &h.new);
        cursor = at + h.new.len();
    }
    Ok(lines.write())
}

// ---------------------------------------------------------------------------
// Checking and committing
// ---------------------------------------------------------------------------

/// What one operation will do to the disk, worked out before anything is.
enum Step {
    Write { path: PathBuf, text: String },
    Remove { path: PathBuf },
    Move { from: PathBuf, to: PathBuf, text: String },
}

/// Work out every operation against the disk and what the earlier
/// operations of the same patch did to it. Every problem is reported, not
/// only the first, so one retry can fix them all.
fn plan(ops: &[Op], root: &Path) -> Result<Vec<Step>, Vec<String>> {
    // `Some(text)`: the file as the patch so far leaves it; `None`: gone.
    let mut virt: HashMap<PathBuf, Option<String>> = HashMap::new();
    let current = |virt: &HashMap<PathBuf, Option<String>>, p: &Path| -> Option<String> {
        match virt.get(p) {
            Some(state) => state.clone(),
            None => std::fs::read_to_string(p).ok(),
        }
    };
    let exists = |virt: &HashMap<PathBuf, Option<String>>, p: &Path| match virt.get(p) {
        Some(state) => state.is_some(),
        None => p.exists(),
    };
    let mut steps = Vec::new();
    let mut problems = Vec::new();
    for (n, op) in ops.iter().enumerate() {
        let label = format!("operation {} ({} {})", n + 1, op.verb(), op.path());
        let resolve = |p: &str| crate::builtins::resolve(root, p);
        let path = match resolve(op.path()) {
            Ok(p) => p,
            Err(e) => {
                problems.push(format!("{label}: {e}"));
                continue;
            }
        };
        match op {
            Op::Add { content, .. } => {
                if exists(&virt, &path) {
                    problems.push(format!(
                        "{label}: {} already exists — use `*** Update File:`",
                        path.display()
                    ));
                    continue;
                }
                let (text, _) = crate::builtins::with_script_bom(&path, content);
                let text = text.into_owned();
                virt.insert(path.clone(), Some(text.clone()));
                steps.push(Step::Write { path, text });
            }
            Op::Delete { .. } => {
                if !exists(&virt, &path) {
                    problems.push(format!("{label}: no such file: {}", path.display()));
                    continue;
                }
                virt.insert(path.clone(), None);
                steps.push(Step::Remove { path });
            }
            Op::Update { move_to, hunks, .. } => {
                let Some(text) = current(&virt, &path) else {
                    problems.push(format!(
                        "{label}: no such file (or not UTF-8 text): {} — use `*** Add File:` to create one",
                        path.display()
                    ));
                    continue;
                };
                let text = match apply_hunks(&text, hunks) {
                    Ok(t) => t,
                    Err(e) => {
                        problems.push(format!("{label}: {e}"));
                        continue;
                    }
                };
                match move_to {
                    Some(to) => {
                        let to = match resolve(to) {
                            Ok(p) => p,
                            Err(e) => {
                                problems.push(format!("{label}: {e}"));
                                continue;
                            }
                        };
                        if to != path && exists(&virt, &to) {
                            problems.push(format!(
                                "{label}: cannot move onto {}, which already exists",
                                to.display()
                            ));
                            continue;
                        }
                        virt.insert(path.clone(), None);
                        virt.insert(to.clone(), Some(text.clone()));
                        steps.push(Step::Move { from: path, to, text });
                    }
                    None => {
                        virt.insert(path.clone(), Some(text.clone()));
                        steps.push(Step::Write { path, text });
                    }
                }
            }
        }
    }
    if problems.is_empty() { Ok(steps) } else { Err(problems) }
}

fn commit(step: &Step) -> std::io::Result<()> {
    let parent_of = |p: &Path| p.parent().map(std::fs::create_dir_all).transpose().map(|_| ());
    match step {
        Step::Write { path, text } => {
            parent_of(path)?;
            std::fs::write(path, text.as_bytes())
        }
        Step::Remove { path } => std::fs::remove_file(path),
        Step::Move { from, to, text } => {
            parent_of(to)?;
            std::fs::write(to, text.as_bytes())?;
            if from != to {
                std::fs::remove_file(from)?;
            }
            Ok(())
        }
    }
}

/// Parse, check and apply a patch under `root`. `ok` only when every
/// operation completed.
pub fn apply(input: &str, root: &Path) -> SkillOutcome {
    let fail = |summary: String| SkillOutcome { ok: false, summary };
    let ops = match parse(input) {
        Ok(ops) => ops,
        Err(e) => return fail(format!("the patch could not be read: {e}. Nothing was changed.")),
    };
    let steps = match plan(&ops, root) {
        Ok(s) => s,
        Err(problems) => {
            return fail(format!(
                "the patch was rejected and nothing was changed:\n- {}",
                problems.join("\n- ")
            ))
        }
    };
    let mut rows = Vec::new();
    let mut failed = false;
    for (op, step) in ops.iter().zip(&steps) {
        let what = match op {
            Op::Update { hunks, move_to: Some(to), .. } => {
                format!("update {} ({} hunk(s)), moved to {to}", op.path(), hunks.len())
            }
            Op::Update { hunks, .. } => format!("update {} ({} hunk(s))", op.path(), hunks.len()),
            _ => format!("{} {}", op.verb(), op.path()),
        };
        if failed {
            rows.push(format!("Not executed: {what}"));
            continue;
        }
        match commit(step) {
            Ok(()) => rows.push(format!("Completed: {what}")),
            Err(e) => {
                failed = true;
                rows.push(format!("Failed: {what} — {e}"));
            }
        }
    }
    SkillOutcome { ok: !failed, summary: rows.join("\n") }
}

/// The skill.
pub struct ApplyPatch {
    pub root: PathBuf,
}

impl ApplyPatch {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

#[async_trait]
impl Skill for ApplyPatch {
    fn name(&self) -> &str { APPLY_PATCH_NAME }
    fn description(&self) -> &str { APPLY_PATCH_DESCRIPTION }
    fn positional_args(&self) -> Vec<String> { vec!["input".into()] }
    fn concurrency(&self, _args: &Value) -> Concurrency { Concurrency::Exclusive }

    async fn run(&self, args: Value, ctx: SkillContext) -> SkillOutcome {
        let Some(input) = input_arg(&args).filter(|s| !s.trim().is_empty()) else {
            return SkillOutcome {
                ok:      false,
                summary: "missing or empty `input` arg — pass the whole patch, \
                          `*** Begin Patch` to `*** End Patch`"
                    .into(),
            };
        };
        let root = crate::builtins::call_root(Some(&self.root), &ctx);
        apply(input, &root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &[&str]) -> Vec<String> {
        s.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn a_hunk_reads_back_as_the_diff_it_was() {
        let patch = "*** Begin Patch\n*** Update File: a\n@@\n one\n-two\n+2\n+2b\n three\n\n-four\n five\n\n\
                     *** Delete File: b\n*** End Patch";
        let ops = parse(patch).unwrap();
        let Op::Update { hunks, .. } = &ops[0] else { panic!("an update") };
        assert_eq!(
            hunks[0].rows(),
            [
                (' ', "one"),
                ('-', "two"),
                ('+', "2"),
                ('+', "2b"),
                (' ', "three"),
                (' ', ""),
                ('-', "four"),
                (' ', "five"),
            ]
        );
    }

    #[test]
    fn a_patch_reads_through_crlf_indentation_and_a_heredoc() {
        let input = "apply_patch <<'EOF'\r\n  *** Begin Patch\r\n  *** Add File: a.txt\r\n+one\r\n+two\r\n\r\n  *** Update File: b.txt\r\n  *** Move to: c.txt\r\n@@ fn x\r\n ctx\r\n-old\r\n+new\r\n*** End of File\r\n*** Delete File: d.txt\r\n  *** End Patch\r\nEOF\r\n";
        let ops = parse(input).unwrap();
        assert_eq!(
            ops,
            vec![
                Op::Add { path: "a.txt".into(), content: "one\ntwo\n".into() },
                Op::Update {
                    path: "b.txt".into(),
                    move_to: Some("c.txt".into()),
                    hunks: vec![Hunk {
                        anchor: Some("fn x".into()),
                        old: lines(&["ctx", "old"]),
                        new: lines(&["ctx", "new"]),
                        context: vec![(0, 0)],
                        at_end: true,
                    }],
                },
                Op::Delete { path: "d.txt".into() },
            ]
        );
        assert_eq!(
            touched(input),
            vec![("a.txt".into(), false), ("b.txt".into(), true), ("c.txt".into(), false), ("d.txt".into(), true)]
        );
    }

    #[test]
    fn a_malformed_patch_says_what_is_wrong() {
        assert!(parse("*** Add File: a\n+x").unwrap_err().contains("Begin Patch"));
        assert!(parse("*** Begin Patch\n*** Add File: a\n+x").unwrap_err().contains("End Patch"));
        assert!(parse("*** Begin Patch\n*** End Patch").unwrap_err().contains("no operations"));
        assert!(parse("*** Begin Patch\n*** Add File: a\nx\n*** End Patch").unwrap_err().contains("start with `+`"));
        assert!(parse("*** Begin Patch\n*** Update File: a\n@@\n ctx\n*** End Patch").unwrap_err().contains("no change"));
        assert!(parse("*** Begin Patch\n*** Update File: a\n@@\n?x\n*** End Patch").unwrap_err().contains("` `, `-` or `+`"));
        assert!(parse("*** Begin Patch\nhello\n*** End Patch").unwrap_err().contains("expected"));
    }

    #[test]
    fn hunks_match_in_four_passes() {
        let hunk = |old: &[&str], new: &[&str]| Hunk { old: lines(old), new: lines(new), ..Hunk::default() };
        // Exact.
        assert_eq!(apply_hunks("a\nb\nc\n", &[hunk(&["b"], &["B"])]).unwrap(), "a\nB\nc\n");
        // Trailing whitespace in the file.
        assert_eq!(apply_hunks("a  \nb\n", &[hunk(&["a", "b"], &["a", "x"])]).unwrap(), "a\nx\n");
        // Indentation differs.
        assert_eq!(apply_hunks("    let a = 1;\n", &[hunk(&["let a = 1;"], &["    let a = 2;"])]).unwrap(), "    let a = 2;\n");
        // Unicode punctuation in the file, ASCII in the patch.
        let file = "say(\u{201C}hi\u{201D}) \u{2014} done\n";
        assert_eq!(apply_hunks(file, &[hunk(&["say(\"hi\") - done"], &["bye"])]).unwrap(), "bye\n");
        // No match names the hunk and its first line.
        let e = apply_hunks("a\n", &[hunk(&["zzz"], &["y"])]).unwrap_err();
        assert!(e.starts_with("hunk 1 does not match") && e.contains("\"zzz\""), "{e}");
    }

    #[test]
    fn a_file_keeps_its_endings_bom_and_final_newline() {
        let hunk = |old: &[&str], new: &[&str]| Hunk { old: lines(old), new: lines(new), ..Hunk::default() };
        let crlf = "\u{feff}one\r\ntwo\r\nthree\r\n";
        assert_eq!(
            apply_hunks(crlf, &[hunk(&["two"], &["2", "2b"])]).unwrap(),
            "\u{feff}one\r\n2\r\n2b\r\nthree\r\n"
        );
        // No final newline: still none after the last line changes.
        assert_eq!(apply_hunks("a\nb", &[hunk(&["b"], &["c", "d"])]).unwrap(), "a\nc\nd");
        // Lines added at the end of such a file: the old last line gets one.
        let append = Hunk { new: lines(&["z"]), at_end: true, ..Hunk::default() };
        assert_eq!(apply_hunks("a\nb", &[append.clone()]).unwrap(), "a\nb\nz");
        assert_eq!(apply_hunks("a\r\nb\r\n", &[append]).unwrap(), "a\r\nb\r\nz\r\n");
        // An anchor places a pure insertion after its line.
        let after = Hunk { anchor: Some("fn main() {".into()), new: lines(&["    init();"]), ..Hunk::default() };
        assert_eq!(
            apply_hunks("fn main() {\n    run();\n}\n", &[after]).unwrap(),
            "fn main() {\n    init();\n    run();\n}\n"
        );
    }

    #[test]
    fn hunks_apply_in_order_and_an_anchor_picks_the_right_one() {
        let file = "fn a() {\n    x();\n}\nfn b() {\n    x();\n}\n";
        let h = Hunk { anchor: Some("fn b() {".into()), old: lines(&["    x();"]), new: lines(&["    y();"]), ..Hunk::default() };
        assert_eq!(apply_hunks(file, &[h]).unwrap(), "fn a() {\n    x();\n}\nfn b() {\n    y();\n}\n");
        let first = Hunk { old: lines(&["    x();"]), new: lines(&["    1();"]), ..Hunk::default() };
        let second = first.clone();
        assert_eq!(
            apply_hunks(file, &[first, Hunk { new: lines(&["    2();"]), ..second }]).unwrap(),
            "fn a() {\n    1();\n}\nfn b() {\n    2();\n}\n"
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sica-patch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_whole_patch_applies_and_reports_each_operation() {
        let d = scratch("ok");
        std::fs::write(d.join("b.txt"), "keep\nold\n").unwrap();
        std::fs::write(d.join("gone.txt"), "x\n").unwrap();
        let out = apply(
            "*** Begin Patch\n*** Add File: new/a.txt\n+hello\n*** Update File: b.txt\n*** Move to: moved/b.txt\n@@\n keep\n-old\n+new\n*** Delete File: gone.txt\n*** End Patch",
            &d,
        );
        assert!(out.ok, "{}", out.summary);
        assert_eq!(
            out.summary,
            "Completed: add new/a.txt\nCompleted: update b.txt (1 hunk(s)), moved to moved/b.txt\nCompleted: delete gone.txt"
        );
        assert_eq!(std::fs::read_to_string(d.join("new/a.txt")).unwrap(), "hello\n");
        assert_eq!(std::fs::read_to_string(d.join("moved/b.txt")).unwrap(), "keep\nnew\n");
        assert!(!d.join("b.txt").exists() && !d.join("gone.txt").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_rejected_patch_changes_nothing_and_names_every_problem() {
        let d = scratch("rejected");
        std::fs::write(d.join("a.txt"), "one\n").unwrap();
        std::fs::write(d.join("exists.txt"), "x\n").unwrap();
        let out = apply(
            "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Add File: exists.txt\n+y\n*** Update File: a.txt\n@@\n-missing\n+z\n*** Delete File: nope.txt\n*** End Patch",
            &d,
        );
        assert!(!out.ok);
        assert!(out.summary.starts_with("the patch was rejected and nothing was changed:"), "{}", out.summary);
        assert!(out.summary.contains("operation 2 (add exists.txt)"), "{}", out.summary);
        assert!(out.summary.contains("operation 3 (update a.txt): hunk 1 does not match"), "{}", out.summary);
        assert!(out.summary.contains("operation 4 (delete nope.txt): no such file"), "{}", out.summary);
        assert!(!out.summary.contains("operation 1"), "the first one was fine: {}", out.summary);
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "one\n", "untouched");
        assert_eq!(std::fs::read_to_string(d.join("exists.txt")).unwrap(), "x\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_later_operation_sees_what_an_earlier_one_did() {
        let d = scratch("sequence");
        let out = apply(
            "*** Begin Patch\n*** Add File: a.txt\n+one\n*** Update File: a.txt\n@@\n-one\n+two\n*** End Patch",
            &d,
        );
        assert!(out.ok, "{}", out.summary);
        assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), "two\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn the_skill_takes_input_or_patch_and_refuses_neither() {
        let d = scratch("skill");
        let sink: std::sync::Arc<dyn crate::agent::EventSink> = std::sync::Arc::new(Quiet);
        let ctx = || SkillContext { sub: crate::ToolSubAgent::root(sink.clone()) };
        let skill = ApplyPatch::new(d.clone());
        let p = "*** Begin Patch\n*** Add File: x.txt\n+x\n*** End Patch";
        assert!(skill.run(serde_json::json!({ "patch": p }), ctx()).await.ok);
        let out = skill.run(serde_json::json!({}), ctx()).await;
        assert!(!out.ok && out.summary.contains("missing or empty `input`"), "{}", out.summary);
        let _ = std::fs::remove_dir_all(&d);
    }

    struct Quiet;
    impl crate::agent::EventSink for Quiet {
        fn emit(&self, _ev: protocol::Event) {}
    }
}
