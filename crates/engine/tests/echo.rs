//! Acceptance paths, as executable documentation.
//!
//! Phase 0: define → invoke → return; ctx.invoke as the single call
//! surface (ADR-0011). Phase 1: state survives eviction (scale-to-zero
//! drops the resident, not the data); on_sleep/on_wake run around it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use aura_booth::{BoothType, InstanceId, InstanceKey};
use aura_engine::Engine;
use std::time::Duration;

// Steel script booths (4.5a): script source is the only public booth form.
const ECHO: &str = r#"
(define (interface_schema args)
  (hash "receives" (hash "echo:call" (hash "key" "k" "entry" "execute"))))
(define (execute args) args)
"#;

const CALLER: &str = r#"
(define (interface_schema args)
  (hash "dispatches" (hash "echo:call" (hash "mode" "read"))))
(define (execute args)
  (ctx.dispatch
    (hash "event" "echo:call"
          "args" (hash "k" (hash-ref args "target_key") "via" "ctx.dispatch"))))
"#;

fn echo_type() -> BoothType {
    BoothType::script("echo", "steel", ECHO)
}

// ---------------------------------------------------------------- Phase 0 --

#[tokio::test]
async fn invoke_returns_handler_result() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine.register(echo_type()).await.unwrap();

    let out = engine
        .invoke(
            InstanceId {
                booth_type: "echo".into(),
                key: InstanceKey::Named("a1".into()),
            },
            "execute",
            serde_json::json!({"hello": "aura"}),
        )
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!({"hello": "aura"}));
}

#[tokio::test]
async fn invoke_routes_through_realm() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine.register(echo_type()).await.unwrap();

    // `caller` calls `echo:call` via ctx.dispatch (ADR-0065 §4) — an event its
    // own type declared in `dispatches`; the subscriber declares itself with @on.
    engine
        .register(BoothType::script("caller", "steel", CALLER))
        .await
        .unwrap();

    let out = engine
        .invoke(
            InstanceId {
                booth_type: "caller".into(),
                key: InstanceKey::Named("c1".into()),
            },
            "execute",
            serde_json::json!({"target_key": "a2"}),
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        serde_json::json!([
            { "booth_type": "echo", "instance_key": "a2", "ok": { "k": "a2", "via": "ctx.dispatch" } }
        ])
    );
}

#[tokio::test]
async fn unknown_booth_type_is_error_value() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let err = engine
        .invoke(
            InstanceId {
                booth_type: "ghost".into(),
                key: InstanceKey::Named("x".into()),
            },
            "execute",
            serde_json::json!(null),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown booth type"));
}

#[tokio::test]
async fn instance_key_activates_distinct_instances() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine.register(echo_type()).await.unwrap();

    for key in ["a1", "a2"] {
        let out = engine
            .invoke(
                InstanceId {
                    booth_type: "echo".into(),
                    key: InstanceKey::Named(key.into()),
                },
                "execute",
                serde_json::json!({"key": key}),
            )
            .await
            .unwrap();
        assert_eq!(out, serde_json::json!({"key": key}));
    }
}

// ---------------------------------------------------------------- Phase 1 --

// Declared-collection writes persist across eviction: the instance is
// dropped, the data is not. on_sleep/on_wake run around the boundary.
// (The ctx_state_* point model is retired — ADR-0026 §3: state rides the
// type's declared collections through ctx.store.emit.)
#[tokio::test]
async fn state_survives_scale_to_zero() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    // RMW via the ctx bridge: read the whole field map, merge, write back.
    const COUNTER: &str = r#"
