# 0056 — the door a booth may knock on: `ctx.dispatch`

> **Languages:** [English](0056-the-door-a-booth-may-knock-on.md) (primary) · [中文](0056-the-door-a-booth-may-knock-on.zh-CN.md)

**Status:** Accepted (2026-12-02; landed — see §Landed). Widens ADR-0051's boundary (c) in exactly one place; depends on effector ADR-0005 (the job envelope) and gravity ADR-0019 (who submits).
**Date:** 2026-12-02

> **Errata (2026-12-30, ADR-0065):** the bridge key is renamed `ctx.submit(job)` so the event-side
> call takes the word `dispatch`; the door's behaviour is unchanged. The rename moves the bridge
> key together with induction's `Arm::Dispatch`, effector's `BridgeOps::dispatch` and aura's
> `HostOp::Dispatch`.

## Context

ADR-0051 ruled that a booth cannot create realms: `RealmSet` is not reachable from anything a booth can call, because a booth that could mint a realm could mint authority. ADR-0055 left one exception open and named it — `job.submit` — saying it would need its own record, since it is a widening of authority that applies to every carrier.

The need is now concrete. A turn's work is a `Job`: an ordered list of calls, with scope, resources and placement around them (effector ADR-0005). A booth that runs turns should hand that list to the realm and be told what happened — not carry an engine for it. gravity is the first such booth, and `schematic` is what it carries today.

## Decision

**RULING — one key: `ctx.dispatch`. Its argument is a job; its answer is the job's outcome. The realm mints the temporary realm, runs the ops, destroys it, and says so. No other realm-creating authority crosses the bridge.**

### 1. The call

```rust
// the bridge key, as a booth sees it
ctx.dispatch({ id, scope, ops, resources, placement })   ->  JobOutcome
```

- **The argument is the envelope**, not a shape of our own: `Job`'s fields are already the vocabulary (effector ADR-0005), and a second spelling would be a second thing to keep in step.
- **`booth` is filled by the door** with the caller's instance key. The caller does not name whose state the results become — it is a booth, and it has exactly one answer to that question.
- **The answer is `JobOutcome`**: `job`, `booth`, `realm`, `placement`, `nodes`, `ops`, `destroyed`. A caller that wants to know what it could reach gets `nodes`; a caller that wants to know the realm is gone gets `destroyed` rather than guessing.

### 2. What the door keeps

- **Preflight is unconditional.** `Dispatch::run` already checks the whole job — declarations, op targets, `needs`, placement — before a realm exists (dispatch.rs, step 1). That is the check a composer would otherwise ask for with a flag; here it is not optional, because the caller is a booth and the cost of a half-run is real.
- **The realm rules still hold.** `SharedScope` is refused, an op naming an undeclared type is refused before any op runs, an unreachable placement is refused rather than silently widened. Dispatch gains a caller; it does not gain a second policy.
- **Scope, resources and placement are the caller's to declare and the door's to enforce.** A booth that dispatches a job with `Placement::Machine { .. }` gets exactly that machine or a refusal.

### 3. What the door refuses

- **A job's realm has no door.** The realm minted for a job is built without the key: a temporary realm cannot mint another, and the refusal is what keeps nesting from becoming unbounded. The error names the fact — "this realm was minted for a job and cannot dispatch".
- **Recursion through a resident booth is still possible** — dispatching a job whose op calls the booth that dispatched it. That is a program's own loop, and it stops the same way any call loop does: at the caller's depth limit and the door's own bookkeeping. It is not prevented here, and pretending otherwise would be a promise the door cannot keep.
- **Nothing about how the job runs crosses the bridge.** There is no progress, no streaming, no cancellation handle: one blocking call, one outcome. The async face belongs to the executor seam (ADR-0034/0036), and `Pending` is where it will arrive (score ADR-0001 §5).

### 4. The shape of the call today

The bridge functions are synchronous (`Fn(Value) -> Result<Value>`), and the door is `async`, so the closure parks a blocking thread on it — the same thing `ctx.invoke` does, and the reason carriers run their program on a blocking thread at all. A booth that dispatches many jobs in one call pays one thread for the duration; that is the honest cost of a synchronous seam, and it is small next to a realm.

## Consequences

- **A booth can spend work.** That is the widening: before this, a booth could address booths one call at a time; now it can hand over a list, and the realm will run it with its own scope. Budgets, if the plane wants them, are enforced here — the door is the one place a job enters.
- **gravity stops carrying an engine.** Its turn ends in one call (gravity ADR-0019), and `schematic` leaves.
- **One record for one widening.** ADR-0051's boundary keeps its shape; this is the named exception, with the rules that make it an exception and not a hole.
- **The job is now the unit a booth's work is visible in.** `JobOutcome` is what a turn's audit reads, which is a better record than a fold in a booth's memory.

