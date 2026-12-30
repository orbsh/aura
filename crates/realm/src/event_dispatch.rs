//! Event-addressed call faces (ADR-0065 §4): `ctx.dispatch` (waits) and
//! `ctx.dispatch_async` (completion job).
//!
//! A booth calls an event its own type declared in `dispatches`; the subscribers are the
//! routes matching that event in specificity order (then priority, then declaration). A round
//! answers entries of `(booth_type, instance_key, Result)`: success carries `ok` (the value),
//! failure carries `err` (the message) — a failure is an entry, never an omission. No runtime
//! veto exists; the only short circuit is the mode's own stop rule (`first` stops at the first
//! non-`None` success).

use super::{Realm, SharedRealm};
use aura_booth::{DispatchDecl, DispatchMode, InstanceId, InstanceKey, RouteResolution};
use serde_json::{json, Value};
use std::time::Duration;

/// One pending async dispatch (ADR-0065 §4). The round runs as its own task; when it completes
/// (answers or deadline), the completion is delivered as a new job to the caller instance at
/// `reply`, carrying the call id and the entry list. Entries are removed at completion; a realm
/// shutdown drops the table with the realm. Eviction of the caller does NOT drop the call: the
/// completion job re-activates the instance (a durable type loses nothing, a `session` type
/// loses its implicit state) — that is the async face's stated price.
#[derive(Clone, Debug)]
pub struct PendingDispatch {
    pub caller: InstanceId,
    pub reply: String,
    pub event: String,
    pub deadline: tokio::time::Instant,
}

fn ok_entry(booth_type: &str, key: &InstanceKey, value: Value) -> Value {
    json!({
        "booth_type": booth_type,
        "instance_key": key.render(),
        "ok": value,
    })
}

fn err_entry(booth_type: &str, key: Option<&InstanceKey>, err: &str) -> Value {
    json!({
        "booth_type": booth_type,
        "instance_key": key.map(|k| k.render()),
        "err": err,
    })
}