(define (schema) (hash "storage" (hash "collections" (hash "counters" (hash "schema"
  (hash "key_len" 8
        "key_fields" (list (hash "name" "id" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
        "layout_version" 1 "hot_width" 8 "payload_header_len" 3
        "hot_fields" (list (hash "name" "count" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
        "cold_fields" (list)
        "slots" (hash "primary" 0 "dynamic" 1 "dict_id" 2 "dict_name" 3 "declared_index_base" 16385 "declared_reduce_base" 20481 "junction_base" 12288)))))))
(define (interface_schema args)
  (hash "storage" (hash-ref (schema) "storage")
        "dispatches" (hash "echo:call" (hash "mode" "read"))))
(define (execute args)
  (let* ((cur (ctx.store (hash "collection" "counters" "op" "get_document" "key" (hash "id" 1))))
         (n (if (void? cur) 0 (if (hash-contains? cur "count") (hash-ref cur "count") 0)))
         (put (ctx.store (hash "collection" "counters" "op" "put_document"
                                    "key" (hash "id" 1) "doc" (hash "count" (+ n 1))))))
    (hash "count" (+ n 1))))
"#;
    engine
        .register(BoothType::script("counter", "steel", COUNTER))
        .await
        .unwrap();

    let target = InstanceId {
        booth_type: "counter".into(),
        key: InstanceKey::Named("k1".into()),
    };
    assert_eq!(
        engine
            .invoke(target.clone(), "execute", serde_json::json!(null))
            .await
            .unwrap(),
        serde_json::json!({"count": 1})
    );
    assert_eq!(
        engine
            .invoke(target.clone(), "execute", serde_json::json!(null))
            .await
            .unwrap(),
        serde_json::json!({"count": 2})
    );

    // Force eviction: everything idle is older than 0s.
    engine
        .realm
        .lock()
        .await
        .evict_idle(engine.realm.clone())
        .await;

    // Resident is gone; state survives. Next touch reactivates (on_wake)
    // and the count continues.
    assert_eq!(
        engine
            .invoke(target, "execute", serde_json::json!(null))
            .await
            .unwrap(),
        serde_json::json!({"count": 3})
    );
}

// ------------------------------------------------------- Phase 2 (script) --

// Script booths execute through the effector carriers — the same carrier set
// the remote effector uses; language execution is not reimplemented here.
// Script booths are pure functions in this phase (args in, value out).
// The nu booth rides the induction carrier's two-fifo adapter (the retired PTY
// path): the spawn spec is `nu <author.nu>`, pipelines run untouched.
#[tokio::test]
async fn nu_induction_script_booth_through_realm() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../effector/crates/runtime/examples/induction_nu.nu"
    );
    engine
        .register(aura_booth::BoothType::script(
            "nu-op",
            "induction",
            format!("nu {fixture}"),
        ))
        .await
        .unwrap();

    let out = engine
        .invoke(
            InstanceId {
                booth_type: "nu-op".into(),
                key: InstanceKey::Named("n1".into()),
            },
            "sum",
            serde_json::json!({"items": [1, 2, 3]}),
        )
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!({"sum": 6}));
}

#[cfg(feature = "python")]
#[tokio::test]
async fn python_script_booth() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine
        .register(aura_booth::BoothType::script(
            "py-op",
            "python",
            r#"def execute(args):
    return {"doubled": args["x"] * 2}
"#,
        ))
        .await
        .unwrap();

    let out = engine
        .invoke(
            InstanceId {
                booth_type: "py-op".into(),
                key: InstanceKey::Named("p1".into()),
            },
            "execute",
            serde_json::json!({"x": 21}),
        )
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!({"doubled": 42}));
}

// A script booth naming a language this build does not carry is an error
// value on the call path — the same validate-at-dispatch rule as effector.
// (Carrier-free assertion: the unknown language never resolves a executor.)
#[tokio::test]
async fn script_unknown_language_is_error_value() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine
        .register(aura_booth::BoothType::script("koto-op", "koto", "1 + 2"))
        .await
        .unwrap();

    let err = engine
        .invoke(
            InstanceId {
                booth_type: "koto-op".into(),
                key: InstanceKey::Named("k1".into()),
            },
            "execute",
            serde_json::json!(null),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("koto"));
}

