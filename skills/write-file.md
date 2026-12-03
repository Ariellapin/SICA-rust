---
name: write-file
description: Write UTF-8 content to a file. Creates parent dirs; supports append.
---
Write text to a file.

Args (JSON):

```
{
  "path":    "notes/scratch.md",   // required, relative to workspace root or absolute
  "content": "hello, world\n",     // required
  "append":  false                  // optional, default false (overwrites)
}
```

One-line form (escape newlines in the content as `\n`):

    write-file 'notes/x.md' 'hello\nworld\n' > confirm bytes written

In the one-line form `\n` in the content is always a line break. A Windows
path can be written with single backslashes — `C:\temp\run.bat` keeps its
`\t` and `\r` — except before an `n`: write `C:\\new` (or `C:/new`).

Behaviour:
- Parent directories are created automatically.
- Relative paths may not escape the workspace via `..`.
- Returns the number of bytes written in the outcome summary.
- A PowerShell file (`.ps1`, `.psm1`, `.psd1`) with any non-ASCII text is
  saved with a UTF-8 byte-order mark, which Windows PowerShell needs to read
  it; the summary says so.
- **Large files: write them in parts.** One reply can only hold so much,
  and a call cut off mid-body never runs. Write the first part, then add
  each further part with `'append=true'`:

      write-file 'out.txt' '<first 20 lines>\n' > confirm the first part
      write-file 'out.txt' '<next 20 lines>\n' 'append=true' > confirm the second part

  A part is added exactly where the file ends. **End every part with `\n`**,
  or the next part continues the last line of this one; the summary says so
  when that happens.
