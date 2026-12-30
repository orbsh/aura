//! Booth model: definition, context, queue.
//!
//! ctx surface is bounded by ADR-0011 (errata through 2026-09-29):
//! store / invoke / iterate(+dispose). emit/on, contracts, and hooks stay
//! off ctx (realm-level or static contract concerns).

// Unit tests may use the unwrap/panic vocabulary the production targets are
// denied (a panicking test is a failing test). `cfg(test)` is on only for this
// crate's own test build; `tests/` crates set the same line at their own root.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unwrap_in_result,
        clippy::panic_in_result_fn
    )
)]
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Booth body: a Rust closure, or a script executed by a effector carrier.
///
/// The script form imports the effector runtime instead of reimplementing
/// language execution: one set of carriers (steel/python embedded,
/// induction/exec out-of-process)
/// serves both the remote effector and embedded booths. Script booths are
/// pure functions in this phase (args in, value out); the ctx bridge
/// (state/invoke from inside scripts via host functions) is the remaining
/// Phase 2 work.
#[derive(Clone)]
pub enum Body {
    /// In-process closure. NOT a user surface (ADR-0044): the convenience
    /// constructor is gone, no wire form can carry it, and persistence stores only
    /// the script and remote forms. Engine tests are its only producer.
    Rust(Arc<Handler>),
    Script {
        language: String,
        source: String,
        /// Frame codec for the PROCESS carriers (induction/exec, ADR-0037 §2 —
        /// dual-protocol by declaration). Json = newline-delimited JSON
        /// lines (the stdlib-reachable default every older booth rides);
        /// Acc = one self-delimited acc value per frame (the `cbor` spelling
        /// is the retired input alias). Embedded carriers
        /// (steel/python/wasm) carry no channel — inert there.
        /// The realm maps this onto effector_runtime's codec enum; this
        /// crate stays effector-free (the same wire VALUES: "json"/"acc").
        encoding: Encoding,
    },
    /// Remote effector booth (Phase 3): the body lives on a effector node that
    /// dialed into THIS control plane. `node_alias` addresses the effector's
    /// outbound connection; `language` + `source` are delivered per call
    /// (inline payload). The effector executes in its executors.
    Remote {
        node_alias: String,
        language: String,
        source: String,
        /// The declared frame codec rides the ToolCall to the node's
        /// process carriers (ADR-0037 §2); inert for embedded carriers.
        encoding: Encoding,
        /// What the node must be for this mount to be allowed to run it (effector ADR-0003 §1).
        /// `None` = nothing special: the node runs the call with whatever authority it has.
        /// `Container` = the code was written a moment ago by a model, and a host node refuses it
        /// BY NAME. Declared once, by the mount, instead of remembered by every caller.
        requires: Option<Requires>,
    },
}

/// What a mount requires of the node that runs it. Deliberately its own vocabulary: this crate is
/// effector-free (ADR-0037 §2), and the realm converts to the wire's `NodeClass` at the one place
/// the call is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requires {
    Host,
    Container,
}

/// The declared frame codec of a process-carrier booth (ADR-0037 §2,
/// dual-protocol). The type is the pipe protocol's
/// (`induction_protocol::Encoding`) — the crate that owns the frame
/// vocabulary owns its codec declaration, so every host stores the same
/// serde values ("json"/"acc"; `cbor` is the retired input alias) instead of
/// minting a lookalike enum
/// (which is how three spellings of one contract happened). Re-exported so
/// aura's crates keep naming it through this crate; the realm passes it
/// straight through to the runtime, no mapping.
pub use induction_protocol::Encoding;

/// An Booth type definition. The handler is a Rust async function for now;
/// embedded languages (Phase 2) wrap the same definition with a script body.
///
/// Lifecycle hooks are Host → Booth calls around eviction and reactivation.
/// ADR-0043 §3 fold-in: they are RESERVED NAMES (`__sleep` / `__wake`) in the
/// one registration vocabulary — Rust bodies register through the
/// construction-side `.hook(name, handler)` builder (a `Compiled` entry);
/// script bodies declare `ctx.on("__sleep", h)` at load, the introspected
/// schema carries the names, and the realm executes them through the
/// instance's executor (`Declared` entries). Not MQ routes: the hook table
/// never enters `receives`.
#[derive(Clone)]
pub struct BoothType {
    /// Registered type name, e.g. "echo".
    pub name: String,
    pub body: Body,
    /// Idle TTL for this type's instances: how long after the last job
    /// before the evictor reclaims the residency (scale-to-zero). `None`
    /// = fall back to the realm-wide default. Per-type because residency
    /// value differs by role — a turn-executor dwells through its
    /// retention window while an entity booth can be reclaimed quickly.
    pub idle_ttl: Option<Duration>,
    /// Execution budget (ADR-0016 revised §4): a reclaim entry fires if a
    /// single job runs longer than this — maximum-duration control, not
    /// idleness. Declared as `lifecycle.max_exec` in interface_schema.
    pub max_exec: Option<Duration>,
    /// Reserved-name lifecycle hooks (ADR-0043 §3): `__sleep` runs before
    /// eviction (return ignored — state flushing is the store's job),
    /// `__wake` after reactivation before the first job. See the struct
    /// doc for the Compiled/Declared split.
    pub hooks: BTreeMap<String, HookBody>,
    /// Event subscriptions declared on the type (Phase 4.5: one declaration
    /// surface per type). Filled three ways: `.on()` / `.on_wildcard()`
    /// builders (Rust-side declaration), introspection at register (script
    /// types), or both merged. `register_type` assembles routes from this.
    pub receives: Vec<ReceiveDecl>,
    /// How ONE instance of this type serves calls that arrive together
    /// (ADR-0046). Only the booth knows whether its body can be re-entered,
    /// so only the booth may say.
    pub concurrency: Concurrency,
    /// The events this type may publish (ADR-0065 §1): names or patterns. An
    /// emit of a name not matched here is refused (ADR-0065 §2).
    pub emits: Vec<String>,
    /// The dispatch points this type may call (ADR-0065 §4).
    pub dispatches: Vec<DispatchDecl>,
}

