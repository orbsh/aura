//! Engine assembly: config + realm + runtime. Phase 1 — store-backed ctx
//! state, idle-TTL eviction (scale-to-zero), submit-based call path.

use aura_booth::BoothType;
use aura_realm::{Realm, SharedRealm};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct Engine {
    /// The `main` realm (ADR-0050 §4): the realm the engine's own surfaces
    /// work against — CLI echo, single-node tests, the boot reload. It is an
    /// ordinary member of `realm_set` (id 1 on a fresh store), not an
    /// unprefixed default; multi-realm surfaces resolve others by name.
    pub realm: SharedRealm,
    /// The realm set (Phase 3.6 mechanism, ADR-0028 naming; binding
    /// dimension demoted to an application decision per PLAN 4.10):
    /// structural isolation — a NamedRealm handle cannot reach another
    /// realm.
    pub realm_set: Arc<aura_realm::realm_set::RealmSet>,
    /// The registration path a door hands to a job's realm — the engine's own,
    /// minus the engine (`Declaring`). Held here so every realm the engine makes
    /// reachable gets a door built the same way (ADR-0056 §C3).
    registrar: Arc<dyn aura_realm::dispatch::Registrar>,
}

impl Engine {
    /// End the engine's tasks and release its stores.
    ///
    /// Dropping an `Engine` stops NOTHING by itself: every realm task holds `Arc`s of the mq store,
    /// and fjall allows one writer per path — a second `start` in the same process fails `Locked`
    /// while the first engine's tasks are still running. This is the counterpart to `start`: abort
    /// each realm's tasks, wait for what they captured to be dropped, then let the value go.
    ///
    /// It is a stop, not a drain: a frame in flight is aborted, not awaited. A process that means to
    /// serve again after this has no in-memory state to carry — the store is the truth.
    pub async fn stop(self) {
        let names = self.realm_set.live().await.unwrap_or_default();
        for name in names {
            if let Ok(named) = self.realm_set.open(&name).await {
                let tasks = named.realm().lock().await.tasks.clone();
                tasks.shutdown().await;
            }
        }
        let tasks = self.realm.lock().await.tasks.clone();
        tasks.shutdown().await;
        drop(self);
    }

    /// Start the engine: resolve the state store from config, spawn the
    /// idle evictor. Boot errors on engine/feature mismatches (PLAN Phase 4
    /// matrix: an engine chosen without its feature compiled in fails at
    /// boot, never silently falls back).
    pub async fn start(config: &aura_config::EngineConfig) -> anyhow::Result<Self> {
        let mq = Self::open_planes(&config.engine, config.data_dir.clone(), &config.node_id)?;
        let cursor_ttl = Duration::from_secs(config.cursor_ttl_secs);
        // Realms share the SAME okm engine (one fjall keyspace); each
        // realm derives a prefix-bound handle at construction —
        // state documents AND mq tables ride it (ADR-0018 steps 1+2).
        let realm_set = Arc::new(
            aura_realm::realm_set::RealmSet::with_mq_and_code_base(
                mq,
                config.code_base_url.clone(),
            )
            .with_cursor_ttl(cursor_ttl)
            .with_venue(config.venue.clone()),
        );
        // ADR-0050 §4: there is no unprefixed realm. `main` is an ordinary
        // persisted realm in the set — opened by name, prefixed by id like
        // every other one — and IT is the handle the engine's own surfaces
        // (register/emit/call, the boot reload) work against. Nothing here
        // writes a key that belongs to no realm.
        // The realm this engine works against is the CONFIG's (ADR-0028: a
        // deployment names it); the default is `main`, the name the realm set
        // creates at boot. The field had no reader until now.
        let main = realm_set.open(&config.realm).await?;
        let realm: SharedRealm = main.realm();
        let main_store = main.store();
        let realm_tasks = realm.lock().await.tasks.clone();
        Realm::spawn_evictor(&realm, &realm_tasks);
        // Boot reload (Phase 4.5b): persisted script booths re-register from
        // the meta store — definitions outlive the process.
        let engine = Self {
            realm: realm.clone(),
            realm_set,
            registrar: std::sync::Arc::new(Declaring),
        };
        // The job door (ADR-0056): this realm's booths may hand it a job. It is
        // installed HERE, on the realm a booth lives in, and nowhere else — the
        // realms `Dispatch` mints for a job are built without one.
        {
            engine.install_door(&engine.realm).await;
        }
        // Boot reload (ADR-0025 Plan A): definitions live in the DATA
        // plane's okm instance (booth_defs beside mq/state) — which is
        // `main`'s own slice of the keyspace (ADR-0050): the plan's rows are
        // read from the realm prefix they were written under.
        // The stored schema IS the declaration (4.5b: introspect ONCE, at
        // upload). Re-introspecting at boot asked the carrier a second time and
        // wrote the answer back — a boot whose carrier could not answer erased
        // the type's schema, its routes and its `ctx.store` plan. The row wins.
        // ADR-0065 §4: boot reload loads every persisted type as ONE batch and validates the
        // event surface after it (a required point's subscriber may be another persisted type).
        {
            engine.realm.lock().await.deferred_surface_validation = true;
        }
        for def in aura_realm::meta::load_all(&main_store)? {
            engine
                .register_into_with(&engine.realm, def.to_type(), def.schema.clone())
                .await?;
        }
        {
            let mut r = engine.realm.lock().await;
            r.deferred_surface_validation = false;
            r.validate_event_surface()?;
        }
        Ok(engine)
    }

