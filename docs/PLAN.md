# PLAN

Decisions live in `docs/adr/`; the design in `docs/design/` (`storage.md`, `realm.md`, `partitioning.md`, `booth-api.md`, `event-flow.md`); this file is the index — which phase, when, which record decided it, and what is still open.

## How to gate this repo

`nu scripts/gate.nu` runs three gates: the workspace with default features, then `aura-engine --features fjall`, then `--features python`. Neither feature leg is redundant — every test that touches the okm-python or the fjall face sits behind `#![cfg(feature = "...")]`, so a plain `cargo test` skips those files instead of failing them, and a rename inside that face stays invisible until someone runs the feature. The fjall face had the worse failure: its file was cfg'd per test while its helpers were not, so gate 1 could not even compile the target and died before running anything else (fixed 2026-12-14 — the file is cfg'd whole and the feature leg runs it).

## Milestone A — the single binary engine

- [x] Phase 0 — Workspace skeleton: `crates/{engine,booth,realm,storage,config,cli}`, one binary, no external dependency
- [x] Phase 1 — The booth runtime: the ctx surface, partition-key routing, scale-to-zero — ADR-0011
- [x] Phase 2 — Embedded languages, by importing the effector runtime's carriers
- [x] Phase 2.5 — The script booth's ctx bridge — ADR-0026
- [x] Phase 2.6 — A resident VM per script instance
- [x] Phase 3 — The realm model: event namespace, exact and wildcard routes, the dead-event ring
- [x] Phase 3.5 — The unified call model (`CallSlot`)
- [x] Phase 3.6 — User namespace isolation, structural at construction
- [~] Phase 4 — Root config and two-instance storage
  - [ ] the slate engine option on both planes — no pressure
- [x] Phase 4.5 — The platform booth model: definitions live on the data plane
- [x] Phase 4.5a — The Rust-closure booth form leaves the public API
- [x] Phase 4.5b — The booth metadata lifecycle: introspect once at upload, persist to the meta store
- [x] Phase 4.5c — Multi-entry booths and the event-queue semantics
- [~] Phase 4.8 — Timers — ADR-0016
  - [x] the durable timer tier — `TimerEntry` rows in ns 27 (ADR-0040): `ctx.timer.register {durable: true}` writes the row (`crates/realm/src/timer.rs` `register_durable`) and the driver rebuilds the wheel from it at boot. Landed 2026-11-09; the retired `StateStore` never needed reviving for it
  - [x] A durable wake outlives eviction, and the id space survives a restart (2026-12-01): `cancel_kind` skips a durable `Deliver` (the 50-minute wake the tier exists for was deleted when its booth idled out at 5 minutes), and the allocator resumes above the table's maximum (a restart's first registration used to land on a restored row). `timer_durable.rs` pins both
  - [x] Coalescing (ADR-0016 §1), 2026-12-01: a wake drains every entry already due and groups by target, so one burst is ONE `__on_timer` with `{"tags": [...]}` (due order, duplicates kept, no single-`tag` shape). `group_deliveries` is the rule and has its own tests; `timer_ctx`/`cron_declared` read the list; gravity's hook loops over it
  - [x] The declarative half — 2026-11-21 (ADR-0016 §3, grammar in `aura_booth::lifecycle`): `lifecycle.cron` in `interface_schema` is an array of `{tag, every}`, armed as durable one-shots at registration; the target is the SINGLETON (a keyed type is refused by name and pointed at `ctx.timer.register`, because a type-level schedule has no instance to wake); a re-registration replaces its chain, row and pending wheel entry both. `cron_declared.rs` pins the three facts