/// How a dispatch point's round answers (ADR-0065 §4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchMode {
    /// Run every subscriber in order and collect every answer as a list.
    #[default]
    All,
    /// Run subscribers in order and stop at the first non-`None` answer.
    First,
    /// At most one subscriber (static, checked at registration); its answer is the call's value.
    Read,
}

/// One dispatch point declaration (ADR-0065 §1): an event this type may call.
#[derive(Clone, Debug)]
pub struct DispatchDecl {
    /// The event name (or pattern) the point calls.
    pub event: String,
    pub mode: DispatchMode,
    /// Whether a realm state without a matching subscriber is illegal (ADR-0065 §4).
    pub required: bool,
    /// The entry an async completion lands on (`ctx.dispatch_async`).
    pub reply: Option<String>,
}

/// A booth instance's answer to concurrent calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    /// One at a time, in arrival order, one executor. The default, and
    /// the right answer for a body that cannot be re-entered: an interpreter
    /// holding one VM behind a GIL, a executor carrying mutable state between
    /// calls, anything whose correctness assumes nobody else is inside.
    #[default]
    Queued,
    /// Up to `slots` executors run calls side by side; a call past
    /// `slots` waits for one to free — the php-fpm pool, where the count is
    /// both the parallelism and the residency the booth is willing to pay for.
    Pool {
        slots: usize,
    },
    /// ONE executor, any number of calls in flight. For a carrier that
    /// pairs every reply with the request that asked for it (induction's
    /// request ids), so overlap costs no extra process and no queue: the
    /// process's own concurrency IS the limit.
    Unbounded,
}

impl Concurrency {
    /// How many executors an instance may hold.
    pub fn slots(self) -> usize {
        match self {
            Concurrency::Queued => 1,
            Concurrency::Pool { slots } => slots.max(1),
            Concurrency::Unbounded => 1,
        }
    }
}

/// How a delivery to this subscription is kept (ADR-0058 §1). A DURABLE
/// delivery is an MQData row with a cursor: replayed after eviction, kept
/// until the watermark passes it. A TRANSIENT one is a job handed to the
/// instance's own queue: no row, no cursor, no replay — a fact whose only
/// meaning is *now* (a click, a location).
///
/// The class is declared per receive, and the emit decides per route: one
/// event may have a durable subscriber and a transient one, and each gets
/// the keeping its own declaration asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Delivery {
    /// MQData row + cursor (the default: every declaration that says nothing).
    #[default]
    Durable,
    /// Direct job onto the instance queue; at-most-once, no row.
    Transient,
}

/// One event subscription: an event name (or wildcard pattern) + HOW the
/// target instances resolve (Phase 4.13: the three shapes are three
/// mechanisms, discriminated here — never a sentinel mixing, ADR-0038 §3).
#[derive(Clone, Debug)]
pub struct ReceiveDecl {
    pub event: String,
    /// The ENTRY this declaration binds — what the body is called as — when it differs from the
    /// event it subscribes to: `ui:add-to-cart` bound to `add_to_cart`. A compiled body does
    /// not need it (the dispatcher holds a closure); a script body does, because its only
    /// binding form is this declaration. `None` = the event name is the entry.
    pub entry: Option<String>,
    pub resolution: RouteResolution,
    pub wildcard: bool,
    /// This event is only served to a sender with a bound user (prism ADR-0017 §2's gate reads
    /// it). ON THE DECLARATION, never in a second table: the event is already named here, and a
    /// name written twice is a name that can disagree with itself.
    pub auth: bool,
    /// How this delivery is kept (ADR-0058 §1). `Durable` unless the
    /// declaration said otherwise: a route that says nothing keeps today's
    /// meaning.
    pub delivery: Delivery,
    /// Orders subscribers WITHIN one pattern (ADR-0065 §3): specificity precedes it;
    /// equal priority keeps declaration order. Default 0.
    pub priority: u32,
}

/// How an emit's target instances are resolved (event-flow.md §8.1/§8.2 —
/// the terminal ruling, landed with Phase 4.13). The reference carries
/// NAMES, never a cross-plane id: rows store facts, resolution lives with
/// the schema owner.
#[derive(Clone, Debug)]
pub enum RouteResolution {
    /// Key-less delivery: the type's singleton instance.
    Singleton,
    /// The payload field carries the instance key (exactly one value →
    /// one instance; zero scan — the cheap shape for keyed routes).
    Field(String),
    /// An access-method reference: scan the collection's index with the
    /// effector taken from `probe_field` — each hit row's primary key IS a
    /// target instance key (naturally one-to-many). The collection's
    /// primary key must be a SINGLE key field (ruled at landing: the
    /// instance key is one String; a composite row key has no honest
    /// string rendering, so multi-key collections are a registration
    /// error, not a rendering convention).
    Scan {
        collection: String,
        index: String,
        probe_field: String,
    },
}

/// ADR-0043 §4: the handler receives the ctx as a BORROW of the realm's
/// long-lived projection — the context is never a value the handler owns or
/// threads (the payload rides the argument position). The future's lifetime
/// FOLLOWS the borrow: a `'static` future cannot hold `&Ctx`, and cloning
/// every handle at handler entry would be per-handler boilerplate. All call
/// sites await the future immediately on a local ctx, so the HRTB is
/// object-safe and the borrow provably outlives the await.
pub type Handler = dyn for<'a> Fn(&'a Ctx, Value) -> futures_boxed::BoxFuture<'a, anyhow::Result<Value>>
    + Send
    + Sync;

