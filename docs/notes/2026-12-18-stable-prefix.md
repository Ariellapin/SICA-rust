# A stable prefix (dsh port plan Wave 2)

2026-12-18. Harness guide §14.4 note.

## Problem

Every turn rewrote bytes the server had already read. The runtime context
(cwd, OS, model, permission, plan state, time) was `Replace`d each turn,
and plan mode changed a system-prompt section. A llama.cpp server reuses
its KV cache only for the common prefix of two requests.

This note first said that every turn therefore re-processed the whole
history, and that time to first token grew with the session. Traced on a
live server (see Measured), that was wrong. The positional bug described
below moved the snapshot: its second replacement landed just before the
newest question instead of at the front. So a session re-processed
everything only in its first turns, while it was short, and after that
only from the previous snapshot on: the previous turn, whatever its size.
A plan-mode switch changed the system prompt, so it did cost the whole
history (by construction; not measured).

## Decision

- The runtime context is appended, never replaced, and only when its
  `- ` lines (the two clock lines aside) differ from the newest one in
  view, when that one is ten minutes old (`CLOCK_REFRESH_MS`), or when a
  compaction folded it. Later snapshots use dsh's header saying they
  replace earlier ones. The elapsed and clock lines therefore refresh only
  when a snapshot lands, not every turn: the model may read a clock up to
  ten minutes stale.
- The cwd moved from personas into the snapshot, JSON-quoted.
- Plan mode is a policy appended once plus a one-line status per switch.
- `chat::each_request_begins_with_the_previous_one` pins the property.

## A bug this exposed

A `Replace` span was read as a seq range. After a first compaction the
view is the summary (a high seq) followed by the tail it kept (lower
seqs). A second compaction that folds the summary and part of that tail
names a span from a high seq to a lower one, which as a range is empty:
nothing was shadowed and the log's derived history stopped matching the
request the model got. Old recordings did not show it only because the
runtime context, replaced every turn, kept landing after the summary.
`derive_surface` now removes the slice of the view between the span's two
ends when both are in view, and keeps the seq range otherwise (an end
already shadowed, as in the older nested-compaction encoding). For a span
over a seq-sorted view the two rules agree. `check_compaction_span_balanced`
and the trajectory's `shadows` still read a seq range; for an inverted span
the invariant checks nothing, which is weaker but never wrong.

## Consequences

- Every recording re-priced (-6 or -7 tokens per request), and
  `compaction-replace` changed shape: snapshots no longer replace each
  other, so its compactions fall on different turns.
- `token_usage` rows carry `ttft_ms` and `model_ms`; the snapshot
  normaliser masks both.

## Measured

`livecheck prefix` (crates/frontend/src/bin/livecheck.rs) against llama.cpp b13385,
Qwen4-35B-A3B Q4_K_M, one slot, 36,100 prompt tokens, each follow-up in a
new clock minute:

| | before (`1851786`) | after |
| --- | --- | --- |
| cold | 5.1-5.2 s | 5.2 s |
| follow-up 1 | 5.1-5.4 s, whole history read again | 0.45 s |
| later follow-ups | 0.55-0.68 s, 559 tokens read | 0.36-0.42 s, about 30 tokens read |

Follow-up 1's miss is an artefact of seeding 200 turns behind one
snapshot: a session that grew turn by turn pays it while it is still
short. The lasting gain is the last row, and it scales with the size of
the previous turn, which here was one short answer.

## Alternatives

- The long-session plan's B1 (a separate appended `Clock` source next to a
  replaced snapshot) still rewrites the front whenever a fact changes, and
  costs a row per turn. dsh's design is simpler and was taken instead.
- A new `SurfaceOp` variant naming the folded seqs explicitly would have
  avoided the positional rule, at the cost of a second encoding every
  reader must know. The positional rule keeps old logs readable unchanged.
