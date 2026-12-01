# 0040 — Framework keyspace bands: 2x for the event plane, 3x for the meta plane (amends ADR-0026 §1)

> **Languages:** [English](0040-keyspace-bands.md) (primary) · [中文](0040-keyspace-bands.zh-CN.md)

**Status:** Accepted (2026-10-02) — LANDED (the `#[ok_ns]` renumbering rode
Phases 4.18/4.19, 2026-10-02, commit `2d1fafb`). User ruling: the bands are `2x`
and `3x`; the `4x` band is not used (2026-10-02).

**Landed shape (2026-10-02):** `crates/realm/src/mq.rs` declares ns 20–25
(EventName 20, PartitionName 21, MqData 22, MqCursor 23, MqHead 24, EventRoute
25) and `crates/realm/src/meta.rs` ns 30–32 (BoothName 30, BoothDef 31, CodeBlob
32); the event plane's own subscriber dictionary is gone (ADR-0038 §2) and takes
no number. The WIPE this implies is an OPERATIONAL act on an existing deployment
(old bytes under `30–35`/`40–42` must not be reinterpreted) — a fresh store has
nothing to wipe, and this repo's tests build fresh stores per run.

## Context

The framework low block grew historically: the event plane took `30–35` and the
meta plane `40–42`, the numbers recording the order in which tables arrived
(`EventName` first, `CodeBlob` last). Nothing in the numbers expressed which
plane a table belongs to, and the block had drifted into a third decade for no
reason.

The moment to fix it is this one: ADR-0039's partition switch re-issues partition
ids and ADR-0038 §2 re-issues the type id in every cursor row, so every
event-plane row is already invalid. A renumbering that rides the same window
costs no extra breakage.

## Decision

**RULING — the framework low block has two bands: ns `20–29` = the event plane,
ns `30–39` = the meta plane. Within a band, table order is CONCEPTUAL
(vocabulary → data → positions → registry), not historical.**

### The layout

| ns | table | plane |
|---|---|---|
| 20 | EventName — the event vocabulary (`by_name` text index) | event |
| 21 | PartitionName — the partition vocabulary (ADR-0039 §1; `by_name` + `HighWater`) | event |
| 22 | MqData — event data + the live `Count` reduce | event |
| 23 | MqCursor — subscription cursors (third segment = the ns 30 booth id) | event |
| 24 | MqHead — partition write heads (the sequence issuer) | event |
| 25 | EventRoute — the persisted subscription registry (`by_booth` index) | event |
| 27 | TimerEntry — the durable timer schedule (due time + target; ADR-0016; assigned 2026-11-09, not built yet) | event |
| 30 | BoothName — the unique booth-TYPE dictionary (also allocates data ns `100+id`) | meta |
| 31 | BoothDef — one row per booth type | meta |
| 32 | CodeBlob — content-addressed code bytes | meta |
| 36 | Resource — the resource registry's rows (ADR-0048; key is the store's typed key, `owner`/`kind` are declared fields with a `by_owner` index) | meta |
| 37 | ResourceVersion — one row per published version, `previous`-linked | meta |
| 38 | ResourceSecret — the keys a resource row NAMES (never the row's own value; a booth's plan cannot address this ns, which is what does the isolating) | meta |

Reserved: `28–29`, `33–35` and `39–99`. **ns 26 retires, decided 2026-11-09** (the code still writes and checks it until the unit lands): it held one raw row naming the low block's generation, because a store written by the older layout would decode old rows as new tables. okm now answers that per table — a meta row at face `0x0F` inside each ns, carrying `version` and the structural `faces` fingerprint (okm ADR-0043 / ADR-0048) — and the operator's stance is that a store of another shape is WIPED and rebuilt, not migrated. A plane-wide number therefore guards nothing that a per-table stamp does not, and the row is deleted rather than kept as ceremony. `BOOTH_NS_BASE = 100` is unchanged: booth types still allocate above the framework block.

### Consequences of the renumbering that must be stated, not discovered

- **The new meta band lands on numbers the OLD event plane used.** New `BoothName`
  rows at ns 30 would decode old `EventName` rows as type names — precisely the
  "reading old data as new data" failure the never-reuse rule exists to prevent.
  The renumber is therefore only safe under a COMPLETE wipe of the low block, and the
  wipe is checked at boot rather than remembered (below).
