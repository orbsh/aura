//! Event routing (Phase 3): emit routing table, dead-event ring.
//!
//! Design (wiki §5): the event name IS the reference. Booths never address
//! each other directly — `emit(name, data)` reaches whoever registered
//! `on(name)`; the instance key is resolved from event data, not from
//! the emitter's identity.
//!
//! ADR-0065: an event name is a sequence of segments (`:` and `/` are one separator); `*` is a
//! wildcard only as a whole segment, matching one segment, and `**` is a whole segment matching
//! any depth. The table is a trie over segments: matching walks it, visiting children in the
//! order literal → `*` → `**`, with the no-`**` paths collected before the `**` ones.
//!
//! ADR-0012 (as amended by ADR-0065): there is NO emits whitelist checked against receivers —
//! the receiver set is a runtime fact, so an emit is never rejected for nobody listening. An
//! event with no matching route lands in the dead-letter ring (observable, bounded); so does a
//! matched event whose append failed.

use serde_json::Value;
use std::collections::{HashMap, HashSet};

use aura_booth::{event_name, Delivery, RouteResolution};

/// One registration: which booth type handles this event, and how the
/// target instances resolve (the three Phase 4.13 shapes).
#[derive(Clone, Debug)]
pub struct Route {
    pub booth_type: String,
    /// How the emit's targets are resolved (singleton / payload field /
    /// access-method scan).
    pub resolution: RouteResolution,
    /// The event name (or pattern) as declared, canonicalised to its segment form.
    pub event: String,
    /// The entry this route calls, when the declaration binds one (`on_as`). `None` = the event
    /// name is the entry.
    pub entry: Option<String>,
    /// This event is served only to a sender with a bound user (the declaration's `auth`).
    /// The venue RECORDS it here; the check is made at the ENTRY that carries the sender's
    /// identity (prism reads `Route.auth` before it publishes, one route lookup and no schema
    /// parse). A booth-to-booth emit does not pass that entry, so it is not gated — the flag
    /// is a declaration about the edge, not an enforcement point inside the realm.
    pub auth: bool,
    /// How a delivery to this route is kept (ADR-0058 §1): the emit path
    /// reads it per target — a durable route writes the queue row, a
    /// transient one hands the job straight to the instance.
    pub delivery: Delivery,
    /// Order among subscribers sharing THIS pattern node (ADR-0065 §3): specificity
    /// precedes it, equal priority keeps declaration order. Sorted once at registration.
    pub priority: u32,
}

/// One node of the segment trie: children by literal segment, by `*`, by `**`, and the routes
/// whose pattern ends here (insertion order; `priority` ordering lands with the declaration
/// surface of ADR-0065 §4).
#[derive(Default, Debug)]
struct Node {
    literals: HashMap<String, Node>,
    any: Option<Box<Node>>,
    many: Option<Box<Node>>,
    routes: Vec<Route>,
}

/// Route table: a trie over event-name segments (ADR-0065 §3).
#[derive(Default, Debug)]
pub struct EventRouter {
    root: Node,
}

impl EventRouter {
    fn insert(&mut self, pattern: &str, route: Route) {
        let Ok(segs) = event_name::pattern_segments(pattern) else {
            // Registration validates the grammar before this point; a name that does not parse
            // cannot match anything, so it never enters the table.
            return;
        };
        insert_into(&mut self.root, &segs, route);
    }

    fn node_for(&mut self, pattern: &str) -> Option<&mut Node> {
        let segs = event_name::pattern_segments(pattern).ok()?;
        let mut node = &mut self.root;
        for seg in &segs {
            node = match seg {
                event_name::Segment::Literal(s) => node.literals.get_mut(s)?,
                event_name::Segment::Any => node.any.as_deref_mut()?,
                event_name::Segment::Many => node.many.as_deref_mut()?,
            };
        }
        Some(node)
    }

