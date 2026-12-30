//! Ctx bridge: per-call ctx assembly and the host-bridge fn table for
//! executors. Split out of lib.rs per ADR-0029.

use super::{dispatch_call, Realm, SharedRealm};
use crate::{mq, store_exec};
use aura_booth::InstanceId;
use std::sync::Arc;

/// Iterate dispatch for the ctx handle (ADR-0034): ride the realm's hot
/// iterate path, then wait the reply — same single-value wait shape as
/// `dispatch_call` for invoke. `IterateStart` answers with the first
/// envelope (stream_id merged by run_job), so the cursor reads both
/// from one reply.
async fn aura_realm_call(
    realm: &SharedRealm,
    caller: Option<&InstanceId>,
    op: aura_booth::IterateOp,
) -> anyhow::Result<serde_json::Value> {
    use aura_booth::call::Waited;
    match Realm::iterate_from(realm, caller, op).await?.wait().await? {
        Waited::Done(result) => result,
        Waited::Pending(_) => Err(anyhow::anyhow!(
            "iterate is hot-tier only (ADR-0034 §5) — no pending slot exists"
        )),
    }
}

impl Realm {
    // Eight arguments, and grouping the tail into a struct would move eight doc
    // comments into a bag named after nothing: each of these is a DIFFERENT part of
    // the realm (store plan, schema copy, owner, registry, stops) and the call sites
    // read better spelled out. The comments below are the contract.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ctx_for(
        self_arc: SharedRealm,
        store_engine: mq::MqStore,
        plan: Option<&store_exec::StorePlan>,
        schema: Option<serde_json::Value>,
        id: &InstanceId,
        // The account this activation runs for (ADR-0048): recorded once at the entrance from the
        // turn's envelope, and the only thing a resource is ever minted for.
        owner: Option<String>,
        // The venue's registry, cloned as DATA like the store plan above: the handle must not
        // dereference the realm at emit time (ctx_for is called under the lock everywhere).
        resources: &crate::resources::Registry,
        // The activation's stop bit (ADR-0047), so a transfer started from here can be abandoned.
        // A venue has no per-call control to interrupt — what an operator cancels is the
        // ACTIVATION — and that is the same question from the transfer's side.
        stops: &crate::stop::Stops,
    ) -> aura_booth::Ctx {
        // The store is already a shared Arc: handlers get a direct handle.
        // (Phase 1 single-node: the store is lock-free per operation. The
        // realm lock only guards registry/instances, never state.)
        // Weak on purpose: the dispatch closure is cloned into resident
        // executors (steel's register_fn requires 'static) and those live
        // inside the realm's own Executors map — a strong capture here is a
        // reference cycle (realm → executors → executor → closure → realm)
        // that keeps the fjall Database open forever after engine drop.
        let dispatch_realm = Arc::downgrade(&self_arc);
        let iterate_realm = Arc::downgrade(&self_arc);
        // ctx.emit (ADR-0043 §2): publish rides the SAME Weak-realm
        // discipline as dispatch/iterate; the emitter is captured as the
        // TYPE name (audit; publishing is instance-free — 0011's own
        // observation kept in force under the new placement).
        let emit_realm = Arc::downgrade(&self_arc);
        let emitter = id.booth_type.clone();
        let caller = id.clone();
        // The iterate handle names the instance that drives the stream: the
        // cursor is addressed by id, and the id is checked against this owner.
        let iterate_caller = id.clone();
        let mut ctx = aura_booth::Ctx::new(
            id.clone(),
            Arc::new(move |target, handler: &str, args| {
                let realm = dispatch_realm.clone();
                let handler = handler.to_string();
                // The ctx belongs to ONE instance, and that is the caller this dispatch acts for:
                // it is what lets the callee inherit the turn's environment (ADR-0048).
                let from = caller.clone();
                Box::pin(async move {
                    let realm = std::sync::Weak::upgrade(&realm).ok_or_else(|| {
                        anyhow::anyhow!("realm dropped: dispatch after engine shutdown")
                    })?;
                    dispatch_call(realm, Some(from), target, &handler, args).await
                })
            }),
            // ADR-0034: the iterate dispatch handle rides the same Weak
            // realm discipline — the cursor lives inside the consumer's
            // executor and may outlive single jobs.
            Arc::new(move |op| {
                let realm = iterate_realm.clone();
                let me = iterate_caller.clone();
                Box::pin(async move {
                    let realm = std::sync::Weak::upgrade(&realm).ok_or_else(|| {
                        anyhow::anyhow!("realm dropped: iterate after engine shutdown")
                    })?;
                    aura_realm_call(&realm, Some(&me), op).await
                })
            }),
        );
        // ctx.emit (ADR-0043 §2): publish into the MQ plane, same Weak
        // discipline; emitter = this ctx's type name (audit rides the
        // Realm::emit signature).
        ctx = ctx.with_emit(Arc::new(move |event: String, data| {
            let realm = emit_realm.clone();
            let emitter = emitter.clone();
            Box::pin(async move {
                let realm = std::sync::Weak::upgrade(&realm)
                    .ok_or_else(|| anyhow::anyhow!("realm dropped: emit after engine shutdown"))?;
                Realm::emit(&realm, Some(&emitter), &event, data).await
            })
        }));
        // ctx.dispatch / ctx.dispatch_async (ADR-0065 §4): the event-addressed call faces,
        // same Weak-realm discipline as emit/iterate; the caller instance is captured by
        // value so the round acts for THIS activation's type and key.
        let events_realm = Arc::downgrade(&self_arc);
        let events_caller = id.clone();
        ctx = ctx.with_event_dispatch(Arc::new(move |wait: bool, event: String, args| {
            let realm = events_realm.clone();
            let caller = events_caller.clone();
            Box::pin(async move {
                let realm = std::sync::Weak::upgrade(&realm)
                    .ok_or_else(|| anyhow::anyhow!("realm dropped: dispatch after engine shutdown"))?;
                if wait {
                    let entries = Realm::dispatch_round(&realm, &caller, &event, args).await?;
                    Ok(serde_json::json!(entries))
                } else {
                    let call_id = Realm::dispatch_round_async(&realm, &caller, &event, args).await?;
                    Ok(serde_json::Value::String(call_id))
                }
            })
        }));
        // Type-scoped storage executor (ADR-0026 §3): the handle resolves
        // the type's plan through the realm (Weak, same retain-cycle
        // discipline) and executes the op against the type's own ns. The
        // schema carries the key layout — there is no caller-supplied
        // addressing to bind at this point.
        // Plan + schema are resolved by the CALLER (it already holds the
        // realm lock — ctx_for is called under it everywhere) and captured
        // as DATA: the emit handle clones the plan and the mq handle, so
        // the executor never dereferences the realm at emit time (no
        // blocking_lock in spawn_blocking, no retain cycle).
        if let Some(plan) = plan {
            let store = store_engine.clone();
            let plan = plan.clone();
            ctx = ctx.with_store_emit(Arc::new(move |op: aura_booth::StoreOp| {
                store_exec::execute(&store, &plan, &op)
            }));
        }
        if let Some(schema) = schema {
            ctx = ctx.with_interface_schema(schema);
        }
        // ctx.resource (ADR-0048/0049): in-process the venue IS the node (effector ADR-0003 §1), so
        // there is no plane to ask and no wire to wait on — the handle mints from this venue's
        // registry and moves the bytes itself. Bound even with no account: the refusal is a sentence
        // the script can act on, not a function that silently is not there.
        {
            let registry = resources.clone();
            let stops = stops.clone();
            let me = id.clone();
            ctx = ctx.with_resource(Arc::new(move |op: aura_booth::ResourceOp| {
                let bit = crate::resource_bridge::StopBit::new(&stops, &me);
                crate::resource_bridge::ask(&registry, owner.as_deref(), &op, Some(&bit))
            }));
        }
        ctx
    }

    /// Whose account an instance runs for — the entrance records it once (ADR-0048), and it is read
    /// here so a resource is minted for the turn's own slice rather than a plausible guess. `pub`
    /// because the WIRE face mints for the same slice, and an activation with no owner is a refusal
    /// on both faces.
    pub fn owner_of(&self, id: &InstanceId) -> Option<String> {
        self.instances
            .get(&(id.booth_type.clone(), id.key.clone()))
            .and_then(|i| i.owner.clone())
    }

    /// Record the account an activation runs for. The entrance calls this and nothing else does;
    /// `false` means the instance does not exist, which the entrance cannot cause (it runs a job
    /// that arrived for one).
    pub fn claim(&mut self, id: &InstanceId, owner: &str) -> bool {
        match self
            .instances
            .get_mut(&(id.booth_type.clone(), id.key.clone()))
        {
            Some(i) => {
                i.owner = Some(owner.to_string());
                true
            }
            None => false,
        }
    }

    pub(crate) fn host_bridge_for(
        ctx: &aura_booth::Ctx,
        // The type's ns + a raw ns-bound engine handle (ADR-0026 §4
        // wasm storage): present when the type resolved a store plan.
        // The wasm full-power path needs RAW engine calls, not the
        // Collection-op layer (the module runs the real Collection in
        // itself; the host is its engine).
        wasm_raw: Option<(u16, crate::mq::MqStore)>,
        // The mq store for the queue relief-valve fns (Phase 4.5c):
        // concrete queue identity resolves through the PERSISTED route
        // registry (routes_of_booth — the same source the watermark
        // denominator uses), so the closure needs no realm deref and no
        // subscription list — only the store handle + this instance's id.
        store: &crate::mq::MqStore,
        // The realm's timer handle (ADR-0016 §3b): ctx.timer.* arm
        // Deliver entries directly — the handle is a cheap command-
        // channel clone, no realm deref at call time.
        timers: &crate::timer::TimerHandle,
        // The realm's stop bits (ADR-0047): a cheap handle, so the arm can
        // answer without a realm deref — the same discipline as the timer
        // handle, and for the same reason (this runs inside a busy activation).
        stops: &crate::stop::Stops,
        // The job door (ADR-0056): installed on a realm a booth lives in, absent
        // on one minted for a job. The key is present either way — a program that
        // writes `dispatch` in a job's realm gets the refusal, not "no method".
        door: Option<&std::sync::Arc<crate::dispatch::Door>>,
        // ADR-0055 §1: the names a loaded program ASKS for, already resolved to
        // the booth each one addresses. The caller resolves them because it is
        // the side that holds the registry; this function only installs the
        // entries. Empty for a body that asks nothing (every non-score
        // language), which is why the parameter is a slice and not an Option.
        asks: &[(String, aura_booth::InstanceId)],
    ) -> std::collections::BTreeMap<String, effector_runtime::carrier::HostFn> {
        use effector_runtime::carrier::HostFn;

        let dispatch = ctx.invoke_handle();
        // A second handle for the `asks` entries below: the first one is moved
        // into the `invoke` closure, which is where the ctx surface keeps it.
        let asks_dispatch = dispatch.clone();
        let handle: tokio::runtime::Handle = tokio::runtime::Handle::current();

        let mut fns: std::collections::BTreeMap<String, HostFn> = Default::default();
        // ctx.self (ADR-0043 §2, ADR-0042): THIS activation's identity. A
        // struct, never a rendered string — the singleton renders as the empty
        // key, and no payload key can alias into it.
        let me = ctx.self_id.clone();
        fns.insert(
            "self".into(),
            Arc::new(move |_arg: serde_json::Value| {
                Ok(serde_json::json!({
                    "booth_type": me.booth_type,
                    "key": me.key.render(),
                }))
            }) as HostFn,
        );
        // ctx.origin: WHO SPOKE, when the delivery came off a queue (the row
        // recorded the emitter). A caller-addressed job has no origin — the arm
        // is absent rather than empty, so a handler can tell "nobody" from "an
        // unnamed speaker".
        if let Some(who) = ctx.origin.clone() {
            fns.insert(
                "origin".into(),
                Arc::new(move |_arg: serde_json::Value| {
                    Ok(serde_json::Value::String(who.clone()))
                }) as HostFn,
            );
        }
        // ctx.submit (ADR-0056 as amended by ADR-0065 §5): a booth hands the realm a job and is told
        // what happened. The argument is the envelope itself; the answer is the
        // outcome. The bridge is synchronous, so this parks the caller's
        // blocking thread for the job's duration — the same shape `invoke` has.
        {
            let door = door.cloned();
            let me = ctx.self_id.clone();
            fns.insert(
                "submit".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let door = door.as_ref().ok_or_else(|| {
                        anyhow::anyhow!(
                            "this realm was minted for a job and cannot submit"
                        )
                    })?;
                    let mut job = arg.as_object().cloned().ok_or_else(|| {
                        anyhow::anyhow!("ctx.submit expects a job object")
                    })?;
                    // The submitting booth is the DOOR's to fill (ADR-0056 §1): a
                    // caller does not name whose state the results become.
                    job.insert(
                        "booth".into(),
                        serde_json::Value::String(format!(
                            "{}/{}",
                            me.booth_type,
                            me.key.render()
                        )),
                    );
                    let job: effector_protocol::Job =
                        serde_json::from_value(serde_json::Value::Object(job))
                            .map_err(|e| anyhow::anyhow!("ctx.submit: {e}"))?;
                    let outcome = door
                        .run(&job)
                        .map_err(|e| anyhow::anyhow!("ctx.submit: {e:#}"))?;
                    // The host fn's face is JSON (ADR-0009: a Value exists only where the
                    // consumer's language is serde_json). This is that edge, named.
                    outcome.to_json()
                }) as HostFn,
            );
        }
        // ctx.dispatch / ctx.dispatch_async (ADR-0065 §4): the event-addressed call faces.
        // The booth-addressed ctx.invoke ({type, key, handler}) retired with the ruling.
        if let Some(dispatch_events) = ctx.event_dispatch_handle().cloned() {
            let dispatch_events_sync = dispatch_events.clone();
            let h = handle.clone();
            fns.insert(
                "dispatch".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let obj = arg.as_object().ok_or_else(|| {
                        anyhow::anyhow!("ctx.dispatch expects an object {{event, args}}")
                    })?;
                    let event = obj
                        .get("event")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow::anyhow!("ctx.dispatch: missing `event`"))?
                        .to_string();
                    let args = obj.get("args").cloned().unwrap_or(serde_json::Value::Null);
                    let dispatch_events = dispatch_events_sync.clone();
                    h.block_on(dispatch_events(true, event, args))
                }) as HostFn,
            );
            let h = handle.clone();
            fns.insert(
                "dispatch_async".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let obj = arg.as_object().ok_or_else(|| {
                        anyhow::anyhow!("ctx.dispatch_async expects an object {{event, args}}")
                    })?;
                    let event = obj
                        .get("event")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow::anyhow!("ctx.dispatch_async: missing `event`"))?
                        .to_string();
                    let args = obj.get("args").cloned().unwrap_or(serde_json::Value::Null);
                    let dispatch_events = dispatch_events.clone();
                    h.block_on(dispatch_events(false, event, args))
                }) as HostFn,
            );
        }
        // ctx.emit (ADR-0043 §2 — the 0011 half-bridge, landed): the
        // script host fn rides the Ctx's own emit handle (Weak realm +
        // type-name emitter captured at ctx_for — publishing is
        // instance-free). Fire-and-forget beyond route resolution: the
        // reply is always Null on success; a bad shape or a dropped
        // realm is an error value, never a silent no-op.
        if let Some(emit) = ctx.emit_handle() {
            let h = handle.clone();
            fns.insert(
                "emit".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let obj = arg
                        .as_object()
                        .ok_or_else(|| anyhow::anyhow!("ctx.emit expects an object"))?;
                    let event = obj
                        .get("event")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow::anyhow!("ctx.emit: missing `event`"))?
                        .to_string();
                    let data = obj.get("data").cloned().unwrap_or(serde_json::Value::Null);
                    let emit = emit.clone();
                    h.block_on(emit(event, data))?;
                    Ok(serde_json::Value::Null)
                }) as HostFn,
            );
        }
        // ADR-0034: the iterate host fns. The cursor loop lives on the
        // script side (the python wrapper is a native generator over
        // these three); each host call is one round trip through the
        // same dispatch machinery invoke rides. Start returns the first
        // envelope with the realm-minted stream_id merged in.
        if let Some(iterate) = ctx.iterate_handle() {
            let h = handle.clone();
            for name in ["iterate.start", "iterate.next", "iterate.dispose"] {
                let iterate = iterate.clone();
                let handle = h.clone();
                let op_kind = match name {
                    _ if name.ends_with("start") => 0u8,
                    _ if name.ends_with("next") => 1u8,
                    _ => 2u8,
                };
                fns.insert(
                    name.into(),
                    Arc::new(move |arg: serde_json::Value| {
                        use aura_booth::IterateOp;
                        let obj = arg
                            .as_object()
                            .ok_or_else(|| anyhow::anyhow!("ctx.{name}: expects an object"))?;
                        let gs = |k: &str| obj.get(k).and_then(|v| v.as_str()).unwrap_or("");
                        let op = match op_kind {
                            0 => IterateOp::Start {
                                target: InstanceId {
                                    booth_type: gs("type").to_string(),
                                    key: aura_booth::InstanceKey::parse(gs("key")),
                                },
                                handler: gs("handler").to_string(),
                                args: obj.get("args").cloned().unwrap_or(serde_json::Value::Null),
                            },
                            // Next/Dispose route by stream id alone —
                            // the realm's registry names the producer.
                            1 => IterateOp::Next {
                                stream_id: gs("stream_id").to_string(),
                            },
                            _ => IterateOp::Dispose {
                                stream_id: gs("stream_id").to_string(),
                            },
                        };
                        handle.block_on(iterate(op))
                    }) as HostFn,
                );
            }
        }
        // Type-scoped storage (ADR-0026 §3): ONE entry, okm Collection
        // instructions as data. The handle is bound to the owning type's
        // ns at ctx construction — the fn itself carries no addressing.
        // Durable data (`ctx.resource`, ADR-0048/0049). The handle is the venue's own node: it mints
        // from this venue's registry and moves the bytes, so this arm is a forward, not a wire. The
        // guest gets a path (get) or the store's reference (publish) — never a credential.
        if let Some(resource) = ctx.resource_handle() {
            let resource = resource.clone();
            fns.insert(
                "resource".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let op = aura_booth::ResourceOp::parse(&arg)?;
                    (resource)(op).map_err(|e| anyhow::anyhow!(e)).map(serde_json::Value::String)
                }) as HostFn,
            );
        }
        if let Some(surface) = ctx.store_emit_handle() {
            let emit_fn = surface.clone();
            fns.insert(
                "store".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let op: aura_booth::StoreOp = serde_json::from_value(arg)
                        .map_err(|e| anyhow::anyhow!("ctx.store: bad op: {e}"))?;
                    (emit_fn)(op).map_err(|e| anyhow::anyhow!(e))
                }) as HostFn,
            );
        }
        if let Some(schema) = ctx.interface_schema() {
            let schema = schema.clone();
            fns.insert(
                "schema".into(),
                Arc::new(move |_arg: serde_json::Value| Ok(schema.clone())) as HostFn,
            );
        }
        if let Some((ns, store)) = wasm_raw {
            // Wasm full-power path (ADR-0026 §4): the guest's in-module
            // Collection emits okm-wire OpFrames; the host answers with
            // OpResponses executed against the type's RAW ns engine
            // plane (no Collection-op layer — the trusted static-mode
            // writer IS the module; the no-bypass-guard ruling covers
            // it). The JSON HostFn seam carries the bytes as number
            // arrays (lossless; storage is not a hot path here).
            let handle = crate::mq::MqStore::ns_raw(&store, ns);
            fns.insert(
                "store.frame".into(),
                Arc::new(move |arg: serde_json::Value| {
                    use okm_wire::{OpFrame, OpResponse};
                    let bytes: Vec<u8> = arg
                        .as_array()
                        .ok_or_else(|| anyhow::anyhow!("ctx.store.frame: expected byte array"))?
                        .iter()
                        .map(|v| {
                            v.as_u64()
                                .map(|x| x as u8)
                                .ok_or_else(|| anyhow::anyhow!("ctx.store.frame: bad byte"))
                        })
                        .collect::<Result<Vec<u8>, _>>()?;
                    let frame = OpFrame::decode(&bytes)
                        .ok_or_else(|| anyhow::anyhow!("ctx.store.frame: malformed op frame"))?;
                    let mut out = OpResponse::default();
                    let s = handle.clone();
                    for (tag, key, value) in &frame.0 {
                        use okm_core::storage::VirtualStorage;
                        match *tag {
                            okm_wire::OP_PUT => s.put(key.clone(), value.clone())?,
                            okm_wire::OP_DELETE => s.del(key)?,
                            okm_wire::OP_GET => out.value = s.get(key)?,
                            okm_wire::OP_SCAN => {
                                out.suffixes = s
                                    .scan_range(key, None)
                                    .map(|item| item.map(|(k, _)| k))
                                    .collect::<okm_core::Result<Vec<Vec<u8>>>>()?
                            }
                            other => anyhow::bail!("ctx.store.frame: unsupported op tag {other}"),
                        }
                    }
                    Ok(serde_json::Value::Array(
                        out.encode()
                            .into_iter()
                            .map(serde_json::Value::from)
                            .collect(),
                    ))
                }) as HostFn,
            );
        }
        // Queue relief valve (Phase 4.5c, realm.md retention ruling):
        // `ctx.queue.depth(event)` reads the live backlog count (a point
        // read of the Count reduce — the zero-scan operational surface);
        // `ctx.queue.skip_to_head(event)` jumps THIS instance's cursor to
        // the partition head, discarding the stale backlog. Both resolve
        // the instance's bound queue through the persisted route registry
        // (an unbound event = an error value, never a silent no-op).
        // ADR-0016 §3b, landed: the imperative ctx.timer face. `register`
        // arms a Deliver entry (fire = an `__on_timer` job carrying the
        // tag); `cancel` is by id, idempotent (unknown = already fired/
        // cancelled). `durable: true` is the second half of the same face
        // (ADR-0016 as amended 2026-11-09): the schedule is then a row in
        // ns 27 (`TimerEntry`, ADR-0040) that the driver rebuilds the wheel
        // from at boot, so a wake outlives the process rather than only the
        // eviction of the booth that armed it. The DEFAULT stays the memory
        // tier — the wheel for the process lifetime — which is the right
        // thing for short windows a booth re-arms on its next real event;
        // durability is asked for per registration, never assumed here.
        {
            let timers_register = timers.clone();
            let target = ctx.self_id.clone();
            fns.insert(
                "timer.register".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let obj = arg
                        .as_object()
                        .ok_or_else(|| anyhow::anyhow!("ctx.timer.register expects an object"))?;
                    let at_ms = obj.get("at_ms").and_then(|v| v.as_u64())
                        .ok_or_else(|| anyhow::anyhow!("ctx.timer.register: missing `at_ms` (delay from now, milliseconds)"))?;
                    let tag = obj.get("tag").and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow::anyhow!("ctx.timer.register: missing `tag` (delivered to the booth's __on_timer handler)"))?
                        .to_string();
                    // DURABLE (ADR-0016 as amended 2026-11-09): the caller says so, and the
                    // schedule is then a row in ns 27 — the wheel still fires it, but a restart
                    // rebuilds the wheel from the table instead of forgetting the wake.
                    let durable = obj
                        .get("durable")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let at = std::time::Duration::from_millis(at_ms);
                    let id = if durable {
                        timers_register.register_durable(target.clone(), tag, at)
                    } else {
                        timers_register.register_deliver(target.clone(), tag, at)
                    };
                    Ok(serde_json::json!({ "timer_id": id.0 }))
                }) as HostFn,
            );
            let timers_cancel = timers.clone();
            fns.insert(
                "timer.cancel".into(),
                Arc::new(move |arg: serde_json::Value| {
                    let id = arg
                        .get("timer_id")
                        .and_then(|v| v.as_u64())
                        .ok_or_else(|| anyhow::anyhow!("ctx.timer.cancel: missing `timer_id`"))?;
                    timers_cancel.cancel(crate::timer::TimerId(id));
                    Ok(serde_json::Value::Null)
                }) as HostFn,
            );
        }
        {
            // STAGE ONE OF THE STOP (ADR-0047 §2): the activation asks, at a boundary it
            // already has, whether someone asked it to stop. A bit, read — never a message
            // delivered: a delivery to a busy instance queues behind the work it means to
            // end. `stop.clear` is for the guest that wants to answer and move on; the
            // realm clears on eviction either way.
            let stops_poll = stops.clone();
            let me = ctx.self_id.clone();
            fns.insert(
                "stop.poll".into(),
                Arc::new(move |_arg: serde_json::Value| {
                    Ok(serde_json::json!(stops_poll.is_set(&me)))
                }) as HostFn,
            );
            let stops_clear = stops.clone();
            let me = ctx.self_id.clone();
            fns.insert(
                "stop.clear".into(),
                Arc::new(move |_arg: serde_json::Value| {
                    stops_clear.clear(&me);
                    Ok(serde_json::Value::Null)
                }) as HostFn,
            );
        }
        {
            let store = store.clone();
            let booth_type = ctx.self_id.booth_type.clone();
            let booth_key = ctx.self_id.key.clone();
            for name in ["queue.depth", "queue.skip_to_head"] {
                let store = store.clone();
                let booth_type = booth_type.clone();
                let booth_key = booth_key.clone();
                let skip = name == "queue.skip_to_head";
                fns.insert(
                    name.into(),
                    Arc::new(move |arg: serde_json::Value| {
                        let event = arg.as_str().ok_or_else(|| {
                            anyhow::anyhow!("ctx.{name}: expects the event name (a string)")
                        })?;
                        // ADR-0038 §1: a key-less route binds the singleton
                        // INSTANCE; any other instance of the type has no
                        // queue for it, so its valve answers "no route of
                        // '<type>' binds '<event>'" — the subscription truth,
                        // not a silent no-op.
                        crate::mq::valve(&store, &booth_type, &booth_key, event, skip)?.ok_or_else(
                            || {
                                anyhow::anyhow!(
                                    "ctx.{name}: no route of '{booth_type}' binds '{event}'"
                                )
                            },
                        )
                    }) as HostFn,
                );
            }
        }
        // The program's own names (ADR-0055 §1): one entry per name it asks
        // for, each a call at the booth that name addresses. A name the ctx
        // surface already answers is the ctx's — a program does not get to
        // redefine `emit` by asking for it.
        for (name, target) in asks {
            if fns.contains_key(name) {
                continue;
            }
            let rt = handle.clone();
            let call = asks_dispatch.clone();
            let target = target.clone();
            fns.insert(
                name.clone(),
                Arc::new(move |arg: serde_json::Value| {
                    // The program's `args` port, or `{}` when it wired none —
                    // the same rule the score carrier applies (effector
                    // ADR-0007 §3), so the two halves agree without a third
                    // convention.
                    let args = if arg.is_null() { serde_json::json!({}) } else { arg };
                    rt.block_on(call(target.clone(), "execute", args))
                        .map_err(|e| anyhow::anyhow!("{e}"))
                }) as HostFn,
            );
        }
        fns
    }
}
