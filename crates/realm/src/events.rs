//! Event + MQ plane: emit, queue compaction. Split out of lib.rs per
//! ADR-0029.
//!
//! Two rulings shape this file. A queue's consumer set must be CLOSED
//! (ADR-0038 §1: a key-less subscription delivers to the singleton
//! instance, so every partition has exactly one consumer) — the slice is a
//! structural `mq::InstanceKey`, never a magic string. And no emit may be
//! dropped silently (ADR-0038 §4: a matched route producing no real target
//! is as observable as an event with no route at all — the `__default__`
//! fallback instance is retired).
//!
//! Retention (ADR-0039 §2) lives here too, because compaction runs on the
//! write path: the watermark's denominator is the route registry filtered
//! by the `cursor_ttl` predicate.

use super::{Realm, SharedRealm};
use crate::event::DeadReason;
use crate::mq::{self, InstanceKey};
use crate::store_exec;
use aura_booth::{InstanceId, InstanceKey as BoothKey, RouteResolution};

impl Realm {
    /// A job's frames, in the order it produced them, resumable by sequence number.
    ///
    /// The frames ARE the stream (ADR-0052). One queue already exists, its rows are
    /// already ordered and already addressable, and a "result stream" that buffered
    /// the same rows a second time would be the same data with a second lifecycle to
    /// get wrong — including the question of what happens to it when the job's realm
    /// dies, which is the question this answers: the rows live in the PARENT, so a
    /// reader can still read them after the realm that produced them is gone.
    ///
    /// Reading needs the address, not just the job: frames are delivered into the
    /// dispatching booth's queue, so a reader that knows the job id alone would have
    /// to search every booth's queue to find it. Whoever dispatched the job filled in
    /// `Job::booth`, so it has both.
    pub fn job_frames(
        store: &mq::MqStore,
        dispatcher: &str,
        job: &str,
        after_seq: u64,
    ) -> anyhow::Result<Vec<(u64, serde_json::Value)>> {
        let (_, key) = dispatcher.split_once('/').ok_or_else(|| {
            anyhow::anyhow!("frame address `{dispatcher}` is not `type/key`")
        })?;
        let part = if key.is_empty() {
            InstanceKey::Singleton
        } else {
            InstanceKey::Named(key.to_string())
        };
        let rows = mq::backlog(store, crate::frame_path::JOB_FRAME_EVENT, &part, after_seq)?;
        Ok(rows
            .into_iter()
            // The partition is the BOOTH, so it may hold several jobs' frames; the
            // path tells them apart, and a reader asking about one job gets one job.
            .filter(|(_, payload, _)| payload["path"][0]["job"] == job)
            .map(|(seq, payload, _)| (seq, payload))
            .collect())
    }

    /// Emit into this realm's own plan, and — if this realm is a job's — out to
    /// the booth that dispatched it.
    ///
    /// Both, always, and in that order. ADR-0051 §4 says the frames a job
    /// produces cross the boundary; it does not say "some of them", and a
    /// filtered version of that sentence would be a policy nobody declared:
    /// picking which events are "internal" would need a per-type declaration
    /// that does not exist, and getting it wrong hides exactly the frames an
    /// operator is looking for. So the local plane delivers what it can, and the
    /// same frame goes home with the path that says which job and op spoke.
    ///
    /// A local failure is returned AFTER the frame has left: a job whose own
    /// router choked still reported what happened, which is the more useful half
    /// of the two.
    pub async fn emit(
        self_arc: &SharedRealm,
        emitter: Option<&str>,
        event: &str,
        data: impl Into<effector_protocol::Payload>,
    ) -> anyhow::Result<()> {
        // ADR-0009: the plane's currency is the payload, and a `serde_json::Value` is one spelling
        // of it. An in-process caller converts here, once; a remote booth's bytes arrive as bytes
        // and are never spelled at all.
        let data: effector_protocol::Payload = data.into();
        // ADR-0065: `:` and `/` are one separator — the canonical spelling is what the router,
        // the queue dictionary and the frame carry, so `a:b` and `a/b` are one event throughout.
        let event = aura_booth::event_name::canonical(event);
        let event = event.as_str();
        // ADR-0065 §2: a booth publishes only what its type declared in `emits`; an undeclared
        // name does not route, and the attempt lands in the dead ring. Host-side emission (no
        // emitter — Engine::emit_in, job frames, timers) is the venue speaking, outside the
        // declaration.
        if let Some(name) = emitter {
            let mut realm = self_arc.lock().await;
            match realm.types.get(name).map(|t| t.declares_emit_of(event)) {
                Some(false) => {
                    realm
                        .dead_events
                        .push(event, data.to_json_display(), DeadReason::UndeclaredEmit);
                    anyhow::bail!(
                        "event `{event}` is not declared in the emits surface of booth `{name}`"
                    );
                }
                _ => {}
            }
        }
        let ephemeral = self_arc.lock().await.is_ephemeral();
        let local = Self::emit_local(self_arc, emitter, event, &data).await;

        // Cloned out from under the lock, then dropped: posting into the parent
        // takes the PARENT's lock, and holding ours across it would be a
        // two-lock ordering the realm never otherwise needs.
        let out = { self_arc.lock().await.frames_out.clone() };
        match out {
            Some(out) => {
                let frame = effector_protocol::Payload(effector_protocol::PayloadValue::Map(vec![
                    (
                        "kind".to_string(),
                        effector_protocol::PayloadValue::Str(
                            crate::frame_path::kind::EMIT.to_string(),
                        ),
                    ),
                    (
                        "event".to_string(),
                        effector_protocol::PayloadValue::Str(event.to_string()),
                    ),
                    ("data".to_string(), data.0),
                ]));
                Self::deliver_frame(&out.parent, &out.dispatcher, &out.path, frame).await?;
            }
            // A persistent realm has no dispatcher, and its emits are its own
            // business — that is not this case. A TEMPORARY realm has one thing to
            // say to the world and one audience; if the channel is missing, its
            // frames would vanish, and "the job emitted nothing" is exactly the
            // silent failure a boundary is supposed to prevent.
            None if ephemeral => {
                anyhow::bail!(
                    "this temporary realm has no outbound channel, so `{event}` would be \
                     dropped: a job's realm is given one at dispatch (ADR-0051 §4)"
                );
            }
            None => {}
        }

        local
    }

