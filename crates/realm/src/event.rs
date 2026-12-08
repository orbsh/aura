//! Event routing (Phase 3): emit routing table, dead-event ring.
//!
//! Design (wiki §5): the event name IS the reference. Booths never address
//! each other directly — `emit(name, data)` reaches whoever registered
//! `on(name)`; the instance key is resolved from event data, not from
//! the emitter's identity. Two routing layers:
//!
//! - exact: event name → routes (booth_type + resolution)
//! - wildcard: prefix `foo.` → singleton instance routes
//!
//! ADR-0012: there is NO emits whitelist — the receiver set is a runtime
//! fact, so an emit is never rejected for being undeclared. An event with
//! no matching route lands in the dead-letter ring (observable, bounded);
//! so does a matched event whose append failed.

use serde_json::Value;

use aura_booth::{Delivery, RouteResolution};

/// One registration: which booth type handles this event, and how the
/// target instances resolve (the three Phase 4.13 shapes).
#[derive(Clone, Debug)]
pub struct Route {
    pub booth_type: String,
    /// How the emit's targets are resolved (singleton / payload field /
    /// access-method scan).
    pub resolution: RouteResolution,
    /// The event name as the handler sees it (kept so multi-event booths
    /// can dispatch; script booths receive a map keyed by event name once
    /// Phase 2.5 lands).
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
}

/// Route table: exact map + wildcard prefixes (linear scan — wildcard
/// count is small by construction; a Trie is over-engineering here).
#[derive(Default, Debug)]
pub struct EventRouter {
    exact: HashMap<String, Vec<Route>>,
    wildcard: Vec<(String, Route)>, // prefix (without trailing `*`)
                                    // ADR-0012: no emits whitelist — the receiver set is a runtime fact;
                                    // the dead-event ring is the audit surface.
}

use std::collections::HashMap;

impl EventRouter {
    /// Register a precise subscription. A NON-empty `key_field` names the
    /// payload field carrying the instance key (`Field` shape — the
    /// zero-scan form); an EMPTY one is the key-less singleton delivery
    /// (`Singleton` shape) — the same "" the ctx face renders for the
    /// singleton (ADR-0042), so callers need no separate entry point.
    pub fn on(&mut self, event: impl Into<String>, booth_type: &str, key_field: impl Into<String>) {
        let name = event.into();
        let key_field = key_field.into();
        let resolution = if key_field.is_empty() {
            RouteResolution::Singleton
        } else {
            RouteResolution::Field(key_field)
        };
        self.exact.entry(name.clone()).or_default().push(Route {
            booth_type: booth_type.into(),
            resolution,
            event: name,
            entry: None,
            auth: false,
            delivery: Delivery::Durable,
        });
    }

    /// `on`, with the body invoked under a different name than the event it subscribes to.
    pub fn on_as(
        &mut self,
        event: impl Into<String>,
        booth_type: &str,
        key_field: impl Into<String>,
        entry: impl Into<String>,
    ) {
        let name = event.into();
        let key_field = key_field.into();
        let resolution = if key_field.is_empty() {
            RouteResolution::Singleton
        } else {
            RouteResolution::Field(key_field)
        };
        self.exact.entry(name.clone()).or_default().push(Route {
            booth_type: booth_type.into(),
            resolution,
            event: name,
            entry: Some(entry.into()),
            auth: false,
            delivery: Delivery::Durable,
        });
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
        let name = event.into();
        self.exact.entry(name.clone()).or_default().push(Route {
            booth_type: booth_type.into(),
            resolution: RouteResolution::Scan {
                collection: collection.into(),
                index: index.into(),
                probe_field: probe_field.into(),
            },
            event: name,
            entry: None,
            auth: false,
            delivery: Delivery::Durable,
        });
    }