    /// Register a precise subscription. A NON-empty `key_field` names the
    /// payload field carrying the instance key (`Field` shape — the
    /// zero-scan form); an EMPTY one is the key-less singleton delivery
    /// (`Singleton` shape) — the same "" the ctx face renders for the
    /// singleton (ADR-0042), so callers need no separate entry point.
    pub fn on(&mut self, event: impl Into<String>, booth_type: &str, key_field: impl Into<String>) {
        let name = event_name::canonical(&event.into());
        let key_field = key_field.into();
        let resolution = if key_field.is_empty() {
            RouteResolution::Singleton
        } else {
            RouteResolution::Field(key_field)
        };
        self.insert(
            &name,
            Route {
                booth_type: booth_type.into(),
                resolution,
                event: name.clone(),
                entry: None,
                auth: false,
                delivery: Delivery::Durable,
                priority: 0,
            },
        );
    }

    /// `on`, with the body invoked under a different name than the event it subscribes to.
    pub fn on_as(
        &mut self,
        event: impl Into<String>,
        booth_type: &str,
        key_field: impl Into<String>,
        entry: impl Into<String>,
    ) {
        let name = event_name::canonical(&event.into());
        let key_field = key_field.into();
        let resolution = if key_field.is_empty() {
            RouteResolution::Singleton
        } else {
            RouteResolution::Field(key_field)
        };
        self.insert(
            &name,
            Route {
                booth_type: booth_type.into(),
                resolution,
                event: name.clone(),
                entry: Some(entry.into()),
                auth: false,
                delivery: Delivery::Durable,
                priority: 0,
            },
        );
    }

    /// Register a scan subscription (Phase 4.13): targets come from an
    /// access-method scan over the type's own storage.
    pub fn on_resolve(
        &mut self,
        event: impl Into<String>,
        booth_type: &str,
        collection: impl Into<String>,
        index: impl Into<String>,
        probe_field: impl Into<String>,
    ) {
        let name = event_name::canonical(&event.into());
        self.insert(
            &name,
            Route {
                booth_type: booth_type.into(),
                resolution: RouteResolution::Scan {
                    collection: collection.into(),
                    index: index.into(),
                    probe_field: probe_field.into(),
                },
                event: name.clone(),
                entry: None,
                auth: false,
                delivery: Delivery::Durable,
                priority: 0,
            },
        );
    }

    /// Register a wildcard subscription: `on("order:*")` — singleton consumer.
    pub fn on_wildcard(&mut self, pattern: &str, booth_type: &str) {
        self.on_wildcard_with(
            pattern,
            booth_type,
            RouteResolution::Singleton,
            Delivery::Durable,
            None,
        );
    }

    /// The declaration's own shape for a wildcard route: a pattern is an ADDRESS like any
    /// other, so the resolution (which payload field picks the instance) and the keeping travel
    /// with it — a script's `@on("ui:land:*", key="device")` is per screen, not per booth.
    pub fn on_wildcard_with(
        &mut self,
        pattern: &str,
        booth_type: &str,
        resolution: RouteResolution,
        delivery: Delivery,
        entry: Option<String>,
    ) {
        let name = event_name::canonical(pattern);
        self.insert(
            &name,
            Route {
                booth_type: booth_type.into(),
                resolution,
                event: name.clone(),
                entry,
                auth: false,
                delivery,
                priority: 0,
            },
        );
    }

    /// Mark the route a declaration produced as gated: served only to a sender with a bound user.
    /// Called once at registration — the DECLARATION carries the flag, the table carries the
    /// answer the venue's gate reads, so the gate costs one lookup and parses nothing.
    pub fn gated(&mut self, event: &str, booth_type: &str) {
        if let Some(node) = self.node_for(event) {
            for route in node.routes.iter_mut().filter(|r| r.booth_type == booth_type) {
                route.auth = true;
            }
        }
    }

    /// Mark the route a declaration produced as transient: no MQData row, no cursor, no replay
    /// (ADR-0058 §1). Called once at registration, exactly like `gated`.
    pub fn transient(&mut self, event: &str, booth_type: &str) {
        if let Some(node) = self.node_for(event) {
            for route in node.routes.iter_mut().filter(|r| r.booth_type == booth_type) {
                route.delivery = Delivery::Transient;
            }
        }
    }

