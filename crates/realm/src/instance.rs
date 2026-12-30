//! Instance lifecycle: construction, activation, job execution,
//! eviction, timer glue, the evictor driver. Split out of lib.rs per
//! ADR-0029.

use super::{Realm, RemotePending, SharedRealm};

/// The remote call counter, one per PROCESS.
///
/// The table that matches an answer to its call is shared by every realm in the engine, because
/// the node's socket is one socket: a per-realm counter would let two realms both call a node
/// `rp-1` and then each take the other's value.
static REMOTE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
use crate::mq::InstanceKey;
use crate::DEFAULT_CURSOR_TTL;
use crate::{event, mq, timer};
use aura_booth::{Instance, InstanceId, Job};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::interval;

/// One subscription's queue, resolved for this pass: the concrete event name,
/// the partition it lands in, whether the subscription was a WILDCARD (its
/// expansion is re-derived every pass, so a new concrete event joins by itself),
/// the names that expansion produced, and the handler that will drain it.
///
/// A named alias rather than a five-field tuple spelled out at the site: the
/// tuple is the shape of the drain loop's table, and it appears in its
/// construction and its walk.
type ResolvedQueue = (String, InstanceKey, bool, Vec<String>, Option<String>);

impl Realm {
    /// THE STOP DOOR (ADR-0047 §3): ask an activation to stop at its next boundary.
    ///
    /// A framework call, not an event: a delivery addressed to a busy instance
    /// queues behind the work it means to stop (measured on gravity's turn
    /// booth). Stage two — abandoning the operation in flight — is the INTERRUPT and is
    /// not here yet; it needs the execution layer's one primitive.
    pub fn stop_set(&self, instance: &aura_booth::InstanceId) {
        self.stops.set(instance);
    }

    /// The activation answered the request (or none is running): forget it. A
    /// bit that outlives its activation would stop the next one.
    pub fn stop_clear(&self, instance: &aura_booth::InstanceId) {
        self.stops.clear(instance);
    }

    /// THE INTERRUPT DOOR (ADR-0047 §4, stage two): stop waiting for the call that is
    /// running on this instance, and let the caller take the terminal value. `false`
    /// means nothing was running — a page's cancel arriving after its turn ended is
    /// exactly that, and it is not an error.
    pub fn stop_interrupt(&self, instance: &aura_booth::InstanceId) -> bool {
        self.stops.interrupt(instance)
    }

    pub async fn shared_async(self) -> anyhow::Result<SharedRealm> {
        let store = self.mq.clone();
        let arc = Arc::new(tokio::sync::Mutex::new(self));
        let handle = timer::TimerDriver::spawn(arc.clone(), store)?;
        arc.lock().await.timers = handle;
        Ok(arc)
    }

    /// A realm over a store that is ALREADY bound to `id` (ADR-0050 §2: the id
    /// is the identity, `[u32 BE id]` is the prefix).
    ///
    /// The two are checked against each other, and the check differs by kind:
    ///
    /// - a PERSISTED realm's store must be prefix-bound to its id — a store
    ///   that is not would be a realm whose keys live somewhere else, and there
    ///   is no unprefixed realm left to fall back to.
    /// - a TEMPORARY realm (`Ephemeral`) owns no slice of any persistent
    ///   keyspace: its store must be an in-memory engine with no prefix at all
    ///   (ADR-0050 §5/§6). Refusing anything else HERE is what makes "nothing
    ///   in a temporary realm is persisted" a property of the realm rather than
    ///   a promise kept by every write path below it.
    ///
    /// Production realms come from `RealmSet::open` and
    /// `RealmSet::create_ephemeral`.
    /// Install the job door (ADR-0056). The entry point calls this on the realm
    /// a booth actually lives in; a realm minted for a job keeps `None`, which is
    /// what makes "a job's realm cannot dispatch" a property rather than a check.
    pub fn set_door(&mut self, door: std::sync::Arc<crate::dispatch::Door>) {
        self.door = Some(door);
    }

    pub fn with_mq(id: crate::RealmId, mq_store: mq::MqStore) -> anyhow::Result<Self> {
        match id.storage_prefix() {
            Some(prefix) => {
                if !mq_store.prefix().starts_with(&prefix) {
                    anyhow::bail!(
                        "realm {id}: this store is not prefix-bound to it (prefix {:02x?}) — \
                         a realm's keys must live under its own id",
                        mq_store.prefix()
                    );
                }
            }
            None => {
                if !mq_store.is_memory() {
                    anyhow::bail!(
                        "realm {id}: a temporary realm's store is memory and only memory \
                         (ADR-0050 §6) — this handle addresses a persistent engine"
                    );
                }
                if !mq_store.prefix().is_empty() {
                    anyhow::bail!(
                        "realm {id}: a temporary realm binds no prefix (prefix {:02x?}) — its \
                         store is an engine of its own, not a slice of another realm's",
                        mq_store.prefix()
                    );
                }
            }
        }
        Ok(Self {
            id,
            types: HashMap::new(),
            instances: HashMap::new(),
            queue_capacity: 64,
            mq: mq_store.clone(),
            stops: crate::stop::Stops::default(),
            idle_ttl: Duration::from_secs(30),
            dispatch_timeout: Duration::from_secs(30),
            cursor_ttl: DEFAULT_CURSOR_TTL,
            router: event::EventRouter::default(),
            deferred_surface_validation: false,
            transient: HashMap::new(),
            executors: effector_runtime::carrier::executor::Executors::new(),
            pool: crate::pool::NodePool::new(),
            reach: crate::pool::Reach::All,
            code_base_url: None,
            venue: None,
            streams: HashMap::new(),
            call_specs: HashMap::new(),
            pending_calls: HashMap::new(),
            pending_dispatches: HashMap::new(),
            call_seq: 0,
            store_plans: HashMap::new(),
            persisted_schemas: HashMap::new(),
            dead_events: event::DeadEvents::default(),
            // A realm is born with no way out. Dispatch is the only thing that installs one, and
            // it does so on the realm it just minted for a job (ADR-0051 §4).
            frames_out: None,
            // And with no door (ADR-0056): the entry point installs it on the
            // realm a booth actually lives in. A realm minted for a job keeps
            // `None` — that is the rule, not an omission.
            door: None,
            // The registry's schemas are compile-time constants, so a failure here is a bug in
            // this crate, not a condition to report — the same shape `json_response` uses for its
            // own infallible encode. (`unwrap_in_result` joins `expect_used` in the allow: this
            // fn returns a `Result`, but THIS value is not a fallible step in it.)
            #[allow(clippy::expect_used, clippy::unwrap_in_result)]
            resources: crate::resources::Registry::new(mq_store.clone())
                .expect("the resource registry's own schemas are fixed at compile time"),
            // Placeholder; the real handle lands right after the realm
            // is wrapped in its Arc (the driver needs the SharedRealm).
            timers: timer::TimerHandle::detached(),
            tasks: crate::tasks::Tasks::new(),
        })
    }

    /// Is this realm the TEMPORARY kind? The kind IS the id (ADR-0050 §5) — there
    /// is no second flag to keep in step. Registration writes the same rows either
    /// way; for a temporary realm they land in a store that dies with it.
    pub fn is_ephemeral(&self) -> bool {
        self.id.persisted().is_none()
    }