    /// Register a wildcard subscription: `on("order.*")` → prefix "order.".
    /// Routes to the booth type's singleton instance.
    pub fn on_wildcard(&mut self, pattern: &str, booth_type: &str) {
        self.on_wildcard_with(
            pattern,
            booth_type,
            RouteResolution::Singleton,
            Delivery::Durable,
            None,
        );
    }

    /// The declaration's own shape for a wildcard route: a prefix pattern is an ADDRESS like any
    /// other, so the resolution (which payload field picks the instance) and the keeping travel
    /// with it — a script's `@on("ui:land.*", key="device")` is per screen, not per booth.
    pub fn on_wildcard_with(
        &mut self,
        pattern: &str,
        booth_type: &str,
        resolution: RouteResolution,
        delivery: Delivery,
        entry: Option<String>,
    ) {
        let prefix = pattern.trim_end_matches('*').to_string();
        self.wildcard.push((
            prefix,
            Route {
                booth_type: booth_type.into(),
                resolution,
                event: pattern.to_string(),
                entry,
                auth: false,
                delivery,
            },
        ));
    }

    /// Mark the route a declaration produced as gated: served only to a sender with a bound user.
    /// Called once at registration — the DECLARATION carries the flag, the table carries the
    /// answer the venue's gate reads, so the gate costs one lookup and parses nothing.
    pub fn gated(&mut self, event: &str, booth_type: &str) {
        let mut marked = false;
        if let Some(routes) = self.exact.get_mut(event) {
            for route in routes.iter_mut().filter(|r| r.booth_type == booth_type) {
                route.auth = true;
                marked = true;
            }
        }
        if !marked && event.ends_with('*') {
            let prefix = event.trim_end_matches('*');
            for (p, route) in self.wildcard.iter_mut() {
                if p == prefix && route.booth_type == booth_type {
                    route.auth = true;
                }
            }
        }
    }

    /// Mark the route a declaration produced as transient: no MQData row, no cursor, no replay
    /// (ADR-0058 §1). Called once at registration, exactly like `gated`.
    pub fn transient(&mut self, event: &str, booth_type: &str) {
        let mut marked = false;
        if let Some(routes) = self.exact.get_mut(event) {
            for route in routes.iter_mut().filter(|r| r.booth_type == booth_type) {
                route.delivery = Delivery::Transient;
                marked = true;
            }
        }
        if !marked && event.ends_with('*') {
            let prefix = event.trim_end_matches('*');
            for (p, route) in self.wildcard.iter_mut() {
                if p == prefix && route.booth_type == booth_type {
                    route.delivery = Delivery::Transient;
                }
            }
        }
    }

    /// Drop every route bound to one booth type (hot-swap re-registration:
    /// the type's NEW `receives` assembles after this, so the version that
    /// wins is the latest declaration — no duplicates, no stale events).
    pub fn drop_booth(&mut self, booth_type: &str) {
        for routes in self.exact.values_mut() {
            routes.retain(|r| r.booth_type != booth_type);
        }
        self.wildcard.retain(|(_, r)| r.booth_type != booth_type);
    }

    /// All routes matching an event name: exact first, then wildcards.
    /// A single event may hit both — each match delivers independently.
    /// All routes bound by one booth type (its @on declarations) — the
    /// subscription set an activated instance binds its queue Receivers
    /// against (Phase 4.5c step 2).
    pub fn routes_of(&self, booth_type: &str) -> Vec<Route> {
        self.exact
            .values()
            .flatten()
            .filter(|r| r.booth_type == booth_type)
            .cloned()
            .chain(
                self.wildcard
                    .iter()
                    .filter(|(_, r)| r.booth_type == booth_type)
                    .map(|(_, r)| r.clone()),
            )
            .collect()
    }

    pub fn matches(&self, event: &str) -> Vec<Route> {
        let mut out: Vec<Route> = self.exact.get(event).cloned().unwrap_or_default();
        for (prefix, route) in &self.wildcard {
            if event.starts_with(prefix.as_str()) {
                out.push(route.clone());
            }
        }
        out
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
