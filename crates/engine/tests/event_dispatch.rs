//! ADR-0065 §4 acceptance: the event-addressed call faces — `ctx.dispatch` (waits) and
//! `ctx.dispatch_async` (completion job) — modes, ordering, entries, deadline and refusals.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use aura_booth::{Body, BoothType, Concurrency, Delivery, ReceiveDecl, RouteResolution};
use aura_engine::Engine;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn rust_booth(name: &str, f: Arc<aura_booth::Handler>) -> BoothType {
    BoothType {
        name: name.into(),
        body: Body::Rust(f),
        idle_ttl: None,
        max_exec: None,
        hooks: BTreeMap::new(),
        receives: Vec::new(),
        concurrency: Concurrency::Queued,
        emits: Vec::new(),
        dispatches: Vec::new(),
    }
}

fn subscribed(mut booth: BoothType, event: &str, key_field: &str, priority: u32) -> BoothType {
    booth.receives.push(ReceiveDecl {
        event: event.into(),
        entry: None,
        resolution: RouteResolution::Field(key_field.into()),
        wildcard: false,
        auth: false,
        delivery: Delivery::Durable,
        priority,
    });
    booth
}

fn value_booth(name: &str, value: Value) -> BoothType {
    rust_booth(
        name,
        Arc::new(move |_ctx, _args| {
            let value = value.clone();
            Box::pin(async move { Ok(value) })
        }),
    )
}

const CALLER_ALL: &str = r#"
(define (interface_schema args)
  (hash "dispatches" (hash "task:run" (hash "mode" "all"))))
(define (go args)
  (ctx.dispatch (hash "event" "task:run" "args" (hash "device" "d1"))))
"#;

#[tokio::test]
async fn dispatch_all_answers_every_subscriber_in_specificity_order() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    // The wildcard registers FIRST; specificity still puts the exact pattern ahead of it.
    engine
        .register(subscribed(value_booth("broad", json!({"who": "broad"})), "task:*", "device", 0))
        .await
        .unwrap();
    engine
        .register(subscribed(
            value_booth("exact", json!({"who": "exact"})),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    engine
        .register(BoothType::script("caller", "steel", CALLER_ALL))
        .await
        .unwrap();

    let out = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "caller".into(),
                key: aura_booth::InstanceKey::Named("c".into()),
            },
            "go",
            json!({}),
        )
        .await
        .unwrap();
    let entries = out.as_array().expect("the entry list");
    assert_eq!(
        entries,
        &vec![
            json!({"booth_type": "exact", "instance_key": "d1", "ok": {"who": "exact"}}),
            json!({"booth_type": "broad", "instance_key": "d1", "ok": {"who": "broad"}}),
        ],
        "specificity precedes registration order"
    );
}

const CALLER_FIRST: &str = r#"
(define (interface_schema args)
  (hash "dispatches" (hash "task:run" (hash "mode" "first"))))
(define (go args)
  (ctx.dispatch (hash "event" "task:run" "args" (hash "device" "d1"))))
"#;

#[tokio::test]
async fn first_stops_at_the_first_non_null_answer() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    let after_calls = Arc::new(AtomicUsize::new(0));
    engine
        .register(subscribed(
            value_booth("nuller", Value::Null),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    engine
        .register(subscribed(
            value_booth("answer", json!({"n": 2})),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    let after_calls2 = after_calls.clone();
    engine
        .register(subscribed(
            rust_booth(
                "after",
                Arc::new(move |_ctx, _args| {
                    let c = after_calls2.clone();
                    Box::pin(async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"late": true}))
                    })
                }),
            ),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    engine
        .register(BoothType::script("caller", "steel", CALLER_FIRST))
        .await
        .unwrap();

    let out = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "caller".into(),
                key: aura_booth::InstanceKey::Named("c".into()),
            },
            "go",
            json!({}),
        )
        .await
        .unwrap();
    assert_eq!(
        out,
        json!([
            {"booth_type": "nuller", "instance_key": "d1", "ok": null},
            {"booth_type": "answer", "instance_key": "d1", "ok": {"n": 2}},
        ])
    );
    assert_eq!(after_calls.load(Ordering::SeqCst), 0, "`first` stopped at the answer");
}

#[tokio::test]
async fn a_failure_is_an_err_entry_never_an_omission() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    engine
        .register(subscribed(
            rust_booth(
                "boom",
                Arc::new(|_ctx, _args| Box::pin(async move { Err(anyhow::anyhow!("boom")) })),
            ),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    engine
        .register(subscribed(
            value_booth("fine", json!({"ok": true})),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    engine
        .register(BoothType::script("caller", "steel", CALLER_ALL))
        .await
        .unwrap();

    let out = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "caller".into(),
                key: aura_booth::InstanceKey::Named("c".into()),
            },
            "go",
            json!({}),
        )
        .await
        .unwrap();
    let entries = out.as_array().unwrap();
    assert_eq!(entries.len(), 2, "both subscribers answer, failure as an entry: {entries:?}");
    assert_eq!(entries[0]["booth_type"], "boom");
    assert!(
        entries[0]["err"].as_str().unwrap_or_default().contains("boom"),
        "the failure is an Err entry: {entries:?}"
    );
    assert_eq!(entries[1]["booth_type"], "fine");
    assert_eq!(entries[1]["ok"], json!({"ok": true}));
}

#[tokio::test]
async fn a_point_the_type_did_not_declare_is_refused() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    const UNDECLARED: &str = r#"
(define (go args)
  (ctx.dispatch (hash "event" "not:declared" "args" (hash))))
"#;
    engine
        .register(BoothType::script("caller", "steel", UNDECLARED))
        .await
        .unwrap();
    let err = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "caller".into(),
                key: aura_booth::InstanceKey::Named("c".into()),
            },
            "go",
            json!({}),
        )
        .await
        .expect_err("an undeclared dispatch point is refused");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("not:declared") && msg.contains("dispatches"),
        "the refusal names the event and the surface: {msg}"
    );
}