    /// Make sure an instance exists (the call and event paths ask for one by address). `pub` for
    /// the wire face, which must create the instance a host call is scoped to before it can answer.
    pub async fn instance(
        &mut self,
        self_arc: SharedRealm,
        id: &InstanceId,
    ) -> anyhow::Result<&mut Instance> {
        let key = (id.booth_type.clone(), id.key.clone());
        if !self.instances.contains_key(&key) {
            let inst = Instance::new(id.clone(), self.queue_capacity);
            // __wake: fresh residency. Runs on first activation too —
            // symmetric with __sleep; a first-time wake is still a wake.
            // ADR-0043 §3: the hook lives in the type's hook table —
            // Compiled runs directly, Declared rides the executor
            // (the handler VM executed ctx.on at load).
            if let Some(booth) = self.types.get(&id.booth_type) {
                if let Some(hook) = booth.hooks.get("__wake").cloned() {
                    let body = booth.body.clone();
                    let executors = self.executors.clone();
                    let owner = self.owner_of(id);
                    let ctx = Self::ctx_for(
                        self_arc.clone(),
                        self.mq.clone(),
                        self.plan_of(&id.booth_type),
                        self.schema_of(&id.booth_type).cloned().flatten(),
                        id,
                        owner,
                        &self.resources,
                        &self.stops,
                    );
                    let host = self.delivery_bridge_for(&ctx, id);
                    Self::run_hook(
                        &hook,
                        Some(body),
                        &executors,
                        host,
                        id,
                        &ctx,
                        "__wake",
                        booth.concurrency,
                    )
                    .await?;
                }
            }
            // Subscribe to the event queues this type's @on declarations
            // bind (Phase 4.5c step 2b): persistent partitions over the
            // store, one per (event, partition); the subscriber holds a
            // cursor. ADR-0038 §1: a KEY-LESS route delivers to the type's
            // singleton instance, so only that instance binds the singleton
            // queue — the old broadcast (every instance holding its own
            // participant cursor on one shared queue behind one shared
            // cursor row) made the retention denominator an open set.
            // (event, partition, wildcard, declared entry — `None` = the event name).
            let mut subs: Vec<(String, InstanceKey, bool, Option<String>)> = Vec::new();
            if let Some(_booth) = self.types.get(&id.booth_type) {
                for route in self.router.routes_of(&id.booth_type) {
                    // A transient route owns no queue and no cursor (ADR-0058 §1): its delivery
                    // is a job handed to the instance, so binding a consumer for it would create
                    // a cursor that never advances and pin the watermark.
                    if route.delivery == aura_booth::Delivery::Transient {
                        continue;
                    }
                    let partition = match route.resolution {
                        // ADR-0038 §1: a key-less route's queue is consumed
                        // by the type's singleton instance only — variant
                        // matching (ADR-0042), never a string compare.
                        aura_booth::RouteResolution::Singleton => {
                            if !matches!(id.key, aura_booth::InstanceKey::Singleton) {
                                continue;
                            }
                            InstanceKey::Singleton
                        }
                        // For keyed/scan routes the partition value equals
                        // the instance key by construction (emit set key =
                        // the resolved variant; a scan route's hit-row key
                        // is the instance key it delivered to).
                        aura_booth::RouteResolution::Field(_)
                        | aura_booth::RouteResolution::Scan { .. } => {
                            InstanceKey::Named(id.key.render().to_string())
                        }
                    };
                    // The third element marks a wildcard subscription:
                    // route.event is a PATTERN, expanded to concrete names
                    // at consume time (queues are keyed by concrete names —
                    // emit writes there).
                    subs.push((
                        route.event.clone(),
                        partition,
                        aura_booth::event_name::is_pattern(&route.event),
                        route.entry.clone(),
                    ));
                }
            }
            self.instances.insert(key.clone(), inst);
            // Spawn the instance's subscription consumer: drains every
            // bound partition serially (backlog scan → run → advance
            // cursor → repeat; idle = short park). The serial-per-instance
            // guarantee lives in this loop; re-activation replays the
            // unconsumed backlog (scale-to-zero keeps triggers alive).
            let consumer_realm = self_arc.clone();
            let consumer_id = id.clone();
            // The registry comes from `self`, NOT from locking `self_arc`: this method is called
            // with the realm lock already held, and a second lock on the same mutex is a deadlock.
            let tasks = self.tasks.clone();
            tasks.spawn(async move {
                // One pass over ALL bound queues per cycle. (The earlier
                // shape — a `for` over subs wrapping an infinite `loop`
                // per subscription — starved every queue but the first
                // for a multi-@on type, and tripped clippy::never_loop.)
                // The cursor's subject is the booth TYPE (ADR-0038 §2): two
                // types on one event hold independent cursors, and one type
                // no longer needs a per-participant id.
                let booth_type = consumer_id.booth_type.clone();
                // Concrete queue names per subscription: an exact
                // subscription is one name; a wildcard expands to every
                // registered event matching its prefix (re-expanded each
                // pass — new concrete names join automatically).
                let mut queues: Vec<ResolvedQueue> =
                    subs.into_iter()
                        .map(|(event, part, is_wildcard, handler)| {
                            (event, part, is_wildcard, Vec::new(), handler)
                        })
                        .collect();
                // An instance with no bound queue has nothing to drain —
                // exit (releasing the realm Arc) instead of spinning the
                // poll loop forever holding the store open.
                if queues.is_empty() {
                    return;
                }
                // A plane that cannot answer is NOT an idle plane: every
                // read below either yields its rows or says why not. There is
                // no caller to return the failure to (this is a spawned task),
                // so it goes to the log and the pass is dropped -- the loop
                // backs off instead of mistaking a broken store for "no
                // events".
                'poll: loop {
                    let mut progressed = false;
                    for (event, part, is_wildcard, names, declared) in &mut queues {
                        if *is_wildcard {
                            // ADR-0065: a pattern expands to the concrete names the registry
                            // has seen that match it on the segment grammar.
                            let pattern = event.clone();
                            let found = {
                                let realm = consumer_realm.lock().await;
                                let vs = realm.mq.clone();
                                match mq::events_matching(&vs, &pattern) {
                                    Ok(found) => found,
                                    Err(e) => {
                                        tracing::warn!(
                                            error = %e, pattern = %pattern,
                                            "consumer: the plane cannot list its queues; pass skipped"
                                        );
                                        continue 'poll;
                                    }
                                }
                            };
                            if found != *names {
                                *names = found;
                            }
                        } else if names.is_empty() {
                            names.push(event.clone());
                        }
                        for concrete in &*names {
                            // Fetch the backlog under a short lock; run jobs
                            // OUTSIDE the realm lock.
                            let batch = {
                                let realm = consumer_realm.lock().await;
                                let vs = realm.mq.clone();
                                let after = match mq::cursor(&vs, concrete, part, &booth_type) {
                                    Ok(after) => after,
                                    Err(e) => {
                                        tracing::warn!(
                                            error = %e, queue = %concrete,
                                            "consumer: no cursor for this queue; pass skipped"
                                        );
                                        continue 'poll;
                                    }
                                };
                                match mq::backlog(&vs, concrete, part, after) {
                                    Ok(batch) => batch,
                                    Err(e) => {
                                        tracing::warn!(
                                            error = %e, queue = %concrete,
                                            "consumer: the backlog cannot be read; pass skipped"
                                        );
                                        continue 'poll;
                                    }
                                }
                            };
                            for (seq, payload, origin) in batch {
                                // The body is called at the declared entry when the declaration
                                // bound one; otherwise the concrete event name is the entry (a
                                // script that declared a wildcard binds it under the pattern, and
                                // says so with `entry`).
                                let job = aura_booth::QueuedJob {
                                    handler: declared.clone().unwrap_or_else(|| concrete.clone()),
                                    args: payload,
                                };
                                Self::run_job_queued(
                                    consumer_realm.clone(),
                                    &consumer_id,
                                    job,
                                    concrete,
                                    origin,
                                )
                                .await;
                                let realm = consumer_realm.lock().await;
                                let vs = realm.mq.clone();
                                // A cursor that will not advance is not
                                // progress: claiming it here would re-run this
                                // same entry on the next pass with no backoff.
                                match mq::advance(&vs, concrete, part, &booth_type, seq) {
                                    Ok(()) => progressed = true,
                                    Err(e) => tracing::warn!(
                                        error = %e, queue = %concrete, seq = seq,
                                        "consumer: the cursor would not advance; entry stays queued"
                                    ),
                                }
                            }
                        }
                    }
                    if !progressed {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            });
        } else if let Some(inst) = self.instances.get_mut(&key) {
            // Resident already: refresh the stamp only. The borrow ends at
            // this block so the returned borrow below is the sole one.
            inst.last_activity = Instant::now();
        }
        // The insert path above guarantees the entry exists; a missing key
        // here would be a state inconsistency, so it is an error value
        // rather than a panic the caller has to trust.
        self.instances.get_mut(&key).ok_or_else(|| {
            anyhow::anyhow!("instance {} missing right after creation", id.key.render())
        })
    }

    pub(crate) async fn run_job_queued(
        self_arc: SharedRealm,
        id: &InstanceId,
        job: aura_booth::QueuedJob,
        event: &str,
        origin: Option<String>,
    ) {
        let entry = job.handler.clone();
        let args = job.args.clone();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        // Unified seam (ADR-0036): an event delivery is a Start whose
        // reply nobody parks on — the envelope is produced and
        // discarded by the drop (§4). The stream id still rides the job
        // (one code path: registration + reply, never a special case).
        let sid = {
            let mut realm = self_arc.lock().await;
            realm.call_seq += 1;
            format!("stream-{}", realm.call_seq)
        };
        let job = Job {
            kind: aura_booth::JobKind::Start,
            stream: sid,
            handler: job.handler,
            args: job.args,
            reply: reply_tx,
        };
        let mut realm = self_arc.lock().await;
        if let Some(i) = realm
            .instances
            .get_mut(&(id.booth_type.clone(), id.key.clone()))
        {
            i.last_activity = std::time::Instant::now();
        }
        drop(realm);
        Self::run_job_from(self_arc.clone(), id, job, origin).await;
        // NOBODY PARKS ON A DELIVERY'S REPLY (§4) — except here: a body that could not be CALLED
        // (an entry the code does not define, a carrier fault) is a fact the operator must be
        // able to see. It is recorded in the dead ring with BOTH names, and said in the log,
        // because the alternative is a subscription that silently never runs (ADR-0045).
        match reply_rx.await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                eprintln!(
                    "aura: delivery of `{event}` failed at entry `{entry}` on {}: {e}",
                    id.booth_type
                );
                let mut realm = self_arc.lock().await;
                realm.dead_events.push(
                    event,
                    serde_json::json!({
                        "entry": entry,
                        "booth_type": id.booth_type,
                        "error": e.to_string(),
                        "payload": args,
                    }),
                    crate::event::DeadReason::DeliveryFailed,
                );
            }
            // The reply sender was dropped without an answer: run_job returned early. Not a
            // delivery failure to report (nothing was attempted) — and not our business here.
            Err(_) => {}
        }
    }

    pub(crate) async fn run_job(self_arc: SharedRealm, id: &InstanceId, job: Job) {
        Self::run_job_from(self_arc, id, job, None).await
    }

    /// The same, with WHO SPOKE: a queued delivery carries the emitter the venue recorded on the
    /// row, and the body reads it as `ctx.origin`.
    async fn run_job_from(
        self_arc: SharedRealm,
        id: &InstanceId,
        job: Job,
        origin: Option<String>,
    ) {
        let mut realm = self_arc.lock().await;
        if let Some(i) = realm
            .instances
            .get_mut(&(id.booth_type.clone(), id.key.clone()))
        {
            i.last_activity = Instant::now();
        }
        // Who this activation is FOR is a fact the envelope already carries (the sender the plane
        // authenticated). Recorded here, once, so no later layer has to infer it from an instance
        // key's shape — that inference was a fact about ADR-0018 living outside its home, and it
        // broke the moment a mount instance carried the call instead of a turn.
        if let Some(user) = job.args.pointer("/sender/user").and_then(|v| v.as_str()) {
            realm.claim(id, user);
        }
        // ADR-0016 revised: the instance's pending idle-reclaim entry is
        // void the moment work arrives (work CANCELLED it — idempotent
        // cancel covers a timer that fired between tick and execution).
        // RECLAIM timers only: the instance's ctx.timer deliveries are
        // its own scheduled wakes and stay armed across a job. The
        // watchdog (max_exec budget) arms for the job's duration; the
        // max_exec is per-type, falling back to no watchdog when unset.
        let watchdog_ttl = realm.types.get(&id.booth_type).and_then(|a| a.max_exec);
        realm.timers.cancel_reclaim_target(id);
        if let Some(budget) = watchdog_ttl {
            realm
                .timers
                .register_reclaim(id.clone(), timer::ReclaimKind::Watchdog, budget);
        }
        let Some(booth) = realm.types.get(&id.booth_type) else {
            let _ = job.reply.send(Err(anyhow::anyhow!(
                "unknown booth type: {}",
                id.booth_type
            )));
            return;
        };
        let body = booth.body.clone();
        // ADR-0046: how many calls this instance may run at once — the type's
        // declaration, read here while the type is borrowed.
        let concurrency = booth.concurrency;
        let realm_plan = realm.plan_of(&id.booth_type).cloned();
        let realm_mq = realm.mq.clone();
        let owner = realm.owner_of(id);
        let ctx = Self::ctx_for(
            self_arc.clone(),
            realm.mq.clone(),
            realm_plan.as_ref(),
            realm.schema_of(&id.booth_type).cloned().flatten(),
            id,
            owner,
            &realm.resources,
            &realm.stops,
        )
        .with_origin(origin);
        let executors = realm.executors.clone();
        let pool = realm.pool.clone();
        let reach = realm.reach.clone();
        let effectors_base_url = realm.code_base_url.clone();
        let realm_timers = realm.timers.clone();
        let realm_stops = realm.stops.clone();
        // The job door (ADR-0056) as of THIS activation: cloned out of the guard so
        // the bridge holds the handle and not the realm — the guard is dropped below,
        // and a program's blocking call must not keep it alive.
        let door = realm.door.clone();
        // How long the CALLER is willing to wait, from its call spec. The dispatch reads the same
        // number for one reason: the plane must stop the NODE at the moment it stops waiting. An
        // expiry that only abandoned the result left the node moving bytes nobody would ever read —
        // and a clone big enough to blow the deadline is the ordinary case, not the pathological one.
        let call_timeout = realm
            .call_specs
            .get(&id.booth_type)
            .and_then(|spec| spec.timeout);
        // Read while the realm is held: the owner travels with the call so the plane can answer a
        // node's material ask without parsing keys that belong to somebody else's vocabulary.
        let owner = realm
            .instances
            .get(&(id.booth_type.clone(), id.key.clone()))
            .and_then(|i| i.owner.clone());
        // The venue's facts travel with the job (ADR-0061 §3): read while the realm is held,
        // because the bridge below is built after the guard is dropped.
        let venue = realm.venue.clone();
        drop(realm);
        // ADR-0047 stage two: every dispatch arms an interrupt slot, so the door has
        // something to notify. It is removed when this call ends — the guard drops
        // with the future, whichever way the call finished.
        let interrupt = realm_stops.begin_interrupt(id);
        // The same call's handle as effector sees it. It rides the CALL (the carrier
        // signature takes it), because an unbounded booth serves many calls at once.
        let control = interrupt.control();
        // When the node last said this call was still moving. One handle shared with the reader
        // loop (which stamps it on `Frame::Progress`) and with the deadline below (which reads it);
        // the plane cannot observe a running child, so this is the node's testimony, not a guess.
        let activity = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(epoch_ms()));
        let mut result = match body {
            aura_booth::Body::Remote {
                node_alias,
                language,
                source,
                encoding,
                requires,
            } => {
                // Remote effector execution (Phase 3): find the effector's live
                // outbound connection, send Frame::Call (inline payload),
                // await the correlated reply. The effector's resident
                // executors own the VM; no ctx bridge crosses the wire yet
                // (host functions over WS arrive with the frame path).
                let Some(node) = pool.get(&node_alias) else {
                    let _ = job.reply.send(Err(anyhow::anyhow!(
                        "effector '{node_alias}' not connected"
                    )));
                    return;
                };
                // Placement is a filter, not a hint (ADR-0053): a job may only call the
                // machines it asked for, and a call that names another one is refused in
                // words rather than quietly served by a node the job did not name.
                if !reach.allows(&node_alias) {
                    let _ = job.reply.send(Err(anyhow::anyhow!(
                        "node '{node_alias}' is outside this job's placement — it may reach [{}]",
                        reach.listing(&pool).join(", ")
                    )));
                    return;
                }
                let conn = node.conn.clone();
                // Code travels by reference (ADR-0027): the bytes were
                // stored under their hash at registration; the frame
                // carries the address the effector fetches and verifies.
                let sha = crate::meta::code_hash(&source);
                let code = match effectors_base_url {
                    Some(base) => effector_protocol::CodeRef {
                        url: format!(
                            "{}/{}",
                            base.trim_end_matches('/'),
                            crate::meta::code_hex(&sha)
                        ),
                        sha256: crate::meta::code_hex(&sha),
                    },
                    None => {
                        let _ = job.reply.send(Err(anyhow::anyhow!(
                            "remote effector '{node_alias}': no code_base_url configured \
                             (ADR-0027 — code is content-addressed; set node {{ code_base_url }})"
                        )));
                        return;
                    }
                };
                let conn = conn.clone();
                // Unique across the PROCESS, not just this realm: the table that correlates the
                // answer is shared by every realm the engine has (the node's socket is one), so
                // two realms counting from zero would answer each other's calls.
                let call_id = format!("rp-{}", REMOTE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                let (tx, rx) = tokio::sync::oneshot::channel();
                pool.pend(
                    &node_alias,
                    &call_id,
                    RemotePending {
                        reply: tx,
                        instance: id.clone(),
                        owner: owner.clone(),
                        activity: activity.clone(),
                    },
                );
                // Residency identity = this booth INSTANCE (type/key), not the handler:
                // two instances of one remote type must never share the effector's
                // resident runtime, and every handler of one instance must.
                // `entry` is the handler the call addresses in the delivered code.
                // Executor key format (ADR-0042): `{type}/{key}` with the
                // singleton's key segment EMPTY (it has no name) — InstanceKey's
                // Display renders Named(k) as k and Singleton as "".
                let executor = format!("{}/{}", id.booth_type, id.key);
                // ADR-0036: the frame kind vocabulary is the stream
                // vocabulary — every dispatch job crosses the wire as a
                // stream op (invoke is a Start whose reply is terminal).
                let kind = match job.kind {
                    aura_booth::JobKind::Start => effector_protocol::CallKind::IterateStart,
                    aura_booth::JobKind::Next => effector_protocol::CallKind::IterateNext,
                    aura_booth::JobKind::Dispose => effector_protocol::CallKind::IterateDispose,
                };
                let call = effector_protocol::ToolCall {
                    call_id: call_id.clone(),
                    // What the MOUNT declared (effector ADR-0003 §1). **Silence means the
                    // container**: a mount that says nothing gets the separated path, and a node
                    // that cannot separate refuses the call by name. `Host` is the exception a mount
                    // has to write down — bare metal never arrives by omission.
                    requires: match requires {
                        None | Some(aura_booth::Requires::Container) => {
                            effector_protocol::NodeClass::Container
                        }
                        Some(aura_booth::Requires::Host) => effector_protocol::NodeClass::Host,
                    },
                    kind,
                    stream: Some(job.stream.clone()),
                    executor,
                    entry: job.handler.clone(),
                    language,
                    // ADR-0037 §2: the declared codec crosses with the
                    // call — the node's process carriers speak it.
                    encoding,
                    args: job.args.clone().into(),
                    code,
                };
                let result = match conn.sender.send(effector_protocol::Frame::Call(call)) {
                    Ok(()) => {
                        // The node's answer and the interrupt, whichever comes first. On
                        // one the node is TOLD (`Frame::Interrupt`) — it is the only
                        // party that can reach the work — but the caller does not wait
                        // for its confirmation: the terminal value is already decided,
                        // and `Interrupted` says whether a carrier could act, which
                        // changes the node's cost, not this call's outcome.
                        tokio::select! {
                            reply = rx => match reply {
                                Ok(Ok(v)) => Ok(v),
                                Ok(Err(e)) => Err(anyhow::anyhow!("{e}")),
                                Err(_) => Err(anyhow::anyhow!(
                                    "effector '{node_alias}' dropped the call"
                                )),
                            },
                            () = interrupt.notified() => {
                                let _ = conn.sender.send(effector_protocol::Frame::Interrupt {
                                    call_id: call_id.clone(),
                                });
                                // The pending entry belongs to a reply that is no
                                // longer wanted; leaving it would be a leak with a
                                // timeout attached.
                                pool.forget(&node_alias, &call_id);
                                Err(anyhow::Error::new(crate::stop::Interrupted))
                            }
                            // The deadline, raised HERE and not only in the caller's wait: the
                            // caller giving up is an abandonment of the result, and abandoning a
                            // result while the node keeps transferring is the leak this arm closes.
                            // The frame is the same one an operator's stop sends — one vocabulary
                            // for "stop what you are doing", whoever decided it.
                            () = idle_for(call_timeout, activity.clone()) => {
                                let _ = conn.sender.send(effector_protocol::Frame::Interrupt {
                                    call_id: call_id.clone(),
                                });
                                pool.forget(&node_alias, &call_id);
                                Err(anyhow::anyhow!(
                                    "call went {} without progress and the node was told to stop; \
                                     a transfer says it is alive (`Frame::Progress`), so this is a \
                                     call that moved nothing, not one that took long",
                                    call_timeout
                                        .map(|t| format!("{}s", t.as_secs()))
                                        .unwrap_or_else(|| "past its deadline".into())
                                ))
                            }
                        }
                    }
                    Err(_) => Err(anyhow::anyhow!("effector '{node_alias}' connection closed")),
                };
                result
            }
            aura_booth::Body::Rust(handler) => {
                // A Rust closure body has no executor to hold a
                // stream (ADR-0034: the producer shape lives in the
                // executor — a recorded residual for Rust bodies). A
                // Start is legal (the handler runs once — the invoke
                // shape, wrapped to a terminal envelope per ADR-0036
                // §2); the stream verbs after it are an error value,
                // never a silent single-shot fallback.
                match job.kind {
                    aura_booth::JobKind::Start => {
                        let args = job.args.clone();
                        let call = handler(&ctx, args);
                        tokio::select! {
                            r = call => r.map(|v| {
                                aura_booth::Envelope::terminal(Some(v))
                            }),
                            () = interrupt.notified() => Err(anyhow::Error::new(
                                crate::stop::Interrupted
                            )),
                        }
                    }
                    aura_booth::JobKind::Next | aura_booth::JobKind::Dispose => {
                        Err(anyhow::anyhow!(
                            "iterate: Rust booth bodies carry no stream state (ADR-0034) — use a script booth"
                        ))
                    }
                }
            }
            aura_booth::Body::Script {
                language,
                source,
                encoding,
            } => {
                // Executors (Phase 2.6): one VM/child per booth
                // instance, loaded once, called per event. Cross-call
                // state lives in the executor (module globals / the child's
                // own memory); eviction drops it. spawn_blocking so host
                // fns may block on the async ctx. The out-of-process
                // shapes carry the bridge over their channels (induction frames,
                // the retired PTY's file round trips are gone).
                // The injected byte engine answers `Result<_, String>`
                // (ADR-0038/0039): the store's own error crosses the seam
                // as its text, so a failed read surfaces as the guest
                // call's error — never as an absent row.
                let host = {
                    // Wasm full-power raw surface: the type's resolved
                    // plan carries its ns; the raw engine handle rides
                    // the mq clone the ctx already holds.
                    let wasm_raw = realm_plan.as_ref().map(|p| (p.ns, realm_mq.clone()));
                    // ADR-0055 §1: what the program asks the world for, resolved
                    // to the booth each name addresses. Only a score body has
                    // such names; every other language resolves nothing and the
                    // ctx surface is the whole bridge.
                    let asks = if language == "score" {
                        // The realm guard was dropped before this arm; the same
                        // mutex answers a fresh look, and the answer is one map
                        // read per name.
                        let looked = self_arc.lock().await;
                        Self::asks_of(&looked, &ctx.self_id.key, &source)
                    } else {
                        Vec::new()
                    };
                    let fns = Self::host_bridge_for(
                        &ctx,
                        wasm_raw,
                        &realm_mq,
                        &realm_timers,
                        &realm_stops,
                        door.as_ref(),
                        &asks,
                    );
                    // Python injection slot (ADR-0037 4.16a): the byte
                    // face rides the SAME realm-mq handle the ctx
                    // executor uses — `ns_raw` is the wasm plane
                    // (guest-side Collection binds no ns); here the
                    // injected Collection binds ns itself, so a raw
                    // handle keeps the two paths byte-identical
                    // (realm-prefixed [realm][ns][slot]...).
                    let storage = realm_plan.as_ref().map(|plan| {
                        use effector_runtime::carrier::{
                            StorageCollection, StorageEngineFns, StorageSlot,
                        };
                        use okm_core::storage::VirtualStorage;
                        let store = realm_mq.clone();
                        let engine = std::sync::Arc::new(StorageEngineFns {
                            put: std::sync::Arc::new(move |k, v| {
                                store.put(k, v).map_err(|e| e.to_string())
                            }),
                            get: std::sync::Arc::new({
                                let store = realm_mq.clone();
                                move |k| store.get(k).map_err(|e| e.to_string())
                            }),
                            del: std::sync::Arc::new({
                                let store = realm_mq.clone();
                                move |k| store.del(k).map_err(|e| e.to_string())
                            }),
                            scan_range: std::sync::Arc::new({
                                let store = realm_mq.clone();
                                move |b, e| {
                                    store
                                        .scan_range(b, e)
                                        .map(|item| item.map(|(k, _)| k))
                                        .collect::<okm_core::Result<Vec<Vec<u8>>>>()
                                        .map_err(|e| e.to_string())
                                }
                            }),
                        });
                        let collections = plan
                            .entries
                            .iter()
                            .map(|(name, entry)| StorageCollection {
                                name: name.clone(),
                                entry: entry.clone(),
                            })
                            .collect();
                        std::sync::Arc::new(StorageSlot {
                            ns: plan.ns,
                            collections,
                            engine,
                        })
                    });
                    Some(effector_runtime::carrier::HostBridge {
                        functions: fns,
                        storage,
                        // 字节载荷的汇点：没有就退回 `$acc` 映射（carrier 的默认行为）。
                        emit_bytes: None,
                        // The venue's own facts (ADR-0061 §3): opaque here, read by the
                        // booth-side SDK in its language. The engine never interprets them.
                        venue,
                    })
                };
                let instance_key = format!("{}/{}", id.booth_type, id.key);
                // Unified seam (ADR-0036): every job drives the
                // executor's iterate surface — the job's verb IS the
                // stream op (generator mode parks the native generator
                // in the executor; envelope mode re-invokes the handler
                // with the injected `{stream_id, op}`; a plain handler's
                // bare Start reply wraps to `{done:true,value}` AT THE
                // CARRIER — `s.call` is no longer a dispatch arm).
                let sjob = stream_op(&job);
                // The instance's declared concurrency decides the residency
                // (ADR-0046): a queue (the default) holds one executor and orders
                // calls; a pool holds up to N and lets the extra call wait;
                // `Unbounded` holds ONE and never waits, because the carrier
                // pairs each reply with the request that asked for it.
                let task = match concurrency {
                    aura_booth::Concurrency::Unbounded => {
                        let call_host = host.clone();
                        let control = control.clone();
                        tokio::task::spawn_blocking(move || {
                            executors.with_shared(
                                &instance_key,
                                &language,
                                &source,
                                encoding,
                                host.as_ref(),
                                move |s| {
                                    s.iterate(sjob, call_host.as_ref(), Some(&control))
                                },
                            )
                        })
                    }
                    concurrency => {
                        let control = control.clone();
                        tokio::task::spawn_blocking(move || {
                        executors.with_slot_encoded(
                            &instance_key,
                            &language,
                            &source,
                            host.as_ref(),
                            // ADR-0037 §2: the declared codec drives the
                            // process carriers' channel; embedded carriers
                            // ignore it (no channel).
                            encoding,
                            concurrency.slots(),
                            move |s| {
                                // The serial seam arms the handle, then runs: the slot is
                                // this call's alone until it returns.
                                s.arm_interrupt(&control);
                                s.iterate(sjob)
                            },
                        )
                    })
                    }
                };
                // ADR-0047 stage two: the call is RACED against the stop door even
                // when the carrier cannot be told about one (an embedded VM
                // mid-call has nowhere to receive it, so `arm_interrupt` is a
                // no-op there). The realm then abandons the RESULT — the work may
                // run on, and its answer is discarded — and the caller gets the
                // terminal `Interrupted` value instead of an answer that arrived
                // after they cancelled. Without this race the door reported success
                // while a python/steel turn ran to completion.
                tokio::select! {
                    r = task => r.unwrap_or_else(|e| Err(anyhow::anyhow!("script task join: {e}"))),
                    () = interrupt.notified() => Err(anyhow::Error::new(crate::stop::Interrupted)),
                }
            }
        };
        // Stream bookkeeping on the reply path — carrier-independent
        // (ADR-0034 §2: a frame identity, and the identity travels the
        // same way for in-process and remote producers), association
        // derived from `done` (ADR-0036 §4):
        // - Start: a NON-terminal first reply gets the realm-minted
        //   stream id merged in (the consumer reads it back; no carrier
        //   — executor or remote effector — invents identities). A terminal
        //   first reply is the invoke shape: no id merged (no stream
        //   opened), and the registration unwinds immediately — mint
        //   and discard costs nothing measurable and keeps ONE code
        //   path ("invoke jobs skip registration" is the special case
        //   §4 removes).
        // - Next: exhaustion is terminal — the routing entry goes when
        //   the producer says done (the producer-side entry already
        //   dropped itself). A stream never disposed dies with
        //   eviction, per §3.
        if job.kind == aura_booth::JobKind::Start {
            let terminal_first = match &result {
                Ok(v) => v.get("done").and_then(|d| d.as_bool()) == Some(true),
                Err(_) => true,
            };
            if !terminal_first {
                // The carrier guarantees an object reply here; merge the
                // realm-minted id in (association rides `done`, §4 — a
                // non-object first reply simply never opens a stream).
                if let Ok(serde_json::Value::Object(map)) = &mut result {
                    map.insert(
                        "stream_id".into(),
                        serde_json::Value::String(job.stream.clone()),
                    );
                }
            }
            // Terminal first reply OR a failed Start: undo the
            // registration (the same rollback discipline as a
            // queue-full send: no orphaned routing entries).
            if terminal_first {
                self_arc.lock().await.streams.remove(&job.stream);
            }
        }
        if job.kind == aura_booth::JobKind::Next {
            let ended = match &result {
                Ok(v) => v.get("done").and_then(|d| d.as_bool()) != Some(false),
                // failed pull: the producer side is dead — drop the
                // routing entry too.
                Err(_) => true,
            };
            if ended {
                self_arc.lock().await.streams.remove(&job.stream);
            }
        }
        // ADR-0016 revised §3: idle_ttl is measured from job COMPLETION.
        // Cancel the watchdog (budget consumed by a finished job is not a
        // violation) and re-arm idle from now. last_activity keeps its
        // meaning as the observation surface (last job arrival).
        {
            let mut realm = self_arc.lock().await;
            realm.timers.cancel_reclaim_target(id);
            let idle = realm
                .types
                .get(&id.booth_type)
                .and_then(|a| a.idle_ttl)
                .unwrap_or(realm.idle_ttl);
            realm
                .timers
                .register_reclaim(id.clone(), timer::ReclaimKind::Idle, idle);
            if let Some(i) = realm
                .instances
                .get_mut(&(id.booth_type.clone(), id.key.clone()))
            {
                i.last_activity = Instant::now();
            }
        }
        let _ = job.reply.send(result);
    }

    pub async fn evict_instance(realm: SharedRealm, id: &InstanceId) {
        let mut locked = realm.lock().await;
        let key = (id.booth_type.clone(), id.key.clone());
        let Some(_inst) = locked.instances.remove(&key) else {
            return;
        };
        // The transient worker's sender goes with the instance (ADR-0058 §1): dropping it ends
        // the worker's `recv`, so no queue outlives the activation it belonged to.
        locked.transient.remove(&key);
        locked.timers.cancel_target(id);
        // A dead activation has nothing left to ask (ADR-0047): the bit goes with it,
        // so the next activation of this instance starts unanswered.
        locked.stops.clear(id);
        if let Some(booth) = locked.types.get(&id.booth_type) {
            if let Some(hook) = booth.hooks.get("__sleep").cloned() {
                let body = booth.body.clone();
                let executors = locked.executors.clone();
                let owner = locked.owner_of(id);
                let ctx = Self::ctx_for(
                    realm.clone(),
                    locked.mq.clone(),
                    locked.plan_of(&id.booth_type),
                    locked.schema_of(&id.booth_type).cloned().flatten(),
                    id,
                    owner,
                    &locked.resources,
                    &locked.stops,
                );
                let host = locked.delivery_bridge_for(&ctx, id);
                if let Err(e) =
                    Self::run_hook(
                        &hook,
                        Some(body),
                        &executors,
                        host,
                        id,
                        &ctx,
                        "__sleep",
                        booth.concurrency,
                    )
                    .await
                {
                    eprintln!("__sleep failed for {}/{}: {e}", key.0, key.1);
                }
            }
        }
        locked.executors.evict(&format!("{}/{}", key.0, key.1));
    }

    pub async fn watchdog_expiry(realm: SharedRealm, id: &InstanceId) {
        Self::evict_instance(realm, id).await;
    }

    /// The delivery-arm host bridge, assembled for a hook dispatch (the
    /// verbatim run_job Script-arm assembly, extracted): a hook-spawned
    /// executor must carry the SAME ctx face later deliveries
    /// reuse — the slot is shared.
    /// Is there a live instance of `name` under this key? ADR-0055 §1's first
    /// resolution step asks exactly this, and the answer is the map the realm
    /// already keeps: an instance that was evicted is not a place a call lands.
    pub fn keyed_instance(&self, name: &str, key: &aura_booth::InstanceKey) -> bool {
        self.instances
            .contains_key(&(name.to_string(), key.clone()))
    }

    /// The names a score program asks the world for, each resolved to the booth
    /// it addresses (ADR-0055 §1).
    ///
    /// Resolution happens HERE, at instantiation, and never as a retry at call
    /// time: a tool that ran and failed must not run a second time under another
    /// key because the first happened to be empty.
    ///
    /// Step one is the caller's own key — a tool whose state belongs to this
    /// conversation. A name with no instance there falls through to the
    /// singleton, which is the stateless shape; a name that resolves to neither
    /// is still addressed at the caller's key, so the failure happens where the
    /// call fires, in the realm's words — the same stance the door takes on a
    /// job (ADR-0056 §2), rather than a preflight that guessed.
    pub fn asks_of(
        realm: &crate::Realm,
        caller_key: &aura_booth::InstanceKey,
        source: &str,
    ) -> Vec<(String, InstanceId)> {
        let Ok(graph) = score_lang::parse(source) else {
            // A program that does not parse has not asked for anything yet; the
            // carrier will refuse it in its own words, with its own line number.
            return Vec::new();
        };
        let mut names: Vec<String> = score_core::interface::needs(&graph)
            .into_iter()
            .map(|need| need.op)
            .collect();
        names.sort();
        names.dedup();
        names
            .into_iter()
            .map(|name| {
                let key = if realm.keyed_instance(&name, caller_key) {
                    caller_key.clone()
                } else {
                    aura_booth::InstanceKey::Singleton
                };
                (
                    name.clone(),
                    InstanceId {
                        booth_type: name,
                        key,
                    },
                )
            })
            .collect()
    }

    fn delivery_bridge_for(
        &self,
        ctx: &aura_booth::Ctx,
        id: &InstanceId,
    ) -> Option<effector_runtime::carrier::HostBridge> {
        let realm_plan = self.plan_of(&id.booth_type).cloned();
        let wasm_raw = realm_plan.as_ref().map(|p| (p.ns, self.mq.clone()));
        // A hook delivery reuses the slot the per-job arm built, so its bridge
        // is the same bridge: the names are already entries in `self.asks` once
        // the body asked them (ADR-0055 §1). Nothing new to resolve here.
        let asks: Vec<(String, InstanceId)> = Vec::new();
        let fns = Self::host_bridge_for(
            ctx,
            wasm_raw,
            &self.mq,
            &self.timers,
            &self.stops,
            self.door.as_ref(),
            &asks,
        );
        // Same seam, same rule as the per-job arm: the store's error crosses
        // the byte face as its text, so the hook call itself carries it.
        let storage = realm_plan.as_ref().map(|plan| {
            use effector_runtime::carrier::{StorageCollection, StorageEngineFns, StorageSlot};
            use okm_core::storage::VirtualStorage;
            let store = self.mq.clone();
            let engine = std::sync::Arc::new(StorageEngineFns {
                put: std::sync::Arc::new(move |k, v| store.put(k, v).map_err(|e| e.to_string())),
                get: std::sync::Arc::new({
                    let store = self.mq.clone();
                    move |k| store.get(k).map_err(|e| e.to_string())
                }),
                del: std::sync::Arc::new({
                    let store = self.mq.clone();
                    move |k| store.del(k).map_err(|e| e.to_string())
                }),
                scan_range: std::sync::Arc::new({
                    let store = self.mq.clone();
                    move |b, e| {
                        store
                            .scan_range(b, e)
                            .map(|item| item.map(|(k, _)| k))
                            .collect::<okm_core::Result<Vec<Vec<u8>>>>()
                            .map_err(|e| e.to_string())
                    }
                }),
            });
            let collections = plan
                .entries
                .iter()
                .map(|(name, entry)| StorageCollection {
                    name: name.clone(),
                    entry: entry.clone(),
                })
                .collect();
            std::sync::Arc::new(StorageSlot {
                ns: plan.ns,
                collections,
                engine,
            })
        });
        Some(effector_runtime::carrier::HostBridge {
            functions: fns,
            storage,
            emit_bytes: None,
            venue: self.venue.clone(),
        })
    }

    /// One lifecycle hook dispatch (ADR-0043 §3): a Compiled hook runs the
    /// Rust handler directly; a Declared hook rides the instance's resident
    /// executor — the handler the script bound at load under the reserved
    /// name, called with the payload the runtime chooses (Null; the hook
    /// reads its situation from ctx, not from a per-delivery payload).
    /// Script executors wrap a plain return to the terminal envelope
    /// (ADR-0036 §2) — the value is discarded, failures surface as errors
    /// (eviction proceeds regardless: the hook is advisory, state lives in
    /// the type's collections).
    #[allow(clippy::too_many_arguments)]
    async fn run_hook(
        hook: &aura_booth::HookBody,
        body: Option<aura_booth::Body>,
        executors: &effector_runtime::carrier::executor::Executors,
        host: Option<effector_runtime::carrier::HostBridge>,
        id: &InstanceId,
        ctx: &aura_booth::Ctx,
        name: &str,
        concurrency: aura_booth::Concurrency,
    ) -> anyhow::Result<()> {
        // NO realm lock here: every call site holds the realm mutex (the
        // activation path runs inside `instance()`, awaited under the
        // caller's guard) — re-locking inline deadlocks. The caller
        // captures body + executors BEFORE awaiting; the blocking executor
        // work runs in spawn_blocking against the (lock-free per-op)
        // executors registry.
        match hook {
            aura_booth::HookBody::Compiled(h) => h(ctx, serde_json::Value::Null).await.map(|_| ()),
            aura_booth::HookBody::Declared => match body {
                Some(aura_booth::Body::Script {
                    language,
                    source,
                    encoding,
                }) => {
                    let instance_key = format!("{}/{}", id.booth_type, id.key);
                    let name = name.to_string();
                    let executors = executors.clone();
                    // The bridge rides like the delivery arm's: a
                    // hook-spawned executor IS the executor later
                    // deliveries reuse — spawning it host-less would
                    // poison the slot (its bridge would lack every ctx
                    // method the booth's handlers call).
                    // The hook rides the instance's residency on the SAME terms
                    // the calls do (ADR-0046): a booth that declared `unbounded`
                    // serves its hooks from its one shared executor, never from a
                    // second process opened beside it.
                    match concurrency {
                        aura_booth::Concurrency::Unbounded => {
                            let call_host = host.clone();
                            tokio::task::spawn_blocking(move || {
                                executors.with_shared(
                                    &instance_key,
                                    &language,
                                    &source,
                                    encoding,
                                    host.as_ref(),
                                    move |s| {
                                        // A lifecycle hook is not an instance's work: it
                                        // has no stop slot and takes no handle.
                                        s.call(
                                            &name,
                                            &serde_json::Value::Null,
                                            call_host.as_ref(),
                                            None,
                                        )
                                    },
                                )
                            })
                        }
                        concurrency => tokio::task::spawn_blocking(move || {
                            executors.with_slot_encoded(
                                &instance_key,
                                &language,
                                &source,
                                host.as_ref(),
                                encoding,
                                concurrency.slots(),
                                move |s| s.call(&name, &serde_json::Value::Null),
                            )
                        }),
                    }
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("hook task join: {e}")))
                    .map(|_v| ())
                }
                _ => anyhow::bail!(
                    "hook {name}: Declared body but the type carries no script source"
                ),
            },
        }
    }

    /// Deliver one wake. The payload is ALWAYS `{"tags": [...]}`: a burst is one
    /// job carrying every tag that came due at that wake (ADR-0016 §1), and a lone
    /// timer is a one-element list. There is no `tag` key — a payload that reads one
    /// way for one timer and another way for two would make a handler's meaning
    /// depend on traffic. A duplicate name means two registrations both came due; a
    /// handler that re-arms per name must re-arm for EVERY element.
    pub async fn deliver_timer(realm: SharedRealm, target: InstanceId, tags: &[String]) {
        let job = aura_booth::QueuedJob {
            handler: "__on_timer".into(),
            args: serde_json::json!({ "tags": tags }),
        };
        Self::run_job_queued(realm, &target, job, "__on_timer", None).await;
    }

    /// The cold-tier submission arm (ADR-0036): like every dispatch job,
    /// a Start with a realm-minted stream id — the caller is not parked
    /// (the result resolves through `resolve_call`); a non-terminal
    /// first reply registers the stream for whoever holds the id (a
    /// cold-tier streaming producer has no known consumer — recorded
    /// residual, same stance as ADR-0034 §5 for iterate).
    pub async fn submit(
        self_arc: &SharedRealm,
        target: InstanceId,
        handler: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<tokio::sync::oneshot::Receiver<anyhow::Result<serde_json::Value>>> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        {
            let mut realm = self_arc.lock().await;
            if !realm.types.contains_key(&target.booth_type) {
                anyhow::bail!("unknown booth type: {}", target.booth_type);
            }
            realm.call_seq += 1;
            let sid = format!("stream-{}", realm.call_seq);
            realm.streams.insert(
                sid.clone(),
                crate::StreamEntry {
                    target: target.clone(),
                    handler: handler.to_string(),
                    args: args.clone(),
                    caller: None,
                },
            );
            let inst = realm.instance(self_arc.clone(), &target).await?;
            let send = inst.queue.tx.try_send(Job {
                kind: aura_booth::JobKind::Start,
                stream: sid.clone(),
                handler: handler.to_string(),
                args,
                reply: reply_tx,
            });
            if send.is_err() {
                realm.streams.remove(&sid);
            }
            send.map_err(|_| anyhow::anyhow!("queue full: {}/{}", target.booth_type, target.key))?;
        }
        // Runtime loop drains the queue; spawn a consumer for this job
        // (per-job spawn is Phase 1's simple shape; the persistent loop
        // task arrives with the scheduler work).
        {
            let realm = self_arc.clone();
            let target2 = target.clone();
            let tasks = realm.lock().await.tasks.clone();
            tasks.spawn(async move {
                let job = {
                    let mut r = realm.lock().await;
                    let inst = r
                        .instances
                        .get_mut(&(target2.booth_type.clone(), target2.key.clone()));
                    match inst {
                        Some(i) => i.queue.rx.recv().await,
                        None => None,
                    }
                };
                if let Some(job) = job {
                    Self::run_job(realm, &target2, job).await;
                }
            });
        }
        Ok(reply_rx)
    }

    pub async fn evict_idle(&mut self, self_arc: SharedRealm) -> Vec<InstanceId> {
        let default_ttl = self.idle_ttl;
        // Per-type residency policy: the type's own TTL wins; `None` falls
        // back to the realm-wide default. Residency value differs by role —
        // a turn-executor dwells through its retention window while an
        // entity booth can be reclaimed quickly (Phase 6.5).
        let ttl_of = |type_name: &str| -> Duration {
            self.types
                .get(type_name)
                .and_then(|a| a.idle_ttl)
                .unwrap_or(default_ttl)
        };
        let mut evicted = Vec::new();
        let keys: Vec<(String, aura_booth::InstanceKey)> = self
            .instances
            .iter()
            .filter(|(k, inst)| inst.last_activity.elapsed() > ttl_of(&k.0))
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            let Some(inst) = self.instances.remove(&key) else {
                continue;
            };
            if let Some(booth) = self.types.get(&key.0) {
                if let Some(hook) = booth.hooks.get("__sleep").cloned() {
                    let body = booth.body.clone();
                    let executors = self.executors.clone();
                    let owner = self.owner_of(&inst.id);
                    let ctx = Self::ctx_for(
                        self_arc.clone(),
                        self.mq.clone(),
                        self.plan_of(&key.0),
                        self.schema_of(&key.0).cloned().flatten(),
                        &inst.id,
                        owner,
                        &self.resources,
                        &self.stops,
                    );
                    let host = self.delivery_bridge_for(&ctx, &inst.id);
                    if let Err(e) = Self::run_hook(
                        &hook,
                        Some(body),
                        &executors,
                        host,
                        &inst.id,
                        &ctx,
                        "__sleep",
                        booth.concurrency,
                    )
                    .await
                    {
                        // Eviction proceeds regardless: the hook is
                        // advisory; state is already in the store.
                        eprintln!("__sleep failed for {}/{}: {e}", key.0, key.1);
                    }
                }
            }
            // The executor dies WITH the instance: the VM/PTY
            // holds no durable truth (durable state lives in the type's
            // declared collections, ADR-0026 §3), so eviction is a plain
            // drop. The next activation cold-starts a fresh executor and
            // reloads the source.
            self.executors.evict(&format!("{}/{}", key.0, key.1));
            evicted.push(inst.id);
        }
        evicted
    }

    pub fn spawn_evictor(realm: &SharedRealm, tasks: &std::sync::Arc<crate::tasks::Tasks>) {
        // Evictor task (post-ADR-0016-revision): idle eviction is fully
        // timer-driven — the wheel's reclaim entries fire `evict_instance`
        // on expiry (idle measured from job completion), so the O(instances)
        // linear scan per tick is gone. Two sweeps remain on the 5s tick:
        // pending-call deadlines, and the exec registry's dead children
        // (ADR-0035: a crashed child must not hold its instance resident
        // until the next call fails — the slot is a cache entry whose
        // process died; sweep reaps it and the next call cold-starts).
        let tasks = std::sync::Arc::clone(tasks);
        let realm = Arc::downgrade(realm);
        tasks.spawn(async move {
            let mut tick = interval(Duration::from_secs(5));
            loop {
                tick.tick().await;
                let Some(realm) = realm.upgrade() else { break };
                let executors;
                {
                    let mut locked = realm.lock().await;
                    locked.sweep_deadlines().await;
                    executors = locked.executors.clone();
                }
                // The exec sweep takes only the registry lock briefly per
                // slot — never held across anything blocking.
                let _dead = executors.sweep_dead();
            }
        });
    }

    pub fn is_resident(&self, id: &InstanceId) -> bool {
        self.instances
            .contains_key(&(id.booth_type.clone(), id.key.clone()))
    }
}