impl Realm {
    /// The dispatch point a caller's own type declared for `event` (ADR-0065 §1): a call the
    /// type did not declare is refused before anything runs.
    fn dispatch_point(&self, caller_type: &str, event: &str) -> anyhow::Result<DispatchDecl> {
        let booth = self
            .types
            .get(caller_type)
            .ok_or_else(|| anyhow::anyhow!("unknown booth type `{caller_type}`"))?;
        booth.dispatches
            .iter()
            .find(|d| aura_booth::event_name::matches(&d.event, event))
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "event `{event}` is not declared in the dispatches surface of booth `{caller_type}`"
                )
            })
    }

    /// A round's deadline (ADR-0065 §4): the realm's dispatch timeout (30s unless set).
    fn round_deadline(&self) -> Duration {
        self.dispatch_timeout
    }

    /// `ctx.dispatch(event, args)` (ADR-0065 §4): run the round inline and answer the entry
    /// list. The caller's handler holds its serial slot for the round's duration.
    pub async fn dispatch_round(
        self_arc: &SharedRealm,
        caller: &InstanceId,
        event: &str,
        args: Value,
    ) -> anyhow::Result<Vec<Value>> {
        let event = aura_booth::event_name::canonical(event);
        let (decl, routes, deadline) = {
            let realm = self_arc.lock().await;
            let decl = realm.dispatch_point(&caller.booth_type, &event)?;
            let routes = realm.router.matches(&event);
            let deadline = tokio::time::Instant::now() + realm.round_deadline();
            (decl, routes, deadline)
        };
        Ok(Self::run_dispatch_round(self_arc, &event, &decl, &routes, args, deadline).await)
    }

    /// `ctx.dispatch_async(event, args)` (ADR-0065 §4): mint a realm call id, drive the round
    /// in its own task, deliver the completion as a new job to the caller instance at the
    /// point's `reply` entry. A point that names no `reply` is refused by name.
    pub async fn dispatch_round_async(
        self_arc: &SharedRealm,
        caller: &InstanceId,
        event: &str,
        args: Value,
    ) -> anyhow::Result<String> {
        let event = aura_booth::event_name::canonical(event);
        let (decl, routes, call_id, deadline) = {
            let mut realm = self_arc.lock().await;
            let decl = realm.dispatch_point(&caller.booth_type, &event)?;
            let reply = decl.reply.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "dispatch point `{event}` of booth `{}` declares no `reply` entry: \
                     dispatch_async needs one (ADR-0065 §4)",
                    caller.booth_type
                )
            })?;
            let routes = realm.router.matches(&event);
            realm.call_seq += 1;
            let call_id = format!("dispatch-{}", realm.call_seq);
            let deadline = tokio::time::Instant::now() + realm.round_deadline();
            realm.pending_dispatches.insert(
                call_id.clone(),
                PendingDispatch {
                    caller: caller.clone(),
                    reply,
                    event: event.clone(),
                    deadline,
                },
            );
            (decl, routes, call_id, deadline)
        };
        let tasks = self_arc.lock().await.tasks.clone();
        let realm = self_arc.clone();
        let id = call_id.clone();
        tasks.spawn(async move {
            let entries = Self::run_dispatch_round(&realm, &event, &decl, &routes, args, deadline).await;
            let pending = realm.lock().await.pending_dispatches.remove(&id);
            let Some(pending) = pending else {
                return; // dropped (realm state changed); never leaked beyond its deadline
            };
            let payload = json!({
                "call_id": id,
                "event": pending.event,
                "entries": entries,
            });
            match Realm::submit(&realm, pending.caller.clone(), &pending.reply, payload).await {
                Ok(rx) => {
                    let tasks2 = realm.lock().await.tasks.clone();
                    tasks2.spawn(async move {
                        let _ = rx.await;
                    });
                }
                Err(e) => eprintln!(
                    "dispatch completion to {}/{} failed: {e:#}",
                    pending.caller.booth_type,
                    pending.caller.key.render()
                ),
            }
        });
        Ok(call_id)
    }

    async fn run_dispatch_round(
        self_arc: &SharedRealm,
        event: &str,
        decl: &DispatchDecl,
        routes: &[crate::event::Route],
        args: Value,
        deadline: tokio::time::Instant,
    ) -> Vec<Value> {
        let payload = effector_protocol::Payload::from_json(&args);
        let mut entries: Vec<Value> = Vec::new();
        for (idx, route) in routes.iter().enumerate() {
            let targets =
                Self::dispatch_targets(self_arc, route, &payload, &mut entries).await;
            let handler = route.entry.clone().unwrap_or_else(|| event.to_string());
            for (key, target) in targets {
                if tokio::time::Instant::now() >= deadline {
                    entries.push(err_entry(
                        &route.booth_type,
                        Some(&key),
                        "dispatch round deadline exceeded",
                    ));
                    Self::expire_remaining(routes, idx + 1, &mut entries);
                    return entries;
                }
                let call = Realm::call(
                    self_arc,
                    None,
                    target,
                    &handler,
                    args.clone(),
                );
                let outcome: Result<Value, String> =
                    match tokio::time::timeout_at(deadline, async {
                        let slot = call.await.map_err(|e| format!("{e:#}"))?;
                        match slot.wait().await.map_err(|e| format!("{e:#}"))? {
                            aura_booth::call::Waited::Done(r) => r.map_err(|e| format!("{e:#}")),
                            aura_booth::call::Waited::Pending(_) => {
                                Err("cold target cannot answer a dispatch round".to_string())
                            }
                        }
                    })
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => Err("dispatch round deadline exceeded".to_string()),
                    };
                match outcome {
                    Ok(v) => {
                        let stop = decl.mode == DispatchMode::First && !v.is_null();
                        entries.push(ok_entry(&route.booth_type, &key, v));
                        if stop {
                            return entries;
                        }
                    }
                    Err(e) => {
                        entries.push(err_entry(&route.booth_type, Some(&key), &e));
                        if e == "dispatch round deadline exceeded" {
                            Self::expire_remaining(routes, idx + 1, &mut entries);
                            return entries;
                        }
                    }
                }
            }
        }
        entries
    }

    /// Expiry completes the round with `Err` entries for whatever has not answered
    /// (ADR-0065 §4): one entry per remaining subscriber route.
    fn expire_remaining(
        routes: &[crate::event::Route],
        from: usize,
        entries: &mut Vec<Value>,
    ) {
        for route in routes.iter().skip(from) {
            entries.push(err_entry(
                &route.booth_type,
                None,
                "dispatch round deadline exceeded",
            ));
        }
    }

    /// Resolve one route's targets against the call's arguments. A route whose target cannot
    /// be resolved (missing key field, missing probe, no plan, zero scan hits, scan error)
    /// contributes an `Err` entry — never an omission (ADR-0065 §4).
    async fn dispatch_targets(
        self_arc: &SharedRealm,
        route: &crate::event::Route,
        payload: &effector_protocol::Payload,
        entries: &mut Vec<Value>,
    ) -> Vec<(InstanceKey, InstanceId)> {
        match &route.resolution {
            RouteResolution::Singleton => vec![(
                InstanceKey::Singleton,
                InstanceId {
                    booth_type: route.booth_type.clone(),
                    key: InstanceKey::Singleton,
                },
            )],
            RouteResolution::Field(field) => match payload.get_str(field) {
                Some(k) if !k.is_empty() => {
                    let key = InstanceKey::Named(k.to_string());
                    vec![(
                        key.clone(),
                        InstanceId {
                            booth_type: route.booth_type.clone(),
                            key,
                        },
                    )]
                }
                _ => {
                    entries.push(err_entry(
                        &route.booth_type,
                        None,
                        &format!("missing key field `{field}`"),
                    ));
                    Vec::new()
                }
            },
            RouteResolution::Scan {
                collection,
                index,
                probe_field,
            } => {
                let Some(effector) = payload.field_json(probe_field) else {
                    entries.push(err_entry(
                        &route.booth_type,
                        None,
                        &format!("missing probe field `{probe_field}`"),
                    ));
                    return Vec::new();
                };
                let plan = { self_arc.lock().await.plan_of(&route.booth_type).cloned() };
                let Some(plan) = plan else {
                    entries.push(err_entry(
                        &route.booth_type,
                        None,
                        "route names a scan but the type declared no storage plan",
                    ));
                    return Vec::new();
                };
                let mq = { self_arc.lock().await.mq.clone() };
                match crate::store_exec::resolve_scan_targets(
                    &mq, &plan, collection, index, &effector,
                ) {
                    Ok(rows) if rows.is_empty() => {
                        entries.push(err_entry(&route.booth_type, None, "scan resolved no target"));
                        Vec::new()
                    }
                    Ok(rows) => rows
                        .into_iter()
                        .map(|k| {
                            let key = InstanceKey::Named(k);
                            (
                                key.clone(),
                                InstanceId {
                                    booth_type: route.booth_type.clone(),
                                    key,
                                },
                            )
                        })
                        .collect(),
                    Err(e) => {
                        entries.push(err_entry(
                            &route.booth_type,
                            None,
                            &format!("scan failed: {e}"),
                        ));
                        Vec::new()
                    }
                }
            }
        }
    }
}