/// One lifecycle hook's body (ADR-0043 §3): a Rust body's compiled
/// handler, or a script body's DECLARED name — the handler lives in the
/// resident VM and the realm calls it through the executor by the same
/// reserved name.
#[derive(Clone)]
pub enum HookBody {
    Compiled(Arc<Handler>),
    Declared,
}

/// The reserved names the HOST delivers and the venue may never emit (ADR-0043 §3).
/// Defined where the declaration surface lives — induction's protocol crate — and
/// re-exported here so a booth author has one name to reach for and every carrier reads
/// the same array.
pub use induction_protocol::schema::RESERVED_HOOKS;

impl BoothType {
    /// Define a script type executed by a effector carrier (JSON-lines
    /// codec — the default).
    pub fn script(
        name: impl Into<String>,
        language: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            body: Body::Script {
                language: language.into(),
                source: source.into(),
                encoding: Encoding::default(),
            },
            idle_ttl: None,
            max_exec: None,
            hooks: BTreeMap::new(),
            receives: Vec::new(),
            concurrency: Concurrency::Queued,
            emits: Vec::new(),
            dispatches: Vec::new(),
        }
    }

    /// Declare the frame codec of a PROCESS-carrier booth (ADR-0037 §2 —
    /// dual-protocol): `Acc` switches the induction/exec channel to
    /// acc values (self-delimited, no line terminator). A declaration
    /// error, not a silent downgrade: the nushell fifo shape rejects an
    /// Acc spec at spawn (nu has no acc codec). Inert for embedded
    /// carriers (they carry no channel).
    pub fn encoded(mut self, encoding: Encoding) -> Self {
        match &mut self.body {
            Body::Script { encoding: e, .. } | Body::Remote { encoding: e, .. } => *e = encoding,
            Body::Rust(_) => {}
        }
        self
    }

    /// Declare an event subscription binding the payload field that
    /// carries the instance key (`Field` shape — the zero-scan form).
    pub fn on(mut self, event: impl Into<String>, key_field: impl Into<String>) -> Self {
        self.receives.push(ReceiveDecl {
            event: event.into(),
            entry: None,
            resolution: RouteResolution::Field(key_field.into()),
            wildcard: false,
            auth: false,
            delivery: Delivery::Durable,
            priority: 0,
        });
        self
    }

    /// `on`, for a subscription whose entry is NOT its event name: the booth is called as
    /// `entry` whenever `event` fires. The marker case — subscribe to `ui:add-to-cart`, call
    /// `add_to_cart` — is the reason this exists.
    pub fn on_as(
        mut self,
        event: impl Into<String>,
        key_field: impl Into<String>,
        entry: impl Into<String>,
    ) -> Self {
        self.receives.push(ReceiveDecl {
            event: event.into(),
            entry: Some(entry.into()),
            resolution: RouteResolution::Field(key_field.into()),
            wildcard: false,
            auth: false,
            delivery: Delivery::Durable,
            priority: 0,
        });
        self
    }

    /// Declare a scan subscription (Phase 4.13): targets resolve by
    /// scanning `index` over `collection` with the effector taken from the
    /// payload's `probe_field` — one hit row per target, fan-out natural.
    pub fn on_resolve(
        mut self,
        event: impl Into<String>,
        collection: impl Into<String>,
        index: impl Into<String>,
        probe_field: impl Into<String>,
    ) -> Self {
        self.receives.push(ReceiveDecl {
            event: event.into(),
            entry: None,
            resolution: RouteResolution::Scan {
                collection: collection.into(),
                index: index.into(),
                probe_field: probe_field.into(),
            },
            wildcard: false,
            auth: false,
            delivery: Delivery::Durable,
            priority: 0,
        });
        self
    }

    /// Declare a wildcard (prefix) subscription — singleton consumer.
    pub fn on_wildcard(mut self, pattern: impl Into<String>) -> Self {
        self.receives.push(ReceiveDecl {
            event: pattern.into(),
            entry: None,
            resolution: RouteResolution::Singleton,
            wildcard: true,
            auth: false,
            delivery: Delivery::Durable,
            priority: 0,
        });
        self
    }

    /// Say the declaration just made is served only to senders with a bound user. A chained
    /// modifier, not another `on*` variant: the event is already named by the declaration above
    /// it, and naming it once is the whole point of the field living on `ReceiveDecl`.
    pub fn gated(mut self) -> Self {
        if let Some(last) = self.receives.last_mut() {
            last.auth = true;
        }
        self
    }

    /// Say the declaration just made is kept only while it is current (ADR-0058 §1): no MQData
    /// row, no cursor, no replay — a job onto the instance's own queue. A chained modifier for
    /// the same reason `gated` is one: the event is already named by the declaration above it.
    pub fn transient(mut self) -> Self {
        if let Some(last) = self.receives.last_mut() {
            last.delivery = Delivery::Transient;
        }
        self
    }

    /// Declare a per-type idle TTL (residency policy). See the field doc.
    /// Execution budget per job (ADR-0016 revised §4): a watchdog reclaim
    /// entry fires when one job exceeds it — evict + fail the reply.
    pub fn with_max_exec(mut self, budget: Duration) -> Self {
        self.max_exec = Some(budget);
        self
    }

    pub fn with_idle_ttl(mut self, ttl: Duration) -> Self {
        self.idle_ttl = Some(ttl);
        self
    }

    /// Register a lifecycle hook by its RESERVED name (ADR-0043 §3): the
    /// construction-side equivalent of the script's `ctx.on("__sleep", h)`.
    /// An unknown name is a declaration error, never a silent entry.
    pub fn hook(mut self, name: impl Into<String>, handler: Arc<Handler>) -> Self {
        let name = name.into();
        assert!(
            RESERVED_HOOKS.contains(&name.as_str()),
            "hook name `{name}` is not reserved (allowed: {RESERVED_HOOKS:?})"
        );
        self.hooks.insert(name, HookBody::Compiled(handler));
        self
    }

    /// Seed a DECLARED hook (script body): the name crossed the introspected
    /// schema; the handler lives in the resident VM (engine.register seeds
    /// these — not a user surface).
    pub fn hook_declared(mut self, name: impl Into<String>) -> Self {
        let name = name.into();
        assert!(
            RESERVED_HOOKS.contains(&name.as_str()),
            "hook name `{name}` is not reserved (allowed: {RESERVED_HOOKS:?})"
        );
        self.hooks.insert(name, HookBody::Declared);
        self
    }

    /// Declare a POOL of `slots` executors (ADR-0046): calls up to
    /// `slots` run side by side, and a call past that waits.
    pub fn concurrent(mut self, slots: usize) -> Self {
        self.concurrency = Concurrency::Pool {
            slots: slots.max(1),
        };
        self
    }

    /// Declare that ONE executor serves every call at once (ADR-0046):
    /// no queue, no second process. Only a carrier that pairs replies with their
    /// requests can do it — an induction child can; an embedded interpreter
    /// cannot, and says so with an error rather than a silent queue.
    pub fn unbounded(mut self) -> Self {
        self.concurrency = Concurrency::Unbounded;
        self
    }

    /// Declare that this type may publish `event` (ADR-0065 §1): a name or a pattern.
    pub fn declares_emit(mut self, event: impl Into<String>) -> Self {
        self.emits.push(event.into());
        self
    }

    /// Declare a dispatch point this type may call (ADR-0065 §4).
    pub fn declare_dispatch(mut self, decl: DispatchDecl) -> Self {
        self.dispatches.push(decl);
        self
    }

    /// Give the declaration just made a `priority` (ADR-0065 §3): the order among
    /// subscribers sharing one pattern. Specificity precedes it.
    pub fn with_priority(mut self, priority: u32) -> Self {
        if let Some(last) = self.receives.last_mut() {
            last.priority = priority;
        }
        self
    }

    /// Does this type's `emits` surface admit `event` (ADR-0065 §2)? An undeclared
    /// name is refused; a declared pattern admits what it matches.
    pub fn declares_emit_of(&self, event: &str) -> bool {
        self.emits
            .iter()
            .any(|pat| event_name::matches(pat, event))
    }
}

