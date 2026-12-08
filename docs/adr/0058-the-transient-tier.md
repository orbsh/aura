# 0058 — the transient tier: a delivery that is not history, a state that is a projection

> **Languages:** [English](0058-the-transient-tier.md) (primary) · [中文](0058-the-transient-tier.zh-CN.md)

**Status:** Accepted (2026-12-07). Not landed — this record fixes the shape the venue needs before a UI runtime can live in a booth; the API built on it (MVVM: slots, signals, views) is the next record.
**Date:** 2026-12-07

## Context

reflux is the rapid-development UI framework: handlers in Python, a page vocabulary, slots and signals, and a renderer reached over one wire. Its host is a single Python process. A device is a connection with a random id; its state is that process's memory; every outbound frame goes to one socket; a slow client loses the middle of its queue and is repaired with a redraw.

The venue already carries most of what reflux built around that host. prism is the connection plane: `/channel` speaks fluxen's wire in both directions, a device has a durable id and a token that restores it, and `broadcast` fans one frame out to live connections. aura is the execution plane: booths, per-instance serialization, events with cursors, and state in okm.

What the venue does not carry is the part of reflux that is neither the wire nor the actor:

- **Every emit is a row (ADR-0014).** A click becomes an MQData row, a cursor position and something a late subscriber can replay. A UI produces thousands of these per second; none of them is a record anyone wants, and the write pays for a history the page will never read.
- **A booth's state is the durable kind by design (ADR-0026, ADR-0032).** "API stateful, operations stateless" means the runtime persists, restores and scales to zero. A connection's page state is the opposite: it lives while the socket lives, and losing it is a refresh rather than a loss.

Two rulings follow. Both are declared, never defaulted: a route or a type that says nothing keeps today's meaning.

## Decision

**RULING — a delivery may be transient, and a booth type may declare its own state session-scoped. Neither is the default.**

### 1. A transient delivery writes no row

A receive declaration (ADR-0057) may carry `delivery: transient`. Its emit goes onto the resolved instances' queues — the same per-instance queue a call uses — instead of through an MQ row; it writes no MQData, moves no watermark, and has no cursor.

- **At-most-once.** A transient delivery that finds no target, or whose target is gone, is counted and logged; it is not stored and cannot be replayed. The dead ring may keep the miss as an observation — it is a metric, not a record.
- **Ordered per instance.** It enters the instance's queue, so it is ordered with that instance's other work; nothing is promised across instances.
- **Not a subscription.** A wildcard on a transient route resolves at emit time; there is no history for a later instance to read and no cursor to advance. Whether a wildcard may be transient is left open below.
- **The payload is unchanged.** The envelope a handler sees is the one a durable event carries — same shape, same origin stamp — only the keeping differs.

### 2. A session type's state is the connection's projection

A booth type may declare `residency: session`. Its own state — what the body keeps between calls — lives in the resident session and nowhere else: no collection is written for it, and eviction loses it. Declared collections stay durable; the declaration is about the instance's implicit state, not about rows the type opts into.

- **Identity is the key's; residency is not identity.** The instance key may be a connection's id (prism's device id, restored by token). A reconnect addresses the same instance if it is still resident and a new one otherwise. "Same device, same key" is the key's promise; "state survives eviction" is not.
- **The contract holds per type, and the registry says which.** "API stateful, operations stateless" (ADR-0032) is the durable class's promise. A session type is the named exception: the class must be visible on the type, and eviction's loss must be a test, not a surprise.
- **A page turn is the repair.** A session type that loses state on eviction is repaired by redrawing the page, not by replaying a journal.

### 3. Fan-out is the gateway's; the venue grows no connection registry

The set of live connections is prism's, and aura does not learn it. A booth that speaks to "all devices" emits one transient UI event whose address the gateway resolves (prism's `all` / `auth` fan-out); when each device's frame differs, it delivers N times. Aura's own multi-target delivery (an EventRoute scan) addresses instances, never connections.

The choice between one addressed frame and N deliveries belongs to the app: identical frames are one address, per-device frames are N.

### 4. Causal order per instance, a bounded writer per connection

The ordering promise is causal per instance, which the instance queue already gives. No order is promised across instances.

Per connection, the gateway's writer is bounded. On overflow it closes the connection with a reason. Silent middle-drop and the stale redraw are reflux's answer to a page tree with no full-state frame; they are not carried over. A page that needs a fresh tree asks for a page turn.

## Consequences

- **A UI runtime can live in a booth.** Its state is the session, its output is transient UI events, its fan-out is an address. The view function stays in the booth's language, next to the state it reads.
- **Two residency contracts.** Scale-to-zero is lossless for durable types and lossy for session types; the registry shows which, and eviction tests pin it.
- **Transient deliveries are invisible to replay and audit.** That is the point, and it is also the limit: nothing that needs a record may be declared transient.
- **reflux remains the rapid-development path.** This record is what the venue must gain before the same API can be its final form.

## Not decided here

- **The MVVM API.** Decided in ADR-0061: a library in the booth's language over ctx, published by the carrier; the view function runs in the session, next to the state, and aura learns nothing.
- **A wildcard on a transient route.** The closed-set rule (ADR-0038) exists to protect watermarks; with no row there is no watermark, but the resolve shape still decides targets. The next record may settle it or keep wildcards durable-only.
- **The gate.** ADR-0057's gate is the venue's and should apply to a transient delivery unchanged; this record does not restate it.

## Landed

Nothing yet.