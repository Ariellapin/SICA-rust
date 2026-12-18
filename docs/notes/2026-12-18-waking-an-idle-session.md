# Waking an idle session (dsh port plan D1)

2026-12-18. Harness guide §14.4 note.

## Problem

A model can end its turn while a job or a background agent it started is
still running. The completion notice then sat in the inbox until the person
typed something, so the session looked finished, or hung, with its result
unread. dsh wakes the session every time, without a limit. Before this,
sica-rust never did.

## Decision

- A notice carries `wake` when it is for work the model left running, unless
  the person stopped that work. Only the model's tools can start a background
  job today. If the person ever can, that job's notice must not carry `wake`.
- `ChatHub::wake_if_idle` starts a turn (`TurnSource::Wake`) when the last
  turn ended by itself. A session the person stopped or archived stays as it
  is.
- Each wake costs one auto-continue, charged before the turn runs, so a wake
  that crashes cannot repeat for ever. With none left, a WARN `LogLine` says
  the model reads the notice with the next message.
- An armed goal wins: its next round opens instead, once its agents are done.
- The decision and the reservation of the session's slot share one lock, so
  two notices that arrive together start one turn.

## Consequences

- A session can spend model time with nobody watching, up to the
  auto-continue budget of the request it serves.
- A woken turn has no user message in the log. Code that looks for "the
  message that opened this turn" has to allow for that.

## Alternatives

- **Never wake** (as before): the person has to notice that work ended.
- **Wake without a limit** (dsh): on a local model, work that starts more
  work could run unattended for hours.
- **Wake for work the person stopped:** they just said they do not want it.