    /// The data plane as ONE okm engine (ADR-0018 steps 1+2): the
    /// "aura_mq" okm keyspace carries BOTH the mq tables and the booth
    /// state documents — one engine, one keyspace, ns-isolated tables.
    /// Fjall opens its own database (single directory). The meta plane
    /// keeps the separate JSON SharedStore (PersistedBooth records).
    fn open_planes(
        engine: &aura_config::Engine,
        dir: Option<std::path::PathBuf>,
        node_id: &str,
    ) -> anyhow::Result<aura_realm::mq::MqStore> {
        match engine {
            aura_config::Engine::Memory => Ok(aura_realm::mq::MqStore::mem()),
            aura_config::Engine::Fjall => {
                #[cfg(feature = "fjall")]
                {
                    let path =
                        dir.unwrap_or_else(|| std::env::temp_dir().join(format!("aura-{node_id}")));
                    let db = fjall::Database::create_or_recover(fjall::Config::new(&path))
                        .map_err(|e| anyhow::anyhow!("fjall open {path:?}: {e}"))?;
                    let mq_store = okm_core::FjallStore::from_db(db, "aura_mq")
                        .map_err(|e| anyhow::anyhow!("fjall mq keyspace {path:?}: {e}"))?;
                    let mq_store = aura_realm::mq::MqStore::fjall(mq_store);
                    // The plane-version gate (ADR-0040 Update): a store
                    // written by an older layout decodes its old rows as
                    // the NEW low-block tables (the renumbering placed the
                    // new meta band on the old event plane's numbers) —
                    // the silent-decode failure mode the number-reuse
                    // discipline exists to prevent. Refuse the boot with
                    // the wipe instruction instead.
                    match aura_realm::meta::plane_version_of(&mq_store)? {
                        None => aura_realm::meta::write_plane_version(&mq_store)?,
                        Some(v) if v == aura_realm::meta::PLANE_VERSION => {}
                        Some(v) => anyhow::bail!(
                            "data-plane layout mismatch: store at {path:?} was written by plane version {v}, \
                             this binary expects {} — the low-block renumbering (ADR-0040/0041) retired the old \
                             bands, and the persisted booth definitions + code blobs are invalid with them. \
                             WIPE the store (delete the data directory) and re-register the booth types; \
                             durable state rides the type's collections, which the wipe also resets.",
                            aura_realm::meta::PLANE_VERSION
                        ),
                    }
                    Ok(mq_store)
                }
                #[cfg(not(feature = "fjall"))]
                {
                    let _ = (engine, dir, node_id);
                    anyhow::bail!("engine=fjall requires building with the `fjall` feature")
                }
            }
        }
    }
}
impl Engine {
    /// Override the idle TTL (realm-wide default; per-type TTL overrides
    /// this — see `BoothType::with_idle_ttl`).
    pub fn with_idle_ttl(self, ttl: Duration) -> Self {
        if let Ok(mut r) = self.realm.try_lock() {
            r.idle_ttl = ttl;
        }
        self
    }