/// Parse the declared event surface (`emits`, `dispatches`) out of an `interface_schema`
/// into the type (ADR-0065 §1). Shared by the engine's introspection merge and the realm's
/// declaration door; idempotent, so both may run on the same type without duplicating entries.
pub fn apply_event_surface(booth: &mut BoothType, schema: &serde_json::Value) -> anyhow::Result<()> {
    if let Some(emits) = schema.get("emits").and_then(|e| e.as_array()) {
        for (i, v) in emits.iter().enumerate() {
            let name = v
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("emits[{i}]: a string event name or pattern"))?;
            if event_name::is_pattern(name) {
                event_name::validate_pattern(name)
                    .map_err(|e| anyhow::anyhow!("emits[{i}]: {e}"))?;
            } else {
                event_name::validate_name(name).map_err(|e| anyhow::anyhow!("emits[{i}]: {e}"))?;
            }
            let name = event_name::canonical(name);
            if !booth.emits.contains(&name) {
                booth.emits.push(name);
            }
        }
    }
    if let Some(dispatches) = schema.get("dispatches").and_then(|d| d.as_object()) {
        for (event, spec) in dispatches {
            let event_c = event_name::canonical(event);
            if event_name::is_pattern(&event_c) {
                event_name::validate_pattern(&event_c)
                    .map_err(|e| anyhow::anyhow!("dispatches['{event}']: {e}"))?;
            } else {
                event_name::validate_name(&event_c)
                    .map_err(|e| anyhow::anyhow!("dispatches['{event}']: {e}"))?;
            }
            let mode = match spec.get("mode").and_then(|m| m.as_str()) {
                Some("all") => DispatchMode::All,
                Some("first") => DispatchMode::First,
                Some("read") => DispatchMode::Read,
                Some(other) => anyhow::bail!(
                    "dispatches['{event}'].mode: `{other}` is not one of all / first / read"
                ),
                None => anyhow::bail!(
                    "dispatches['{event}']: `mode` is required (all / first / read)"
                ),
            };
            let required = spec
                .get("required")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let reply = spec
                .get("reply")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if !booth.dispatches.iter().any(|d| d.event == event_c) {
                booth.dispatches.push(DispatchDecl {
                    event: event_c,
                    mode,
                    required,
                    reply,
                });
            }
        }
    }
    Ok(())
}

/// Narrow alias so the public API stays readable without a futures dep.
pub mod call;
pub mod event_name;
pub mod lifecycle;
pub mod persist;
pub mod store_emit;
pub mod resource;
pub use persist::PersistedBooth;
pub use resource::ResourceOp;
pub use store_emit::{StoreOp, StoreOpKind};

pub mod futures_boxed {
    pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
}

