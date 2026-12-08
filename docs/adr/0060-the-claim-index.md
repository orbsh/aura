# 0060 — a page claims its paths; the claim index answers, it does not route

> **Languages:** [English](0060-the-claim-index.md) (primary) · [中文](0060-the-claim-index.zh-CN.md)

**Status:** Accepted (2026-12-07). Partly landed — the declaration half; the venue's index is open.
**Date:** 2026-12-07

## Context

ADR-0059 split the page from the island and gave the page its composition and its policy. One question remains: when `ui:location` says where the browser stands, which booth claims the path, and what does the venue answer when nobody does?

Two shapes were expressible, and both are now wrong for the same reason:

- **Per-island claims** made an island a routing unit. Islands are MVVM scopes, not pages; and it paid N deliveries per navigation per device and left page-level policy homeless — which 0059 has since given to the page.
- **A central router** has a readable table and a home for policy, but the table has to know every booth, the router is a single point of failure and one more hop, and a page event emitted after the fact races a click that was already queued.

With the page as the routing unit, a third shape is the natural one: the booth that declares the pages owns their table, and the venue's only view over the claims is an index for the questions the hot path never asks.

## Decision

**RULING — a page claims its paths; the booth that declares the pages owns the table; the claim index is derived from declarations and answers 404 and duplicate claims. No global router.**

### 1. A page claims its paths

The booth that declares the pages declares ONE door — `on("ui:location", key="device")` (ADR-0059 §3) — and holds the page table behind it. The fact reaches one instance per device, not every island; the page matches the path and mounts its islands. In the common shape that booth is the app booth, one instance per device. No island is a routing unit.

### 2. The claims are declared, and the index is derived

The claims ride the booth's own declaration: the interface schema carries an SDK-defined field (the paths this booth serves, and the page each one names). The engine stores the schema as opaque data and learns no route (ADR-0059 §2); the venue builds a view over the declarations — on demand or cached, both cold paths — and answers two questions:

- **What serves this path?** A miss is a 404.
- **Did two booths claim one path?** Reportable at registration; both cannot own it.

The page's island list is the page's own declaration, kept for diagnostics — it is not a second routing table. The hot path never reads the index: a navigation reads the cached view at most once, an event never does.

### 3. Page-level auth is the page's

`@page(path, auth=True)` is checked where the page matches, before any island mounts. A page that requires a user refuses to mount and says so; the islands it would have mounted are not mounted. An island may still gate its own events (ADR-0057); it does not repeat the page's decision.

### 4. No global router

A page covers its own composition and policy. A router booth would only be needed for composition across booths — two deployments sharing a path set — or a venue-level policy that outlives a page. That is a later record; the SDK owns the lowering, and the two event sources must never run at once, or one navigation would mount twice.

## Consequences

- **Adding a page is a row in the declaring booth's table and a claim in its schema.** No manifest is edited.
- **404 and duplicate claims read a derived view.** No hand-written table, no second truth about what the venue serves.
- **Page-level policy has a home.** The page owns it, so the router is deferred rather than needed.
- **The cost is one location delivery per device** to the declaring booth, plus the page's mounts (library scopes or island booths). Navigation is rare next to a frame, and the per-instance queue gives the fact and a click one order.
- **The engine stays opaque.** The index's subject is the declaring booth; nothing in aura learns the spelling.

## Not decided here

Two items that used to sit here are settled by what the code already does, and neither needs a new
mechanism:

- **The schema field is `claims`, shaped `[{path, auth}]`.** It is the SDK's vocabulary (the engine
  never reads it); one entry per path, the booth named by the table it lives in, and `auth` is the
  one policy bit the venue acts on. A booth that declares nothing claims nothing.
- **There is no global router, at any trigger.** A location is a plane fact every subscribing booth
  receives, and each booth's own door answers only for the paths it registered (aura
  `page_door::a_path_the_booth_did_not_register_answers_nothing`). Composition across booths is the
  SHELL's: its `regions` list names the booths and the boxes they draw into (prism `shell_frame`).
  Adding a second dispatcher would be a second truth about who serves what — the index would answer
  one thing and the router another.

The not-found view used to sit here too; it is settled, and not by a vote: the shell is the
operator's file (`shell::Shell`, drawn from a file the deployment writes), so the venue cannot put
nodes inside it — a `create` would replace the shell, and a reserved slot would be a contract with a
file the venue does not own. What the venue owes a miss is what it already sends: the notice, and an
index that says nobody claims the path. The picture belongs to whoever writes the shell or the page.

## Landed

- **The declaration half.** `@page(path, auth=False)` records `{path, auth}` and the carrier puts the list in the schema as `claims`; the engine stores the field opaque. A second page on one path refuses to load — one path, one owner. Tests: effector `py_page`.
- **The derived index (prism).** `pages::Claims` is built at boot from the booths' declarations (`claims_of` on an introspected schema), with the venue's own shell claiming `/`; a second owner is a boot error naming both. A location naming a path nobody serves gets the venue's notice (`no page serves /x`) — the index answers, it does not route, and drawing a not-found view stays the page application's job. Tests: prism `page_app`.
- **The claim's `auth` acts (prism).** A navigation to a path whose claim declares `auth` is refused above the fact for an anonymous device: `ui:location` never reaches the page, the platform gets `auth.required`, the person a notice. The check sits where an event's declaration is checked, not inside the booth — one gate for both, because both are the venue's decision about who may be served. Tests: prism `ui_leg` (`a_page_that_needs_a_user_refuses_an_anonymous_navigation`, `a_path_nobody_serves_is_stated_on_the_notice_rack`).
- **Open:** nothing in this record. The not-found view, the `claims` shape and the router are settled above; the engine-side vocabulary of those declarations is the SDK's business and the engine never reads it.