- [x] Phase 4.9 — Type-scoped booth storage — ADR-0026
- [x] Phase 4.10 — Effector affinity and realm demotion — ADR-0026, ADR-0028
- [x] Phase 4.11 — Content-addressed code delivery — ADR-0027
- [x] Phase 4.12 — Realm-set terminology — ADR-0028
- [x] Phase 4.13 — Routing's final form: an instance key through okm's access methods — ADR-0042
- [x] Phase 4.14 — The exec carrier: out-of-process booths — ADR-0035
  - [x] The host-op surface over the wire — 2026-12-01, `timer.register` / `timer.cancel` first: `timer.register` / `timer.cancel` (`HostOp::TimerRegister`/`TimerCancel`, gateway arms against the SAME wheel the script face uses — `at_ms` a delay, `durable` choosing the ns-27 row, cancel idempotent). The runtime's op table (`timer.register`, `timer.cancel`) was already named on both script faces; nothing carried it until now
  - [x] The round-trip contract test for those two variants — 2026-12-01, `effector/crates/protocol/tests/contract.rs::a_timer_ask_is_a_delay_and_a_tier` (wire shape `timer_register` / `timer_cancel`, the delay-not-timestamp rule, and cancel carrying the id alone because it is idempotent)
  - [x] `queue.depth` / `queue.skip_to_head` over the wire — 2026-12-01: `HostOp::QueueDepth`/`QueueSkipToHead` (the event name alone; the frame's instance scopes the valve), gateway resolving through `mq::bound_instance_key` so a route binding another instance answers "no route", never zero. Contract test `a_queue_valve_names_one_event_and_nothing_else`
  - [x] `schema` over the wire — 2026-12-01: `HostOp::Schema` (no argument; the frame names the instance, the instance names the type), answered from the REGISTRY's uploaded copy (`schema_of`) — the same place the resident face reads, never a re-introspection. Contract test `a_schema_ask_names_no_argument`
  - [x] `resource` over the wire — 2026-12-01, shape (a): the plane mints (`HostOp::ResourceMaterial` → `{base, credential, mode}` out of `resources.material(tenant, write)`, tenant from `owner_of` — no owner is a refusal), the NODE moves (`effector`'s exec carrier runs `resource::ensure` against its own root, so the script gets a path beside its own machine). The credential crosses the wire once per ask, and that is the price paid: the rival shape — the plane mints a per-call store capability and the node uses it once — has no git story (a git remote takes a token or nothing), so it would be two paths for one type. The ask carries `verb` (`get` | `publish`), not a bare boolean: the direction has a name with one home (`effector_protocol::resource::Verb`), refused at the door, so "not a get" can never be minted as a publish. Contract test `a_resource_ask_carries_the_kind_and_the_direction`; the in-process face is unchanged (`resource_induction` 1/1). The gateway half has its own test — `host_wire_resource`: an owned activation gets `<base>/alice/git`, one with no account is refused, an ungranted kind is refused by name. The node half is now witnessed too — `effector/crates/runtime/tests/resource_wire.rs` gives the carrier a plane (a bridge answering `resource.material`) and asserts it clones a real repository into ITS OWN `EFFECTOR_RESOURCES_ROOT` and tells the guest that path. The two tests meet at the material: the gateway's shape and tenant on one side, the node's transfer and root on the other.
  - [x] gravity's `wake` loop over `{"tags": [...]}` — 2026-12-01: verified once its dependency tree moved, `cargo test -p gravity-booth --test turn_booth a_wake_folds` → 1 passed. The blocker was gravity's lockfile pinning okm at `3f03384` (no `okm_core::Clusters`), while krystallizer's `mem-core` already used it; `cargo update -p okm-core` took the whole set to `b6352d8` and the build went green with no code change
- [x] Phase 4.15 — Envelope unification: invoke is iterate's one stream — ADR-0036
- [x] Phase 4.16 — Booth storage access: the typed host channel and the in-process bindings — ADR-0037
- [x] Phase 4.17 — Event-plane identity and the delivery end state — ADR-0038
- [x] Phase 4.18 — Partition identity and the keyspace bands — ADR-0039, ADR-0040
- [x] Phase 4.19 — The cursor retention promise — ADR-0039
- [x] Phase 4.20 — The ctx object: one ambient execution context — ADR-0043
- [x] Phase 4.21 — The wasm channel retires: compiled languages go bgi-first — 2026-10-12

## Milestone B — agent base

- [ ] Phase 6 — Turn-executor booth hosting — implemented in the gravity repo, out of scope here
- [~] Phase 6.5 — Resident execution windows
  - [ ] the turn-executor type declares its long TTL
  - [ ] same-session consecutive calls fill via the in-memory oneshot; the session persists and the executor is released at turn end or retention expiry
- [x] Phase 6.6 — WITHDRAWN 2026-10-10, the k10r decoupling ruling
- [x] Phase 7 — Effector embedding, REMOTE ONLY (restated 2026-11-09) — ADR-0003
- [x] Phase 8 — Prism hosting: prism keeps the WS gateway and reaches the realm directly (restated 2026-11-09) — ADR-0017

## The door and the dispatch job — ADR-0051 … ADR-0057, decided 2026-12-02 … 2026-12-04

- [x] ADR-0055 — the name is the address. `Instance::asks_of` (`crates/realm/src/instance.rs`) parses the program, takes `score::needs` and addresses each name: the caller's own key when that instance exists, the singleton otherwise. `host_bridge_for` installs one closure per entry with the program's `args` port or `{}`, and a name the ctx surface already answers stays the ctx's. The alias table the record punts on is that one function, not a separate mechanism
- [x] ADR-0056 — `ctx.dispatch` on both faces: the bridge key for a body in this process, and `HostOp::Dispatch` for a body on another node (effector `a527926`). The resolver fills the submitting `booth` from the ROUTED instance and never from the payload, runs the door on a blocking thread because the door blocks by design, and a realm minted for a job carries no door and answers the same refusal string — `remote_effector.rs::a_remote_booth_dispatches_a_job_through_the_door` pins the wire half
- [x] ADR-0057 — receives is a booth declaration: one `ReceiveDecl` carries the pattern, the key, the entry and the gate, and the engine ships no host-level subscription (§5 rules the gate is the venue's to honour; the engine only moves the flag onto the route)
- [x] The score front end is its own crate (2026-12-04): `score-lang` parses and `score-core` keeps the graph, the tables and the run, so both the bridge builder here and effector's `score` carrier call `score_lang::parse`; `validate_with` takes `&mut Graph` at score's main

## The transient tier — ADR-0058, decided 2026-12-07

- [x] A transient delivery class — `delivery: transient` on the receive declaration; the instance queue orders it; no MQData row, no cursor, no replay; a miss is counted and the dead ring may observe it
- [x] Session residency — `residency: session` on a booth type: the instance's own state is the session's and eviction loses it; declared collections stay durable; the registry shows the class, and an eviction test pins the loss
- [ ] Fan-out stays the gateway's — aura grows no connection registry; a UI broadcast is an address prism resolves (`all` / `auth`) or N deliveries when each device's frame differs
- [x] Per-instance causal order; a bounded writer per connection that closes on overflow — no middle-drop, no automatic resync: one writer per renderer, `FRAME_QUEUE = 64` action lists, overflow closes the leg (prism ADR 0025). Order inside a script is the channel's FIFO; a reconnect draws again from the truth rather than repairing a half-applied script, so there is no resync to design

## The MVVM API — ADR-0061, decided 2026-12-08

- [x] The venue's namespace reaches the carrier as a fact — the host supplies it; the SDK ships no baked default and a session without it fails loudly
- [ ] A library in the booth's language over ctx — the core (`signal`/`computed`/`effect`/`batch`), the adapter's `.at(slot, view)` and its landings, the node vocabulary and the `variant=` token lane are landed
- [x] The frame lowering, field level — a value node built from a signal keeps today's value in the wire shape and remembers the signal; one walk over the answered tree turns it into `(slot, JSON Pointer)` (no comparison: the compile pass knows the address), and a change emits ONE `patch` at that field, which the renderer applies in place — the subtree is not resent and its nodes keep focus/scroll/animation. A page turn drops the drawing's field bindings. effector `186e1a0`, aura `page_door`, fluxen `a_field_patch_rewrites_one_value_inside_the_layout`
- [x] The frame lowering, structure: rows — `tiles(rows=signal, view=…)` is the list form; the venue names the slot, the draw pass appends one node per row BEFORE the tree that reads them, and a change emits `remove` for an id that left and `append` for one that arrived. A row that stayed is the node the renderer already drew. aura `rows_enter_and_leave_by_keyed_ops`
- [x] The frame lowering, structure: the list's turn — a drawing's rows end with the drawing, and the slot's NAME leaves the renderer's table too (`drop`, fluxen ADR 0058): the turn drops every list slot it created, before the next drawing fills its own. aura `a_turn_drops_the_previous_drawings_slots`
- [x] What a drawing writes, it takes back — the page's own `set` slots (and those of a binding made WHILE drawing) are dropped at the next turn; a module-level `at` is the session's and is kept, repainted once per turn. aura `a_turn_retires_the_slots_the_drawing_wrote`
- [x] A reorder compiles to `move` — the delta plans the order the wire's own ops leave behind and emits one move per row out of place, positioned from the head on the list with that row lifted out. aura `a_reorder_compiles_to_one_move`
- [x] A conditional is a region — `when(cond, then, otherwise=…)` allocates a slot at the page's build time and fills it with the chosen branch before the tree that reads it; a swap is ONE `set` of that slot. Both branches are required: a branchless conditional is a sometimes-append, a different compile. aura `a_conditional_swaps_one_slot`
- [x] The frame lowering: the `vals` table's names — a `scope: local` source/sink is the only ask that reaches the renderer's `vals` table and it lives in the tree, not in an op, so the draw pass records the names and the next turn drops them (`kind: "value"`). aura `a_turn_drops_the_local_names_the_drawing_asked_for`

## Routing and the MVVM scope — ADR-0059, decided 2026-12-07

- [x] The location fact — the client runtime reports `{path, query}` on connect and on popstate; the gateway puts it on the plane as `ui:location` (path in the payload, `device` stamped); a navigation intent is an ordinary event plus a server page turn, never a second verb — verified in a browser (ADR-0059 Landed), and the booth side's door + turn landed 2026-12-08
- [x] Name-opaque engine — nothing in the registry, the routes or the ctx surface learns `page` / `location`; the `ui:` spelling lives in the booth-side SDK only (the venue's `UI_PREFIX` is a fact the SDK reads)
- [x] `@page(path)` lowers to ONE receive (`on("ui:location", key="device")`) plus a page table at the declaring booth — not one receive per page (`venue.py`'s door is mounted by the first `@page`; the page table is the claim)
- [x] A page is not its scope — the page holds path, layout and mounts; `@island` holds the state (the SDK's `mount` renders an instance under a prefix of page path + key, `dispose` ends it, a turn disposes the previous drawing — effector `py_islands`, aura `page_door`; ` like `chat/row-42`, or a booth of its own); a path that stops matching unmounts its islands
- [x] The page owns mounting, unmounting and page-level policy — mounting/unmounting and auth are the page's now, and the not-found view is the shell's or the page's by construction (the shell is the deployment's file, so the venue may not draw inside it; its answer to a miss is the notice, already sent)

## The claim index — ADR-0060, decided 2026-12-07

- [x] A page claims its paths — the declaring booth (the app booth, one instance per device) owns the table and the one `ui:location` door; one delivery per device per navigation — the door answers once, the islands are mounted inside the page's answer
- [x] The claims are declared — the SDK writes `{path, auth}` into the schema as `claims` (a duplicate path refuses to load); prism derives `pages::Claims` at boot, the shell claims `/`, a duplicate owner is a boot error
- [x] The index answers two cold-path questions — what serves this path (a miss is a notice `no page serves /x`), and whether two booths claimed one (a boot error naming both); drawing the not-found view is the page application's
- [x] Page-level auth is the page's (`@page(path, auth=True)`) — the venue gates the navigation above the location fact, exactly as it gates an event's declaration: an anonymous device's `ui:location` never reaches the page (the platform gets `auth.required`, the person a notice). Nothing mounts, so nothing to check before an island; an island may still gate its own events
- [x] The schema field is `claims` shaped `[{path, auth}]` (the SDK's word; the engine never reads it), and there is no global router at any trigger — a location is a plane fact, each booth's own door answers only for its paths, composition is the shell's `regions` (prism `shell_frame`). A second dispatcher would be a second truth about who serves what

## The resource contract, inside the venue — 2026-11-09 … 2026-11-17

- [x] `ctx.resource` closes inside ONE host call for code the venue contains, through the same `effector_runtime::resource::{ensure, sync}` a node runs; grants are rows (ns 36 grant, ns 38 credential), not config — the tenant is `Instance.owner`, never named by the script
- [x] A cancelled call ends the transfer, not only the waiting — the stop bit answers the same question in-process, a dispatch's deadline now measures SILENCE (`Frame::Progress`) rather than duration, and a cancelled `ensure` removes what it left
- [x] The grant surface is operable: `/admin/resources` and the plane's own page (`resources_ui.rs`); the credential only ever travels in

## The stop primitive — ADR-0047, decided and built 2026-11-09

- [x] SET: one in-memory bit per instance (`realm/src/stop.rs`), cleared on eviction — not storage, not an ns
- [x] INTERRUPT: the realm races the body against a per-call slot and the caller takes the terminal `Interrupted`; a remote body sends `Frame::Interrupt` and the node answers `landed`
- [x] Every carrier answers honestly: `exec` kills its child, `induction` writes the frame, `steel` and `python` report `landed: false` because they cannot reach the work

## The engine's own lifecycle — 2026-12-08

- [x] `Engine::stop(self)` is the counterpart to `start`: every realm keeps a `tasks::Tasks` registry, every live spawn in `crates/realm` goes through it, and a stop aborts each realm's tasks and waits for what they captured to be dropped (`crates/realm/src/tasks.rs`, `crates/engine/src/lib.rs`). Before this, dropping an `Engine` stopped nothing — its tasks held the store and fjall allows one writer per path, so a second boot in the same process answered `Locked`
- [x] The `--features fjall` gate is green again: `plane_version` ×2 (`fresh_store_seeds_the_marker_and_boots`, `stale_marker_is_a_boot_error_with_the_wipe_instruction`). Both had been failing for the reason above, not for the version gate they exist to prove. Note recorded in the tests: fjall releases its file lock on its own flush thread, not in the drop that asked for it, so the reopen waits the hand-off out with a bounded retry — a real leak fails in ~2 s instead of hanging
- [ ] Not covered: the carrier gateway's own spawns in `crates/engine/src/effectors.rs` are not in any registry — that task tree belongs to the accept loop (`serve_effectors`), which a deployment starts beside the engine and stops by dropping the listener

## Open items needing a ruling — measured 2026-11-09
- [x] Binding a table costs a meta read — measured and closed 2026-11-21, the answer was neither of the two planned ways out. A throwaway probe (5,000 iterations, warm store) put `Collection::open` at 5.1 µs on the memory engine and 7.5 µs on fjall, against 0.04 µs for copying a handle — i.e. attach cost more than the write it wrapped (a put is 1.5 µs / 6.4 µs). Root cause was not okm: its lookaside for exactly this exists (ADR-0078, `VirtualStorage::attached`/`mark_attached`) but is OPT-IN, and this realm's `MqStore` — a wrapper over `okm_core::FjallStore`/`EphemeralStore` — never forwarded the two methods, so every open took the default `false` and ran the full attach: a meta point read plus a schema comparison. The fix is the forward, keyed by the QUALIFIED header (`[realm prefix][partition][ns]`) so two realms holding two tables at one header never share a claim; after it, an open costs 1.0 µs on both engines and the attach is a lookaside hit. Held handles were NOT adopted: a microsecond per bind does not pay for the ownership, and a `Collection` stored in the store it borrows would be a reference cycle

- [x] Phase 4.8's durable timer tier has no home — it got one on 2026-11-09: `TimerEntry` in ns 27 (ADR-0040), written by `register_durable` (`crates/realm/src/timer.rs:125`) and rebuilt into the wheel at boot. The retired StateStore was never the only home; this item was measured on the day the landing went in
- [x] Phases 7 and 8 promised more than the split allows — restated the same day (see Milestone B)
- [x] A gated WILDCARD is unreachable from scripts — 2026-11-21: `wildcard_receives` entries are objects carrying their knobs (`{"pattern": …, "auth": true}`), the carriers emit that shape (`(on "ui:*" (hash "auth" #t) h)`, `@on("ui:*", auth=True)`), and the bare pattern string still reads as the zero-knob declaration. The classification is now `ends_with('*')` rather than `ends_with(".*")`, so a `ui:*` wildcard is a wildcard at all — it used to land in `receives` as a literal name that could never match. `wildcard_gate_declared.rs` (aura) and `steel_wildcard_keeps_its_declared_gate` (effector) pin the route's gate, not the schema's

- [x] A database as a resource — built 2026-12-09 (ADR-0062). It is an **external resource, not the
  venue's store**: `ctx.resource({op: "query", kind: "sql", sql, params?})` runs one statement on a
  granted PostgreSQL and answers `{columns, rows, rows_affected}`; the node holds the connection and
  the credential, and the script installs no driver. That is the point — a cloud database the user
  already pays for, an analytical store, or a language whose SQL story is awkward (steel, score)
  reaches SQL through the same grant the file kinds use. **What the booth does with the rows is its
  own business logic; the venue does not arbitrate it.** The ordering question that kept this open is
  answered by not owning it: two booths writing one row is rare, and when it happens the answer
  belongs to the upstream database — its isolation level and its constraints — exactly as it would for
  a client the booth had opened itself. MySQL is refused by name (another wire, another vocabulary);
  SQLite and DuckDB are refused because a local database is a mount — its file, tablespace and CPU
  share are the node's, not a grant row's. Landing: `sql` in `KINDS` (realm + protocol), `query` as
  the third verb with `sql`/`params`, `ro` enforced by a READ ONLY transaction (the server refuses the
  write), and `crates/runtime/src/sql.rs` speaking the protocol over rustls. Verified against a real
  PostgreSQL 18.7 through both faces. Not built: the WIRE face (a booth asking the node directly) —
  the file kinds do not have one either. `numeric` stays refused: `postgres-types` ships no NUMERIC
  codec, so the sentence names `::text` and a live test checks that cast works

## The binary codec is acc — 2026-12-26

- [x] The booth frame codec and the declaration envelope are acc (ADR-0064): `aura_booth::Encoding` re-exports `induction_protocol::Encoding { Json, Acc }` (induction 0.3.0, induction ADR-0004); `BoothDef.encoding` 1 = acc; the `boothset` attachment is `application/acc` decoded through `decode_acc_value`; ciborium leaves `aura-realm` and `aura-engine`'s dev-deps. Witness: `realm::dispatch_realm::both_media_decode_to_the_same_declarations`, `engine::dispatch_job` (boothset attachment), `engine::exec_booth::induction_acc_booth_store_emit_roundtrip`.

## The declared event surface — ADR-0065, decided 2026-12-30

- [x] The declared surface — `interface_schema` gains `emits` and `dispatches` (mode `all` / `first` / `read`, optional `required`, optional `reply`) beside `receives` / `wildcard_receives`, and a receive entry may add `priority`; carriers derive literals and merge the explicit schema; all fields persist in `BoothDef`
- [x] An undeclared emit is refused — no route resolution, no queue row; script face sees an error value, the dead ring records the attempt; host-side emission (`Engine::emit_in`, job frames, timers) is outside the declaration
- [x] Event names are segments — split on `:` or `/` (one separator, canonical rendering `:`), internally a segment vector; `.`/`-`/`_` are ordinary characters; `*` is a wildcard only as a whole segment, `**` is arbitrary depth and ranks below a pattern that names the segment; the in-memory route table becomes a segment trie, wildcard expansion a subtree walk
- [x] Dispatch points — subscriber order by pattern specificity, then `priority`, then declaration; a second subscriber to a `read` point refused at registration naming both booths; `required` validated on the registry state after every transition (boot reload batch, live register, hot swap; a boot violating it fails to start); a call answers `(booth_type, instance_key, Result)` entries; no runtime veto (a refusal is an `Err` entry)
- [x] The job door's rename wave — `ctx.dispatch` → `ctx.submit` across the bridge key, induction's `Arm::Dispatch`, effector's `HostOps`/`BridgeOps::dispatch` and aura's `HostOp::Dispatch`; behaviour unchanged
- [x] Migration of the repo's dot-hierarchy examples and tests — `order.*` → `order:*`, `ui:land.*` → `ui:land:*`, prism's renderer `ui:*` → `ui:**` where every depth was meant
- [x] Two call faces — `ctx.dispatch(event, args)` waits inline (today's invoke shape, timeout as failure value); `ctx.dispatch_async(event, args)` returns at once with the realm-minted call id and the completion lands as a new job on the caller instance at the `reply` entry (no reply declared → refused by name); a deadline completes unanswered entries as `Err` and cleans the pending table (removed at completion; shutdown drops the table with the realm; eviction re-activates on completion)