/// Per-instance context. ADR-0011 (errata through 2026-09-29): exactly
/// store / invoke / iterate(+dispose) — the former `ctx.metadata` was
/// withdrawn (ADR-0025), the point-state model replaced by type-scoped
/// collections (ADR-0026 §3).
pub struct Ctx {
    /// This instance's identity: (booth type, instance key). Answers who
    /// serially processes this message (ADR-0026) — storage addressing
    /// lives in the type's declared collections (the store_emit handle),
    /// never in this struct.
    pub self_id: InstanceId,
    /// WHO EMITTED the message this ctx is answering — the emitting booth's TYPE, stamped by the
    /// venue at emit time (it is the venue's own knowledge: it routed the event). `None` for a
    /// direct call and for anything emitted before this fact existed. A subscriber that has to tell
    /// one speaker from another (a fan-in queue, a per-booth cache) reads it here instead of asking
    /// every application to write its own name into its payloads.
    pub origin: Option<String>,
    /// Call surface — the single controlled path (ADR-0011).
    invoke: Invoke,
    /// Streaming call surface (ADR-0034): iterate/dispose ride the same
    /// dispatch machinery as invoke — a stateful producer pulled by the
    /// consumer. `None` only on the introspection ctx (no realm to
    /// dispatch against); a booth handler always has it.
    iterate: Option<iterate_handle::IterateHandle>,
    /// Publish into the MQ plane (ADR-0043 §2): the realm injects a
    /// closure that upgrades Weak (same retain discipline as dispatch)
    /// and captures the emitter as this ctx's TYPE name — publishing is
    /// instance-free. `None` on the introspection ctx.
    emit: Option<emit_handle::EmitHandle>,
    /// Type-scoped storage executor (ADR-0026 §3): one entry carrying okm
    /// Collection ops as data (`ctx.store.emit(op)`). The runtime injects
    /// the handle bound to the OWNING TYPE's ns — cross-type access is not
    /// expressible through it. `None` when the runtime has no storage plan
    /// for the type (no declared collections → no storage surface).
    store_emit: Option<store_emit_handle::StoreEmitHandle>,
    /// `ctx.resource` (ADR-0048/0049): the venue's own answer, when this Ctx belongs to code the
    /// venue contains. `None` = nobody bound one, and the guest is told the fn is not bridged.
    resource: Option<resource_handle::ResourceHandle>,
    /// The persisted interface_schema copy (uploaded version, 4.5b
    /// lifecycle). `None` = the type declared none.
    interface_schema: Option<Value>,
    /// Event-addressed call faces (ADR-0065 §4): `ctx.dispatch` / `ctx.dispatch_async`.
    /// `None` only on the introspection ctx.
    event_dispatch: Option<event_dispatch_handle::EventDispatchHandle>,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct InstanceId {
    pub booth_type: String,
    /// Instance key: identity within the type (session_id, node_id, ...).
    /// A variant, never a string (ADR-0042): the singleton is a variant,
    /// so no payload key can alias into it — `Named` values carry no
    /// reservation at all.
    pub key: InstanceKey,
}

/// The instance key's structured form (ADR-0042). Twin of the MQ plane's
/// `mq::InstanceKey` slice marker — deliberately isomorphic (the slice
/// value IS the instance key), a distinct type because the two live on
/// different planes (MQ / call model).
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum InstanceKey {
    /// The type's singleton instance (at most one; needs no name).
    Singleton,
    /// A named instance — the routing value the payload carried.
    Named(String),
}

impl InstanceKey {
    /// The script/ctx-face rendering (ADR-0042): a named instance is its
    /// key text; the singleton renders as the EMPTY string — it has no
    /// name, and an empty string is documented rather than a reserved
    /// literal. The inverse is `InstanceKey::parse`.
    pub fn render(&self) -> &str {
        match self {
            InstanceKey::Singleton => "",
            InstanceKey::Named(k) => k,
        }
    }
    /// The ctx-string inverse: `""` is the singleton, anything else is a
    /// named instance. Round-trips with `render` by construction.
    pub fn parse(s: &str) -> Self {
        if s.is_empty() {
            InstanceKey::Singleton
        } else {
            InstanceKey::Named(s.to_string())
        }
    }
}

impl std::fmt::Display for InstanceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.render())
    }
}

/// Invoke capability: held privately, exposed via `Ctx::invoke`. Target
/// resolution is registry-declared (ADR-0011); the realm fills this in.
#[derive(Clone)]
pub struct Invoke {
    dispatch: dispatch_handle::DispatchHandle,
}

pub mod dispatch_handle {
    use super::*;
    pub type DispatchHandle = Arc<
        dyn Fn(InstanceId, &str, Value) -> futures_boxed::BoxFuture<'static, anyhow::Result<Value>>
            + Send
            + Sync,
    >;
}

/// One stream verb for the iterate dispatch path (ADR-0034). Only
/// Start names a target — the realm mints the stream id and the
/// registry resolves Next/Dispose back to the producer, so the cursor
/// and the script host fns route by id alone after start (the id is
/// unguessable and globally scoped within the realm — a stream is an
/// addressing fact, never a permission you re-present).
pub enum IterateOp {
    Start {
        target: InstanceId,
        handler: String,
        args: Value,
    },
    Next {
        stream_id: String,
    },
    Dispose {
        stream_id: String,
    },
}

pub mod iterate_handle {
    use super::*;
    pub type IterateHandle = Arc<
        dyn Fn(IterateOp) -> futures_boxed::BoxFuture<'static, anyhow::Result<Value>> + Send + Sync,
    >;
}

pub mod event_dispatch_handle {
    use super::*;
    /// The event-addressed call faces (ADR-0065 §4): `ctx.dispatch` (wait) and
    /// `ctx.dispatch_async` (completion job). `wait = true` runs the round inline and answers
    /// the entry list; `wait = false` mints a pending call and answers the realm call id.
    pub type EventDispatchHandle = Arc<
        dyn Fn(bool, String, Value) -> futures_boxed::BoxFuture<'static, anyhow::Result<Value>>
            + Send
            + Sync,
    >;
}

pub mod emit_handle {
    use super::*;
    /// Publish one event into the MQ plane (ADR-0043 §2). Async like the
    /// dispatch/iterate handles: route resolution awaits, sends are
    /// fire-and-forget MPSC.
    pub type EmitHandle = Arc<
        dyn Fn(String, Value) -> futures_boxed::BoxFuture<'static, anyhow::Result<()>>
            + Send
            + Sync,
    >;
}

