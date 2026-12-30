//! Gateway: resolve the effector's host-function calls against the realm.
//! appends to effectors.rs — the reader loop gains a Frame::Host(Call) arm.

use aura_booth::call::CallSlot;
use aura_booth::InstanceId;
use aura_realm::SharedRealm;

/// Execute one host op against the realm, scoped to the instance the
/// enclosing remote call was routed to. Returns the JSON result (or error
/// string — the effector surfaces it as a script error).
pub async fn resolve_host_call(
    realm: &SharedRealm,
    instance: &InstanceId,
    op: &effector_protocol::HostOp,
) -> Result<serde_json::Value, String> {
    use effector_protocol::HostOp;
    match op {
        HostOp::Invoke {
            target_type,
            target_key,
            handler,
            args,
        } => {
            let target = InstanceId {
                booth_type: target_type.clone(),
                // Wire string → variant (ADR-0042): "" is the singleton.
                key: aura_booth::InstanceKey::parse(target_key),
            };
            // Unified call model: wait hot (script ctx.invoke semantics —
            // the effector blocks until the reply, same as in-process).
            let args = args
                .to_json()
                .map_err(|e| format!("ctx.invoke: {e}"))?;
            let slot = aura_realm::Realm::call(
                realm,
                Some(&format!("effector/{}", instance.booth_type)),
                target,
                handler,
                args,
            )
            .await
            .map_err(|e| e.to_string())?;
            match slot {
                CallSlot::Hot { rx, .. } => match rx.await {
                    Ok(Ok(v)) => Ok(v),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("invoke reply dropped".to_string()),
                },
                CallSlot::Cold { .. } => {
                    Err("cold-call (pending) resolution over the wire is not supported yet".into())
                }
            }
        }
        // ADR-0034 consumer legs over the wire: a remote script booth
        // drives a stream through the realm — start routes by the target
        // in the op; Next/Dispose route by the stream id alone (the
        // realm's registry names the producer). Each call parks the
        // effector's host thread on one hot pull, exactly like Invoke.
        HostOp::Iterate {
            target_type,
            target_key,
            handler,
            args,
        } => {
            let iterate_op = aura_booth::IterateOp::Start {
                target: InstanceId {
                    booth_type: target_type.clone(),
                    key: aura_booth::InstanceKey::parse(target_key),
                },
                handler: handler.clone(),
                args: args.to_json().map_err(|e| format!("ctx.iterate: {e}"))?,
            };
            wait_iterate(realm, instance, iterate_op).await
        }
        HostOp::IterateNext { stream_id } => {
            wait_iterate(
                realm,
                instance,
                aura_booth::IterateOp::Next {
                    stream_id: stream_id.clone(),
                },
            )
            .await
        }
        HostOp::IterateDispose { stream_id } => {
            wait_iterate(
                realm,
                instance,
                aura_booth::IterateOp::Dispose {
                    stream_id: stream_id.clone(),
                },
            )
            .await
        }
        // Phase 4.14 gate 1 (ADR-0026 §3 over the wire): one okm
        // Collection instruction travels as DATA — the effector side never
        // parses it, the schema lives here with the type registration.
        // The plan + store handle are resolved under the realm lock and
        // CLONED out (the ctx_for discipline: execution never
        // dereferences the realm); no plan = the type declared no
        // storage, a named error value (ADR-0026 Consequences: remote
        // ctx.store requires a resolved plan — the 4.5b upload
        // lifecycle's, not this frame path's).
        HostOp::StoreEmit { instruction } => {
            let instruction = instruction
                .to_json()
                .map_err(|e| format!("ctx.store: malformed instruction: {e}"))?;
            let store_op: aura_booth::StoreOp = serde_json::from_value(instruction)
                .map_err(|e| format!("ctx.store: malformed op: {e}"))?;
            let (plan, store) = {
                let r = realm.lock().await;
                (r.plan_of(&instance.booth_type).cloned(), r.mq.clone())
            };
            match plan {
                Some(plan) => aura_realm::store_exec::execute(&store, &plan, &store_op),
                None => Err(format!(
                    "ctx.store: type '{}' has no storage plan (no declared \
                     collections) — ctx.store is unavailable",
                    instance.booth_type
                )),
            }
        }
        // ctx.emit over the wire (ADR-0043 §2, remote shape): the event
        // lands in the control plane's realm MQ. The frame hop stays
        // request/response (reply pairing is protocol, the method's
        // fire-and-forget is business); the answer is Null on success.
        // The emitter records the remote instance's TYPE name.
        HostOp::Emit { event, data } => {
            aura_realm::Realm::emit(realm, Some(&instance.booth_type), event, data.clone())
                .await
                .map(|_| serde_json::Value::Null)
                .map_err(|e| e.to_string())
        }
        // `ctx.submit` over the wire (ADR-0056 as amended by ADR-0065 §5): the same door the in-process arm
        // reaches, with the same two rules, restated here because this side is where
        // a remote booth's claim could otherwise be taken at face value.
        //
        // The submitting booth is filled from the ROUTED instance, never from the
        // payload — a caller does not name whose state the results become.
        // `Door::run` parks the calling thread (it is synchronous by design, §4), so
        // it goes to a blocking thread: calling it here would block a runtime worker
        // for the job's whole duration. A realm minted for a job carries no door, and
        // the refusal is the same string the in-process face gives.
        HostOp::Submit { job } => {
            let door = {
                let realm = realm.lock().await;
                realm.door.clone()
            }
            .ok_or_else(|| {
                "this realm was minted for a job and cannot dispatch".to_string()
            })?;
            let mut obj = job
                .to_json()
                .map_err(|e| format!("ctx.submit: {e}"))?
                .as_object()
                .cloned()
                .ok_or_else(|| "ctx.submit expects a job object".to_string())?;
            obj.insert(
                "booth".into(),
                serde_json::Value::String(format!(
                    "{}/{}",
                    instance.booth_type,
                    instance.key.render()
                )),
            );
            let job: effector_protocol::Job =
                serde_json::from_value(serde_json::Value::Object(obj))
                    .map_err(|e| format!("ctx.submit: {e}"))?;
            let joined = tokio::task::spawn_blocking(move || door.run(&job))
                .await
                .map_err(|e| format!("ctx.submit: the door's thread is gone: {e}"))?;
            let outcome = joined.map_err(|e| format!("ctx.submit: {e:#}"))?;
            // The wire face's answer is JSON, and so is the door's outcome (ADR-0009: a Value
            // exists only where the consumer's language is serde_json). This is that edge.
            outcome.to_json().map_err(|e| format!("ctx.submit: {e:#}"))
        }
        // ctx.dispatch / ctx.dispatch_async over the wire (ADR-0065 §4): the round runs in
        // this realm, acting for the ROUTED instance (the remote carrier cannot resolve
        // routes itself). The wait face answers the entry list; the async face mints a
        // pending call whose completion lands as a new job on this instance at `reply`.
        HostOp::Dispatch { event, args } => {
            let args = args.to_json().map_err(|e| format!("ctx.dispatch: {e}"))?;
            let entries = aura_realm::Realm::dispatch_round(realm, instance, event, args)
                .await
                .map_err(|e| format!("ctx.dispatch: {e}"))?;
            Ok(serde_json::Value::Array(entries))
        }
        HostOp::DispatchAsync { event, args } => {
            let args = args
                .to_json()
                .map_err(|e| format!("ctx.dispatch_async: {e}"))?;
            let call_id = aura_realm::Realm::dispatch_round_async(realm, instance, event, args)
                .await
                .map_err(|e| format!("ctx.dispatch_async: {e}"))?;
            Ok(serde_json::Value::String(call_id))
        }
        // ADR-0016 §3b over the wire: the remote booth asks the control plane's wheel
        // for a wake. `at_ms` is a DELAY from now (the caller computes it, as on the
        // script face); `durable` picks the tier — a row in ns 27 outlives eviction
        // AND a restart, which is what a remote carrier cannot do for itself.
        HostOp::TimerRegister {
            at_ms,
            tag,
            durable,
        } => {
            let at = std::time::Duration::from_millis(*at_ms);
            let id = {
                let realm = realm.lock().await;
                if *durable {
                    realm
                        .timers
                        .register_durable(instance.clone(), tag.clone(), at)
                } else {
                    realm
                        .timers
                        .register_deliver(instance.clone(), tag.clone(), at)
                }
            };
            Ok(serde_json::json!({ "timer_id": id.0 }))
        }
        // Idempotent by contract: an unknown id is already fired or cancelled.
        HostOp::TimerCancel { timer_id } => {
            realm
                .lock()
                .await
                .timers
                .cancel(aura_realm::timer::TimerId(*timer_id));
            Ok(serde_json::Value::Null)
        }
        // The queue valves (ADR-0038 §1): the same two mq calls the script face makes,
        // with the same rule — a route that does not bind THIS instance is answered as
        // "no route of '<type>' binds '<event>'", never as a zero depth.
        HostOp::QueueDepth { event } => queue_valve(realm, instance, event, false).await,
        HostOp::QueueSkipToHead { event } => queue_valve(realm, instance, event, true).await,
        // `ctx.resource` where the venue is NOT the node: the plane mints and the node moves
        // (`resource_bridge` is the other half — it does both because it is the venue's own
        // node). A resource is minted for the turn's own account, so an activation with no
        // owner is a refusal, not a default: materialising for "somebody" would be minting a
        // grant nobody asked for.
        HostOp::ResourceMaterial { kind, verb } => {
            // The direction is a NAME, checked against the protocol's vocabulary at the door: an
            // unknown verb must not be read as "not a get" and minted for the wrong way.
            let verb = effector_protocol::resource::Verb::parse(verb)
                .map_err(|e| e.to_string())?;
            let realm = realm.lock().await;
            let tenant = realm
                .owner_of(instance)
                .ok_or_else(|| {
                    "ctx.resource: this activation runs for no account, and a resource is \
                     minted for the turn's own account — the plane refuses to guess whose \
                     slice this is"
                        .to_string()
                })?;
            let material = realm
                .resources
                .material(&tenant, kind.as_str(), verb.writes())
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({
                "base": material.base,
                "credential": material.credential,
                "mode": aura_realm::resource_bridge::mode_text(material.mode),
            }))
        }
        // The persisted schema copy the script face also answers with (`ctx.schema()`):
        // the UPLOADED version, never a re-introspection — a remote booth must see the
        // same contract a resident one sees.
        HostOp::Schema => {
            let realm = realm.lock().await;
            // The schema copy lives on the REGISTRY (the `BoothDef` row), not on
            // `BoothType` — that is the uploaded version the resident face answers
            // with, so both faces read the same place.
            match realm
                .schema_of(&instance.booth_type)
                .and_then(|schema| schema.clone())
            {
                Some(schema) => Ok(schema),
                None => Err(format!(
                    "ctx.schema: '{}' carries no interface_schema",
                    instance.booth_type
                )),
            }
        }
    }
}

/// One hot iterate pull, parked-to-reply — the shape all three stream
/// verbs share over the wire.
async fn wait_iterate(
    realm: &SharedRealm,
    instance: &InstanceId,
    op: aura_booth::IterateOp,
) -> Result<serde_json::Value, String> {
    let slot = aura_realm::Realm::iterate_from(realm, Some(instance), op)
        .await
        .map_err(|e| e.to_string())?;
    match slot {
        CallSlot::Hot { rx, .. } => match rx.await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("iterate reply dropped".to_string()),
        },
        CallSlot::Cold { .. } => Err("iterate is hot-tier only (ADR-0034 §5)".into()),
    }
}

/// The queue valve over the wire: the same `mq::valve` the script face calls. Both
/// faces share the RULE; only the sentence naming the verb lives here.
async fn queue_valve(
    realm: &SharedRealm,
    instance: &InstanceId,
    event: &str,
    skip: bool,
) -> Result<serde_json::Value, String> {
    let realm = realm.lock().await;
    aura_realm::mq::valve(&realm.mq, &instance.booth_type, &instance.key, event, skip)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "ctx.queue.{}: no route of '{}' binds '{event}'",
                if skip { "skip_to_head" } else { "depth" },
                instance.booth_type
            )
        })
}
