# Booth API (Script Language Reference)

> Script contracts and host functions per language. English primary;
> Chinese counterpart: [booth-api.md](booth-api.md).
> Execution model and design background: [realm.md](realm.md);
> introspection mechanism: [interface_schema](realm.md#4-interface_schema统一声明面).

## Lifecycle (three separate lines)

```
UPLOAD (set)     its own lifecycle; may never execute
  └─ host introspects once (calls interface_schema(), or derives from @on decorators)
  └─ metadata (receives/wildcard_receives/lifecycle) extracted and persisted (the BoothDef table, data-plane okm instance — ADR-0025)
  └─ receives derives the delivery routes (event → type + key field)
EXECUTION        per message: load script (latest version) → address handler by event name → run
  └─ interface_schema is NEVER called — it is already a static record in the BoothDef table
VERSION CHANGE   a new `set` re-introspects once and updates the persisted metadata and routes;
                 until then the old metadata governs
```

## Event-Driven Model (Multi-Entry)

An Booth type is **multi-entry**: `@on` decorators (steel's `on` function,
wasm's export convention) declare which event each handler listens to,
and the event name is the handler's addressing name. There is no single
entry — the single-entry model was asymmetric (one way in, many ways out
via emits) and forced booths with several handlers to split apart,
duplicating shared logic.

```python
@on("add_to_cart", key="user_id")   # instance key declared on the decorator
def add(args): ...

@on("remove_from_cart")             # no key → singleton consumer
def remove(args): ...

@on("order:*")                      # whole-segment wildcard → wildcard_receives, singleton
def audit(args): ...

@on("ui:*", auth=True)              # gated wildcard: {"pattern": "ui:*", "auth": true}
def draw(args): ...
```

A wildcard is a **whole segment** on a segmented name (ADR-0065 §3): the name is split on `:` or `/` (the same separator, canonical rendering `:`; `.`, `-`, `_` are ordinary segment characters, so `order.created` is one segment), a `*` segment matches exactly one segment and `**` matches any depth (zero or more); `ui:land*`, `*foo`, `order.*` are refused at registration. Its entry in `wildcard_receives` is an object carrying its own knobs — `{"pattern": …, "auth": true}` — so a gate is expressible on a wildcard and not only on an exact event; a bare pattern string is still read as the zero-knob declaration it is.

**Delivery semantics: event queues, not the instance's queue**. An event
belongs to no booth — `emit("add_to_cart", data)` writes the event into
the `add_to_cart` event queue; a queue for a handler with a declared
`key` partitions by `(event, partition)` (the key field's value comes
from the event data), a queue without a key is one queue per event. A
queue can have **multiple subscribers** (several booth types listening
to one event — one-to-many is structural, not a fan-out simulation).
Booth instances subscribe to queues per their `@on` declarations; a
per-subscription cursor keeps each instance's consumption serial — the
instance does not own the queue.

**Emits are declared, and an undeclared emit is refused (ADR-0065 §1–§2)**: a type declares in `interface_schema.emits` the event names or patterns it may publish; `ctx.emit` of a name not declared there is not routed (no queue row, no delivery), the script sees an error value, and the dead ring records `undeclared-emit`. The receiver set is still a runtime fact — a declared emit nobody subscribed to is the dead ring's `NoRoute`. Carriers derive what they can from the source (python parses literal `ctx.emit` call sites with `ast` and merges them; steel collects only `@on`, the rest is the explicit schema) and merge that with the explicit schema and the SDK's own declared names. Host-side publishing (`Engine::emit_in`, job frames, the timer's `__on_timer`) is the venue speaking and is outside the declaration.

**`interface_schema` is assembled implicitly and merged with the explicit part**: the carrier builds an implicit `interface_schema` at module assembly (`receives` from `@on` parameters, wildcards into `wildcard_receives`, literal emits into `emits`) and merges it field-wise with a partial explicit declaration the script writes — decorators own receives, the script contributes lifecycle, dispatches and anything else the decorators cannot express. The single merged function is the only thing aura calls. Rust assembles it from the induction-guest `Guest` builder (the same registry its `.on`/`.hook` declarations feed — ADR-0043 §5, PLAN 4.21); steel/python via the carrier collectors; nushell/induction child processes hand-write the reply.

**`dispatches` and the two call faces (ADR-0065 §4)**: `interface_schema.dispatches` declares the event points this type may call — `{event: {mode: all|first|read, required?: bool, reply?: entry}}` (`mode` is required; a `read` point has at most one subscriber, a `required` point must have one after every registration-surface change, refused by name otherwise). Subscribers are ordered by pattern specificity (exact name → `*` segments without `**` → `**` edges, per-segment literal first), then `priority`, then declaration; `all` collects every answer, `first` stops at the first non-null success, `read` is the single implementation point. The async completion is a NEW activation (local variables do not survive, state lives in `ctx.store`; eviction loses nothing durable, a `session` type loses its implicit state).

## Common Contract (All Languages)

A script Booth = **one source file** + **a set of handler functions**:

| Function | Required | Purpose |
|----------|----------|---------|
| handlers (multiple `@on` functions) | yes | Message-handling entries; the event name maps to the function argument. Event delivery and `ctx.dispatch` address the handler by declared event/entry; the venue surface `engine invoke(target, handler, args)` still addresses a handler by name |
| `interface_schema(args)` | optional | Hand-written metadata (lifecycle); derived from decorators when absent |

**Execution contract**: JSON in (one argument, already decoded into a
structured value), JSON-serializable value out; failures surface as the
language's native exceptions/errors, which the host converts to error
values — never a panic.

**Host functions** (the ctx bridge, Phase 2.5): scripts may call the
following — each takes one JSON argument and returns a JSON value:

- `ctx.emit({"event": ..., "data": ...})` → publishes an event into the MQ
  plane (ADR-0043 §2; the emitter is the TYPE name, instance-free;
  fire-and-forget — success answers Null, a bad shape or a dropped realm
  is an error value)
- `ctx.on(event, handler)` → the registration primitive (ADR-0043 §3;
  `@on` / `on` are its sugar): **legal during activation only** (the body
  run); a handler-phase call is an error value. A `__`-prefixed event is
  a reserved lifecycle hook (`__sleep`/`__wake` only) — it lands in the
  schema's `hooks` array, never in receives
- `ctx.receives` → the activation registry (read-only, readable any
  phase — the "what did I bind" introspection)
- `ctx.store(op)` → the operation's result (one storage instruction:
  collection name + operation + arguments, over **the type's declared
  collections** — ADR-0026 §3; storage addressing is bound to the type's
  ns, cross-type access is not expressible; a type that declares no
  storage schema errors — there is no ctx.store surface)
- `ctx.schema(arg)` → the type's persisted interface_schema copy
  (handlers reflecting over their own declared shape)
- `ctx.dispatch({"event": ..., "args": ...})` → the event-addressed call (ADR-0065 §4): the event must be declared in this type's `dispatches`; runs one round and answers the `{booth_type, instance_key, ok|err}` entry list (a failure is an `err` entry, never an omission; an unanswered entry at the deadline is an `err` entry; mode `first` stops at the first non-null success). `ctx.dispatch_async({"event", "args"})` → returns the realm-minted call id (a string) at once; the completion lands as a new job on the caller instance at the declared `reply` entry with `{call_id, event, entries}` (refused by name when the point declares no `reply`)
- `ctx.submit(job)` → hands a job envelope to the realm's door (ADR-0056, renamed by ADR-0065 §5; a job's realm cannot submit again) and answers the `JobOutcome`
- `ctx.queue.depth(event)` → this instance's backlog depth on the event's
  queue (a point read of the live Count reduce over mq-data — never a
  scan; the watermark compaction's unfold maintains it); the queue
  resolves through the persisted route registry (the consumer loop's own
  source) — an event this type has no route for is an error value
- `ctx.queue.skip_to_head(event)` → jumps this instance's cursor to the
  partition head, discarding the stale backlog (the relief valve;
  cursors are monotonic — a skipped backlog never re-surfaces on the
  next drain; events after the skip flow normally)
- `ctx.timer.register({"at_ms": ..., "tag": ..., "durable": false})` → `{"timer_id": n}`
  (ADR-0016 §3b — the imperative timer: delivers an `__on_timer` queue
  job carrying `{"tags": [...]}` — every tag due at that wake, in due order, a
  lone timer being a one-element list (ADR-0016 §1's coalescing contract) —
  after `at_ms` milliseconds from now; the wake
  time is computed at runtime by the booth, not declared statically.
  Two tiers, chosen per registration: the default lives in the wheel for
  the process lifetime, and `durable: true` writes a row in ns 27
  (`TimerEntry`, ADR-0040) that the driver rebuilds the wheel from at
  boot — for windows longer than the booth's own residency)
- `ctx.self` → this activation's identity, as `{"booth_type": ..., "key": ...}` — the singleton renders as an EMPTY key (ADR-0043 §2, ADR-0042: a struct, never an aliasable string)
- `ctx.origin` → who spoke, for a delivery off a queue (the emitter the row recorded). A caller-addressed job has no such function — absent means "nobody", not an empty name
- `ctx.resource({"op": ..., "kind": ..., "remote": ...})` → the durable data plane this type may reach (ADR-0048/0049): `kind ∈ git | object | archive` (the file kinds — a database is asked with `query`, below), the tenant comes from `Instance.owner` and is never named by the script; it answers a path or the store's reference, never a credential
- `ctx.resource({"op": "query", "kind": "sql", "sql": ..., "params": [...]})` → one statement on the granted remote database (ADR-0062, PostgreSQL only), answered as `{columns, rows, rows_affected}` with rows keyed by column name. `ro` runs it in a READ ONLY transaction, so the server refuses a write; nothing is transferred and no path comes back — a database is asked, not moved
- `ctx.timer.cancel({"timer_id": n})` → cancels a pending timer; an
  unknown id (already fired / already cancelled) is an idempotent
  no-op, not an error

**Language capability matrix**:

| | python | steel | nushell (induction) | induction (native child) |
|---|---|---|---|---|
| In-process | ✅ | ✅ | ❌ | ❌ |
| ctx host functions | ✅ ctx object | ✅ dotted symbols | frame up-call (fifo) | typed host frames |
| Resident (Phase 2.6) | ✅ | ✅ | ✅ (resident child) | ✅ |
| Registration entry | `@on` decorator / `ctx.on` | `on` builtin / `ctx.on` | hand-written schema (the interface_schema reply) | induction-guest builder / hand-written schema |
| Lifecycle hooks | `ctx.on("__sleep", h)` | `ctx.on("__sleep", h)` | schema `hooks` array | schema `hooks` array |
| Phase gate (ADR-0043 §3) | ctx.on errors post-activation | on/ctx.on error post-activation | no runtime registration face | builder-closed (structural) |
| Best for | business logic | AI-generated ops | pipeline/CLI shape | compiled languages (Rust/C/C++/Zig/Go…) |

**`interface_schema` is transparent to the execution path**: the effector
execution carrier only does "load source → call entry → serialize
result" and never touches `interface_schema`. Declaration collection
(python `@on` injection, steel `on` builtin) is language-shape; the
assembly and merge semantics live in the one `carrier::introspect` call
that aura makes at upload and persists. The same script handed to effector
execution has an `interface_schema` nobody calls; handed to aura upload,
it becomes the type definition's metadata source.

---

## Python

[中文](#python)

```python
@on("add_to_cart", key="user_id")
def add(args):
    # args: the decoded JSON value (dict/list/...), not a string
    ctx.store(json.dumps({"collection": "counters", "op": "put_document",
                               "key": {"id": 1}, "doc": {"visits": 1}}))   # host fns take a JSON string
    got = ctx.store(json.dumps({"collection": "counters", "op": "get_document", "key": {"id": 1}}))
    entries = ctx.dispatch(json.dumps({"event": "echo:call", "args": {"k": "k1", "x": 1}}))
    return {"stored": got["visits"], "echo": entries[0]["ok"]["x"]}

@on("remove_from_cart")
def remove(args):
    return {"removed": True}

@on("order:*")          # whole-segment wildcard: listens to a class of events, singleton instance
def audit(args):
    return None

# lifecycle hooks (ADR-0043 §3): ctx.on's reserved-name form — the decorator
# and ctx.on are ONE primitive; __ names land in the schema's hooks array
ctx.on("__sleep", lambda args: None)

# optional explicit partial declaration: merged field-wise with the
# decorator-derived receives (decorators own receives; this adds lifecycle etc.)
def interface_schema(args=None):
    return {"lifecycle": {"idle_ttl": "5m"}}   # number = seconds; string needs a unit s/m/h
```

Notes:

- host-function arguments are **one JSON string** (decoded at the
  carrier boundary) — build them with `json.dumps(...)`; return values
  are already native dicts (no `json.loads` needed)
- the `@on` decorator is injected by the carrier; scripts never define
  `on` themselves; the decorator is an identity transform — decorated
  functions remain directly callable. `ctx.on(event, handler)` is the SAME
  primitive's alias (decorators are its sugar) — **legal during the body
  run (activation) only**; a handler-phase call is an error value (the
  ADR-0043 §3 phase gate)
- wildcards are whole segments on a segmented name (ADR-0065 §3): `:` / `/` split the name, `*` matches one segment and `**` any depth; a wildcard handler with no declared key routes to the singleton instance
- **calls are event-addressed**: scripts call `ctx.dispatch` / `ctx.dispatch_async` on a point their type declared in `dispatches` (`ctx.invoke({type, key, handler})` retired); the venue surface `engine invoke(target, handler, args)` still addresses a handler directly; when registered without an entry, a module-level `result` variable also works

## Steel

[中文](#steel)

```scheme
;; Multi-entry: the carrier-injected `on` builtin declares listeners
;; (collected while the body runs). Args: event, key field (empty string =
;; singleton), handler.
(on "add_to_cart" "user_id"
  (lambda (args)
    (ctx.store (hash "collection" "counters" "op" "put_document"
                          "key" (hash "id" 1) "doc" (hash "visits" 1)))
    (let* ((got (ctx.store (hash "collection" "counters" "op" "get_document" "key" (hash "id" 1))))
           (echoed (ctx.dispatch (hash "event" "echo:call" "args" (hash "k" "k1" "x" 1)))))
      (hash "visits" (hash-ref got "visits")
            "echo" (hash-ref echoed "x")))))

(on "order:*" "" (lambda (args) #t))

;; lifecycle hooks: ctx.on is the alias of the `on` builtin (ONE primitive,
;; ADR-0043 §3); __ reserved names land in the hooks array, not receives
(ctx.on "__sleep" "" (lambda (args) #t))   ;; wildcard → wildcard_receives

;; Optional explicit partial declaration: merged field-wise with the
;; collector-derived receives (collector owns receives; this adds lifecycle)
;; — use hash, not alist (pairs have no JSON mapping)
(define (interface_schema args)
  (hash "lifecycle" (hash "idle_ttl" "5m")))
```

Host-function arguments are JSON strings (native steel values marshal
automatically); **return values are native steel values** — hashes,
numbers, and booleans are directly usable, no JSON string re-parsing.
Alists (`'((k . v))`) have no JSON marshal — declaration structures use
`hash` exclusively.

No-entry semantics: define a `*result*` variable in the source.

## Nushell

[中文](#nushell-2)

```nu
# The induction two-fifo shape (ADR-0035 §8; the PTY carrier retired): the
# spawn spec is `nu <author.nu>`, and `def main [req rep]` IS the loop —
# the parent writes frames to req (writer-close = the batch-EOF wake-up),
# ctx answers ride a SECOND channel, rep (two readers on one fifo
# deadlocked in measurement), results print to stdout. Cross-call state
# lives in `$env` (the `for` batch-loop scope persists; an `each` closure
# eats the writes).
def --env dispatch [m] {
    match ($m.event? | default "") {
        "sum" => { {sum: ($m.args.items | math sum)} }
        # … hand-written arms for the other handlers (nu has no eval and
        # `source` rejects dynamic paths — the dispatch-table ruling: a
        # language without a runtime name lookup hand-writes the match)
    }
}
def main [req: string, rep: string] { … loop { for line in (open --raw $req | lines) { … } } }
```

- The entry is `def main [req rep]` (nu auto-calls main with script args);
  handler dispatch is a match on event names INSIDE the author's script —
  no lookup fallback, an unknown event answers an error value
- The argument is one parsed value (record/list), not a string; the return
  value must survive `to json --raw`
- Unified envelope (ADR-0036): a plain handler answers a bare value — the
  carrier wraps it to `{done:true,value}`; only the stream verbs
  (iterate_start/next) write `done` explicitly
- ctx calls ride literal-name defs (`ctx-invoke` / `ctx-store-emit` —
  the author's own helpers; the op names are the carrier's fixed
  vocabulary) — the same op set as the other carriers
- Measured pitfalls (do not reinvent; PLAN 2026-09-29): a non-TTY stdin
  cannot block-read, `open` delivers at writer-EOF, `else` must sit on the
  same line as the branch's `}`, `$env` writes do not escape an `each`
  closure

## Wasm — retired (Phase 4.21)

[中文](#wasm-rust-1)

> **Retired (2026-10-12)**: the wasm channel is REMOVED from the engine (no
> wasmtime carrier in effector, the actor-guest crate deleted, the engine's
> wasm e2e retired with it). Ruling and rationale: PLAN Phase 4.21 + ADR-0044 —
> the cross-language promise never materialized, fine-grained import refusal is
> not this system's security boundary (isolation lives at deployment), no real
> consumer, wasmtime's binary weight. The channel for Rust booths is **induction**
> (a native child process speaking the frame protocol); the user face is the
> **induction-guest** crate (`Guest` builder + typed `Ctx`, zero aura deps). The
> boundary ruling of ADR-0044 (never compile booths into the host — that
> collapses the platform into a framework) stands; only the out-of-process
> channel changed, wasm → induction.


## Relationship to effector (restated)

effector = **the operation execution plane**: `ToolCall` in → `execute()` →
`ToolResult` out. It knows nothing about Booths, events, or the semantics
of `interface_schema` — all of these are **aura's field-layer concepts**.
The same python file: as a effector operation only `execute` is called; as an
aura Booth the introspection runs first and every `@on` handler becomes
one of the instance's message entries. One file, two hosts, transparent
contracts.
