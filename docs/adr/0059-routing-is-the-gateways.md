# 0059 — routing is the gateway's, and a page is not its scope

> **Languages:** [English](0059-routing-is-the-gateways.md) (primary) · [中文](0059-routing-is-the-gateways.zh-CN.md)

**Status:** Accepted (2026-12-07). Partly landed — the location fact is in place; the page table, the booth-side receive and the MVVM API are not.
**Date:** 2026-12-07

## Context

reflux's `@page` did three jobs at once: it matched the path (routing), it drew the shell around what it showed (layout), and it declared the signals and closures of everything on the page (the MVVM scope). The third was an accident of the first — the page function was the only place a closure could be declared, so it became the scope everything lived in.

The split says what was always true: **`@page` is routing only; `@island` is the MVVM scope.** A page holds a path, a layout and the islands it mounts; it holds no signals. An island holds the signals, the views and the landings of one piece, and can be mounted on more than one page.

The venue's layering says where the halves belong. prism owns the connection and the browser's location; aura's engine is name-opaque — an event name is a string, and nothing in the registry, the routes or the ctx surface interprets it; the booth-side SDK is the adapter that knows the gateway's names.

What is missing is the location fact. prism's renderer leg says `ui:connect` with `{device, islands, island}`, and an uplink becomes `ui:<dest>` — but nothing carries where the browser stands. reflux's client runtime sends it (`hello` / `nav`); the venue's does not.

## Decision

**RULING — the route is the gateway's; the engine learns no route; `@page` is one receive plus a table at the booth that declares the pages; `@island` is the scope a page mounts.**

### 1. The location is a fact, not a request

The client runtime reports where the page stands on connect and on `popstate`: `{path, query}`. On the plane that is `ui:location`, with the path in the payload and `device` stamped by the gateway like any other routing fact. The path is never a segment of the event name: a name per path would be an unbounded namespace, and the wildcard and gate rules would stop meaning anything.

A navigation *intent* — take me somewhere — is not this fact. It is an ordinary event, and its answer is a server page turn: a new tree, a new path marker, and the runtime mirrors it. There is no second request verb.

### 2. The engine stays name-opaque

Nothing in aura learns the word `page` or `location`: not the registry, not the routes, not the ctx surface. The `ui:` namespace is prism's, and the booth-side SDK is the only place that spells it. An engine that knew the spelling would be a second owner of a protocol fact, and the gateway would have to ask it.

### 3. `@page(path)` lowers to one receive and a table

The booth that declares the pages declares ONE door — `on("ui:location", key="device")` — and its entry matches the path against the page table. It cannot be one receive per page: the carrier binds a handler under the event name (one handler per name), and `@on` is legal during activation only. The shape is the one closure landings already use: one door, a table behind it.

### 4. A page is not the scope it mounts

A page holds the path, the layout and the mount list; `@island` holds the state. An island may be a scope in the page's own booth (a dynamic piece, keyed like `chat/row-42`) or a booth of its own (a static region, independently registered). The page function shrinks to layout plus mounts; it holds no signals of its own.

### 5. The page owns mounting, unmounting, and page-level policy

When a path stops matching, the page unmounts its islands: the region is cleared and the landings retire. Page-level policy — a page that requires a user, the layout order, the not-found view — lives at the page, not at an island and not at a global router. The booth that declares the pages owns the table; in the common shape that is the app booth, one instance per device.

## Consequences

- **aura stays UI-agnostic.** The gateway owns the browser fact; one client runtime can serve every host that speaks fluxen's wire.
- **reflux's `@page` splits.** Routing is the declaring booth's table, layout stays with the page, MVVM becomes an island scope. A piece can be reused and a page can be composed.
- **Page-level policy has a home.** The page is the composition owner for its own islands; a global router is not needed for it (ADR-0060).
- **The location fact is a client-runtime addition on the prism side.** The renderer gains nothing, and `accrete` keeps having no URL type.

## Not decided here

- **Composition across booths:** which booth claims a path, and what the claim index answers (ADR-0060).
- **The reserved name:** `ui:location`; the gateway owns the spelling and one name is enough. ADR-0061 has the SDK's adapter receive the namespace from the venue, with no baked default.
- **Gating:** the location fact is not gated — a device reporting where it stands is not a request for data. A page that requires a user decides that above the fact.

## Landed

- The location fact (2026-12-08): prism's own page reports `{path, query}` on every socket open (reconnects included) and on `popstate`, as an ordinary uplink; the venue prefixes it to `ui:location` and stamps `device`. Verified in a browser against a running venue (connect, popstate, and the query's token stripped). The booth side followed on 2026-12-08 (ADR-0061): the page door and the page table in the booth's SDK, and the island scope — `@island` marks a component, `mount(component, key=...)` renders an instance under a prefix of page path + key, `dispose()` ends its drawings, and a page turn disposes what the previous drawing mounted. Tests: effector `py_islands`, aura `page_door`.