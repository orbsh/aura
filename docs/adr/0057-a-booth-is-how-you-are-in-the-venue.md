# 0057 — a booth is how you are in the venue: there is no bare subscription

> **Languages:** [English](0057-a-booth-is-how-you-are-in-the-venue.md) (primary) · [中文](0057-a-booth-is-how-you-are-in-the-venue.zh-CN.md)

**Status:** Accepted (2026-12-04). Records a shape the engine has had since ADR-0012 and refuses the cheaper one; the two cases it is argued from live in prism ADR-0023 and gravity ADR-0020.
**Date:** 2026-12-04

> **Errata (2026-12-30, ADR-0065):** §1's wildcard shape ("a trailing `*` is the only wildcard",
> recognised by `ends_with('*')`) is replaced by whole-segment wildcards on an event name that is
> a sequence of segments (`*` occupies one segment; `:` and `/` are one separator). The rest of
> the receive declaration stands; a receive entry may also carry `priority`.

## Context

Two deployments in this family receive events, and neither of them does anything unusual to do it: prism's renderer takes every UI frame and puts it on a socket (prism ADR-0023), and gravity answers a person's turn (gravity ADR-0020). Both are ordinary booths — Rust bodies registered with `Engine::register`, one `receives` entry each.

The question this record answers is why that is the only way. A subscription that is just a callback looks simpler: `engine.on("ui:*", |event, data| …)`, one channel, no booth type, no body, no declaration. If that is all a deployment needs, why make it learn a booth first?

## Decision

**RULING — receiving is a booth declaration with a body. There is no host-level subscribe, and no plan to add one.**

`Engine`'s surface is the proof rather than the assertion: `start`, `register` / `register_in` / `register_into` / `register_decl`, `call` / `call_in`, `emit_in`, `invoke`, `resolve_call`, `dispatch`, `job_frames`, and the grant family. Nothing named `on`, `subscribe` or `listen`, and the route table is built at registration from each type's `receives` — an event with no matching route does not go to a listener that could not be named; it lands in the realm's dead-event ring with `DeadReason::NoRoute` (`crates/realm/src/events.rs`).

### 1. What a declaration says

```rust
// the sugar, which pushes into the same `receives` a literal would fill
BoothType::script("gravity_turn", "induction", spec)
    .on_as("ui:turn.submit", "device", "turn")  // event, instance-key field, entry
    .gated()                                    // needs a bound user
    .on_as("ui:run.answer", "device", "answer")
    .gated()

// the literal, when the shape is not one of the sugar's
ReceiveDecl {
    event: "ui:*".into(),                        // a trailing `*` is the only wildcard
    entry: None,
    resolution: RouteResolution::Singleton,
    wildcard: true,
    auth: false,
}
```

One entry carries four facts at once: **what** is heard (an exact name, or a prefix plus `*` — `event.ends_with('*')` is how the consumer recognises it), **which instance** serves it (`RouteResolution::Field(key)` reads the key out of the envelope, `Singleton` is the one-per-venue shape), **which handler** inside the body (`entry`), and **whether a bound identity is required** (`auth`, set by `.gated()` on the entry just declared).

### 2. What a bare binding would have to reinvent

A callback has none of those four, and each one is load-bearing here rather than decorative:

- **Addressing.** Who receives is the envelope's `device` or `user` (prism ADR-0018). Without a resolution rule the emitter has to know the receiver's instance identity, which is exactly the fact a booth is not told.
- **The gate.** `auth` rides the declaration because the declaration already names the event; a callback would need a second table keyed by event name, and a second table that can disagree with the first is how an unauthenticated sender gets served.
- **The lifecycle.** `concurrent` / `unbounded`, `idle_ttl`, `max_exec` are properties of the receiving instance. A bare listener has to grow its own answer to all three, or accept unbounded work and no timeout.
- **The identity in the record.** A routed event activates an instance, and the instance key is what the outcome, the dead-letter ring and the operator's view are keyed by. A callback has an address nobody can name after the fact.

The cheaper interface is cheaper only until one of those four is needed, and every deployment in this family needs at least three of them on the first day.

### 3. The two cases

Both are in the tree and neither is special-cased in the engine.

**prism's renderer** (prism ADR-0023) is one `ReceivesDecl` with `event: "ui:*"`, `resolution: Singleton`, `wildcard: true`, `auth: false`. It closes over the venue's connection table — `Arc<Mutex<HashMap<u64, UiConn>>>`, where each `UiConn` holds an unbounded `mpsc` sender, a device and a user — and its handler resolves the reach, drops the sender's own echo, turns operation lists into frames or data into a `set`, namespaces island slots, and sends one list per matching connection. It has no socket: the writer task owns that. `Singleton` is the honest resolution because the venue is one process and the fan-out is its job.

