//! Call-slot plane: static call declarations, in-flight calls with
//! deadlines, the deadline sweep. Split out of lib.rs per ADR-0029.

use super::{Realm, SharedRealm};
use aura_booth::call::{CallId, CallSlot, CallSpec, PendingEntry, Tier};
use aura_booth::{InstanceId, IterateOp, Job, JobKind};
use std::time::{Duration, Instant};

/// A stream's owner check: an id is an address, not a capability.
fn stream_owner(
    caller: Option<&InstanceId>,
    entry: &crate::StreamEntry,
    stream_id: &str,
) -> anyhow::Result<()> {
    if let (Some(who), Some(owner)) = (caller, entry.caller.as_ref()) {
        if who != owner {
            anyhow::bail!(
                "iterate: stream '{stream_id}' was started by {}/{}, not by {}/{}",
                owner.booth_type,
                owner.key.render(),
                who.booth_type,
                who.key.render()
            );
        }
    }
    Ok(())
}

impl Realm {
    pub fn declare_call(&mut self, booth_type: &str, spec: CallSpec) {
        self.call_specs.insert(booth_type.into(), spec);
    }

    /// Streaming call (ADR-0034): the iterate verbs ride the same hot
    /// call machinery as `call` — queue job + oneshot + deadline — and
    /// the stream registry is frame identity, not new machinery. Hot
    /// tier only (§5): a pull parks the caller briefly; cold streaming
    /// has no known consumer. Start mints the stream id (the same
    /// counter shape pending_remote uses) and registers the producer
    /// binding; Next/Dispose resolve through it and re-address the
    /// handler with the original start args (envelope-mode handlers are
    /// stateless per call — the guard state is theirs).
    pub async fn iterate(self_arc: &SharedRealm, op: IterateOp) -> anyhow::Result<CallSlot> {
        Self::iterate_from(self_arc, None, op).await
    }