    /// Set the declaration's `priority` on the routes its booth bound at this node, then re-sort
    /// the node's route list (ADR-0065 §3: priority ascending, equal keeps declaration order).
    pub fn set_priority(&mut self, event: &str, booth_type: &str, priority: u32) {
        if let Some(node) = self.node_for(event) {
            for route in node.routes.iter_mut().filter(|r| r.booth_type == booth_type) {
                route.priority = priority;
            }
            node.routes.sort_by_key(|r| r.priority);
        }
    }

    /// Drop every route bound to one booth type (hot-swap re-registration:
    /// the type's NEW `receives` assembles after this, so the version that
    /// wins is the latest declaration — no duplicates, no stale events).
    pub fn drop_booth(&mut self, booth_type: &str) {
        fn prune(node: &mut Node, booth_type: &str) {
            node.routes.retain(|r| r.booth_type != booth_type);
            for child in node.literals.values_mut() {
                prune(child, booth_type);
            }
            if let Some(child) = node.any.as_deref_mut() {
                prune(child, booth_type);
            }
            if let Some(child) = node.many.as_deref_mut() {
                prune(child, booth_type);
            }
        }
        prune(&mut self.root, booth_type);
    }

    /// All routes bound by one booth type (its @on declarations) — the
    /// subscription set an activated instance binds its queue Receivers
    /// against (Phase 4.5c step 2).
    pub fn routes_of(&self, booth_type: &str) -> Vec<Route> {
        fn collect(node: &Node, booth_type: &str, out: &mut Vec<Route>) {
            out.extend(node.routes.iter().filter(|r| r.booth_type == booth_type).cloned());
            for child in node.literals.values() {
                collect(child, booth_type, out);
            }
            if let Some(child) = node.any.as_deref() {
                collect(child, booth_type, out);
            }
            if let Some(child) = node.many.as_deref() {
                collect(child, booth_type, out);
            }
        }
        let mut out = Vec::new();
        collect(&self.root, booth_type, &mut out);
        out
    }

    /// Every route in the table (all nodes, all patterns) — the static event-surface checks
    /// read this (ADR-0065 §4). Not a hot path.
    pub fn all_routes(&self) -> Vec<Route> {
        fn collect(node: &Node, out: &mut Vec<Route>) {
            out.extend(node.routes.iter().cloned());
            for child in node.literals.values() {
                collect(child, out);
            }
            if let Some(child) = node.any.as_deref() {
                collect(child, out);
            }
            if let Some(child) = node.many.as_deref() {
                collect(child, out);
            }
        }
        let mut out = Vec::new();
        collect(&self.root, &mut out);
        out
    }

    /// Every route matching an event name, in specificity order (ADR-0065 §3): paths with no
    /// `**` first, then paths that take a `**` edge; within each group the walk visits children
    /// literal → `*` → `**`, which is left-to-right specificity.
    pub fn matches(&self, event: &str) -> Vec<Route> {
        let Ok(segs) = event_name::segments(event) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        walk_no_many(&self.root, &segs, 0, &mut out);
        let mut seen = HashSet::new();
        walk_many(&self.root, &segs, 0, false, &mut seen, &mut out);
        out
    }
}

fn insert_into(node: &mut Node, segs: &[event_name::Segment], route: Route) {
    match segs.split_first() {
        None => node.routes.push(route),
        Some((event_name::Segment::Literal(s), rest)) => {
            insert_into(node.literals.entry(s.clone()).or_default(), rest, route)
        }
        Some((event_name::Segment::Any, rest)) => {
            let child = node.any.get_or_insert_with(|| Box::new(Node::default()));
            insert_into(child, rest, route)
        }
        Some((event_name::Segment::Many, rest)) => {
            let child = node.many.get_or_insert_with(|| Box::new(Node::default()));
            insert_into(child, rest, route)
        }
    }
}