    /// Post one frame into the dispatching booth's queue on the parent realm.
    ///
    /// Addressed, not emitted: `emit` would run the parent's ROUTER, and a
    /// dispatcher is not a subscriber to an event — it is the recipient of a
    /// message about a job it submitted. Directed delivery also means the channel
    /// needs no route row anywhere: the address is `Job::booth`, which the
    /// dispatcher itself filled in.
    ///
    /// The queue row is the ordinary one (`mq::append`), so the booth reads its
    /// frames with the machinery it already has — a cursor over `job.frame` — and
    /// a dispatcher that is not live gets a backlog rather than a lost frame.
    pub async fn deliver_frame(
        parent: &SharedRealm,
        dispatcher: &str,
        path: &crate::frame_path::FramePath,
        mut payload: effector_protocol::Payload,
    ) -> anyhow::Result<()> {
        let (booth_type, key) = dispatcher.split_once('/').ok_or_else(|| {
            anyhow::anyhow!(
                "frame address `{dispatcher}` is not `type/key`: a job's frames go to the booth \
                 that dispatched it, and that booth is named by its instance id"
            )
        })?;
        let target = aura_booth::InstanceId {
            booth_type: booth_type.to_string(),
            key: BoothKey::parse(key),
        };
        let part = match &target.key {
            BoothKey::Singleton => InstanceKey::Singleton,
            BoothKey::Named(key) => InstanceKey::Named(key.clone()),
        };

        // The path is added here, not by the caller: every frame has one, and a
        // payload builder that forgot it would produce a frame from nowhere.
        let effector_protocol::PayloadValue::Map(fields) = &mut payload.0 else {
            anyhow::bail!("a job frame is a map carrying `kind` (ADR-0052)");
        };
        fields.push((
            "path".to_string(),
            effector_protocol::Payload::from_json(&path.to_value()).0,
        ));
        let frame = payload;

        let store = {
            // Activation first, the same way a routed emit does it: an inactive
            // subscriber binds its `@on` subscriptions on activation, and the row
            // then lands in a queue somebody is holding a cursor for.
            let mut realm = parent.lock().await;
            if !realm
                .instances
                .contains_key(&(target.booth_type.clone(), target.key.clone()))
            {
                realm.instance(parent.clone(), &target).await?;
            }
            realm.mq.clone()
        };
        // `append` answers the queue's new depth; the caller of an emit asked for
        // "it landed", and a depth nobody reads is noise. The error is not noise:
        // it means the frame did not leave.
        mq::append(
            &store,
            crate::frame_path::JOB_FRAME_EVENT,
            &part,
            &frame,
            Some(booth_type),
        )
        .map(|_depth| ())
    }