/// Build the executor-facing stream op from a job (ADR-0034, unified
/// seam ADR-0036 — every verb is a stream op now; a plain handler's bare
/// Start reply wraps to `{done:true,value}` at the carrier). Every verb
/// carries handler + args: envelope-mode executors re-invoke the handler
/// each turn (the guard state is theirs, the args are the stream's
/// start args), generator-mode executors use only the stream id.
pub(crate) fn stream_op(job: &Job) -> effector_runtime::carrier::executor::StreamOp {
    use effector_runtime::carrier::executor::StreamOp;
    let stream_id = job.stream.clone();
    match job.kind {
        aura_booth::JobKind::Start => StreamOp::Start {
            stream_id,
            handler: job.handler.clone(),
            args: job.args.clone(),
        },
        aura_booth::JobKind::Next => StreamOp::Next {
            stream_id,
            handler: job.handler.clone(),
            args: job.args.clone(),
        },
        aura_booth::JobKind::Dispose => StreamOp::Dispose {
            stream_id,
            handler: job.handler.clone(),
            args: job.args.clone(),
        },
    }
}

/// Completes when the call has moved NOTHING for `grace`, or never when its type declared none.
///
/// The distinction is the whole point. A wall-clock deadline answers "how long may a call last",
/// which is the wrong question for work whose length is the data's: a 1.5 GB clone is healthy at
/// minute three, and killing it is not enforcement, it is damage. What the plane can actually
/// judge is silence — and a transfer is silent in every way except one: the node says it is still
/// moving (\`Frame::Progress\`, effector 8efa811). So this measures the gap between testimonies.
///
/// The loop sleeps a full grace before each look, so a call that reports and then hangs still dies
/// on the grace after its last report; the cost is that detection is never early, which is the safe
/// direction.
async fn idle_for(grace: Option<std::time::Duration>, activity: std::sync::Arc<std::sync::atomic::AtomicU64>) {
    let Some(grace) = grace else {
        return std::future::pending::<()>().await;
    };
    let grace_ms = grace.as_millis() as u64;
    loop {
        tokio::time::sleep(grace).await;
        let seen = activity.load(std::sync::atomic::Ordering::Relaxed);
        if epoch_ms().saturating_sub(seen) >= grace_ms {
            return;
        }
    }
}

/// Milliseconds since the epoch — the unit both sides stamp and compare.
fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}
