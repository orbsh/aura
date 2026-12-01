# 0047 — A stop is a control bit in the realm, and its door is a framework primitive

> **Languages:** [English](0047-stop-is-a-control-bit.md) (primary) · [中文](0047-stop-is-a-control-bit.zh-CN.md)

**Status:** Accepted (2026-11-09), and BUILT the same day in two stages. Stage one (SET's cooperative half): `crates/realm/src/stop.rs`, `Realm::stop_set`/`stop_clear`, the `stop.poll`/`stop.clear` arms, cleared on eviction. Stage two (INTERRUPT): the realm arms an interrupt slot per running call and races the body against it, the caller takes `Interrupted` (ADR-0012's terminal value), and a Remote body tells the node with `Frame::Interrupt` — the node's half is effector's, the guest's half is induction ADR-0003. Named limits, not gaps in the decision: a carrier with no way in answers `landed: false` (steel and python are in-process VMs), and one-shot executors are not armed yet.
**Date:** 2026-11-09

## Context

A turn can run for minutes. Something has to be able to stop it, and the two shapes that look obvious both fail here.

**An application event.** An event addressed to an instance that is running work is delivered to that instance's queue and waits behind the work. Measured 2026-11-09 on gravity's turn booth: a cancel keyed by `device` took effect only after the turn ended, while the same entry called on that instance overlapped with it. So a message cannot reach a busy activation — it is the same conclusion gravity's ADR-0008 reached from the other side.

**A stored marker.** A row is reachable by everyone, including while the turn runs — but it makes cancellation application state, which it is not. Cancellation is resource control, the same family as the watchdog (`max_exec`) that already lives in this realm: nothing is owed to an activation the process no longer runs, and the record of what the turn did is the store's (rows left OPEN, which the projection skips). Persisting a stop buys durability for a fact that dies with the work it stops.

## Decision

**RULING — one in-memory control state per activation, one door with two actions, and the door is the framework's.**

1. **The state is memory, not storage.** A map keyed by ~~`(instance, call)`~~ *the INSTANCE, holding one slot per RUNNING call (Revision 2026-12-01)* beside the watchdog's own bookkeeping, guarded by the same lock discipline the realm already uses for per-instance control. Eviction clears it with everything else the instance held. No table, no ns, no restore path — there is nothing to restore.
2. **Two actions: SET and INTERRUPT.** SET is cooperative: the activation reads it at a boundary it already has and stops issuing work. INTERRUPT abandons the operation in flight, through the execution layer, for the one case SET cannot reach — an activation parked inside an LLM stream, a mount call or a script.
3. **INTERRUPT comes back as a value, not a signal.** The call fails with an INTERRUPTED error that crosses to the guest the way every other failure does (ADR-0012), and it is TERMINAL: a handler must not retry it. That is the only way a forced stop survives a retry loop.
4. **Who may ask.** The venue's sender envelope says who is asking (a bound user or nobody). The application decides whose work that is: gravity checks the marker's member against the turn's own. The realm does not invent an ownership model it cannot see (ADR-0018 keeps identity on the connection side).
5. **The execution layer offers exactly one primitive.** Per carrier: kill the script child, drop the in-flight request, or — where an embedded language cannot be reached — terminate the node process, the watchdog's coarse family. It does not carry two stages; soft stopping is the application's business.
6. **The door is not a booth event and not a public RPC.** It is a realm call made by whoever already holds authority over the connection (prism, for the browser) or by the realm itself (the watchdog's use of it). A booth cannot ask to stop another instance: a guest that needs that is a guest whose boundary logic is missing.

## Revision (2026-12-01, from the implementation)

The door is per INSTANCE, and it reaches every call of it. §1's `(instance, call)`
key was never expressible from the caller's side: what asks is
`stop_interrupt(instance)` (prism's cancel, the watchdog), which carries no call
id — so the slot map is keyed by the instance and holds a LIST of running calls,
and a drop removes only its own entry. §1's "one call" consequence is therefore
corrected, not implemented: with a single slot, a second call on the same
activation overwrote the first's entry and left that call uninterruptible.

§3's INTERRUPTED value now holds for a SCRIPT body too. An embedded VM cannot be
told to stop (`Executor::arm_interrupt` is a no-op there), so the realm races the
call itself and abandons the RESULT: the work may run on and its answer is
discarded, and the caller takes `Interrupted`. Before this revision the door
answered `true` while a steel/python call ran to completion and answered
normally — the outcome §5 names as the one that must not happen.

## Considered and rejected

- **A row in the app's ns as the marker** (the interim gravity shipped): it works and is what makes today's cancel possible, but it stores resource control, and it needs a second instance to write while the first runs. It retires with this record's primitive.
- **A queued cancel event**: measured not to arrive at a busy activation. Rejected as a mechanism, kept as the wire shape a client uses to ASK.
- **Aborting by killing the process as the cooperative path**: the watchdog's silhouette, and it loses every row the turn wrote. It stays the last resort of an interrupt, never the first answer to a click.

## Consequences

- One map and one lock data structure; a test can drive SET from outside an activation and observe the handler stopping at its boundary, and an interrupt against a parked call and observe the INTERRUPTED value.
- The realm gains an authority it did not have: it can now interrupt an activation. The scope is deliberately one instance, one call.
- `max_exec` and an interrupt are two retirement routes to the same wake — the watchdog evicts, an interrupt returns. They must not be folded: one is a budget, the other is an intent.
- **A deadline is the same act.** A hot call that runs out of time raises exactly what an operator raises — the same `Frame::Interrupt`, the same pending-entry cleanup — because abandoning the RESULT while the node keeps working is not a position anybody can defend: for `ctx.resource` it means a transfer nobody will ever read, running to completion on someone's machine. The clock and the person are two sources of one intent, so the vocabulary stays one word.
- **What the clock measures is SILENCE** (2026-11-09). A wall-clock deadline answers "how long may a call last", which is the wrong question for work whose length is the data's: a 1.5 GB clone is healthy at minute three, and killing it is damage, not enforcement. The node therefore reports `Frame::Progress` while a transfer runs (effector), the plane stamps that on the pending entry, and the deadline fires on the GAP between testimonies — the caller's own wait carries no timer at all, because a second wall-clock timer there would abandon a result the plane had not abandoned. What remains unmeasurable is a node that lies or a transfer with no child to watch; those fall back to the old behaviour, and the sentence the caller gets says which case it was. What an interrupt cannot do is unchanged: a guest that never looks at its token still finishes, and its answer is discarded — the node acts on the work where it can, and the caller is told the truth either way.