    /// The realm's own plane: routes, activation, queues. Split out of `emit` so
    /// that "delivered here" and "crossed the boundary" stay two statements.
    async fn emit_local(
        self_arc: &SharedRealm,
        emitter: Option<&str>,
        event: &str,
        data: &effector_protocol::Payload,
    ) -> anyhow::Result<()> {
        let routes = {
            let mut realm = self_arc.lock().await;
            // ADR-0012: no emits whitelist — the receiver set is a runtime
            // fact; an emit with no subscribers lands in the dead ring.
            // `emitter` rides the queued row (mq's `_emitter` key) so a subscriber can tell who
            // spoke: the venue routed the event, so who sent it is the venue's own knowledge.
            let matched = realm.router.matches(event);
            if matched.is_empty() {
                realm.dead_events.push(event, data.to_json_display(), DeadReason::NoRoute);
                return Ok(());
            }
            matched
        };
        // Dedupe by queue identity: several routes may bind the same queue
        // (two subscriber types on one event) — the queue fans out to all
        // of them, a second send would double-deliver. Activation of every
        // matched route's target happens in the SAME pass, before any send,
        // so every subscriber's cursor exists before the message lands.
        // Two keeping-classes, decided per route (ADR-0058 §1): durable targets share one queue
        // row per (event, instance); transient targets each get a job on their own instance.
        let mut rows: Vec<InstanceKey> = Vec::new();
        let mut direct: Vec<(String, InstanceKey, String)> = Vec::new();
        for route in routes {
            // Queue identity: the route's resolution produces the slice set
            // (Phase 4.13 — three mechanisms, discriminated at the row
            // layer). The slice is a STRUCTURAL marker (ADR-0039 §1) — the
            // singleton never enters the name dictionary, so no payload key
            // can alias into it; and the instance key is the variant
            // (ADR-0042), not a string round trip.
            let slices: Vec<InstanceKey> = match &route.resolution {
                RouteResolution::Singleton => vec![InstanceKey::Singleton],
                RouteResolution::Field(field) => {
                    match data.get_str(field) {
                        Some(key) if !key.is_empty() => {
                            vec![InstanceKey::Named(key.to_string())]
                        }
                        // ADR-0038 §4: a matched route whose declared key field
                        // is absent (or is not a non-empty string) is a MALFORMED
                        // event — not a delivery to some fallback instance. It
                        // reaches nobody, so it is recorded: the same class as a
                        // zero-target scan. (Empty = the singleton's ctx
                        // rendering, ADR-0042 — a named instance's key is
                        // non-empty by the route rule.)
                        _ => {
                            let mut realm = self_arc.lock().await;
                            realm.dead_events.push(
                                event,
                                data.to_json_display(),
                                DeadReason::MissingKeyField,
                            );
                            continue;
                        }
                    }
                }
                RouteResolution::Scan {
                    collection,
                    index,
                    probe_field,
                } => {
                    // The effector comes from the payload; missing = malformed
                    // (the same class as a missing key field). The scan
                    // itself resolves against the OWNING TYPE's plan —
                    // zero hits is a legitimate empty fan-out (delivers
                    // nowhere, no dead entry: append per slice is a
                    // backlog write, and there is no slice to write).
                    let Some(effector) = data.field_json(probe_field) else {
                        let mut realm = self_arc.lock().await;
                        realm
                            .dead_events
                            .push(event, data.to_json_display(), DeadReason::MissingKeyField);
                        continue;
                    };
                    let plan = {
                        let realm = self_arc.lock().await;
                        realm.plan_of(&route.booth_type).cloned()
                    };
                    let Some(plan) = plan else {
                        // The TYPE declared no storage plan, so its scan route
                        // cannot be resolved: a registration fault, not a quiet
                        // "nobody subscribed".
                        let mut realm = self_arc.lock().await;
                        realm
                            .dead_events
                            .push(event, data.to_json_display(), DeadReason::BrokenRoute);
                        continue;
                    };
                    match store_exec::resolve_scan_targets(
                        &self_arc.lock().await.mq,
                        &plan,
                        collection,
                        index,
                        &effector,
                    ) {
                        // ADR-0038 §4(b): a scan that answers no instance reached
                        // nobody — the same class as a payload missing its key
                        // field, and recorded the same way. Leaving it silent was
                        // the one delivery hole the invariant still had.
                        Ok(rows) if rows.is_empty() => {
                            let mut realm = self_arc.lock().await;
                            realm
                                .dead_events
                                .push(event, data.to_json_display(), DeadReason::NoTarget);
                            continue;
                        }
                        Ok(rows) => rows.into_iter().map(InstanceKey::Named).collect(),
                        Err(e) => {
                            // A broken reference (undeclared collection/index)
                            // is a registration fault, as observable as no
                            // route: recorded, never silent.
                            eprintln!("scan resolve failed for {event}: {e}");
                            let mut realm = self_arc.lock().await;
                            realm
                                .dead_events
                                .push(event, data.to_json_display(), DeadReason::BrokenRoute);
                            continue;
                        }
                    }
                }
            };
            for part in slices {
                // Virtual-booth activation: emitting to an instance that has
                // never run activates it first, so its @on subscriptions bind
                // before the event lands in the queue. The target's key IS
                // the slice value (the instance key = the resolved variant).
                let target = InstanceId {
                    booth_type: route.booth_type.clone(),
                    key: match &part {
                        InstanceKey::Singleton => BoothKey::Singleton,
                        InstanceKey::Named(k) => BoothKey::Named(k.clone()),
                    },
                };
                {
                    let realm = self_arc.lock().await;
                    if !realm
                        .instances
                        .contains_key(&(route.booth_type.clone(), target.key.clone()))
                    {
                        drop(realm);
                        let mut r = self_arc.lock().await;
                        r.instance(self_arc.clone(), &target).await?;
                    }
                }
                // Queue identity is the CONCRETE event name — for a wildcard
                // route that is the emitted name (route.event is the pattern);
                // one row per concrete event per partition, N cursors fan out.
                // The KEEPING is the route's: a transient route writes no row
                // and hands the job to the instance's own queue instead.
                match route.delivery {
                    aura_booth::Delivery::Durable => {
                        if !rows.contains(&part) {
                            rows.push(part);
                        }
                    }
                    aura_booth::Delivery::Transient => {
                        let handler =
                            route.entry.clone().unwrap_or_else(|| event.to_string());
                        if !direct
                            .iter()
                            .any(|(b, k, _)| b == &route.booth_type && k == &part)
                        {
                            direct.push((route.booth_type.clone(), part, handler));
                        }
                    }
                }
            }
        }
        for part in rows {
            let mut realm = self_arc.lock().await;
            // Persistent queues (step 2b): events are passively persisted on
            // emit — an evicted/not-yet-active subscriber's backlog is
            // delivered on re-activation. The dead ring only sees events
            // with NO matching route or no real target (checked above): a
            // matched route with no live instance is a backlog write, not a
            // loss.
            let event_name = event.to_string();
            let store = realm.mq.clone();
            if let Err(e) = mq::append(&store, &event_name, &part, data, emitter) {
                eprintln!("mq append failed for {event_name}/{part:?}: {e}");
                realm
                    .dead_events
                    .push(event, data.to_json_display(), DeadReason::AppendFailed);
                continue;
            }
            // Retention (step 2b follow-up + ADR-0039 §2): min-watermark
            // over REGISTERED subscribers — the route registry matching this
            // concrete event is the denominator (evicted instances still
            // count: their backlog replays; a type whose @on for this event
            // is gone does not), and a cursor past `cursor_ttl` leaves the
            // denominator (its backlog is forfeit). Compaction deletes
            // mq-data below the watermark. Runs on the emit path (write-path
            // compaction per the ruling); the scan cost is bounded by the
            // subscriber count.
            if let Err(e) = Self::compact_queue_locked(&mut realm, &event_name, &part, &store).await
            {
                eprintln!("mq compaction failed for {event_name}/{part:?}: {e}");
            }
        }
        // Transient deliveries: no row, no cursor, no compaction. Each goes onto its own
        // instance's transient queue, drained by one worker per instance (ordered).
        for (booth_type, key, handler) in direct {
            if let Err(e) =
                Self::deliver_transient(self_arc, &booth_type, &key, handler, event, data, emitter)
                    .await
            {
                eprintln!("transient delivery failed for {event}/{booth_type}: {e}");
            }
        }
        Ok(())
    }