**gravity's turn** (gravity ADR-0020) is four `on_as(...).gated()` entries on one script booth: a person's message (keyed by `device`, entry `turn`), a run's answer, the management screen, and the shell a renderer asks for. `unbounded` because rounds overlap in one process; the gate on the message entry because an anonymous page has no turn to run.

### 4. Emitting is the mirror image

A booth emits with `ctx.emit(event, data)`; a host emits with `Engine::emit_in(realm, event, data)`. Both reach `Realm::emit`, which routes locally and, when the realm belongs to a job, also sends the frame home with the path of the job and op that spoke (ADR-0051 §4).

The `ui:` prefix in this family is a **marker, not a bypass**: every UI-facing emit starts with it so the venue can tell a page's own vocabulary from an internal event, and a wildcard route is how a subscriber takes the whole namespace without knowing its names in advance. It is still routed by the realm like any other event — nothing is intercepted before the realm sees it.

### 5. Where the gate is honoured, and why not here

`Route.auth` is written and never read: the only occurrences of it inside aura are the assignments at registration. What reads it is the venue (`crates/prism/src/lib.rs`'s `requires_auth`, one `matches()` lookup), because the sender the gate asks about is a field the venue writes into the envelope and the application reads out of it — aura carries it as opaque JSON, and `Realm::emit` has no parameter for a person at all.

That is not an oversight, it is the boundary:

- **Identity is the venue's fact.** It is derived from a connection (prism ADR-0018), and only the venue terminates connections. An engine that had a `Who` would have to answer questions it has no standing over — whether an instance may be per-user, who may read the dead-event ring — which is the ownership model ADR-0047 §4 refuses to invent.
- **One venue per application.** One `Engine` holds one realm set: `main` plus the named realms (ADR-0050 §4), and a `NamedRealm` handle cannot reach across. prism works against `main` and mints no realm of its own; a job gets a temporary realm, which dies with it. A second venue for the same application would mean a second source of "which device is this", and a gate that answers differently depending on which venue saw the sender first.
- **The one-venue shape is structural, not enforced.** The renderer's route is `Singleton` and the connection table is process-local, so a page's socket exists in exactly one process; nothing refuses a second instance against the same store (`prism`'s `boot_twice` test covers sequential boots, not mutual exclusion). Serving a page from a second venue would need a rendezvous outside the venue — a different design, not a second copy of this one.

**Refused: enforcement inside the engine.** It is technically a small change — a `who: { device, user: Option<…> }` beside the payload, `route.auth && who.user.is_none()` skipping activation into the dead-event ring with a `DeadReason::Unauthenticated`, and three rules that are not small: the host ingress stamps it, a booth's `ctx.emit` **inherits** it and may not set it (otherwise any booth can claim a user and the gate is theatre), and frames crossing into a job's realm carry it (ADR-0051 §4) or every gated event becomes anonymous inside a job. The bill is an identity model in a layer that refuses one, an envelope that becomes engine-visible schema — where version skew shows up as a route that is silently ungated, not as an error — a delegation policy for graphs emitting inside a job, and timers that can no longer address gated routes at all. What it buys is uniformity (a second venue does not re-implement `requires_auth`), not safety: `Engine::emit_in` is an in-process API with full rights, so the gate only ever guards remote anonymous clients, which is the venue's work already.

## Consequences

- **One table, one mechanism.** A deployment that wants to receive registers a type; the sugar and the literal write the same `receives` field, and `.gated()` edits the last entry of it. There is no second table to drift.
- **The engine stays ignorant of the UI.** Nothing in aura knows prism, `ui:`, or a socket; the renderer is a booth because being a booth is the only way in, not because the engine has a concept for it.
- **A listener that cannot be named cannot be debugged.** The cost of the decision is that a one-off consumer must declare a type and a body to receive anything. The benefit is that every subscriber is discoverable from the venue: its type, its key, its gate and its budget.
- **Bodies are not free.** A Rust body is in-process only (ADR-0044): no wire form carries it, so a deployment that wants subscribers on other nodes writes a script or a remote body instead.

## Tests

```
cargo test -p aura-engine --test dispatch_door       # a booth's declaration is what makes it reachable
cargo test -p aura-realm                             # routing, wildcard, dead events
cargo test -p gravity-booth                          # the subscription chain, gated entries
```

## Related records

- ADR-0012 — the router, and the dead-event ring for what no route matched.
- ADR-0044 — the engine ships no in-process booth, so a Rust body is not a user surface and never crosses a wire.
- ADR-0047 §4 — the realm invents no ownership model it cannot see.
- ADR-0050 — the realm set, the `main` realm, and why a `NamedRealm` cannot reach across.
- ADR-0051 — the boundary frames take when a realm belongs to a job.
- ADR-0055 / ADR-0056 — the table a graph asks, and the door a booth may knock on.
- prism ADR-0018 — devices, users, and why a booth cannot enumerate them.
- prism ADR-0023 — the renderer as an ordinary booth, and its case.
- gravity ADR-0020 — the turn's subscriptions, and its case.