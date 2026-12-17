---
name: read-file
description: Read a UTF-8 file from disk, whole, with line numbers; optionally a line range.
---
Read a file from disk. You get the file's exact text, line-numbered
(`  <n>\t<line>`) so you can quote exact lines to `edit-file`.

Use `read-file`, not shell commands such as `Get-Content`, `type`, `more`,
`cat`, `sed`, `head` or `tail`, to look at a text file. `start` and `end`
read a line range or continue a long file.

Args (JSON):

```
{
  "path":  "crates/backend/src/main.rs",  // required
  "start": "1",                            // optional, 1-based first line
  "end":   "80",                           // optional, 1-based last line
  "full":  "true"                          // optional: read a long file page by page
}
```

Natural-language form reads the whole file:

    read-file 'skills/run-cli.md' > what positional args does run-cli accept

Behaviour:
- Relative paths resolve against the working directory.
- A `skills/<name>.md` the working directory does not have is read from the
  app's own `skills/` folder, so a skill's contract opens from any project.
- Relative paths may not escape the workspace via `..`.
- Files larger than **1 MiB** are rejected.
- `start` / `end` are named args. In the one-line form put them after the
  path: `read-file 'wk.txt' 'start=40' 'end=80' > lines 40-80`. Out-of-range
  bounds clamp; the output carries a `[lines a-b of N]` header when a range
  was requested.
- **You get the file's exact text, never a summary of it.** One call
  returns the whole file whenever it fits (up to **48 KB** of numbered
  lines) — do not read a file in pieces to get its real text.
- **A file too long for one call is not read blindly.** A plain
  `read-file '<path>'` returns a map of it instead — its size, an outline
  (headings and definitions, or a sample of its lines) and the ways to read
  it — under a `[read-file: too long for one read …]` line. Decide from the
  map: a `start` / `end` range for the part you need, `grep` for the lines
  that matter, or `'full=true'` to read all of it, one call after another —
  each call stops at the last whole line that fits and ends with a
  `[read-file: output capped …]` line naming the next `start` / `end`.
- The path is taken exactly as written — backslashes included.
- The text after `>` says why you are reading; the result is the file's
  text either way.