    /// Hand one transient delivery to an instance's own queue (ADR-0058 §1).
    ///
    /// The sender is created on first use and lives in the realm until the instance is evicted;
    /// the worker drains it one job at a time, so transient deliveries to one instance keep their
    /// order. It holds a Weak realm — the retain-cycle rule for anything that outlives a job.
    async fn deliver_transient(
        self_arc: &SharedRealm,
        booth_type: &str,
        key: &InstanceKey,
        handler: String,
        event: &str,
        data: &effector_protocol::Payload,
        emitter: Option<&str>,
    ) -> anyhow::Result<()> {
        let sender = {
            let booth_key = match key {
                InstanceKey::Singleton => BoothKey::Singleton,
                InstanceKey::Named(k) => BoothKey::Named(k.clone()),
            };
            let mut realm = self_arc.lock().await;
            let slot = (booth_type.to_string(), booth_key.clone());
            match realm.transient.get(&slot) {
                Some(tx) => tx.clone(),
                None => {
                    let capacity = realm.queue_capacity.max(1);
                    let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::TransientJob>(capacity);
                    realm.transient.insert(slot, tx.clone());
                    let weak = std::sync::Arc::downgrade(self_arc);
                    let id = InstanceId {
                        booth_type: booth_type.to_string(),
                        key: booth_key,
                    };
                    // The guard above holds the registry: locking `self_arc` again here would
                    // deadlock the very task that owns the lock.
                    let tasks = realm.tasks.clone();
                    tasks.spawn(async move {
                        while let Some(job) = rx.recv().await {
                            let Some(realm) = std::sync::Weak::upgrade(&weak) else {
                                break;
                            };
                            Self::run_job_queued(
                                realm,
                                &id,
                                aura_booth::QueuedJob {
                                    handler: job.handler,
                                    args: job.args,
                                },
                                &job.event,
                                job.origin,
                            )
                            .await;
                        }
                    });
                    tx
                }
            }
        };
        let job = crate::TransientJob {
            handler,
            // A transient delivery is a handler call, and `aura_booth`'s handlers take JSON: this
            // edge spells, by name, rather than pretending the payload is a document.
            args: data.to_json().map_err(|e| anyhow::anyhow!("{e}"))?,
            event: event.to_string(),
            origin: emitter.map(str::to_string),
        };
        // At-most-once: a full queue sheds the delivery, and the shed is an observation.
        if sender.try_send(job).is_err() {
            let mut realm = self_arc.lock().await;
            realm
                .dead_events
                .push(event, data.to_json_display(), DeadReason::Shed);
        }
        Ok(())
    }