/// The per-pull wire envelope (ADR-0034 §1, unified by ADR-0036 §1):
/// a typed `done` field, always present, never a sentinel value; a
/// terminal round may carry `value` (invoke is the stream whose first
/// reply is terminal — `Realm::call` is Start+unwrap sugar), a
/// non-terminal round carries `item`. `item` is legal only with
/// `done: false`, `value` only with `done: true` — enforced, not
/// convention. (failure is a value, ADR-0012 — mid-stream errors
/// surface through the Result the cursor hands back, not a second
/// channel in the envelope).
#[derive(Clone, Debug, PartialEq)]
pub struct Envelope {
    pub done: bool,
    pub item: Option<Value>,
    pub value: Option<Value>,
}

impl Envelope {
    /// Decode the JSON envelope a executor returned. Structural errors
    /// (non-object, missing `done`, cross-field violations) are failure
    /// values — the pull itself failed, distinct from a mid-stream
    /// producer error. The generator-mode null reply is gone (ADR-0036
    /// — the pull that starts a stream answers its first envelope).
    pub fn from_value(v: &Value) -> anyhow::Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("iterate: envelope must be an object, got {v}"))?;
        let done = obj.get("done").and_then(|d| d.as_bool()).ok_or_else(|| {
            anyhow::anyhow!("iterate: envelope needs a boolean `done` field, got {v}")
        })?;
        let item = obj.get("item").cloned();
        let value = obj.get("value").cloned();
        if done && item.is_some() {
            anyhow::bail!(
                "iterate: envelope with `done: true` must not carry an `item` (ADR-0036)"
            );
        }
        if !done {
            if item.is_none() {
                anyhow::bail!(
                    "iterate: envelope with `done: false` must carry an `item` (ADR-0036)"
                );
            }
            if value.is_some() {
                anyhow::bail!("iterate: `value` is legal only with `done: true` (ADR-0036)");
            }
        }
        Ok(Envelope { done, item, value })
    }

    /// The terminal envelope an invoke fast path produces: the value
    /// wrapped for a reply channel that carries envelopes end to end.
    pub fn terminal(value: Option<Value>) -> Value {
        match value {
            Some(v) => serde_json::json!({ "done": true, "value": v }),
            None => serde_json::json!({ "done": true }),
        }
    }

    /// The consume-one-value unwrap (ADR-0036 §1/§3): a reply channel
    /// carries envelopes end to end, a value consumer terminal-unwraps.
    /// A non-terminal reply is the invoke misuse named as a protocol
    /// error — a caller wanting items iterates, not unwraps.
    pub fn unwrap_terminal(v: Value) -> anyhow::Result<Value> {
        let env = Envelope::from_value(&v)?;
        if !env.done {
            anyhow::bail!("call: first reply is not terminal — a value consumer must iterate the stream (ADR-0036)");
        }
        Ok(env.value.unwrap_or(Value::Null))
    }
}

/// A live stream cursor (ADR-0034, unified envelope ADR-0036): the
/// consumer's handle to a producer executor's state. Lazily started — the
/// first `next()` sends Start (the stream id is minted by the realm) and
/// then pulls; every later `next()` pulls. Stream association derives
/// from `done`, never from a positional field-presence heuristic (0036
/// §4): a non-terminal first reply MUST carry the realm-minted
/// `stream_id`; a terminal first reply carries none (the stream never
/// opened — that reply IS an invoke). Exhaustion is terminal: pulls
/// after `done: true` are rejected. Abandoning mid-stream requires
/// `dispose()` in carriers without a destructor hook; the python
/// wrapper sends it automatically on GeneratorExit. A stream never
/// disposed is released by residency eviction, not by magic.
pub struct StreamCursor {
    iterate: iterate_handle::IterateHandle,
    target: InstanceId,
    handler: String,
    args: Value,
    /// Set after a NON-terminal Start reply: the realm-minted stream
    /// id. The id alone routes Next/Dispose (the realm's registry owns
    /// the binding). A terminal first reply leaves it None — there is
    /// no stream to route to.
    stream_id: Option<String>,
    done: bool,
    /// The terminal round's `value`, once seen (ADR-0036 §3: the
    /// explicit-consumer accessor — the native sugars deliberately do
    /// NOT consume it; iterate a stream for items, call (or pull
    /// explicitly) for a value).
    value: Option<Value>,
}

impl StreamCursor {
    pub(crate) fn new(
        iterate: iterate_handle::IterateHandle,
        target: InstanceId,
        handler: String,
        args: Value,
    ) -> Self {
        Self {
            iterate,
            target,
            handler,
            args,
            stream_id: None,
            done: false,
            value: None,
        }
    }

    /// Pull one envelope. First call starts the stream — the Start
    /// round trip IS the first pull (the realm delivers the first
    /// envelope together with the minted stream id when the stream
    /// stays open).
    pub async fn next(&mut self) -> anyhow::Result<Envelope> {
        if self.done {
            anyhow::bail!("iterate: stream already exhausted");
        }
        let started = self.stream_id.is_some();
        // The stream id IS the branch: matching on it removes the
        // "checked above" expect that a separate `is_some` forced.
        let v = match self.stream_id.clone() {
            Some(id) => (self.iterate)(IterateOp::Next { stream_id: id }).await?,
            None => {
                (self.iterate)(IterateOp::Start {
                    target: self.target.clone(),
                    handler: self.handler.clone(),
                    args: self.args.clone(),
                })
                .await?
            }
        };
        let env = Envelope::from_value(&v)?;
        if env.done {
            self.done = true;
            self.value = env.value.clone();
        } else if !started {
            // Association from `done` (ADR-0036 §4): a non-terminal
            // first reply without the realm's stream id is a protocol
            // error, never a guess.
            let id = v
                .get("stream_id")
                .and_then(|s| s.as_str())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "iterate: non-terminal first reply carries no `stream_id` (ADR-0036 §4)"
                    )
                })?
                .to_string();
            self.stream_id = Some(id);
        }
        Ok(env)
    }

    /// The realm-minted stream id, once the stream has started
    /// (script-side wrappers need it to drive the host fns). `None`
    /// before start AND after a terminal first reply (invoke shape —
    /// no stream ever opened).
    pub fn stream_id(&self) -> Option<&str> {
        self.stream_id.as_deref()
    }

    /// The terminal round's value, available after `next()` returns a
    /// `done: true` envelope that carried one (ADR-0036 §1: invoke is
    /// the stream whose first reply is terminal; a generator's
    /// `return x` arrives here). `None` = no value was carried, or the
    /// stream has not terminated. Deliberately NOT consumed by the
    /// native iteration sugars — this is the explicit accessor.
    pub fn value(&self) -> Option<&Value> {
        self.value.as_ref()
    }

    /// Abandon the stream mid-flight (ADR-0034 §3). Idempotent; a
    /// stream never started (or already terminal) disposes nothing.
    pub async fn dispose(&mut self) -> anyhow::Result<()> {
        if let Some(id) = self.stream_id.take() {
            (self.iterate)(IterateOp::Dispose { stream_id: id }).await?;
        }
        self.done = true;
        Ok(())
    }
}