    /// Declare (or replace) what this venue offers for one kind (ADR-0048/0049).
    ///
    /// A grant is a ROW in this venue's own okm table (ns 36), not a line in a config file: it can be
    /// changed while the venue runs, and the surface that changes it is the plane's management API
    /// rather than a deploy. That is the whole distinction the model rests on — a SCRIPT cannot
    /// create one (there is no ctx arm for it), an operator can, and the difference between those two
    /// parties is who holds the plane's admin face.
    ///
    /// The credential is handed in as a VALUE once and lives in the registry's separate table (ns
    /// 38) afterwards; reading the grant never reads the key, which is why they are two namespaces.
    pub async fn declare_grant(
        &self,
        kind: &str,
        grant: aura_realm::resources::Grant,
        secret: Option<&str>,
    ) -> anyhow::Result<()> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let r = self.realm.lock().await;
        r.resources.declare(kind, &grant, now_ms)?;
        if let Some(value) = secret {
            r.resources.secret(kind, value)?;
        }
        Ok(())
    }

    /// Every declared grant, in the kind vocabulary's order — what a management surface lists. The
    /// credential is not part of an answer: a grant names its key, it does not carry it.
    pub async fn grants(&self) -> anyhow::Result<Vec<(String, serde_json::Value)>> {
        let r = self.realm.lock().await;
        r.resources.declared()
    }

    /// Withdraw a kind: the grant row AND its credential. `ctx.resource` then answers that kind the
    /// way it answers one that was never declared — by name — because a withdrawn grant that still
    /// resolved would be a grant nobody can see in the listing.
    pub async fn revoke_grant(&self, kind: &str) -> anyhow::Result<()> {
        let r = self.realm.lock().await;
        r.resources.revoke(kind)
    }

    /// Register an booth type with this engine's realm.
    ///
    /// For script types (python/steel/wasm), the registration runs the
    /// script's `interface_schema()` introspection ONCE and adopts
    /// declared metadata into the type definition — `lifecycle.idle_ttl`
    /// seeds `BoothType.idle_ttl` when the host did not set one
    /// explicitly. The host-side builder always wins over the script
    /// declaration (explicit > introspected). The script never touches
    /// the engine: introspection is a pure function the host calls,
    /// direction is host ← script.
    /// Give one realm a door (ADR-0056 §C3).
    ///
    /// One door PER REALM, not one shared handle: a door seeds a job's realm
    /// from the realm its caller lives in, so a shared handle would seed every
    /// job from whichever realm was installed last.
    async fn install_door(&self, realm: &SharedRealm) {
        let door = std::sync::Arc::new(aura_realm::dispatch::Door::new(
            &self.realm_set,
            realm,
            self.registrar.clone(),
        ));
        realm.lock().await.set_door(door);
    }

    /// Open a realm and make it dispatchable.
    ///
    /// Every realm the engine makes reachable by NAME comes through here, which
    /// is what makes "a booth in any realm the engine opened can dispatch" a
    /// property rather than a thing each caller remembers (ADR-0056 §C3). A
    /// realm opened directly on `realm_set` still has no door: that is not the
    /// engine making it reachable, and a booth there is outside its registry.
    async fn realm_named(
        &self,
        name: &str,
    ) -> anyhow::Result<aura_realm::realm_set::NamedRealm> {
        let ns = self.realm_set.open(name).await?;
        self.install_door(&ns.realm()).await;
        Ok(ns)
    }

    pub async fn register(&self, booth: BoothType) -> anyhow::Result<()> {
        self.register_into(&self.realm, booth).await
    }

    /// Shared registration body: introspection + definition persistence +
    /// type registration, against the caller's realm handle (the engine's
    /// own realm, a named one, or a temporary one). `register` / `register_in`
    /// ride the same path so every kind of realm gets the same ctx.store plan
    /// (ADR-0026 §3).
    ///
    /// A TEMPORARY realm takes this path with its persistence steps SKIPPED
    /// (ADR-0050 §6, ADR-0051 §4): the definition row, the interface_schema
    /// copy it carries, the type dictionary entry and the code blob are all
    /// writes that would die with the realm. Skipping them by name here is what
    /// keeps "nothing in a temporary realm is persisted" true for the ONE code
    /// path every registration goes through, rather than for each write it
    /// happens to issue.
    pub async fn register_into(
        &self,
        realm: &aura_realm::SharedRealm,
        booth: BoothType,
    ) -> anyhow::Result<()> {
        self.register_into_with(realm, booth, None).await
    }

    /// `register_into` with the CALLER'S OWN declaration in hand — the shape a
    /// job's `BoothDecl` arrives in (ADR-0051 §1).
    ///
    /// `declared` is the `interface_schema` the caller brought (its storage
    /// collections, its receives). Introspection still runs, because it seeds
    /// lifecycle facts and the routes a SCRIPT declares; where both speak, the
    /// caller's declaration wins — it is data written for this job, while a
    /// script's answer is a courtesy read from it.
    pub async fn register_into_with(
        &self,
        realm: &aura_realm::SharedRealm,
        booth: BoothType,
        declared: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        Self::register_decl(realm, booth, declared).await
    }

    /// The registration path with none of the engine: what a dispatched job's
    /// declarations go through (ADR-0056). It reads no field of `Engine`, which
    /// is why the registrar a realm holds can be a value of its own instead of
    /// the engine — a doorway back to the engine would close a reference cycle.
    pub async fn register_decl(
        realm: &aura_realm::SharedRealm,
        mut booth: BoothType,
        declared: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        // Phase 4.5c: derive delivery routes from the introspected schema —
        // `receives` (event → key field) seeds the router per @on
        // declaration; empty key = singleton (per-event queue consumer).
        // A caller that already holds the schema (a dispatched declaration carries its
        // `interface_schema`) does not pay for a second introspection — and, more to the point,
        // must not: a declaration's schema is the one its upload produced, and re-deriving it
        // through a carrier would ask the body for facts it may not be able to answer yet.
        // Everything below (ttl, concurrency, receives, hooks) reads whichever schema won.
        let mut introspected: Option<serde_json::Value> = None;
        let venue = { realm.lock().await.venue.clone() };
        let resolved = match declared {
            Some(schema) => Some(schema),
            None => aura_realm::introspect_schema(&booth, venue.as_ref()).await,
        };
        if let Some(schema) = resolved {
            if booth.idle_ttl.is_none() {
                if let Some(ttl) = schema
                    .get("lifecycle")
                    .and_then(|l| l.get("idle_ttl"))
                    .and_then(parse_ttl)
                {
                    booth.idle_ttl = Some(ttl);
                }
            }
            // Execution budget (ADR-0016 §3c): the type declares it in the same block
            // the idle TTL rides. Without this read the declaration was inert —
            // `max_exec` existed only on the Rust builder, so a script type
            // could never have a watchdog.
            if booth.max_exec.is_none() {
                if let Some(budget) = schema
                    .get("lifecycle")
                    .and_then(|l| l.get("max_exec"))
                    .and_then(aura_booth::lifecycle::duration)
                {
                    booth.max_exec = Some(budget);
                }
            }
            // The instance's concurrency is the BOOTH's declaration (ADR-0046): a
            // body that can be re-entered says how many calls it may run at once,
            // and the host's builder wins over the script's own word (explicit >
            // introspected, the rule every lifecycle fact here follows).
            if booth.concurrency == aura_booth::Concurrency::Queued {
                match schema.get("lifecycle").and_then(|l| l.get("concurrency")) {
                    // A number is a pool size: 1 queues, n > 1 overlaps with n
                    // executors.
                    Some(serde_json::Value::Number(n)) => {
                        if let Some(slots) = n.as_u64().map(|s| usize::try_from(s).unwrap_or(1)) {
                            booth.concurrency = if slots <= 1 {
                                aura_booth::Concurrency::Queued
                            } else {
                                aura_booth::Concurrency::Pool { slots }
                            };
                        }
                    }
                    // `"unbounded"` is the word for "one executor, no queue".
                    Some(serde_json::Value::String(s)) if s == "unbounded" => {
                        booth.concurrency = aura_booth::Concurrency::Unbounded;
                    }
                    _ => {}
                }
            }
            // Introspected declarations land ON THE TYPE (one declaration
            // surface); register_type assembles routes as a side effect.
            // Phase 4.13: each event's resolution is declared per event —
            // `resolve` (scan reference), `key` (payload field), or NEITHER
            // (= singleton delivery; no type-wide default, ADR-0038 §3).
            if let Some(receives) = schema.get("receives").and_then(|r| r.as_object()) {
                for (event, spec) in receives {
                    // ADR-0065: an exact receive key is a name, not a pattern.
                    aura_booth::event_name::validate_name(event).map_err(|e| anyhow::anyhow!("{e}"))?;
                    if let Some(resolve) = spec.get("resolve") {
                        let get = |f: &str| {
                            resolve.get(f).and_then(|v| v.as_str()).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "receives['{event}'].resolve: missing string field `{f}`"
                                )
                            })
                        };
                        booth = booth.on_resolve(
                            event.clone(),
                            get("collection")?,
                            get("index")?,
                            get("probe_field")?,
                        );
                    } else {
                        let key_field = spec.get("key").and_then(|k| k.as_str()).unwrap_or("");
                        // A declaration may bind an ENTRY separately from the event it
                        // subscribes to: the marked-stream case — subscribe to
                        // `ui:add-to-cart`, be called as `add_to_cart`.
                        match spec.get("entry").and_then(|h| h.as_str()) {
                            Some(entry) => booth = booth.on_as(event.clone(), key_field, entry),
                            None => booth = booth.on(event.clone(), key_field),
                        }
                    }
                    // THE SCRIPT'S OWN `auth` RIDES ITS EVENT DECLARATION (`@on(..., auth=True)`,
                    // `(on event (hash "auth" #t) handler)`): the carrier derives it per receive,
                    // and it lands on the same declaration the event name is written on.
                    if spec.get("auth").and_then(serde_json::Value::as_bool) == Some(true) {
                        booth = booth.gated();
                    }
                    // ADR-0058 §1: the delivery class rides the same declaration. A script's
                    // `@on(..., transient=True)` reaches here as the spec's `transient` key.
                    if spec.get("transient").and_then(serde_json::Value::as_bool) == Some(true) {
                        booth = booth.transient();
                    }
                    // ADR-0065 §3: priority orders subscribers sharing one pattern.
                    if let Some(p) = spec
                        .get("priority")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|p| u32::try_from(p).ok())
                    {
                        booth = booth.with_priority(p);
                    }
                }
            }
            if let Some(wildcards) = schema.get("wildcard_receives").and_then(|w| w.as_array()) {
                for (i, entry) in wildcards.iter().enumerate() {
                    // A wildcard entry is an OBJECT naming its pattern and knobs
                    // (`{"pattern": "ui:*", "auth": true}`) or, from a hand-written
                    // declaration, the bare pattern. Both name one route; the object is how a
                    // script's `(on "ui:*" (hash "auth" #t) h)` reaches here at all, since a
                    // string had nowhere to put the gate.
                    let (pattern, auth, transient, key, bound) = match entry {
                        serde_json::Value::String(p) => (p.as_str(), false, false, None, None),
                        serde_json::Value::Object(map) => {
                            let p = map.get("pattern").and_then(|p| p.as_str()).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "wildcard_receives[{i}]: an object entry names its `pattern`"
                                )
                            })?;
                            let auth = map
                                .get("auth")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            let transient = map
                                .get("transient")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            // A wildcard route is an ADDRESS: the field that picks the instance
                            // travels with it, exactly as it does on an exact receive.
                            let key = map
                                .get("key")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string);
                            // The name the body bound the handler under, when it differs from the
                            // dispatch fallback: a wildcard script binds under the PATTERN, and
                            // the delivered event's concrete name is no function at all.
                            let bound = map
                                .get("entry")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string);
                            (p, auth, transient, key, bound)
                        }
                        _ => anyhow::bail!(
                            "wildcard_receives[{i}]: a pattern string, or an object with `pattern`"
                        ),
                    };
                    // ADR-0065: a pattern is whole-segment wildcards on a segmented name.
                    aura_booth::event_name::validate_pattern(pattern)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    booth = booth.on_wildcard(pattern);
                    if let Some(decl) = booth.receives.last_mut() {
                        if let Some(key) = key {
                            decl.resolution = aura_booth::RouteResolution::Field(key);
                        }
                        decl.entry = bound;
                    }
                    if auth {
                        booth = booth.gated();
                    }
                    if transient {
                        booth = booth.transient();
                    }
                    if let Some(p) = entry
                        .get("priority")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|p| u32::try_from(p).ok())
                    {
                        booth = booth.with_priority(p);
                    }
                }
            }
            // ADR-0065 §1: the declared event surface — emits and dispatch points ride the
            // interface_schema into the type (shared parse with the realm's declaration door).
            aura_booth::apply_event_surface(&mut booth, &schema)?;
            // Reserved lifecycle hooks (ADR-0043 §3): the introspected
            // `hooks` array seeds Declared entries — the handler lives in
            // the resident VM (bound under the reserved name at load); the
            // realm's eviction/reactivation dispatch calls it through the
            // executor. Script `ctx.on("__sleep", h)` is the whole flow.
            if let Some(hooks) = schema.get("hooks").and_then(|h| h.as_array()) {
                for name in hooks.iter().filter_map(|n| n.as_str()) {
                    booth = booth.hook_declared(name);
                }
            }
            // Keep the uploaded copy: it persists with the definition AND
            // seeds the ctx store plan + `ctx.interface_schema` read.
            introspected = Some(schema);
        }
        // Phase 4.5b + ADR-0025 Plan A: persist the definition as a data-plane row
        // (booth_defs beside mq/state) — definitions outlive the process, one okm
        // instance for everything.
        //
        // Both realm kinds take this path (ADR-0050 §6). What decides whether a
        // row outlives the process is the STORE, not a branch here: a persisted
        // realm's store is fjall, a temporary realm's is its own memory engine,
        // and the row is written the same way into either. One rule, two engines.
        //
        // The writes themselves are `Realm::register_definition` (aura-realm): the
        // definition row, the code blob and the type registration are one body, so
        // the crate that OWNS the realm can write a DECLARATION without naming an
        // engine (ADR-0051 §1 — a job brings its declarations as data). This door
        // adds the introspection above and nothing else; there is no second rule.
        realm
            .lock()
            .await
            .register_definition(booth, introspected)?;
        Ok(())
    }

    /// Invoke a registered booth instance (hot path convenience: wait for
    /// the value). The general entry is `call`, returning a CallSlot.
    pub async fn invoke(
        &self,
        target: aura_booth::InstanceId,
        handler: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        match self.call(target, handler, args).await? {
            aura_booth::call::Waited::Done(result) => result,
            aura_booth::call::Waited::Pending(id) => {
                anyhow::bail!(
                    "cold call returned a Pending slot to a hot caller: {}",
                    id.0
                )
            }
        }
    }

    /// The unified call (Phase 3.5): every surface — CLI, HTTP, remote
    /// Effector, booth ctx.invoke — converges here. Hot targets return
    /// Done on wait; cold targets return Pending(call_id) and the
    /// result arrives via resolve_call.
    pub async fn call(
        &self,
        target: aura_booth::InstanceId,
        handler: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<aura_booth::call::Waited> {
        // Slot construction errors (unknown type/full queue) are Err;
        // wait results — including Done(Err(timeout/handler failure)) —
        // travel inside the Waited so callers see failure as a value.
        Realm::call(&self.realm, None, target, handler, args)
            .await?
            .wait()
            .await
    }

    /// Register an booth type into a named realm (Phase 3.6 mechanism,
    /// demoted binding per PLAN 4.10; renamed namespace → realm by
    /// ADR-0028). The realm is an EXPLICIT application decision passed at
    /// the call site — construction-time prefix isolation is the
    /// mechanism; what dimension the realm binds (user, project, nothing)
    /// is the application's choice. No credential derivation exists
    /// anywhere on this path.
    pub async fn register_in(&self, realm: &str, booth: BoothType) -> anyhow::Result<()> {
        let ns = self.realm_named(realm).await?;
        // Same introspection + persistence path as register() (ADR-0026 §3:
        // the ctx.store plan resolves from the persisted interface_schema —
        // a named-realm type without it has no ctx.store surface).
        self.register_into(&ns.realm(), booth).await
    }

    /// Realm-scoped call (explicit realm name — an application decision,
    /// not a credential derivation): target resolution = realm + node
    /// alias + operation. A realm handle never sees another realm's types
    /// or events — cross-realm delivery is not expressible.
    pub async fn call_in(
        &self,
        realm: &str,
        target: aura_booth::InstanceId,
        handler: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<aura_booth::call::Waited> {
        let ns = self.realm_named(realm).await?;
        Realm::call(&ns.realm(), None, target, handler, args)
            .await?
            .wait()
            .await
    }

    /// Realm-scoped emit (explicit realm — application decision): events
    /// route only within the realm.
    pub async fn emit_in(
        &self,
        realm: &str,
        emitter: Option<&str>,
        event: &str,
        data: serde_json::Value,
    ) -> anyhow::Result<()> {
        let ns = self.realm_named(realm).await?;
        Realm::emit(&ns.realm(), emitter, event, data).await
    }

    /// Resolve a pending call (cold re-entry): framework delivers the
    /// result; unknown call_id is a no-op (completed never replay).
    pub async fn resolve_call(
        &self,
        call_id: &aura_booth::call::CallId,
        result: anyhow::Result<serde_json::Value>,
    ) -> bool {
        Realm::resolve_call(&self.realm, call_id, result).await
    }

    /// THE JOB DOOR (ADR-0051 step 2a): run a job in a temporary realm of its
    /// own, built from the declarations that travelled with it.
    ///
    /// The realm is the dispatch's, not the caller's: it is minted here, filled
    /// with the declarations, and destroyed before this returns — whatever the
    /// outcome. The caller gets the per-op answer and never a handle, because a
    /// handle would be a way to touch a realm the job no longer owns (ADR-0051 §2:
    /// a booth asks for work; the realm decides that work needs a space).
    ///
    /// The engine is passed as the `Registrar` — the job's declarations go
    /// through `register_into_with`, the same door a registered booth takes, so a
    /// temporary realm's types are written by the ONE path into the realm's own
    /// store (ADR-0050 §6).
    /// A job's frames so far, resumable: pass the last sequence number you consumed.
    ///
    /// This is the pull face of ADR-0052 — a dispatcher that is reading over a wire
    /// asks for what happened instead of being called back. `dispatcher` is the
    /// address the job was submitted to (`Job::booth`), because that is the queue the
    /// frames went into.
    pub async fn job_frames(
        &self,
        dispatcher: &str,
        job: &str,
        after_seq: u64,
    ) -> anyhow::Result<Vec<(u64, serde_json::Value)>> {
        let parent = self.realm_set.open(aura_realm::realm_set::MAIN_REALM).await?;
        aura_realm::Realm::job_frames(&parent.store(), dispatcher, job, after_seq)
    }

    /// Dispatch a job that ARRIVED: its declarations come out of the envelope's attachment
    /// (ADR-0051 §Attachments), so this is the one door — a remote submission and an in-process
    /// one take the same path, and there is no second way to hand a job a set of definitions.
    ///
    /// A caller that already holds declarations in hand (composition, a test) enters one level
    /// down at `aura_realm::dispatch::Dispatch::run`, which is this call's implementation.
    pub async fn dispatch(
        &self,
        job: &effector_protocol::Job,
    ) -> anyhow::Result<aura_realm::dispatch::JobOutcome> {
        aura_realm::dispatch::Dispatch::new(self.realm_set.as_ref(), self)
            .run_attached(job)
            .await
    }
}

/// Dispatch's registration capability, held by the ENGINE (ADR-0051 §1/§2).
///
/// The registrar a realm's job door holds (ADR-0056): the engine's registration
/// path with none of the engine.
///
/// It is deliberately a value of its own rather than `Engine`. The engine owns
/// the realm set, a realm lives in that set, and a realm holding a door that
/// held the engine would be a reference cycle: nothing would ever be freed. This
/// type reads no field of `Engine`, so the loop does not close.
pub struct Declaring;

impl aura_realm::dispatch::Registrar for Declaring {
    fn register<'a>(
        &'a self,
        realm: &'a SharedRealm,
        decl: &'a aura_realm::dispatch::BoothDecl,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>>
    {
        Box::pin(async move {
            Engine::register_decl(realm, decl.booth_type(), decl.storage.clone()).await
        })
    }
}

/// One impl, no new work: `register_into_with` IS the registration path, and the
/// declaration's own schema rides it. The boxing is the trait's (`dyn Registrar`),
/// not a second code path.
impl aura_realm::dispatch::Registrar for Engine {
    fn register<'a>(
        &'a self,
        realm: &'a SharedRealm,
        decl: &'a aura_realm::dispatch::BoothDecl,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.register_into_with(realm, decl.booth_type(), decl.storage.clone())
                .await
        })
    }
}

/// Parse lifecycle.idle_ttl from a schema value: number (seconds) or a
/// string with a mandatory unit suffix ("300s" / "5m" / "2h").
/// The `lifecycle` duration grammar, in ONE place (`aura_booth::lifecycle`):
/// `idle_ttl`, `max_exec` and `cron[].every` all read the same spelling, so a
/// booth author learns it once and a realm arming a declared schedule cannot
/// disagree with the engine reading the same block.
fn parse_ttl(v: &serde_json::Value) -> Option<std::time::Duration> {
    aura_booth::lifecycle::duration(v)
}

pub mod effectors;
pub mod host_wire;