    async fn compact_queue_locked(
        realm: &mut Realm,
        event: &str,
        part: &InstanceKey,
        store: &mq::MqStore,
    ) -> anyhow::Result<()> {
        let Some(event_id) = mq::event_id_of(store, event)? else {
            return Ok(());
        };
        let instance_key_id = mq::instance_key_id(store, part)?;
        let rows = mq::cursor_rows(store, event_id, instance_key_id)?;
        if rows.is_empty() {
            return Ok(());
        }
        // Registered subscriber check: the row's TYPE must currently
        // register a route that MATCHES this concrete event (exact or
        // wildcard). The EventRoute registry is the watermark's denominator
        // — the durable subscription set, never the raw cursor keys.
        // Eviction (instance scale-to-zero) does NOT deregister, so an
        // evicted instance keeps pinning; a type hot swap drops the route
        // and the stale cursor row falls out.
        let ttl = realm.cursor_ttl;
        let now = mq::now_ms();
        let mut min_seq: Option<u64> = None;
        for (booth_id, cursor, last_active) in &rows {
            if !mq::booth_subscribes(store, *booth_id, event)? {
                continue;
            }
            // ADR-0039 §2: a row that has not advanced within `cursor_ttl`
            // LEAVES the denominator — its backlog is forfeit (compaction
            // may pass it). The row itself stays: deleting it would read the
            // cursor back as 0 and re-deliver whatever survives above the
            // watermark. `last_active_ms == 0` = unmarked, never expires.
            if mq::cursor_expired(*last_active, now, ttl) {
                continue;
            }
            min_seq = Some(match min_seq {
                Some(m) => m.min(*cursor),
                None => *cursor,
            });
        }
        if let Some(min_seq) = min_seq {
            if min_seq > 0 {
                let _ = mq::delete_before(store, event_id, instance_key_id, min_seq)?;
            }
            // Inert rows: a cursor at or below the watermark can never
            // replay anything (the rows it would have read are gone), so the
            // row itself is reclaimable. This is what keeps the cursor table
            // from accumulating one row per partition ever seen.
            for (booth_id, cursor, _) in &rows {
                if *cursor < min_seq {
                    mq::drop_cursor(store, event_id, instance_key_id, *booth_id)?;
                }
            }
        }
        Ok(())
    }

    pub async fn compact_queue_for_test(
        self_arc: &SharedRealm,
        event: &str,
        part: &InstanceKey,
    ) -> anyhow::Result<()> {
        let mut realm = self_arc.lock().await;
        let store = realm.mq.clone();
        Self::compact_queue_locked(&mut realm, event, part, &store).await
    }
}