const CALLER_ASYNC: &str = r#"
(define (interface_schema args)
  (hash "dispatches" (hash "task:run" (hash "mode" "all" "reply" "on_reply"))
        "emits" (list "reply:seen")))
(define (go args)
  (ctx.dispatch_async (hash "event" "task:run" "args" (hash "device" "d1"))))
(define (on_reply args)
  (ctx.emit (hash "event" "reply:seen"
                  "data" (hash "device" "d"
                                "call_id" (hash-ref args "call_id")
                                "entries" (hash-ref args "entries"))))
  (hash "seen" #t))
"#;

fn collector(name: &str, seen: Arc<Mutex<Vec<Value>>>) -> BoothType {
    let seen2 = seen.clone();
    subscribed(
        rust_booth(
            name,
            Arc::new(move |_ctx, args| {
                let seen = seen2.clone();
                Box::pin(async move {
                    seen.lock().unwrap().push(args);
                    Ok(Value::Null)
                })
            }),
        ),
        "reply:seen",
        "device",
        0,
    )
}

async fn settle(seen: &Arc<Mutex<Vec<Value>>>, want: usize) {
    for _ in 0..200 {
        if seen.lock().unwrap().len() >= want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the completion never landed: {:?}", seen.lock().unwrap());
}

#[tokio::test]
async fn dispatch_async_delivers_the_completion_as_a_new_job() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    engine
        .register(subscribed(
            value_booth("worker", json!({"done": true})),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(collector("collector", seen.clone())).await.unwrap();
    engine
        .register(BoothType::script("caller", "steel", CALLER_ASYNC))
        .await
        .unwrap();

    let call_id = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "caller".into(),
                key: aura_booth::InstanceKey::Named("c".into()),
            },
            "go",
            json!({}),
        )
        .await
        .unwrap();
    let call_id = call_id.as_str().expect("the realm-minted call id").to_string();
    assert!(call_id.starts_with("dispatch-"), "{call_id}");

    settle(&seen, 1).await;
    let got = seen.lock().unwrap()[0].clone();
    assert_eq!(got["call_id"], json!(call_id));
    assert_eq!(
        got["entries"],
        json!([{"booth_type": "worker", "instance_key": "d1", "ok": {"done": true}}])
    );
    // Completion removed the pending entry.
    for _ in 0..100 {
        if engine.realm.lock().await.pending_dispatches.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("pending_dispatches leaked after completion");
}

#[tokio::test]
async fn dispatch_async_without_a_reply_entry_is_refused_by_name() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    const NO_REPLY: &str = r#"
(define (interface_schema args)
  (hash "dispatches" (hash "task:run" (hash "mode" "all"))))
(define (go args)
  (ctx.dispatch_async (hash "event" "task:run" "args" (hash "device" "d1"))))
"#;
    engine
        .register(BoothType::script("caller", "steel", NO_REPLY))
        .await
        .unwrap();
    let err = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "caller".into(),
                key: aura_booth::InstanceKey::Named("c".into()),
            },
            "go",
            json!({}),
        )
        .await
        .expect_err("a point with no reply is refused");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("reply") && msg.contains("task:run"),
        "the refusal names the point and the missing reply: {msg}"
    );
}

#[tokio::test]
async fn a_round_deadline_completes_unanswered_entries_as_err() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    engine
        .register(subscribed(
            rust_booth(
                "slow",
                Arc::new(|_ctx, _args| {
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(800)).await;
                        Ok(json!({"late": true}))
                    })
                }),
            ),
            "task:run",
            "device",
            0,
        ))
        .await
        .unwrap();
    engine
        .register(BoothType::script("caller", "steel", CALLER_ALL))
        .await
        .unwrap();
    // The realm's dispatch timeout bounds the round (ADR-0065 §4).
    engine.realm.lock().await.dispatch_timeout = Duration::from_millis(120);

    let out = engine
        .invoke(
            aura_booth::InstanceId {
                booth_type: "caller".into(),
                key: aura_booth::InstanceKey::Named("c".into()),
            },
            "go",
            json!({}),
        )
        .await
        .unwrap();
    let entries = out.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["booth_type"], "slow");
    assert!(
        entries[0]["err"].as_str().unwrap_or_default().contains("deadline"),
        "expiry is an Err entry: {entries:?}"
    );
}