## Landed (2026-12-02)

- `dispatch::Door` — `Weak<RealmSet>` plus `Arc<dyn Registrar>`, `run(&Job) -> Result<JobOutcome>` blocking on `Dispatch::run_attached`. The set reference is weak because a realm lives in the set it came from, and a strong handle would be a cycle.
- `Realm.door: Option<Arc<Door>>` — installed by `Engine::start` on the realm a booth lives in, and nowhere else. `Dispatch`-minted realms are built with `None`, so "a job's realm has no door" is a property, not a check.
- `engine::Declaring` — the registrar a door holds: the engine's registration path (`register_decl`) with none of the engine. `register_decl` reads no field of `Engine`, which is exactly why the loop does not close.
- The key: `host_bridge_for` gains `door: Option<&Arc<Door>>` and inserts `dispatch` unconditionally — present in a job's realm too, where it refuses by name. The `booth` field is overwritten from `ctx.self_id`, never taken from the argument.
- **A0, the job's types may already exist.** The door seeds the minted realm from the realm the booth lives in: every op's `type` is looked up in the caller's own registry and registered into the job's realm first (`Realm::declaration` clones the type WITH its schema — without it the seeded type would have no store plan and no routes). The `boothset` attachment is therefore optional and wins where it speaks: a job that brings a definition replaces the seeded one. Refusing a job for "naming types it did not declare" was the wrong rule — a caller calling a mount the host already runs is not shipping a declaration, it is calling.
- **A1, code by address or inline.** `PersistedBooth` gains `code: Option<CodeAddress{url, sha256}>`, and `source` becomes optional-by-emptiness. Exactly one of the two may be present: a declaration that carries both makes "which one is the program" a rule nobody can see, and a byte string that disagrees with an address is a different program than the caller meant.
- **A2, the door fetches.** `DeclIn::into_decl` resolves a `code` on a worker thread (`ureq`, `CODE_CAP` = the attachment cap), and refuses when the bytes' sha256 is not the address's — the refusal names the booth, the URL, what arrived and what was expected. Nothing is fetched for inline code, so both forms are first-class rather than one falling out of the other.
- **C3, every realm the engine opens has a door.** The door is built per realm in `Engine::install_door`, and `Engine::realm_named` (the one place `register_in` / `call_in` / `emit_in` open a realm by name) installs it, so "a booth in a realm the engine made reachable can dispatch" is a property. One door per realm, not one shared handle: a door seeds a job's realm from the realm its caller lives in, so a shared handle would seed every job from whichever realm was installed last. A realm opened directly on `realm_set` still has none — that is not the engine making it reachable.
- **The wire face (2026-12-04).** `HostOp::Dispatch` carries the same key to a booth whose body runs on another node (effector `a527926`): the envelope goes out as DATA — which fields a job has is the control plane's rule, not the node's — and the resolver fills `booth` from the ROUTED instance before handing it to the door, so the wire does not weaken §1's first rule. `Door::run` blocks by design (§4), so the resolver runs it on a blocking thread instead of parking a runtime worker. A realm minted for a job carries no door and answers with the same refusal string, which is the one place the two faces must not differ. Locked by `crates/engine/tests/remote_effector.rs::a_remote_booth_dispatches_a_job_through_the_door`.
- `JobOutcome::to_json` — added because the outcome could not cross a JSON boundary at all: `RealmId::Ephemeral(u128)` exceeds what JSON can hold, so the bridge speaks the id's own rendering (`ephemeral:0197…`), the same string a log line carries.

## Tests

```
cargo test -p aura-engine --test dispatch_door
cargo test -p aura-realm --test dispatch_realm
```

Five cases: a steel booth reaches the key and gets an outcome whose `booth` is its own instance and whose realm is gone; a job naming a type its own realm declares runs WITHOUT any `boothset`; the same booth inside a realm `Dispatch` minted is refused with "this realm was minted for a job and cannot dispatch"; the engine still registers through its own door; and the job's op list carries no edge information. The realm tests cover code by address: a declaration fetched and verified, a fetch whose sha256 disagrees refused by name, and a declaration carrying neither (or both) refused before any realm exists.

## Related records

- ADR-0051 — the entrance, and boundary (c) this record names the exception to.
- ADR-0055 — the bridge and the method table a `score` booth is handed.
- effector ADR-0005 — the job envelope; `0a77ce3` withdrew `JobSource::Plan`.
- gravity ADR-0019 — the first caller: a turn is a job.