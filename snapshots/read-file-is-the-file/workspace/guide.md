# House rules for release notes

1. Lead with the change a user will notice, not with the refactor behind it.
   Why: rule 1 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R01-7919.

2. Name the version exactly as the tag spells it, v-prefix included.
   Why: rule 2 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R02-5865.

3. One line per change; a second line only for a migration step.
   Why: rule 3 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R03-3811.

4. Never write 'various fixes' - list them or leave them out.
   Why: rule 4 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R04-1757.

5. Breaking changes go first, under their own heading, each with the way forward.
   Why: rule 5 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R05-9676.

6. Quote a setting by its key, in backticks, with its default value.
   Why: rule 6 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R06-7622.

7. Dates are ISO 8601; times carry the UTC offset.
   Why: rule 7 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R07-5568.

8. Credit an outside contributor by handle at the end of their line.
   Why: rule 8 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R08-3514.

9. Link the issue, not the pull request, when both exist.
   Why: rule 9 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R09-1460.

10. A security fix names the affected versions and nothing about the exploit.
   Why: rule 10 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R10-9379.

11. Deprecations state the release that removes the feature.
   Why: rule 11 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R11-7325.

12. Performance claims carry the number and the benchmark that produced it.
   Why: rule 12 exists because a reader skims; the detail a line leaves out is the
   detail somebody files a question about. Marker R12-5271.
