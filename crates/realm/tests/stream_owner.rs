#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result
)]
//! ADR-0034 §2: a stream id is an ADDRESS. The realm mints it as a counter, so
//! it is guessable by construction; what keeps one booth out of another's
//! cursor is that the entry remembers who started it and Next/Dispose check
//! that identity. The trusted host doors (the gateway, a test) pass `None` and
//! are not restricted — they are not booths.

use aura_booth::{BoothType, InstanceId, InstanceKey, IterateOp};
use aura_realm::mq::MqStore;
use aura_realm::{Realm, StreamEntry};

fn at(key: &str) -> InstanceId {
    InstanceId {
        booth_type: "prod".into(),
        key: InstanceKey::Named(key.into()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_booth_cannot_drive_another_booths_stream() {
    let root = MqStore::mem();
    let store = MqStore::for_realm(&root, aura_realm::RealmId::Persisted(1)).unwrap();
    let realm = Realm::with_mq(aura_realm::RealmId::Persisted(1), store)
        .unwrap()
        .shared_async()
        .await
        .unwrap();
    {
        let mut r = realm.lock().await;
        r.register_type(BoothType::script(
            "prod",
            "steel",
            "(define (execute args) args)",
        ));
        // A stream started by `a/one`.
        r.streams.insert(
            "stream-77".into(),
            StreamEntry {
                target: at("one"),
                handler: "execute".into(),
                args: serde_json::Value::Null,
                caller: Some(at("one")),
            },
        );
    }

    // The owner drives it: allowed (it may fail later at the producer, which is
    // not what this test is about).
    let _ = Realm::iterate_from(
        &realm,
        Some(&at("one")),
        IterateOp::Next {
            stream_id: "stream-77".into(),
        },
    )
    .await;

    // A DIFFERENT instance is refused, and says who owns it.
    let err = Realm::iterate_from(
        &realm,
        Some(&at("two")),
        IterateOp::Next {
            stream_id: "stream-77".into(),
        },
    )
    .await
    .expect_err("another instance must not drive this stream");
    assert!(
        err.to_string().contains("started by prod/one"),
        "the refusal names the owner: {err}"
    );

    // Dispose is the destructive verb and takes the same check.
    let err = Realm::iterate_from(
        &realm,
        Some(&at("two")),
        IterateOp::Dispose {
            stream_id: "stream-77".into(),
        },
    )
    .await
    .expect_err("another instance must not dispose this stream");
    assert!(err.to_string().contains("started by prod/one"), "{err}");
    assert!(
        realm.lock().await.streams.contains_key("stream-77"),
        "a refused dispose must not have removed the stream"
    );
}