pub mod resource_handle {
    use super::*;
    use crate::ResourceOp;
    /// One resource ask, answered by whoever contains the code: a node over the wire, the venue
    /// in-process. Returns the local path (`get`) or the store's reference (`publish`).
    /// Sync: script host fns run inside spawn_blocking.
    pub type ResourceHandle = Arc<dyn Fn(ResourceOp) -> Result<String, String> + Send + Sync>;
}

pub mod store_emit_handle {
    use super::*;
    use crate::StoreOp;
    /// One storage instruction, executed against the owning type's ns
    /// (the runtime resolves the plan; the handle carries no addressing).
    /// Sync: script host fns run inside spawn_blocking.
    pub type StoreEmitHandle = Arc<dyn Fn(StoreOp) -> Result<Value, String> + Send + Sync>;
}

impl Invoke {
    /// Call the dispatch target and wait for its result. Used by the script
    /// ctx bridge (which blocks inside spawn_blocking).
    pub async fn call(
        &self,
        target: InstanceId,
        handler: &str,
        args: Value,
    ) -> anyhow::Result<Value> {
        (self.dispatch.clone())(target, handler, args).await
    }
}

impl Ctx {
    pub fn new(
        self_id: InstanceId,
        dispatch: dispatch_handle::DispatchHandle,
        iterate: iterate_handle::IterateHandle,
    ) -> Self {
        Self {
            self_id,
            origin: None,
            invoke: Invoke { dispatch },
            iterate: Some(iterate),
            emit: None,
            store_emit: None,
            resource: None,
            interface_schema: None,
            event_dispatch: None,
        }
    }

    /// Inject the MQ publish closure (realm-side assembly; same
    /// Weak-realm discipline as dispatch/iterate).
    /// Stamp who spoke. The venue calls this on the delivery path; a body never sets its own.
    pub fn with_origin(mut self, origin: Option<String>) -> Self {
        self.origin = origin;
        self
    }

    pub fn with_emit(mut self, handle: emit_handle::EmitHandle) -> Self {
        self.emit = Some(handle);
        self
    }

    /// Inject the event-addressed call faces (realm-side assembly; same Weak-realm
    /// discipline as emit/iterate).
    pub fn with_event_dispatch(
        mut self,
        handle: event_dispatch_handle::EventDispatchHandle,
    ) -> Self {
        self.event_dispatch = Some(handle);
        self
    }

    pub fn event_dispatch_handle(&self) -> Option<&event_dispatch_handle::EventDispatchHandle> {
        self.event_dispatch.as_ref()
    }

    /// Inject the type-scoped storage executor (realm-side assembly;
    /// booths never construct a Ctx themselves).
    pub fn with_store_emit(mut self, handle: store_emit_handle::StoreEmitHandle) -> Self {
        self.store_emit = Some(handle);
        self
    }

    /// Inject the resource answer (realm-side assembly): in-process, the venue is the node, so it
    /// mints the grant and moves the bytes itself (`realm::resource_bridge`).
    pub fn with_resource(mut self, handle: resource_handle::ResourceHandle) -> Self {
        self.resource = Some(handle);
        self
    }

    /// The resource answer, for the script host bridge.
    pub fn resource_handle(&self) -> Option<&resource_handle::ResourceHandle> {
        self.resource.as_ref()
    }

    /// Inject the persisted interface_schema copy.
    pub fn with_interface_schema(mut self, schema: Value) -> Self {
        self.interface_schema = Some(schema);
        self
    }