/// Patterns with no `**` edge: the walk follows literal then `*` children along the name.
fn walk_no_many(node: &Node, segs: &[String], i: usize, out: &mut Vec<Route>) {
    if i == segs.len() {
        out.extend(node.routes.iter().cloned());
        return;
    }
    if let Some(child) = node.literals.get(&segs[i]) {
        walk_no_many(child, segs, i + 1, out);
    }
    if let Some(child) = node.any.as_deref() {
        walk_no_many(child, segs, i + 1, out);
    }
}

/// Patterns that take at least one `**` edge. `seen` memoises visited `(node, position, used)`
/// states, so a pattern with two `**` segments cannot report the same route twice.
fn walk_many(
    node: &Node,
    segs: &[String],
    i: usize,
    used: bool,
    seen: &mut HashSet<(usize, usize, bool)>,
    out: &mut Vec<Route>,
) {
    let key = (node as *const Node as usize, i, used);
    if !seen.insert(key) {
        return;
    }
    if i == segs.len() && used {
        out.extend(node.routes.iter().cloned());
    }
    if i < segs.len() {
        if let Some(child) = node.literals.get(&segs[i]) {
            walk_many(child, segs, i + 1, used, seen, out);
        }
        if let Some(child) = node.any.as_deref() {
            walk_many(child, segs, i + 1, used, seen, out);
        }
    }
    if let Some(child) = node.many.as_deref() {
        for k in i..=segs.len() {
            walk_many(child, segs, k, true, seen, out);
        }
    }
}

/// Dead-letter ring: unmatched events, bounded, observable. Not a queue —
/// dead events are diagnostic output, not retryable work.
///
/// ADR-0038 §4 (no silent drops): every matched route that reaches nobody is
/// recorded with its reason, because "nobody subscribed", "the event was
/// malformed", "the scan found no instance" and "the subscriber could not be
/// called" call for different reactions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeadReason {
    /// No route matched the event at all.
    NoRoute,
    /// A route matched, but its declared key field was absent from the
    /// payload (or was not a string) — a malformed event, not a delivery.
    MissingKeyField,
    /// A route matched and resolved, but its target set was EMPTY: a scan
    /// whose index answered no instance (ADR-0038 §4(b)'s third class — the
    /// fact reached nobody, which must be as observable as no route at all).
    NoTarget,
    /// A route matched but its resolution could not be evaluated: a scan whose
    /// declared collection/index/effector is missing or malformed. That is a
    /// REGISTRATION fault, not "nobody subscribed" — recording it as `NoRoute`
    /// sent operators looking for a missing subscriber that was never missing.
    BrokenRoute,
    /// A route matched but persisting the fact failed (a storage fault).
    AppendFailed,
    /// A route matched, the fact persisted, and the body could not be CALLED: the declared entry
    /// is not there, or the call itself failed. The event reached its subscriber's queue and then
    /// stopped — which is invisible unless it is recorded here (ADR-0045's owed defect).
    DeliveryFailed,
    /// A TRANSIENT delivery was shed (ADR-0058 §1): the instance's queue was full, and a fact
    /// whose only meaning is now has no backlog to wait in. At-most-once, made observable.
    Shed,
    /// ADR-0065 §2: the emitting booth's type did not declare this event in `emits`. Refused —
    /// no route, no row, no delivery; recorded so the refusal is observable.
    UndeclaredEmit,
}

impl std::fmt::Display for DeadReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            DeadReason::NoRoute => "no-route",
            DeadReason::MissingKeyField => "missing-key-field",
            DeadReason::NoTarget => "no-target",
            DeadReason::BrokenRoute => "broken-route",
            DeadReason::AppendFailed => "append-failed",
            DeadReason::DeliveryFailed => "delivery-failed",
            DeadReason::Shed => "shed",
            DeadReason::UndeclaredEmit => "undeclared-emit",
        };
        f.write_str(s)
    }
}

