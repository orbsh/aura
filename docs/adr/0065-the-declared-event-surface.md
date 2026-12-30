# 0065 — The declared event surface, and the segment grammar of event names

> **Languages:** [English](0065-the-declared-event-surface.md) (primary) · [中文](0065-the-declared-event-surface.zh-CN.md)

**Status:** Accepted (2026-12-30) — implemented (see Consequences). Supersedes ADR-0012 on the emits ruling; amends the wildcard shape of ADR-0057 §1, the prefix scans of ADR-0038 / ADR-0041, and the job door's spelling in ADR-0056.
**Date:** 2026-12-30

## Context

Two rulings of the current engine change here.

ADR-0012 ruled that emits are never collected, declared or validated: the receiver set is a runtime fact, an unmatched emit is a dead-ring entry, and an undeclared emit is not a violation. That kept the emitter side of the vocabulary invisible: a realm cannot answer at registration who may emit what, and a venue that wants to invert control — a caller names an event, whoever hears it declares itself — has declarations on the listening side only.

ADR-0057 §1 makes a receive declaration the one place an event is named, with a wildcard spelled as a trailing `*` (`ui:*`, `order.*`). The router recognises it by `ends_with('*')` and matches by `starts_with(prefix)`; a wildcard consumer expands the pattern through a prefix scan over the event registry (`events_matching`). A string prefix is not a boundary — it cannot name a middle segment, and `ui:` also matches a hypothetical `ui2:` event — and event names today mix `.` and `:` with no grammar at all (`order.created`, `ui:location`, `ui:*`, `ui:land.*`).

Calling a booth (`ctx.invoke`) is a second addressing vocabulary beside the event surface: `{type, key, handler}` named by the caller, bypassing declarations. The shape that follows from an event-addressed call needs both halves of the declaration to exist first: the dispatching booth declares what it dispatches, the subscriber declares itself with `@on`, the realm checks the point at registration, and a call answers a list of results that say who spoke. The word `dispatch` itself is held today by the job door (ADR-0056), so the two cannot both keep it.

## Decision

**RULING — a booth type declares its whole event surface (`emits`, `receives`, `dispatches`) in `interface_schema`; an emit it did not declare is refused; an event name is a sequence of segments on which `*` is a whole-segment wildcard and `**` is arbitrary depth; an event is called by `ctx.dispatch` (waits) or `ctx.dispatch_async` (completion job), and the job door becomes `ctx.submit`.**

### 1. The declared surface

`interface_schema` gains two fields beside the existing `receives` / `wildcard_receives`:

| field | shape | what it says |
|---|---|---|
| `emits` | array of names or patterns | the events this type may publish |
| `dispatches` | object: name → `{ "mode": "all" \| "first" \| "read", "required"?: bool, "reply"?: string }` | the events this type may call (a point), how the round answers, whether somebody must hear it, and the entry an async completion lands on |
| `receives` / `wildcard_receives` | as today (ADR-0057); a receive entry may add `priority` | the events this type hears |

```json
{
  "emits": ["cart/added", "ui:*:id:*"],
  "receives": {
    "ui:add-to-cart": { "entry": "add_to_cart", "key": "device", "priority": 100 }
  },
  "dispatches": {
    "skill:filter": { "mode": "all", "required": true, "reply": "on_skill_filter" }
  }
}
```

- The fields ride `interface_schema` and persist in `BoothDef` with the other declarations — one table, one mechanism (ADR-0057).
- A script carrier derives what it can from the source (literal emit call sites, `@on` bindings) and merges the explicit schema; a computed event name needs an explicit declaration or a matching pattern.
- The declaration is the type's event vocabulary, not an assertion about receivers: a declared emit nobody listens to is still a dead-ring `NoRoute` (ADR-0038 §4). ADR-0012's receiver set as a runtime fact stands for delivery.
- Rejected: a declaration that validates only against currently registered listeners. The listener set changes (a booth may upload later), so such a check is a snapshot; what is static is the type's own vocabulary, and that is what this field states.

### 2. An undeclared emit is refused

- `ctx.emit` for a name the type did not declare does not route: no route resolution, no queue row, no delivery. The script face sees an error value; the dead ring records the attempt (the no-silent-drops rule of ADR-0038 §4 is not suspended by the declaration).
- Host-side emission — `Engine::emit_in`, the venue's own frame path (`JOB_FRAME_EVENT`), the timer's reserved `__on_timer` — is the venue speaking, not a booth, and is outside the declaration.
- Reason: a declaration that binds nothing is decoration. The moment `emits` is read statically, an unchecked emit returns ADR-0012's drift argument in reverse — the schema would be a second copy nobody can trust against the running code. With the reverse rule the declaration is the only key, and whichever carrier can read literals generates the copy instead of a person keeping it.