    /// The type-scoped storage surface: exactly one entry, `emit(op)` —
    /// okm Collection instructions as data (ADR-0026 §3). Fails when the
    /// type declared no storage (no schema → no collections → no surface).
    pub fn store(&self) -> StoreSurface<'_> {
        StoreSurface {
            emit: self.store_emit.as_ref(),
        }
    }

    /// The persisted interface_schema (uploaded copy; execution never
    /// re-introspects). `None` = not declared.
    pub fn interface_schema(&self) -> Option<&Value> {
        self.interface_schema.as_ref()
    }

    /// The raw store-emit handle (host-bridge assembly clones the Arc).
    pub fn store_emit_handle(&self) -> Option<&store_emit_handle::StoreEmitHandle> {
        self.store_emit.as_ref()
    }

    /// The single controlled call surface (ADR-0011).
    pub async fn invoke(
        &self,
        target: InstanceId,
        handler: &str,
        args: Value,
    ) -> anyhow::Result<Value> {
        (self.invoke.dispatch.clone())(target, handler, args).await
    }

    /// Publish into the MQ plane (ADR-0043 §2): fire-and-forget beyond
    /// route resolution; the emitter rides as this ctx's type name.
    /// Error on the introspection ctx (no realm).
    pub async fn emit(&self, event: &str, data: Value) -> anyhow::Result<()> {
        let emit = self
            .emit
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("ctx.emit: introspection ctx carries no realm"))?
            .clone();
        emit(event.to_string(), data).await
    }

    /// The emit handle, for the script ctx bridge (host fns drive the
    /// same closure the Rust method rides).
    pub fn emit_handle(&self) -> Option<emit_handle::EmitHandle> {
        self.emit.clone()
    }

    /// The invoke dispatch handle, for sync wrappers around `invoke`.
    pub fn invoke_handle(&self) -> dispatch_handle::DispatchHandle {
        self.invoke.dispatch.clone()
    }

    /// Begin a streaming call (ADR-0034): returns a cursor into the
    /// target handler's stateful producer. Nothing crosses until the
    /// cursor's first pull (lazy start). `dispose` is the mandatory
    /// dual — mid-stream abandonment without it is the dead-ring
    /// problem wearing a request badge (released only by eviction).
    ///
    /// Fallible because the handle is Optional: only the introspection
    /// ctx lacks it, and that ctx asking for a cursor is a caller error,
    /// not a state the runtime should panic over.
    pub fn iterate(
        &self,
        target: InstanceId,
        handler: &str,
        args: Value,
    ) -> anyhow::Result<StreamCursor> {
        let iterate = self.iterate.clone().ok_or_else(|| {
            anyhow::anyhow!("this ctx carries no iterate handle (the introspection ctx has none)")
        })?;
        Ok(StreamCursor::new(
            iterate,
            target,
            handler.to_string(),
            args,
        ))
    }

    /// The iterate dispatch handle, for the script ctx bridge (host fns
    /// drive the same machinery the Rust cursor rides).
    pub fn iterate_handle(&self) -> Option<iterate_handle::IterateHandle> {
        self.iterate.clone()
    }
}

/// The booth-visible storage surface: one method, `emit`. The op is the
/// protocol type (`StoreOp`); the runtime executes it against the type's
/// declared collections (okm Collection semantics — documents, indexes,
/// preset reduces, dynamic-segment fields).
pub struct StoreSurface<'a> {
    emit: Option<&'a store_emit_handle::StoreEmitHandle>,
}

impl StoreSurface<'_> {
    /// Execute one okm Collection instruction against the type's ns.
    pub fn emit(&self, op: StoreOp) -> Result<Value, String> {
        let f = self.emit.ok_or_else(|| {
            "this type declares no storage (no storage schema) — ctx.store is unavailable"
                .to_string()
        })?;
        f(op)
    }
}

/// One instance's queue: MPSC pipeline (Aura §1 topology). The realm owns
/// the senders; the runtime drains and runs handlers.
pub struct Queue {
    pub id: InstanceId,
    pub tx: mpsc::Sender<Job>,
    pub rx: mpsc::Receiver<Job>,
}

/// A unit of work: the stream verb + handler name + args, and the reply
/// channel (oneshot, `reply_to` semantics; the general call model lands at
/// Phase 3.5). ADR-0036 (unifies ADR-0034): every job is a stream op —
/// `Start` runs the handler as a producer, and an invoke is exactly the
/// stream whose first reply is terminal (the carrier wraps a plain
/// return into `{done:true,value}`, ADR-0036 §2). The JobKind verb
/// vocabulary retired with the protocol split.
pub struct Job {
    /// The stream verb this job carries (ADR-0036: every kind is a
    /// stream op — the Invoke kind retired with the protocol split).
    pub kind: JobKind,
    /// Stream identity: minted by the realm at Start (the same counter
    /// shape pending_calls uses), echoed by Next/Dispose.
    pub stream: String,
    /// Handler name the delivery addresses: the event name for event
    /// delivery, the caller-declared function for direct invocation.
    pub handler: String,
    pub args: Value,
    pub reply: tokio::sync::oneshot::Sender<anyhow::Result<Value>>,
}

/// The verb a Job carries (ADR-0036: the call wire rides ONE envelope
/// vocabulary — every dispatch job is a stream op riding the same
/// machinery; `call` is Start+unwrap sugar at the Realm surface, not a
/// frame kind).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Start,
    Next,
    Dispose,
}

impl Queue {
    pub fn new(id: InstanceId, capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        Self { id, tx, rx }
    }
}

/// A job traveling an event queue: handler name + args. No reply channel —
/// event delivery is fire-and-forget (an booth that must return values is
/// invoked, not emitted to). Clone: broadcast queues fan it out to every
/// subscriber.
#[derive(Clone)]
pub struct QueuedJob {
    pub handler: String,
    pub args: Value,
}

/// Live instance: queue + last-activity instant, the unit the runtime
/// loop schedules and the idle-TTL evicts.
pub struct Instance {
    pub id: InstanceId,
    pub queue: Queue,
    /// Event-queue subscriptions (Phase 4.5c step 2): one private Receiver
    /// per (event, partition) queue this instance's @on declarations bind —
    /// the per-subscription cursor that keeps consumption serial here.
    pub subscriptions: Vec<(
        (String, String),
        tokio::sync::broadcast::Receiver<QueuedJob>,
    )>,
    /// Last job arrival; the evictor compares against idle_ttl.
    pub last_activity: std::time::Instant,
    /// The account this activation runs for, as the turn's ENVELOPE stated it (`sender.user`).
    /// The realm records it once at the entrance; nothing downstream re-derives it from an id's
    /// shape, and no booth reads it — it exists so the plane can be told "whose call is this"
    /// without knowing how any other layer keys its instances.
    pub owner: Option<String>,
}

impl Instance {
    pub fn new(id: InstanceId, capacity: usize) -> Self {
        let queue = Queue::new(id.clone(), capacity);
        Self {
            id,
            queue,
            subscriptions: Vec::new(),
            last_activity: std::time::Instant::now(),
            owner: None,
        }
    }
}

/// Field map kept for handlers that want a scratch space independent of the
/// durable store (never persisted).
pub type Scratch = HashMap<String, Value>;
