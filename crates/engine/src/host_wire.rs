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
            let slot = aura_realm::Realm::call(
                realm,
                Some(&format!("effector/{}", instance.booth_type)),
                target,
                handler,
                args.clone(),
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
                args: args.clone(),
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
            let store_op: aura_booth::StoreOp = serde_json::from_value(instruction.clone())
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
        HostOp::QueueDepth { event } => {
            let realm = realm.lock().await;
            let part = aura_realm::mq::bound_instance_key(
                &realm.mq,
                &instance.booth_type,
                &instance.key,
                event,
            )
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "ctx.queue.depth: no route of '{}' binds '{event}'",
                    instance.booth_type
                )
            })?;
            aura_realm::mq::depth(&realm.mq, event, &part)
                .map(serde_json::Value::from)
                .map_err(|e| e.to_string())
        }
        HostOp::QueueSkipToHead { event } => {
            let realm = realm.lock().await;
            let part = aura_realm::mq::bound_instance_key(
                &realm.mq,
                &instance.booth_type,
                &instance.key,
                event,
            )
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "ctx.queue.skip_to_head: no route of '{}' binds '{event}'",
                    instance.booth_type
                )
            })?;
            aura_realm::mq::skip_to_head(&realm.mq, event, &part, &instance.booth_type)
                .map(|_| serde_json::Value::Null)
                .map_err(|e| e.to_string())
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
