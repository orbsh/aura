//! ADR-0058 §2 acceptance: a booth type may declare `residency: session` — its own state is the
//! session's, so eviction loses it and re-activation starts from the script's initial values.
//! Declared collections stay durable (the storage tests pin that half); this file pins the half
//! that must NOT survive.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use aura_booth::call::Waited;
use aura_booth::{BoothType, InstanceId, InstanceKey};
use aura_engine::Engine;
use aura_realm::Realm;
use serde_json::json;

const SESSION: &str = r#"
(define count 0)
(define (execute args)
  (set! count (+ count 1))
  count)
(define (interface_schema args)
  (hash "residency" "session"))
"#;

async fn call(engine: &Engine, id: &InstanceId) -> serde_json::Value {
    match engine.call(id.clone(), "execute", json!(null)).await.unwrap() {
        Waited::Done(Ok(v)) => v,
        other => panic!("expected Done, got {other:?}"),
    }
}

#[tokio::test]
async fn eviction_loses_the_session_state() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    let booth = BoothType::script("sess", "steel", SESSION);
    let schema = aura_realm::introspect_schema(&booth, None)
        .await
        .expect("the steel carrier declares a schema");
    assert_eq!(
        schema["residency"],
        json!("session"),
        "the class is the type's own declaration: {schema}"
    );
    engine.register(booth).await.unwrap();

    let id = InstanceId {
        booth_type: "sess".into(),
        key: InstanceKey::Named("s1".into()),
    };
    assert_eq!(call(&engine, &id).await, json!(1));
    assert_eq!(call(&engine, &id).await, json!(2));

    // The session is the state's only home: eviction loses the counter, and the next activation
    // starts again from `(define count 0)`.
    Realm::evict_instance(engine.realm.clone(), &id).await;
    assert_eq!(
        call(&engine, &id).await,
        json!(1),
        "a new session must start from the initial value"
    );
}