### 3. An event name is a sequence of segments

- A name is split on `:` or `/`; the two are one separator, so `ui:add-to-cart` and `ui/add-to-cart` are the same event. Internally a name is its segment vector (separators dropped); identity, registry keys and queue identity all use that form. The canonical rendering joins with `:`; `/` is accepted on input.
- No other character is a separator. `.`, `-` and `_` are ordinary characters inside a segment, left to the application's own naming conventions and invisible to the venue (`ui:turn.submit` is two segments; `order.created` is one). A `.`-written hierarchy has no structure here: a name that wants one migrates (`order:created`, matched by `order:*`); a name that keeps `.` is a single segment and only exact-matches.
- `*` is a wildcard only when it is a whole segment, and it matches exactly one segment. `**` is a whole segment that matches any number of segments (zero or more, at any depth): `ui:**` covers everything at or under `ui`. Any other use of `*` — `ui:land*`, `*foo`, `order.*` — is refused at registration.
- Matching returns every matching subscriber (fan-out is structural: several types on one event is the event plane's normal shape). The ORDER of a match is by specificity: an exact name first; then patterns with no `**`, compared segment by segment (a literal beats `*` at the first differing segment); then patterns with `**`, compared the same way with `**` lowest. A pattern without `**` therefore precedes one with it — `ui:*:id:*` ahead of `ui:**`. Specificity precedes `priority`; `priority` orders subscribers within one pattern.
- In the trie this costs no comparison at match time: matching runs as two walks — first the paths with no `**` (from each node, the literal then the `*` child), then the paths that take a `**` edge (the same order, `**` last) — which yields the specificity order above; `priority` is not a sibling order — it is the sort key of the route list held at ONE pattern node (priority ascending, then declaration order), sorted once at registration. Two different patterns that match the same name differ at some segment, where one is literal, `*` or `**`, so the order is total; identical patterns share a node and fall back to the list order.
- The in-memory route table becomes a trie over segments; matching is a walk, and wildcard-subscription expansion reads a subtree instead of scanning a string prefix. The persisted rows keep their kind (ADR-0041): one row per event per partition, keyed by the segment form.
- Two spellings that differ only in separator are one event — one row, one queue, one cursor.
- Rejected: keeping the string prefix and adding a second "namespace" rule. Two matching semantics for one name space is the drift the grammar removes.

### 4. Dispatch points: static exclusivity and `required`, two call faces, no runtime veto

- A `dispatches` entry is a point with a mode: `read` = at most one subscriber (one exclusive implementation); `first` = run subscribers in order and stop at the first non-`None` answer; `all` = run every subscriber in order and collect every answer as a list.
- Subscriber order is the specificity order of §3, then `priority` ascending within one pattern, then declaration order.
- A call is a dispatch: the caller names an event its own type declared in `dispatches`; subscribers hear it through `@on` (ADR-0057 — no second listening surface and no `hook` vocabulary). The booth-addressed `ctx.invoke` (`{type, key, handler}`) retires with this ruling, and the job door of ADR-0056 gives up the word: it becomes `ctx.submit(job)`. One request, two call faces:
  - `ctx.dispatch(event, args)` waits: the round runs inline, the handler holds its serial slot while it does, and the entry list is the return value; an expiry is an error value. This is today's invoke shape re-founded on declarations.
  - `ctx.dispatch_async(event, args)` returns at once with the realm-minted call id. The realm drives the round and delivers the completion as a new job to the caller instance at the entry the `dispatches` entry's `reply` names, carrying the call id and the same entry list. The reply is a new activation: local variables are gone (state lives in `ctx.store`), other messages may run while the round is in flight, and the instance may be evicted and re-activated in between — a durable type loses nothing, a `session` type loses its implicit state. Calling `dispatch_async` on a point whose declaration names no `reply` is refused by name.
  - Every round has a deadline: expiry completes it with `Err` entries for whatever has not answered and removes the pending call; a pending call whose caller is gone (eviction, realm shutdown) is dropped, not leaked.
- Exclusivity is decided at registration: a second subscriber to a `read` point is refused, with both booth types named. The rule is "at most one"; that the second to register is the one refused is the order in which time manifests the rule, not the rule itself.
- `required` is static too: a realm state in which a required point has no matching subscriber may not exist. The check reads the registry's position AFTER each transition — the boot reload pass is one batch, validated after it has loaded every persisted type; a live registration, hot swap included (a type's routes are replaced as one operation), is another, validated after its routes land. A transition whose result leaves a required point unheard is refused, naming the point; a boot whose persisted set violates it fails to start. There is no separate "all types are loaded" moment to wait for: the state the registry settles into after a transition is the static fact the check reads.
- A call answers a list of `(booth_type, instance_key, Result)` entries in dispatch order: source identity per entry (one type can hold many instances, and a scan resolution reaches several), and a failure (error value, timeout, missing target) is an `Err` entry, never an omission.
- No runtime veto: a subscriber that refuses is an `Err` entry like any other failure. The only short circuit is the mode's own stop rule — `first` stops at the first non-`None` success.

