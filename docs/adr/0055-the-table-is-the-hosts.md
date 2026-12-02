# 0055 — The name is the address: the realm turns a call into a booth call

> **Languages:** [English](0055-the-table-is-the-hosts.md) (primary) · [中文](0055-the-table-is-the-hosts.zh-CN.md)

**Status:** Proposed (2026-12-02). Depends on score ADR-0001 (the seam) and effector ADR-0007 (the carrier). Amends ADR-0051's preflight only.
**Date:** 2026-12-02

## Context

A score program arrives as a code row and is run by the `score` carrier with a bridge built by the realm. score asks nothing of the realm except one question per firing: *`call(op, ports)` — answer this*. It holds no table, no interface list, no id space.

So the realm has exactly one job: given the string a program wrote and the values wired to it, produce an answer. The question this record settles is what that string addresses, and who checks that it addresses something.

Today `host_bridge_for` (`crates/realm/src/ctx.rs:174`) registers the ctx surface — `self`, `origin`, `invoke`, `emit`, `resource`, `store`, `schema`, `store.frame`, `timer.register`, `timer.cancel`, `stop.poll`, `stop.clear`, `queue.depth`, `queue.skip_to_head` — as named host functions. Those are the words a *script* already had. A skill graph says `recall(query: q)` or `search_web(query: q)`: the tool names the model saw when it wrote the graph.

## Decision

**RULING — the name is the address. For each step the program asks of the world, the realm installs one bridge function under that name, and its body turns the call into a booth call at the booth whose key is the name. No interface list passes through the realm, and no signature is checked, because score cannot check one and the deployment does not need it.**

### 1. What the realm adds to the bridge

At booth instantiation, from the program the carrier is about to load, the realm takes `score::needs(&graph)` — every op the language does not have, with the ports it was wired with — and adds one closure per distinct name:

```rust
for name in needs.iter().map(|n| &n.op) {
    // A name the realm already answers is the realm's: the ctx surface comes
    // first, and a program does not get to redefine `emit`.
    if fns.contains_key(name) { continue; }
    let (dispatch, target) = (handle.clone(), address(name));
    fns.insert(name.clone(), Arc::new(move |arg: Value| {
        dispatch.block_on(dispatch_call(target.clone(), "execute", arg))
            .map_err(|e| anyhow::anyhow!("{e}"))
    }));
}
```

`address(name)` is the deployment's addressing rule, and the simple one is the whole of it: **a booth's key is its name**. So `search_web` addresses the booth registered under key `search_web` — gravity's mounts already register one booth per (alias × language) with `entry: "execute"`, which is exactly this shape. A deployment that needs an alias table instead puts it in `address`; score never sees either.

The closure's argument is the program's `args` port when it wrote one, else `{}` — the same rule the score carrier applies (effector ADR-0007 §3), so the two halves agree without a third convention.

### 2. Checking is the Job's choice

```rust
pub struct Job {
    // … id, booth, scope, ops, resources, placement, attachments
    /// Resolve each name the program asks for to an address before the realm
    /// is built, and refuse the job if one has none.
    #[serde(default)]
    pub check_tools: bool,
}
```

- **`check_tools: false`** (default, and score's own stance): nothing is verified ahead. A name with no address is discovered when that step fires, and the failure names the node, the line and the name — the same sentence score produces locally for "this run binds nothing under that name".
- **`check_tools: true`**: dispatch walks `score::needs(&graph)` and resolves each name. One with no address refuses the whole job before any realm exists, listing the step. That is the belt-and-braces a platform wants for work it did not compose itself.
- **Either way**, a resolved address that turns out to be wrong (a booth that does not exist at call time) fails at the call, with the realm's error, not silently.

Who sets it: the composer. k10r and gravity build the graph from a tool table they hold, so they already know; a job assembled by hand, or one whose tool table came from somewhere the platform does not trust, sets `check_tools: true`.

### 3. What the realm does *not* do

- **It does not take an interface list.** No signature, no parameter types, no description crosses into the realm. If a deployment wants typed tools and schema rendering it is free to hold `score::Interface` values — the type and its two renderings live in score for that reason — but the realm's bridge takes a name and a value, and the door does not change.
- **It does not check arguments against declarations.** score's own seam has no types to check against; a host that wants checking does it inside its closure.
- **It does not create realms.** A bridge function may address a booth; it may not create one. ADR-0051's boundary (c) stands: `RealmSet` is not reachable from any booth. `job.submit`, if it is ever added, is the one sanctioned door and it gets its own record — it applies to every carrier, and it is a widening of authority, not a line in a bridge.
- **No per-call bridge.** The bridge is built when the booth is instantiated. A program that could swap answers between calls would mean one code row behaves two ways with one journal.

## Consequences

- **A tool's name is its address, deployment-wide.** Two booths may not share a key, so a graph cannot mean one thing here and another there — the graph is portable, the deployment decides what the name reaches.
- **aura learns no tool vocabulary.** It moves strings from `needs` into a map and calls what the string addresses. Adding a tool is a deployment act: register the booth.
- **The error for an unresolved name is the language's own sentence**, because it is the same code path — the carrier deferred, the step fired, nothing answered.
- **Names the realm already answers win.** The ctx surface is the realm's; a program that names `emit` reaches the realm's `emit`, not a mount.

## Landed / not yet

- **Landed:** the ctx layer in `host_bridge_for`; the call model (`ctx.invoke`); score's `needs` and `Host`.
- **To build:** the `needs`-driven layer in `host_bridge_for`; `address(name)` against the booth registry; `Job.check_tools` and its preflight; the `score` carrier from effector ADR-0007; the tests below.

## Tests

```
cargo test -p aura-realm --test dispatch_bindings
```

Four cases: a program naming `search_web` reaches the booth registered under that key, with the args the graph wrote; `check_tools: true` with a name that has no address refuses the job before a realm exists, naming the step; `check_tools: false` with the same name on a dead path runs to completion; a program naming `emit` reaches the realm's `emit` and not the booth of that name.

## Related records

- ADR-0051 — dispatch creates the realm (preflight, boundaries).
- ADR-0043 — the ctx object; the names that come first in the bridge.
- score `docs/adr/0001-a-name-is-a-method.md` — the seam this fills.
- effector `docs/adr/0007-a-carrier-gets-a-table.md` — the carrier that looks names up.
- gravity `docs/adr/0019-schematic-becomes-score.md` — the composer that writes graphs and registers the booths they address.

## Errata (2026-12-02) — the seam is a stack of method tables

score's exit is not one host function table but `Methods::invoke(name, ports)`: the run hands the name to a stack of `MethodTable` layers, and the first layer that claims the name answers — `std` is simply the bottom layer, and a layer whose interface is `*` answers what nothing else does. Nothing in the rulings above changes: a carrier still looks a name up and believes the answer. Two consequences are worth writing down.

- The carrier is handed the whole stack, not one table. How it was composed — which environment loaded which layers, and what the deny list removed — is the host's business; the node neither composes nor inspects it.
- No existence question remains anywhere. score's parser accepts any name, its validator checks none, and a name no layer claims fails at the firing in the table's words ("no method `x` in this table"), placed with the node and its line by the run's driver.
