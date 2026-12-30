//! Registry plane: booth types, storage plans, persisted schemas.
//! Split out of lib.rs per ADR-0029.

use super::Realm;
use crate::{mq, store_exec};
use aura_booth::call::CallSpec;
use aura_booth::BoothType;
use std::time::Duration;

impl Realm {
    pub fn register_type(&mut self, booth: BoothType) {
        self.register_type_with(booth, None)
    }

    /// Registration with the upload's introspected schema IN HAND.
    ///
    /// This is where a storage plan resolves (ADR-0026), and BOTH realm kinds
    /// answer it the same way (ADR-0050 §6): ask this realm's own rows —
    /// `meta::ns_and_schema_of` — where a `BoothName` row carries the ns and a
    /// `BoothDef` row carries the interface_schema copy. A persisted realm's
    /// rows live in fjall and outlive the process; a temporary realm's rows live
    /// in its own memory engine and die with it. That is the only difference, and
    /// it is a difference of engine, not of rule.
    pub fn register_type_with(&mut self, booth: BoothType, caller_schema: Option<serde_json::Value>) {
        self.call_specs
            .entry(booth.name.clone())
            .or_insert_with(|| CallSpec::hot(Duration::from_secs(30)));
        // Storage plan resolve (ADR-0026): ns from the registry that owns this
        // realm's namespaces, the declared collections from the schema copy
        // that registry keeps. Failure = no plan = no ctx.store surface
        // (surface absence is the correct form for "declared no storage" —
        // never a panic).
        let name = booth.name.clone();
        // ONE rule for both kinds of realm (ADR-0050 §6): the ns comes from the
        // dictionary row that lives in THIS realm's own store — fjall for a
        // persisted realm, its own memory for a temporary one — so a temporary
        // realm allocates exactly like a persisted one (BOOTH_NS_BASE + id,
        // monotonic, never reclaimed) and forgets the whole dictionary when it
        // dies. The engine is the only difference between them.
        let (ns, schema) = match crate::meta::ns_and_schema_of(&self.mq, &name) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("storage plan resolve failed for `{name}`: {e}");
                (0, None)
            }
        };
        // A caller holding a schema can seed the plan when the realm's own row
        // has no copy (a Rust body registered without an upload), but the row
        // wins when it exists: it is the copy that survived the last write.
        let schema = schema.or(caller_schema);
        self.persisted_schemas.insert(name.clone(), schema.clone());
        self.store_plans.remove(&name);
        if let Some(schema) = schema {
            match store_exec::StorePlan::from_schema(ns as u16, &schema) {
                Ok(plan) => {
                    self.store_plans.insert(name.clone(), plan);
                }
                Err(e) => eprintln!("storage plan parse failed for `{name}`: {e}"),
            }
        }
        // One declaration surface per type: routes assemble from the
        // type's own `receives` as a side effect of registration. Re-
        // registration is a REPLACEMENT (hot-swap): drop the type's old
        // routes first, so the latest declaration is the only one — a
        // re-register that pushed would double-deliver every matched event.
        // Two stores: the in-memory router (matching hot path — rebuilt from
        // the persisted registry is unnecessary; the registry IS rebuilt on
        // restart through this same code from boot reload) and, for a PERSISTED
        // realm, the EventRoute table (mq): subscription facts survive restart
        // and are readable by ops without introspecting scripts.
        //
        // Both halves, for both kinds of realm: the rows go to this realm's own
        // store, so a temporary realm's routes die with it exactly as its type
        // dictionary does. Writing them is not "state that exists only to be
        // discarded" — it is the same code path, against a memory engine.
        self.router.drop_booth(&booth.name);
        if let Err(e) = mq::routes_drop_booth(&self.mq, &booth.name) {
            eprintln!("route drop failed for {}: {e}", booth.name);
        }
        // Hot replacement reaches execution too: executors hold
        // the PREVIOUS source, so instances of this type are reclaimed —
        // the next message cold-starts on the new code. Nothing is lost:
        // the instance map is a discardable hot cache (state lives in the
        // type's collections, backlog in the mq queues, replayed by
        // cursor on re-activation).
        let stale: Vec<_> = self
            .instances
            .keys()
            .filter(|(t, _)| t == &booth.name)
            .cloned()
            .collect();
        for (t, k) in stale {
            self.instances.remove(&(t.clone(), k.clone()));
            self.transient.remove(&(t.clone(), k.clone()));
            self.executors.evict(&format!("{t}/{k}"));
        }
        for decl in &booth.receives {
            match &decl.resolution {
                aura_booth::RouteResolution::Scan {
                    collection,
                    index,
                    probe_field,
                } if !decl.wildcard => {
                    self.router.on_resolve(
                        decl.event.clone(),
                        &booth.name,
                        collection.clone(),
                        index.clone(),
                        probe_field.clone(),
                    );
                }
                _ if decl.wildcard => self.router.on_wildcard_with(
                    &decl.event,
                    &booth.name,
                    decl.resolution.clone(),
                    decl.delivery,
                    decl.entry.clone(),
                ),
                // A declaration may bind an ENTRY separately from the event (`entry`):
                // subscribe to `ui:add-to-cart`, be called as `add_to_cart`.
                aura_booth::RouteResolution::Singleton => match &decl.entry {
                    Some(h) => self
                        .router
                        .on_as(decl.event.clone(), &booth.name, "", h.clone()),
                    None => self.router.on(decl.event.clone(), &booth.name, ""),
                },
                aura_booth::RouteResolution::Field(f) => match &decl.entry {
                    Some(h) => {
                        self.router
                            .on_as(decl.event.clone(), &booth.name, f.clone(), h.clone())
                    }
                    None => self.router.on(decl.event.clone(), &booth.name, f.clone()),
                },
                // A wildcard scan declaration is a category error at the
                // declaration layer; treated as the wildcard's singleton
                // delivery by the `_ if wildcard` arm above.
                _ => {}
            }
            // The declaration's auth flag becomes the route's: one name, one place, and the
            // venue's gate reads the table instead of re-parsing a schema.
            if decl.auth {
                self.router.gated(&decl.event, &booth.name);
            }
            // The delivery class becomes the route's for the same reason: one declaration, one
            // place; the emit path reads the table it already matches against.
            if decl.delivery == aura_booth::Delivery::Transient {
                self.router.transient(&decl.event, &booth.name);
            }
            // ADR-0065 §3: priority orders subscribers sharing one pattern node.
            if decl.priority != 0 {
                self.router
                    .set_priority(&decl.event, &booth.name, decl.priority);
            }
            // Written for both kinds of realm, into this realm's own store — a
            // temporary realm's route rows die with it, exactly as its type
            // dictionary does (ADR-0050 §6: one rule, two engines).
            if let Err(e) = mq::route_put_with(
                &self.mq,
                &decl.event,
                &booth.name,
                &decl.resolution,
                decl.wildcard,
                decl.delivery,
            ) {
                eprintln!(
                    "route persist failed for {}/{}: {e}",
                    decl.event, booth.name
                );
            }
        }
        self.types.insert(booth.name.clone(), booth);
    }

    /// The DECLARATION half of registration: the definition row, the code blob
    /// and the type registration, in that order, against THIS realm's own store.
    ///
    /// It is the same body every registration ends at (`Engine::register_into`
    /// calls it after introspection), exposed here because a host is not the only
    /// thing that can hold a declaration: a job brings its declarations as data
    /// (ADR-0051 §1), and the layer that owns the realm — this crate — must be
    /// able to write them without naming an engine. One implementation, two
    /// callers; there is no second rule.
    ///
    /// `schema` is the caller's storage/interface declaration, handed to
    /// `register_type_with` as the caller copy: a row already in this realm (a
    /// re-registration) still takes precedence there, and an absent declaration
    /// simply leaves the type without a `ctx.store` surface (ADR-0026 — surface
    /// absence, never a panic).
    pub fn register_definition(
        &mut self,
        mut booth: BoothType,
        schema: Option<serde_json::Value>,
    ) -> anyhow::Result<()> {
        // ADR-0016 §3, the DECLARATIVE half: `lifecycle.cron` becomes durable
        // one-shot timers here, at registration, and every later instant is the
        // body's own computation on delivery (it re-arms) — the runtime never
        // reads a schedule at runtime.
        //
        // The target is the SINGLETON instance, and that is a rule, not a
        // shortcut: a type-level declaration has no key to name, so a type that
        // routes per key has no instance this registration could wake. Such a
        // type registers its own wake from the handler that knows the key —
        // exactly what the imperative door is for (gravity's compression wake).
        let declared_cron = match schema
            .as_ref()
            .and_then(|s| s.get("lifecycle"))
            .and_then(|l| l.get("cron"))
        {
            Some(raw) => {
                let entries =
                    aura_booth::lifecycle::cron(raw).map_err(|e| anyhow::anyhow!("{e}"))?;
                for receive in &booth.receives {
                    if !matches!(receive.resolution, aura_booth::RouteResolution::Singleton) {
                        anyhow::bail!(
                            "lifecycle.cron: `{}` routes `{}` per key, so a type-level schedule \
                             has no instance to wake — a keyed booth asks for its wake from the \
                             handler that knows the key (ctx.timer.register)",
                            booth.name,
                            receive.event
                        );
                    }
                }
                entries
            }
            None => Vec::new(),
        };
        // ADR-0065 §1: the declared event surface rides the schema into the type, for every
        // registration path (the engine's introspection merge is the same idempotent parse).
        if let Some(schema) = &schema {
            aura_booth::apply_event_surface(&mut booth, schema)?;
        }
        let type_name = booth.name.clone();
        // ADR-0065 §4: the transition is validated on the registry state it produces, and a
        // refused transition leaves the previous state — snapshot the type first (routes and
        // type map are rebuilt from the snapshot on refusal).
        let prev_type = self.types.get(&type_name).cloned();
        let prev_schema = self.persisted_schemas.get(&type_name).cloned().flatten();
        self.register_type_with(booth.clone(), schema.clone());
        if !self.deferred_surface_validation {
            if let Err(e) = self.validate_event_surface() {
                match prev_type {
                    Some(prev) => {
                        // Restore the previous declaration (its own receives re-assemble its routes).
                        self.register_type_with(prev, prev_schema);
                    }
                    None => {
                        // The type did not exist before: drop everything this transition wrote.
                        self.types.remove(&type_name);
                        self.router.drop_booth(&type_name);
                        if let Err(drop_e) = mq::routes_drop_booth(&self.mq, &type_name) {
                            eprintln!("route drop failed for {type_name}: {drop_e}");
                        }
                        self.store_plans.remove(&type_name);
                        self.persisted_schemas.remove(&type_name);
                    }
                }
                return Err(e);
            }
        }
        // A Rust body has no definition to persist (`from_type` answers None):
        // it is a compile-time construct, in either kind of realm.
        if let Some(mut def) = aura_booth::persist::PersistedBooth::from_type(&booth) {
            def.schema = schema.clone();
            crate::meta::persist(&self.mq, &def)?;
        }
        // Content addressing covers remote types too (ADR-0027): the dispatch arm
        // references `sha256(source)`, and the serving source reads CodeBlob — so
        // the bytes must enter the blob store at upload. Same for both realm
        // kinds: a temporary realm's blob goes into its own store and dies with it
        // (ADR-0051 §4).
        if let aura_booth::Body::Remote {
            ref source, ..
        } = booth.body
        {
            crate::meta::put_blob(&self.mq, crate::meta::code_hash(source), source.as_bytes())?;
        }
        // The type is registered BEFORE any wake is armed: a timer that fired
        // against an unknown type would be a delivery the realm cannot answer.
        for decl in declared_cron {
            // `register_declared`, not `register_durable`: a declaration
            // REPLACES its chain, so a re-registration cannot double a schedule.
            // The replace happens in the driver — the one writer — because a
            // purge here would race the row the previous registration has only
            // queued.
            self.timers.register_declared(
                aura_booth::InstanceId {
                    booth_type: type_name.clone(),
                    key: aura_booth::InstanceKey::Singleton,
                },
                decl.tag,
                decl.every,
            );
        }
        Ok(())
    }

    /// ADR-0065 §4: the static event surface, read on the registry state AFTER a transition.
    ///
    /// - a `read` dispatch point has at most one subscriber (an exclusive implementation);
    /// - a `required` dispatch point has at least one.
    ///
    /// Subscribers are the routes whose pattern overlaps the point's pattern (some event name
    /// both admit). A transition whose result violates either rule is refused by its caller
    /// naming the point; boot validates once after the persisted batch.
    pub fn validate_event_surface(&self) -> anyhow::Result<()> {
        let routes = self.router.all_routes();
        for (name, booth) in &self.types {
            for decl in &booth.dispatches {
                let subs: Vec<&crate::event::Route> = routes
                    .iter()
                    .filter(|r| aura_booth::event_name::overlap(&r.event, &decl.event))
                    .collect();
                if decl.mode == aura_booth::DispatchMode::Read && subs.len() > 1 {
                    anyhow::bail!(
                        "dispatch point `{}` of booth `{name}` is mode `read`: at most one \
                         subscriber, but `{}` and `{}` both subscribe",
                        decl.event,
                        subs[0].booth_type,
                        subs[1].booth_type,
                    );
                }
                if decl.required && subs.is_empty() {
                    anyhow::bail!(
                        "required dispatch point `{}` of booth `{name}` has no subscriber",
                        decl.event,
                    );
                }
            }
        }
        Ok(())
    }

    pub fn plan_of(&self, type_name: &str) -> Option<&store_exec::StorePlan> {
        self.store_plans.get(type_name)
    }

    pub fn schema_of(&self, type_name: &str) -> Option<&Option<serde_json::Value>> {
        self.persisted_schemas.get(type_name)
    }

    /// A registered type as a job declaration (ADR-0056 §A0) — the door seeds a
    /// job's realm with the deployment's own types, so a caller that merely
    /// CALLS a mount does not ship that mount's definition in the envelope.
    ///
    /// The schema travels with it because the schema is part of what was
    /// registered: without it the seeded type has no `ctx.store` plan and no
    /// routes, which is a different type wearing the same name.
    pub fn declaration(&self, name: &str) -> Option<crate::dispatch::BoothDecl> {
        let booth = self.types.get(name)?;
        Some(crate::dispatch::BoothDecl {
            name: booth.name.clone(),
            body: booth.body.clone(),
            storage: self.schema_of(name).cloned().flatten(),
            receives: booth.receives.clone(),
        })
    }

    pub fn booth_type(&self, name: &str) -> Option<&BoothType> {
        self.types.get(name)
    }
}