pub struct DeadEvents {
    ring: std::collections::VecDeque<(String, Value, DeadReason, std::time::Instant)>,
    capacity: usize,
    dropped: u64,
}

impl DeadEvents {
    pub fn new(capacity: usize) -> Self {
        Self {
            ring: Default::default(),
            capacity,
            dropped: 0,
        }
    }

    pub fn push(&mut self, event: &str, data: Value, reason: DeadReason) {
        if self.ring.len() == self.capacity {
            self.ring.pop_front();
            self.dropped += 1;
        }
        self.ring
            .push_back((event.into(), data, reason, std::time::Instant::now()));
    }

    /// Snapshot for observation (oldest first).
    pub fn snapshot(&self) -> Vec<(String, Value)> {
        self.ring
            .iter()
            .map(|(e, d, _, _)| (e.clone(), d.clone()))
            .collect()
    }

    /// Snapshot WITH the reason (ADR-0038 §4: the observation must say why
    /// the fact reached nobody).
    pub fn detailed(&self) -> Vec<(String, Value, DeadReason)> {
        self.ring
            .iter()
            .map(|(e, d, r, _)| (e.clone(), d.clone(), *r))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

impl Default for DeadEvents {
    fn default() -> Self {
        Self::new(256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(matched: &[Route]) -> Vec<&str> {
        matched.iter().map(|r| r.booth_type.as_str()).collect()
    }

    #[test]
    fn exact_and_two_literal_names_do_not_cross() {
        let mut r = EventRouter::default();
        r.on("evt.a", "a", "k");
        r.on("evt.b", "b", "k");
        assert_eq!(types(&r.matches("evt.a")), vec!["a"]);
        assert_eq!(types(&r.matches("evt.b")), vec!["b"]);
    }

    #[test]
    fn separators_name_one_event() {
        let mut r = EventRouter::default();
        r.on("ui:add", "a", "");
        assert_eq!(types(&r.matches("ui/add")), vec!["a"]);
        assert_eq!(types(&r.matches("ui:add")), vec!["a"]);
    }

    #[test]
    fn star_and_double_star_matches() {
        let mut r = EventRouter::default();
        r.on_wildcard("ui:*", "one");
        r.on_wildcard("ui:*:id:*", "mid");
        r.on_wildcard("ui:**", "deep");
        assert_eq!(types(&r.matches("ui:location")), vec!["one", "deep"]);
        assert_eq!(
            types(&r.matches("ui:x:id:1")),
            vec!["mid", "deep"],
            "a no-** pattern precedes the ** one"
        );
        assert_eq!(types(&r.matches("ui:a:b:c")), vec!["deep"]);
        assert!(r.matches("uix:y").is_empty(), "a prefix string is not a boundary");
    }

    #[test]
    fn matches_come_out_in_specificity_order() {
        let mut r = EventRouter::default();
        r.on("ui:x:id:1", "exact", "");
        r.on_wildcard("ui:*:id:*", "star");
        r.on_wildcard("ui:x:id:*", "lit");
        r.on_wildcard("ui:**", "deep");
        assert_eq!(
            types(&r.matches("ui:x:id:1")),
            vec!["exact", "lit", "star", "deep"]
        );
    }

    #[test]
    fn gated_and_transient_reach_wildcard_nodes_too() {
        let mut r = EventRouter::default();
        r.on_wildcard_with("ui:*", "a", RouteResolution::Singleton, Delivery::Durable, None);
        r.gated("ui:*", "a");
        r.transient("ui:*", "a");
        let matched = r.matches("ui:location");
        assert!(matched[0].auth);
        assert_eq!(matched[0].delivery, Delivery::Transient);
    }

    #[test]
    fn double_star_with_two_many_segments_reports_once() {
        let mut r = EventRouter::default();
        r.on_wildcard("**:x:**", "a");
        assert_eq!(types(&r.matches("x:x")), vec!["a"]);
        assert_eq!(types(&r.matches("a:x:b")), vec!["a"]);
    }
}