- **That wipe is bigger than "mq bytes are transient".** Persisted booth
  definitions and code blobs go with it: a deployment must re-register its types
  (the code blobs are re-derivable from source, the definitions are re-uploaded).
  Accepted — the engine is pre-production (Phase 4, single node) and ADR-0018 set
  the clean-break precedent — but it is recorded here because it is the real cost
  of the band change.
- **The alternative, for the record**: put the meta band ABOVE the old event band
  (e.g. `36–38`) so no new number coincides with an old one — then old definition
  rows could be read once and rewritten into the new numbers (migration stays
  possible). Not chosen: band tidiness over a migration path no deployment needs
  yet.
- **The bands are dense — no hole is carried over.** The retired subscriber
  dictionary (ADR-0038 §2, old ns 33) gets no slot: under the wipe its old number
  is dead and its new band position is fresh. The never-reuse rule is satisfied by
  the wipe, and after this layout a number is still never reassigned to a
  different table.
- **Old numbers `30–35` and `40–42` are dead**: they describe a layout that no
  longer exists. Code annotations, the event-flow §7 table and ADR-0026 §1 move to
  the new numbering; documents that recorded the old numbers at their own time
  (older ADRs, PLAN log entries, descriptive design pages) keep their landing-time
  wording.

### The plane-version gate

Nothing in the store says which layout wrote it, so an unchecked wipe would rest on the
operator's memory. The wipe is therefore enforced at boot:

**DECIDED 2026-11-09: this boot check goes away; the code still runs it, and the row and the check are deleted with the unit that removes it.** The answer it provides now lives per table: okm writes a meta row at face `0x0F` inside every ns, carrying `version` and the structural `faces` fingerprint (okm ADR-0043 / ADR-0048), and the stance for a store of another shape is a wipe, not a detection. What follows is the mechanism as it stood, kept because the failure it names — old rows decoded as new tables — remains the reason the number-reuse discipline exists.

- One raw row at **ns 26** (`b"plane-version"` → `u32` BE date-stamp). The row is a MARKER,
  not a table: no derive, no schema, and the ns carries nothing else.
- Seeded at first boot on a fresh store; checked at every boot after. A mismatch is a **boot
  error** naming both versions and the wipe instruction (delete the data directory; persisted
  booth definitions and code blobs are invalid with the old bands — re-register the types;
  state rides the type's collections, which the wipe also resets).
- `PLANE_VERSION` bumps with any `#[ok_ns]`/key-width/table-shape change an old store cannot
  decode — the same discipline as the §7 table sync, one more line to edit in the same commit.

The marker costs one point-read per boot and reserves one ns; it converts "remember to wipe"
into "the node refuses to start until you wipe". The operational act survives as the error
message's instruction, executable by whoever sees the boot fail.

## Consequences

- **Code**: the `#[ok_ns]` annotations in `crates/realm/src/mq.rs` (30–35 → 20–25)
  and `crates/realm/src/meta.rs` (40–42 → 30–32), plus the two new numbers above and
  the ns 26 plane-version seed/check. Landed with Phase 4.18/4.19 — the wipe and the
  renumber are one operation.
- **Docs**: `event-flow.md`/`-en.md` §7 is the authoritative table (both
  languages); ADR-0026 §1 carries the bands and the booth base; ADR-0038/0039 follow
  the new numbers where they name one.
- **`ns-layout.md`/`ns-layout-en.md`**: pointers, no change (they name no
  numbers).

## Errata (2026-12-01, three later rulings)

The body above records the bands as decided on 2026-10-02. Three accepted
rulings landed afterwards and the table above did not follow them; the code
annotations win, and the current rows are:

- **21** is `InstanceKeyRegistry`, not `PartitionName` (ADR-0041 §1): the table
  is the instance-key dictionary.
- **24** is EMPTY. `MqHead` retired with ADR-0041 §3; the write head is
  `MqData`'s `HighWater(seq)`.
- **27** is BUILT (`crates/realm/src/timer_entry.rs`, PLAN 4.8, landed
  2026-11-09): "not built yet" is stale.
- **36/37/38**: ADR-0049 replaced the resource registry with one grant per kind.
  The grant table is ns 36 (key `{disc, id}`, `id` = the kind's number, no
  `by_owner` index), the secrets stay at 38, and **37 is retired** with the
  version table. A retired number is never reused.
- **26** retires by this file's own paragraph above (decided 2026-11-09); the
  code still writes the marker until per-table faces land, so `event-flow` §7
  still lists it. The decision, not the code, is the terminal state.
- The reserved list is therefore `28–29`, `33–35`, `39–99`, plus the retired 24
  and 37.
