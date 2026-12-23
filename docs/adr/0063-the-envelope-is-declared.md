# 0063 — The envelope is declared; the payload stays dynamic

> **Languages:** [English](0063-the-envelope-is-declared.md) (primary) · [中文](0063-the-envelope-is-declared.zh-CN.md)

**Status:** Accepted (2026-12-23).
**Date:** 2026-12-23

## Context

Effector ADR-0009 made the payload CBOR at the hops aura owns (`Payload` over `ciborium::Value`), and effector ADR-0010 put the control plane ↔ node frames on acc's declared layout. Between those two decisions one question stays open: should an event's payload also get a declared acc layout — a typed event row — instead of riding the open half of the stored document?

What exists today:

- In flight, an event is a `Payload` and routing reads it as one: the field resolution reads `Payload::get_str(key_field)`, the scan resolution reads `Payload::field_json(probe_field)` (`crates/realm/src/events.rs`), and neither builds a full JSON tree of the payload.
- At rest, an `MqData` row is one acc v10 merged document: the declared half comes from the table's declaration (ns 22, key `[event_id][instance_key_id][seq]`), and the payload is the open half — the root variant segment, keyed by field name, with byte strings kept as bytes (okm `docs/MODELING.md`, "Dynamic fields and the merged document").
- An event has no payload schema anywhere: `EventName` (ns 20) stores only the name, and a subscription (`EventRoute`, ns 25) declares which payload field carries the instance key or the scan probe, never what the other fields are. Producers are arbitrary booth scripts.
- Delivery to a booth spells JSON at the guest edge because the guest's language is JSON-shaped (effector ADR-0009 §5).

The proposition was to let an event declare its payload fields and store typed rows (positional cells plus one presence bitmap), so routing and storage could address fields by position and rows would drop the per-row field keys.

## Decision

**RULING — no typed event payload: the payload stays dynamic. acc's declared layer belongs to closed vocabularies shared at compile time; an event payload's vocabulary is open, so its acc form is the dynamic one — `Payload` (CBOR) in flight, the root variant segment at rest, JSON only at the guest edge.**

1. **An event has no schema to declare, and inventing one is a new concept with one buyer.** Today a name, a routing field and the payload are all an event is. A typed payload would need a schema registry for events, an owner per event, and a rule for two producers that emit the same event with different fields — added model surface whose only return is per-row field keys.
2. **Rows are append-only and outlive the code that wrote them.** A declared layout is positional; a payload shape change would change the layout, so old rows would need a per-row schema version and a registry of historical layouts to stay readable. The variant segment is self-describing by construction; it survives producer and code changes without a migration.
3. **The declared layer requires a closed vocabulary, and that is the line.** Frames (`effector-protocol`, shared Rust types compiled into both ends), okm static tables (derive-time DDL) and the plan compiled from them are closed. An event payload is open: any booth, any script, any version can be a producer. Letting the open shape live in the variant segment is not a fallback; it is what the variant segment is for.
4. **There is no hot read left for a declared layout to serve.** Routing reads the in-memory `Payload` fields directly; a dynamic field that needs an index can have one through the existing path-index path; delivery converts to JSON for the guest regardless. A declared layout would save field keys in stored rows, not hops.
5. **A closed, hot, framework-shaped event becomes its own typed table, not a typed row shape inside `MqData`.** If an internal event (e.g. `job.frame`) ever grows enough volume that its row size is measured, the move is to give it a declared table (derive-time DDL, typed rows, its own ns), not a second storage shape for events with per-event schemas.

## Consequences

- `MqData` stays one shape: declared key and the empty row struct from the table, payload in the open half (event-flow.md §2 stands as written). No event schema registry exists.
- The places that carry a declared acc layout are the control links (effector ADR-0010), the typed tables built from okm declarations, and the stored rows those tables write. Open data uses acc's value/variant layer or CBOR — never a declared layout inferred from a convention.
- Client links stay as negotiated (prism `accrete-acc` / `accrete-json`): that codec is acc's value layer over the frame's JSON-shaped value, a client protocol choice, not a declared schema for payloads.

## Not decided here

- Whether a particular internal event should become its own typed table.
- Whether events ever gain declared validation; that would bring a schema declaration with it and is decided then.

## Related records

Effector ADR-0009 (the payload is CBOR), effector ADR-0010 (the control link's frames are acc), aura ADR-0037 (the typed storage plane), `docs/design/event-flow.md` §2.