    /// `caller` names the instance this stream is being driven FROM (a booth's
    /// `ctx.iterate`) or `None` for a trusted host door (the gateway, a test).
    /// The stream remembers it; Next/Dispose from another instance is refused.
    pub async fn iterate_from(
        self_arc: &SharedRealm,
        caller: Option<&InstanceId>,
        op: IterateOp,
    ) -> anyhow::Result<CallSlot> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let (kind, stream, handler, args, target) = {
            let mut realm = self_arc.lock().await;
            let (kind, stream, handler, args, target) = match op {
                IterateOp::Start {
                    target,
                    handler,
                    args,
                } => {
                    if !realm.types.contains_key(&target.booth_type) {
                        anyhow::bail!("unknown booth type: {}", target.booth_type);
                    }
                    realm.call_seq += 1;
                    let sid = format!("stream-{}", realm.call_seq);
                    realm.streams.insert(
                        sid.clone(),
                        crate::StreamEntry {
                            target: target.clone(),
                            handler: handler.clone(),
                            args: args.clone(),
                            caller: caller.cloned(),
                        },
                    );
                    (JobKind::Start, sid, handler, args, target)
                }
                IterateOp::Next { stream_id } => {
                    // The registry is the routing authority: the id
                    // alone names the producer (ADR-0034 §2 — a frame
                    // identity, no re-presented address).
                    let entry = realm.streams.get(&stream_id).ok_or_else(|| {
                        anyhow::anyhow!(
                            "iterate: stream '{stream_id}' not live (ended or released by eviction)"
                        )
                    })?;
                    stream_owner(caller, entry, &stream_id)?;
                    (
                        JobKind::Next,
                        stream_id,
                        entry.handler.clone(),
                        entry.args.clone(),
                        entry.target.clone(),
                    )
                }
                IterateOp::Dispose { stream_id } => {
                    if let Some(entry) = realm.streams.get(&stream_id) {
                        stream_owner(caller, entry, &stream_id)?;
                    }
                    match realm.streams.remove(&stream_id) {
                    // Dispose is idempotent (ADR-0034 §3): an unknown
                    // stream answers success without a job.
                    None => {
                        let spec_timeout = realm
                            .call_specs
                            .values()
                            .next()
                            .and_then(|s| s.timeout)
                            .unwrap_or(Duration::from_secs(30));
                        let _ = reply_tx.send(Ok(serde_json::Value::Null));
                        return Ok(CallSlot::Hot {
                            rx: reply_rx,
                            deadline: Some((
                                tokio::time::Instant::now() + spec_timeout,
                                spec_timeout,
                            )),
                        });
                    }
                        Some(entry) => (
                            JobKind::Dispose,
                            stream_id,
                            entry.handler.clone(),
                            entry.args.clone(),
                            entry.target,
                        ),
                    }
                }
            };
            (kind, stream, handler, args, target)
        };
        // THE WAIT HAS A TIMER ONLY WHERE NOTHING CAN REPORT PROGRESS (ADR-0047 as extended).
        //
        // Remote: the spec's number is a SILENCE budget, and the party that can observe silence is
        // the dispatch — it sees the node's `Frame::Progress` and the clock together. A second,
        // wall-clock timer here would abandon the result while the node is still working, which is
        // the defect the dispatch's arm exists to remove.
        //
        // In-process: there is no such report. The body runs on the caller's own thread and says
        // nothing until it answers, so silence is indistinguishable from work — and the honest
        // reading of an unobservable call is the old one: the deadline is wall time.
        let (grace, remote) = {
            let realm = self_arc.lock().await;
            let grace = realm
                .call_specs
                .get(&target.booth_type)
                .and_then(|s| s.timeout)
                .unwrap_or(Duration::from_secs(30));
            let remote = matches!(
                realm.types.get(&target.booth_type).map(|t| &t.body),
                Some(aura_booth::Body::Remote { .. })
            );
            (grace, remote)
        };
        {
            let mut realm = self_arc.lock().await;
            let inst = realm.instance(self_arc.clone(), &target).await?;
            let send = inst.queue.tx.try_send(Job {
                kind,
                stream: stream.clone(),
                handler,
                args,
                reply: reply_tx,
            });
            if send.is_err() && kind == JobKind::Start {
                // Roll the registration back: a Start that never made it
                // into the queue must not leave a live-but-dead stream.
                realm.streams.remove(&stream);
            }
            send.map_err(|_| anyhow::anyhow!("queue full: {}/{}", target.booth_type, target.key))?;
        }
        // Per-job consumer, same shape as `call`'s hot arm: drain OUR
        // job from the instance queue and run it.
        let spawn_realm = self_arc.clone();
        let spawn_target = target.clone();
        let tasks = spawn_realm.lock().await.tasks.clone();
        tasks.spawn(async move {
            let job = {
                let mut r = spawn_realm.lock().await;
                r.instances
                    .get_mut(&(spawn_target.booth_type.clone(), spawn_target.key.clone()))
                    .and_then(|i| i.queue.rx.try_recv().ok())
            };
            if let Some(job) = job {
                Realm::run_job(spawn_realm, &spawn_target, job).await;
            }
        });
        Ok(CallSlot::Hot {
            rx: reply_rx,
            deadline: (!remote).then(|| (tokio::time::Instant::now() + grace, grace)),
        })
    }

    /// The unified call (ADR-0036): a call IS a stream Start (the realm
    /// registers, the producer may answer terminal immediately — the
    /// invoke fast path's registration unwinds in run_job). Value
    /// consumers wait the slot through `CallSlot::unwrap` (the
    /// Start+terminal-unwrap sugar); cold-tier callers get Pending and
    /// the result arrives via resolve_call as before.
    pub async fn call(
        self_arc: &SharedRealm,
        caller: Option<&str>,
        target: InstanceId,
        handler: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<CallSlot> {
        let handler = handler.to_string();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let call_id = {
            let mut realm = self_arc.lock().await;
            if !realm.types.contains_key(&target.booth_type) {
                anyhow::bail!("unknown booth type: {}", target.booth_type);
            }
            let spec = realm
                .call_specs
                .get(&target.booth_type)
                .cloned()
                .unwrap_or_else(|| CallSpec::hot(Duration::from_secs(30)));
            match spec.tier {
                Tier::Hot => {
                    // Measured by the dispatch for a remote body (silence) and here for a local one
                    // (wall time) — the same split, and the same reason, as the submit path above.
                    let grace = spec.timeout.unwrap_or(Duration::from_secs(30));
                    let remote = matches!(
                        realm.types.get(&target.booth_type).map(|t| &t.body),
                        Some(aura_booth::Body::Remote { .. })
                    );
                    // One code path (§4): mint + register like every
                    // Start. A terminal first reply (the invoke shape —
                    // the common case here) unwinds the registration in
                    // run_job's bookkeeping; mint-and-discard costs
                    // nothing measurable.
                    realm.call_seq += 1;
                    let sid = format!("stream-{}", realm.call_seq);
                    realm.streams.insert(
                        sid.clone(),
                        crate::StreamEntry {
                            target: target.clone(),
                            handler: handler.clone(),
                            args: args.clone(),
                            caller: None,
                        },
                    );
                    let inst = realm.instance(self_arc.clone(), &target).await?;
                    let send = inst.queue.tx.try_send(Job {
                        kind: aura_booth::JobKind::Start,
                        stream: sid.clone(),
                        handler: handler.to_string(),
                        args: args.clone(),
                        reply: reply_tx,
                    });
                    if send.is_err() {
                        realm.streams.remove(&sid);
                        return Err(anyhow::anyhow!(
                            "queue full: {}/{}",
                            target.booth_type,
                            target.key
                        ));
                    }
                    drop(realm);
                    // Spawn the consumer that drains this job (submit's
                    // per-job consumer shape).
                    let spawn_realm = self_arc.clone();
                    let tasks = spawn_realm.lock().await.tasks.clone();
                    tasks.spawn(async move {
                        let job = {
                            let mut r = spawn_realm.lock().await;
                            r.instances
                                .get_mut(&(target.booth_type.clone(), target.key.clone()))
                                .and_then(|i| {
                                    // Take only OUR job: recv from this instance's rx.
                                    i.queue.rx.try_recv().ok()
                                })
                        };
                        if let Some(job) = job {
                            Self::run_job(spawn_realm, &target, job).await;
                        }
                    });
                    // The Start+unwrap sugar, right here (ADR-0036 §1:
                    // "the realm unwraps `value` into the parked caller
                    // as the single value"): the machinery replies with
                    // the envelope; a parked VALUE consumer sees the
                    // unwrapped terminal value. `Realm::iterate` — the
                    // other entry to the same machinery — hands the
                    // cursor the envelope unchanged.
                    let (value_tx, value_rx) = tokio::sync::oneshot::channel();
                    let tasks = self_arc.lock().await.tasks.clone();
                    tasks.spawn(async move {
                        let out = match reply_rx.await {
                            Ok(Ok(v)) => aura_booth::Envelope::unwrap_terminal(v),
                            Ok(Err(e)) => Err(e),
                            Err(_) => Err(anyhow::anyhow!("call reply dropped")),
                        };
                        let _ = value_tx.send(out);
                    });
                    return Ok(CallSlot::Hot {
                        rx: value_rx,
                        deadline: (!remote).then(|| (tokio::time::Instant::now() + grace, grace)),
                    });
                }
                Tier::Cold => {
                    realm.call_seq += 1;
                    let call_id = CallId(format!("call-{}", realm.call_seq));
                    realm.pending_calls.insert(
                        call_id.clone(),
                        PendingEntry {
                            registered_at: Instant::now(),
                            deadline: None,
                            reply: Some(reply_tx),
                            session: caller.map(|s| s.to_string()),
                        },
                    );
                    call_id
                }
            }
        };
        // Cold path: the job still reaches the target's queue (the
        // target executes without a parked caller); the result is
        // resolved back through resolve_call when it completes. The
        // ADR-0036 unwrap rides the same rule as the hot arm: a value
        // consumer terminal-unwraps before the reply leaves the realm
        // (re-entry answers the transcript with the value, not the
        // envelope — surfaces stay value-shaped).
        let resolve_id = call_id.clone();
        {
            let realm = self_arc.clone();
            let tasks = realm.lock().await.tasks.clone();
            tasks.spawn(async move {
                let rx = Self::submit(&realm, target, &handler, args).await;
                if let Ok(rx) = rx {
                    if let Ok(result) = rx.await {
                        let result = result.and_then(aura_booth::Envelope::unwrap_terminal);
                        Self::resolve_call(&realm, &resolve_id, result).await;
                    }
                }
            });
        }
        Ok(CallSlot::Cold { call_id })
    }

    pub async fn resolve_call(
        self_arc: &SharedRealm,
        call_id: &CallId,
        result: anyhow::Result<serde_json::Value>,
    ) -> bool {
        let Some(mut entry) = self_arc.lock().await.pending_calls.remove(call_id) else {
            return false;
        };
        if let Some(reply) = entry.reply.take() {
            let _ = reply.send(result);
        }
        true
    }

    pub fn pending_calls_len(&self) -> usize {
        self.pending_calls.len()
    }

    pub async fn sweep_deadlines(&mut self) {
        let now = Instant::now();
        let expired: Vec<CallId> = self
            .pending_calls
            .iter()
            .filter(|(_, e)| matches!(e.deadline, Some(d) if d <= now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(mut entry) = self.pending_calls.remove(&id) {
                if let Some(reply) = entry.reply.take() {
                    let _ = reply.send(Err(anyhow::anyhow!("call timed out: {}", id.0)));
                }
            }
        }
    }
}
