//! ADR-0058 §1 acceptance: a transient route owns no MQData row, no cursor and no replay; a
//! durable route keeps today's keeping; and one event with both kinds delivers each subscriber
//! by its own declaration.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use aura_booth::{
    Body, BoothType, Delivery, InstanceId, InstanceKey as BoothKey, ReceiveDecl, RouteResolution,
};
use aura_engine::Engine;
use aura_realm::mq;
use aura_realm::Realm;
use serde_json::json;

fn counting(name: &str, event: &str, delivery: Delivery, hits: Arc<AtomicUsize>) -> BoothType {
    BoothType {
        name: name.into(),
        body: Body::Rust(Arc::new(move |_ctx, args| {
            let hits = hits.clone();
            Box::pin(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(args)
            })
        })),
        idle_ttl: None,
        max_exec: None,
        hooks: BTreeMap::new(),
        receives: vec![ReceiveDecl {
            event: event.into(),
            entry: None,
            resolution: RouteResolution::Field("device".into()),
            wildcard: false,
            auth: false,
            delivery,
            priority: 0,
        }],
        concurrency: aura_booth::Concurrency::Queued,
        emits: Vec::new(),
        dispatches: Vec::new(),
    }
}

fn device(booth: &str, key: &str) -> InstanceId {
    InstanceId {
        booth_type: booth.into(),
        key: BoothKey::Named(key.into()),
    }
}

async fn wait_for(hits: &AtomicUsize, want: usize) {
    for _ in 0..100 {
        if hits.load(Ordering::SeqCst) >= want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!(
        "handler did not run: {} < {want}",
        hits.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn transient_writes_no_row_and_is_not_replayed() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let hits = Arc::new(AtomicUsize::new(0));
    engine
        .register(counting("ui", "ui:click", Delivery::Transient, hits.clone()))
        .await
        .unwrap();

    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    wait_for(&hits, 1).await;

    let store = engine.realm.lock().await.mq.clone();
    let rows = mq::backlog(&store, "ui:click", &mq::InstanceKey::Named("d1".into()), 0).unwrap();
    assert!(
        rows.is_empty(),
        "a transient delivery wrote an MQData row: {rows:?}"
    );

    // Eviction loses the activation. The next emit re-activates and runs once; nothing replays,
    // because a transient delivery never became a row.
    Realm::evict_instance(engine.realm.clone(), &device("ui", "d1")).await;
    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    wait_for(&hits, 2).await;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "a transient delivery was replayed"
    );
    let rows = mq::backlog(&store, "ui:click", &mq::InstanceKey::Named("d1".into()), 0).unwrap();
    assert!(rows.is_empty(), "a replay left a row behind: {rows:?}");
}

#[tokio::test]
async fn durable_writes_a_row() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let hits = Arc::new(AtomicUsize::new(0));
    engine
        .register(counting("ui", "ui:click", Delivery::Durable, hits.clone()))
        .await
        .unwrap();

    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    wait_for(&hits, 1).await;

    let store = engine.realm.lock().await.mq.clone();
    let rows = mq::backlog(&store, "ui:click", &mq::InstanceKey::Named("d1".into()), 0).unwrap();
    assert_eq!(rows.len(), 1, "a durable delivery must keep its row");
}

/// The decorator's kw crosses the carrier boundary as a receive entry, and the engine gives that
/// receive the transient keeping — the script-side half of the same declaration.
#[cfg(feature = "python")]
#[tokio::test]
async fn a_python_declaration_reaches_the_route_as_transient() {
    const SCRIPT: &str = r#"
@on("ui:py_click", key="device", transient=True)
def click(args):
    return {"ok": True}
"#;
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let booth = BoothType::script("py_ui", "python", SCRIPT);
    let schema = aura_realm::introspect_schema(&booth, None)
        .await
        .expect("the python carrier declares a schema");
    assert_eq!(
        schema["receives"]["ui:py_click"]["transient"],
        json!(true),
        "the decorator's transient must reach the interface schema: {schema}"
    );

    engine.register(booth).await.unwrap();
    Realm::emit(&engine.realm, None, "ui:py_click", json!({"device": "d1"}))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let store = engine.realm.lock().await.mq.clone();
    let rows = mq::backlog(&store, "ui:py_click", &mq::InstanceKey::Named("d1".into()), 0).unwrap();
    assert!(
        rows.is_empty(),
        "a transient python delivery wrote a row: {rows:?}"
    );
}

/// One event, two subscribers, two keepings: the durable booth gets the row, the transient booth
/// gets a job, and each handler runs once. This is the shape the ADR allows — the class is the
/// route's, not the event's.
#[tokio::test]
async fn mixed_subscribers_each_get_their_keeping() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    let durable = Arc::new(AtomicUsize::new(0));
    let transient = Arc::new(AtomicUsize::new(0));
    engine
        .register(counting("ui_d", "ui:click", Delivery::Durable, durable.clone()))
        .await
        .unwrap();
    engine
        .register(counting(
            "ui_t",
            "ui:click",
            Delivery::Transient,
            transient.clone(),
        ))
        .await
        .unwrap();

    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    wait_for(&durable, 1).await;
    wait_for(&transient, 1).await;

    let store = engine.realm.lock().await.mq.clone();
    let rows = mq::backlog(&store, "ui:click", &mq::InstanceKey::Named("d1".into()), 0).unwrap();
    assert_eq!(
        rows.len(),
        1,
        "exactly the durable subscriber's row exists: {rows:?}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(durable.load(Ordering::SeqCst), 1, "durable delivered once");
    assert_eq!(
        transient.load(Ordering::SeqCst),
        1,
        "transient delivered once"
    );
}