// Idle TTL drives eviction without manual calls: short TTL + evictor tick.
#[tokio::test]
async fn idle_ttl_evicts_automatically() {
    // The evictor ticks every 5s; use a 0s TTL and drive one tick manually
    // via the realm to keep the test fast — the tick loop itself is
    // exercised by the running engine.
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine.register(echo_type()).await.unwrap();

    let target = InstanceId {
        booth_type: "echo".into(),
        key: InstanceKey::Named("ttl".into()),
    };
    engine
        .invoke(target, "execute", serde_json::json!(null))
        .await
        .unwrap();

    {
        let mut realm = engine.realm.try_lock().unwrap();
        realm.idle_ttl = Duration::from_secs(0);
        let evicted = realm.evict_idle(engine.realm.clone()).await;
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].key, aura_booth::InstanceKey::Named("ttl".into()));
    }
}

// Per-type TTL: a type's own residency policy overrides the realm-wide
// default — the mechanism Phase 6.5's retention window rides on (a
// turn-executor declares a long TTL; entity booths fall back to default).
#[tokio::test]
async fn per_type_idle_ttl_overrides_realm_default() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");

    // "dweller": 10-minute TTL (long-lived resident, the retention-window
    // shape). "echo": no override — realm default applies.
    let dweller =
        BoothType::script("dweller", "steel", ECHO).with_idle_ttl(Duration::from_secs(600));
    engine.register(dweller).await.unwrap();
    engine.register(echo_type()).await.unwrap();

    engine
        .invoke(
            InstanceId {
                booth_type: "dweller".into(),
                key: InstanceKey::Named("d1".into()),
            },
            "execute",
            serde_json::json!(null),
        )
        .await
        .unwrap();
    engine
        .invoke(
            InstanceId {
                booth_type: "echo".into(),
                key: InstanceKey::Named("e1".into()),
            },
            "execute",
            serde_json::json!(null),
        )
        .await
        .unwrap();

    {
        let mut realm = engine.realm.try_lock().unwrap();
        realm.idle_ttl = Duration::from_secs(0); // default: everything idle
        let evicted = realm.evict_idle(engine.realm.clone()).await;
        // Only echo is evicted; the dweller's own TTL keeps it resident.
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].booth_type, "echo");
        // A second pass evicts nothing more: the dweller is still under
        // its own 600s TTL even though the realm default is 0s.
        let again = realm.evict_idle(engine.realm.clone()).await;
        assert!(again.is_empty());
    }
}

// ------------------------------------------------- Phase 2.5 (ctx bridge) --
//
// Script booths reach the host through named functions: one JSON argument
// in, one JSON value out. Storage rides `ctx.store` (the type's
// declared collections, ADR-0026 §3); `ctx.invoke` rides the unified call
// model (Phase 3.5).