### 5. What this supersedes and amends

- **ADR-0012 is superseded** on emits: they are declared, and an undeclared emit is refused. Its other half — the receiver set is a runtime fact, and an event with no subscriber is a dead-ring entry rather than a registration error — stands and is restated in §1–§2.
- **ADR-0057 §1**'s "a trailing `*` is the only wildcard" and its `ends_with('*')` recognition are replaced by §3. The rest of the receive declaration (key, entry, auth, delivery) is unchanged, with `priority` added.
- **ADR-0038 / ADR-0039 / ADR-0041**'s prefix scans over event names (the wildcard expansion and the route lookup) become segment-trie walks; their retention and identity rulings are untouched.
- **ADR-0056 is amended on one word**: the job door `ctx.dispatch` becomes `ctx.submit` (it submits a job). The bridge key, induction's `Arm::Dispatch`, effector's `BridgeOps::dispatch` and aura's `HostOp::Dispatch` move with it in one wave; the door's behaviour is unchanged.

## Honest semantic cost

- A name now carries structure: a mistyped separator cuts a name into other segments, and `a:b` and `a/b` are one event even when two vocabularies meant two names; conversely a `.` written into a name carries no structure — a hierarchy spelled with dots is invisible to wildcards.
- `emits` lives beside the call sites rather than in them. A carrier that cannot see a computed name leaves the author to declare it; a forgotten declaration turns a working emit into a refused one — loud and immediate, but a migration cost for every script today.
- Whole-segment wildcards give up the string prefix's accidental breadth: a `*` covers one segment only; arbitrary depth needs `**`, and `**` always ranks below a pattern that names the segment — a `ui:**` catch-all is asked after every specific pattern and inherits the lowest precedence in `first` rounds.
- Two call faces for one operation: the async one buys the caller's serial slot back while the round runs and pays for it with a completion that is a new activation — no locals, an interleaving window between call and reply, and `session`-residency state that does not survive an eviction in between. The sync one keeps the activation's continuity at the price of holding the caller's slot (and, for `Queued` bodies, every other message queued behind it) for the round's duration.
- A registration-time exclusivity check depends on a registration order that boot reload does not promise; the error must name both sides, and boot's outcome for a persisted conflict needs its own line when this lands. The `required` check has the same property: at boot the whole persisted set is one batch, so order does not matter there; a live registration is validated on its own result, so a required point's subscriber must already be registered when the point is declared.

## Consequences

- Implementation (2026-12-30, landed): `aura_booth` schema fields (`emits`, `dispatches` with `mode`/`required`/`reply`, `priority`) with the idempotent parse `apply_event_surface`; the engine's schema merge parses them; the router is a segment trie (`crates/realm/src/event.rs`) with two-pass matching; the emit path refuses an undeclared name and the dead ring records `UndeclaredEmit`; `validate_event_surface` runs after every register/hot-swap (a refusal restores the previous state) and once after the boot batch; the realm keeps `pending_dispatches` for `dispatch_async` and delivers completions to the declared `reply` entry; round deadlines are the realm's `dispatch_timeout` (30s default) and unanswered entries become `Err` entries; completion removes the pending entry, a completion job re-activates an evicted caller (shutdown drops the table with the realm); `BoothDef` persists the fields; python derives literal `ctx.emit` call sites by `ast`, steel takes its emits from the explicit schema; the wire carries `HostOp::Dispatch` / `HostOp::DispatchAsync`; `docs/design/event-flow.md`, `realm.md`, `booth-api.md` and their en twins are updated. No compatibility alias: a script that emits an undeclared name stops at the emit seam (the repo's no-alias precedent, ADR-0032 §2).
- Migration wave: `order.*` / `ui:land.*` style examples and tests move to `order:*` / `ui:land:*`; names such as `order.created` stay one segment (no hierarchy) unless rewritten to `order:created`; prism's renderer declares `ui:**` where it meant every depth (`ui:*` now covers two-segment names only).
- The job-door rename touches induction (`Arm::Dispatch`), effector (`HostOps`/`BridgeOps::dispatch`) and aura (`HostOp::Dispatch`, `crates/realm/src/ctx.rs`, ADR-0056 twins) in one wave; the door's semantics do not change.
- The venue's own events (`Engine::emit_in`, job frames, timers) are not booth events and take no declaration.