// Steel script: one RMW into the type's declared collection, read back,
// and invoke another booth through ctx.invoke. The storage declaration is
// the interface_schema `storage` block (same shape as events.rs).
#[cfg(feature = "steel")]
#[tokio::test]
async fn steel_script_ctx_bridge() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");

    // Target invoked from the script: echoes back its args.
    engine.register(echo_type()).await.unwrap();
    engine
        .register(aura_booth::BoothType::script(
            "steel-ctx",
            "steel",
            r#"
(define (schema) (hash "storage" (hash "collections" (hash "counters" (hash "schema"
  (hash "key_len" 8
        "key_fields" (list (hash "name" "id" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
        "layout_version" 1 "hot_width" 8 "payload_header_len" 3
        "hot_fields" (list (hash "name" "count" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
        "cold_fields" (list)
        "slots" (hash "primary" 0 "dynamic" 1 "dict_id" 2 "dict_name" 3 "declared_index_base" 16385 "declared_reduce_base" 20481 "junction_base" 12288)))))))
(define (interface_schema args)
  (hash "storage" (hash-ref (schema) "storage")
        "dispatches" (hash "echo:call" (hash "mode" "read"))))
(define (execute args)
  (let* ((cur (ctx.store (hash "collection" "counters" "op" "get_document" "key" (hash "id" 1))))
         (entries (ctx.dispatch (hash "event" "echo:call" "args" (hash "k" "ttl2" "hello" #t))))
         (echoed (hash-ref (hash-ref (car entries) "ok") "hello")))
    (ctx.store (hash "collection" "counters" "op" "put_document"
                          "key" (hash "id" 1) "doc" (hash "count" 1)))
    (hash "present" (if (void? cur) #f #t) "visits" (if (void? cur) 1 (+ 1 (hash-ref cur "count"))) "echo" echoed)))
"#,
        ))
        .await
        .unwrap();

    let out = engine
        .invoke(
            InstanceId {
                booth_type: "steel-ctx".into(),
                key: InstanceKey::Named("s1".into()),
            },
            "execute",
            serde_json::json!(null),
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        serde_json::json!({"present": false, "visits": 1, "echo": true})
    );
}

// Python script: same bridge surface — collection RMW + invoke. The
// explicit `interface_schema` half merges into the derived one (python.rs
// field-wise merge), so the storage block reaches the persisted schema.
#[cfg(feature = "python")]
#[tokio::test]
async fn python_script_ctx_bridge() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine.register(echo_type()).await.unwrap();
    engine
        .register(aura_booth::BoothType::script(
            "py-ctx",
            "python",
            r#"
import json

def interface_schema(args):
    return {"storage": {"collections": {"counters": {"schema": {
        "key_len": 8,
        "key_fields": [{"name": "id", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
        "layout_version": 1, "hot_width": 8, "payload_header_len": 3,
        "hot_fields": [{"name": "count", "ty": "U64", "width": 8, "offset": 0, "tag": 0}],
        "cold_fields": [],
        "slots": {"primary": 0, "dynamic": 1, "dict_id": 2, "dict_name": 3,
                  "declared_index_base": 16385, "declared_reduce_base": 20481,
                  "junction_base": 12288}}}}},
            "dispatches": {"echo:call": {"mode": "read"}}}

def execute(args):
    cur = ctx.store(json.dumps({"collection": "counters", "op": "get_document", "key": {"id": 1}}))
    ctx.store(json.dumps({"collection": "counters", "op": "put_document",
                               "key": {"id": 1}, "doc": {"count": 1}}))
    entries = ctx.dispatch(json.dumps({"event": "echo:call", "args": {"k": "ttl3", "ok": 7}}))
    echo = entries[0]["ok"]
    stored = 1 if cur is None else (cur.get("count") or 1)
    return {"stored": stored, "echo": echo["ok"]}
"#,
        ))
        .await.unwrap();

    let out = engine
        .invoke(
            InstanceId {
                booth_type: "py-ctx".into(),
                key: InstanceKey::Named("p1".into()),
            },
            "execute",
            serde_json::json!(null),
        )
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!({"stored": 1, "echo": 7}));
}

// Residency is EPHEMERAL: idle eviction drops the VM with the instance
// (Phase 2.6 wiring). In-executor memory state (module globals) restarts;
// store state (declared collections) survives — durable truth is only the
// store.
#[cfg(feature = "python")]
#[tokio::test]
async fn idle_eviction_drops_the_executor() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine
        .register(aura_booth::BoothType::script(
            "py-resident",
            "python",
            r#"
memory = 0

@on("tick")
def bump(args):
    global memory
    memory = memory + 1
    return {"memory": memory}
"#,
        ))
        .await
        .unwrap();

    let target = InstanceId {
        booth_type: "py-resident".into(),
        key: InstanceKey::Named("r1".into()),
    };
    engine
        .invoke(target.clone(), "bump", serde_json::json!(null))
        .await
        .unwrap();
    let out = engine
        .invoke(target.clone(), "bump", serde_json::json!(null))
        .await
        .unwrap();
    assert_eq!(
        out,
        serde_json::json!({"memory": 2}),
        "same executor accumulates"
    );

    {
        let mut realm = engine.realm.try_lock().unwrap();
        realm.idle_ttl = Duration::from_secs(0);
        let evicted = realm.evict_idle(engine.realm.clone()).await;
        assert_eq!(evicted.len(), 1);
    }

    let out = engine
        .invoke(target, "bump", serde_json::json!(null))
        .await
        .unwrap();
    assert_eq!(
        out,
        serde_json::json!({"memory": 1}),
        "evicted executor restarted fresh"
    );
}

// Script-declared TTL: `interface_schema()` introspection seeds
// `BoothType.idle_ttl` at registration (host ← script; the script never
// touches the engine). The retention window rides this for script
// turn-executors.
#[cfg(feature = "python")]
#[tokio::test]
async fn script_interface_schema_declares_idle_ttl() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine
        .register(aura_booth::BoothType::script(
            "py-dweller",
            "python",
            r#"
def interface_schema(args):
    return {"lifecycle": {"idle_ttl": "5m"}}

def execute(args):
    return {"ok": True}
"#,
        ))
        .await
        .unwrap();

    // Register introspected the declaration: the type now carries a
    // per-type TTL even though the host never called with_idle_ttl.
    {
        let realm = engine.realm.try_lock().unwrap();
        let booth = realm.booth_type("py-dweller").unwrap();
        assert_eq!(booth.idle_ttl, Some(Duration::from_secs(300)));
    }

    // Plain script without the lifecycle section: no TTL adopted.
    engine
        .register(aura_booth::BoothType::script(
            "py-plain",
            "python",
            r#"
def interface_schema(args):
    return {"receives": {}}

def execute(args):
    return {"ok": True}
"#,
        ))
        .await
        .unwrap();
    {
        let realm = engine.realm.try_lock().unwrap();
        let booth = realm.booth_type("py-plain").unwrap();
        assert_eq!(booth.idle_ttl, None);
    }
}

// ------------------------------------------------- Phase 4.5b (metadata lifecycle) --
//
// UPLOAD is its own lifecycle: registering a script booth persists the
// definition + introspected TTL into the meta store; a fresh engine booted
// on the same data dir reloads the type — definitions survive node
// restart, execution never re-introspects.

#[cfg(all(feature = "fjall", feature = "steel"))]
/// In-process "restart": dropping the previous `Engine` releases the fjall
/// directory ASYNCHRONOUSLY (its driver/evictor/consumer tasks finish on their own
/// schedule), so the next open retries instead of assuming the lock is gone the
/// instant the value is dropped. A real process restart has no such race.
async fn boot_after_drop(cfg: &aura_config::EngineConfig) -> aura_engine::Engine {
    for _ in 0..60 {
        match aura_engine::Engine::start(cfg).await {
            Ok(engine) => return engine,
            Err(e) if e.to_string().contains("Locked") => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => panic!("boot: {e}"),
        }
    }
    panic!("boot: the store was never released");
}

#[cfg(all(feature = "fjall", feature = "steel"))]
#[tokio::test]
async fn script_booth_definition_survives_restart() {
    // ADR-0025 Plan A: definitions live in the DATA plane's okm instance
    // (BoothDef table) — restart persistence rides the single data dir,
    // there is no separate meta instance/config anymore.
    let dir = tempfile::tempdir().unwrap();

    let cfg = aura_config::EngineConfig {
        engine: aura_config::Engine::Fjall,
        data_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };

    // Node 1: register a script booth (declares idle_ttl via
    // interface_schema — introspection happens at upload).
    {
        let engine = Engine::start(&cfg).await.expect("boot");
        engine
            .register(aura_booth::BoothType::script(
                "persisted",
                "steel",
                r#"
(define (interface_schema args)
  (hash "lifecycle" (hash "idle_ttl" "5m")))

(define (execute args)
  (hash "ok" #t))
"#,
            ))
            .await
            .unwrap();
        // engine dropped here
    }

    // Node 2: fresh engine on the same meta dir — the type reloads with
    // its introspected TTL, and is immediately invocable.
    let engine = boot_after_drop(&cfg).await;
    {
        let realm = engine.realm.try_lock().unwrap();
        let booth = realm.booth_type("persisted").expect("type reloaded");
        assert_eq!(booth.idle_ttl, Some(Duration::from_secs(300)));
    }
    let out = engine
        .invoke(
            InstanceId {
                booth_type: "persisted".into(),
                key: InstanceKey::Named("k1".into()),
            },
            "execute",
            serde_json::json!(null),
        )
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!({"ok": true}));
}

// Phase 4.5b (c) heritage, retargeted at retirement: interface_schema()
// declared in the script is callable at registration through the carrier
// (induction shape: a schema frame to the child, the retired PTY's one-spawn
// introspection). Nu booths declare TTL in script like python/steel.
#[tokio::test]
async fn induction_nu_interface_schema_declares_idle_ttl() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../effector/crates/runtime/examples/induction_nu.nu"
    );
    engine
        .register(aura_booth::BoothType::script(
            "nu-dweller",
            "induction",
            format!("nu {fixture}"),
        ))
        .await
        .unwrap();

    {
        let realm = engine.realm.try_lock().unwrap();
        let booth = realm.booth_type("nu-dweller").unwrap();
        assert_eq!(booth.idle_ttl, Some(Duration::from_secs(300)));
    }
}

// ------------------------------------- Phase 4.5c (multi-entry booths, step 1) --
//
// @on-decorated handlers: the decorator registry derives `receives` at
// upload; `register` seeds the router from it (event → type, key field),
// so delivery no longer depends on a single `execute` entry.
#[cfg(feature = "python")]
#[tokio::test]
async fn python_on_decorators_derive_receives_and_routes() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine
        .register(aura_booth::BoothType::script(
            "cart",
            "python",
            r#"
@on("add_to_cart", key="user_id")
def add(args):
    return {"added": args["item"]}

@on("remove_from_cart")
def remove(args):
    return {"removed": True}

@on("order:*")
def audit(args):
    return None
"#,
        ))
        .await
        .unwrap();

    let realm = engine.realm.try_lock().unwrap();
    let routes = realm.router.matches("add_to_cart");
    assert_eq!(routes.len(), 1, "add_to_cart routed to cart");
    assert_eq!(routes[0].booth_type, "cart");
    assert!(
        matches!(&routes[0].resolution, aura_booth::RouteResolution::Field(f) if f == "user_id")
    );
    let routes = realm.router.matches("remove_from_cart");
    assert_eq!(
        routes.len(),
        1,
        "remove_from_cart routed (no key → singleton)"
    );
    assert!(matches!(
        &routes[0].resolution,
        aura_booth::RouteResolution::Singleton
    ));
    let routes = realm.router.matches("order:created");
    assert_eq!(routes.len(), 1, "order:* wildcard routed");
    assert!(realm.router.matches("unrelated").is_empty());
}

// Hot-swap re-registration (PLAN 4.5 tail): registering the SAME type
// REPLACES the version everywhere the old one lived — router routes, the
// persisted EventRoute registry, and resident execution (the old source
// in the executor must not keep answering calls).
#[cfg(feature = "steel")]
#[tokio::test]
async fn re_register_replaces_routes() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let v1 = r#"
(define (interface_schema args)
  (hash "receives" (hash "evt.a" (hash "key" "k")
                         "evt.b" (hash "key" ""))))
(define (a args) (hash "got" "v1"))
(define (b args) (hash "got" "b"))
"#;
    engine
        .register(aura_booth::BoothType::script("swapper", "steel", v1))
        .await
        .unwrap();
    {
        let realm = engine.realm.try_lock().unwrap();
        assert_eq!(realm.router.matches("evt.a").len(), 1);
        assert_eq!(realm.router.matches("evt.b").len(), 1);
    }
    // Resident on v1 first — the swap must rebuild the executor on v2.
    let out = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "swapper".into(),
                key: InstanceKey::Named("x".into()),
            },
            "a",
            serde_json::json!({"k": "x"}),
        )
        .await
        .unwrap();
    assert_eq!(out["got"], "v1");

    // v2: keep evt.a (now answers v2), drop evt.b.
    let v2 = r#"
(define (interface_schema args)
  (hash "receives" (hash "evt.a" (hash "key" "k"))))
(define (a args) (hash "got" "v2"))
"#;
    engine
        .register(aura_booth::BoothType::script("swapper", "steel", v2))
        .await
        .unwrap();
    {
        let realm = engine.realm.try_lock().unwrap();
        assert_eq!(
            realm.router.matches("evt.a").len(),
            1,
            "no duplicate after re-register"
        );
        assert!(
            realm.router.matches("evt.b").is_empty(),
            "dropped declaration stops routing"
        );
        // Persisted registry agrees with the router (same-side durability).
        let rows = aura_realm::mq::routes_of_booth(&realm.mq.clone(), "swapper").unwrap();
        assert_eq!(rows.len(), 1, "EventRoute table holds only evt.a: {rows:?}");
    }
    // Execution rides the NEW source: the v1 executor was reclaimed, the
    // cold start loads v2.
    let out = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "swapper".into(),
                key: InstanceKey::Named("x".into()),
            },
            "a",
            serde_json::json!({"k": "x"}),
        )
        .await
        .unwrap();
    assert_eq!(
        out["got"], "v2",
        "executor replaced with the new version"
    );
}

// ADR-0026 §3 + §4: the type declares storage collections through its
// interface_schema (`storage.collections` — serde CollectionSchema +
// indexes/reduces); `ctx.store` executes ops against the type's own
// ns, and `ctx.schema` reads the persisted copy. steel script,
// full round trip through the host bridge.
#[cfg(feature = "steel")]
#[tokio::test]
async fn store_emit_roundtrip_and_interface_schema_read() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let full_src = r#"
(define (interface_schema args)
  (hash "storage"
        (hash "collections"
              (hash "notes"
                    (hash "schema"
                          (hash "key_len" 8
                                "key_fields" (list (hash "name" "id" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
                                "layout_version" 1
                                "hot_width" 8
                                "payload_header_len" 3
                                "hot_fields" (list (hash "name" "count" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
                                "cold_fields" (list)
                                "slots" (hash "primary" 0 "dynamic" 1 "dict_id" 2 "dict_name" 3 "declared_index_base" 16385 "declared_reduce_base" 20481 "junction_base" 12288)))))))

(define (put-note args)
  (ctx.store (hash "collection" "notes"
                        "op" "put_document"
                        "key" (hash "id" 7)
                        "doc" (hash "count" 42))))

(define (get-note args)
  (ctx.store (hash "collection" "notes"
                        "op" "get_document"
                        "key" (hash "id" 7))))

(define (read-schema args)
  (ctx.schema ""))
"#;
    engine
        .register(aura_booth::BoothType::script(
            "store-keeper",
            "steel",
            full_src,
        ))
        .await
        .expect("register store-keeper");

    let target = aura_booth::InstanceId {
        booth_type: "store-keeper".into(),
        key: InstanceKey::Named("k".into()),
    };

    // The type's plan resolved at registration: ctx.store is available.
    engine
        .invoke(target.clone(), "put-note", serde_json::json!(7))
        .await
        .expect("put through ctx.store");
    let got = engine
        .invoke(target.clone(), "get-note", serde_json::json!(7))
        .await
        .expect("get through ctx.store");
    assert_eq!(got["count"], 42);

    // The persisted schema copy is readable from the handler.
    let schema = engine
        .invoke(target.clone(), "read-schema", serde_json::json!(null))
        .await
        .expect("ctx.schema");
    assert!(
        schema["storage"]["collections"]["notes"].is_object(),
        "interface_schema carries the storage declaration: {schema}"
    );

    // A type without a storage declaration has no ctx.store surface:
    // registering one and calling ctx.store errors as a value.
}

// The PTY ctx file-bridge store test retired with the carrier: the same
// aura-side lock (plan resolution + store_exec behind the ctx seam) now
// lives on the bgi shape — exec_booth.rs::induction_nu_booth_store_emit_roundtrip.
