#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]
//! ADR-0047 stage two, on a SCRIPT body: the door is not a claim about the
//! carrier. An embedded VM cannot be told to stop mid-call (`arm_interrupt`
//! is a no-op there), so the realm races the call itself and abandons the
//! RESULT; the work may run on, and the caller gets the terminal
//! `Interrupted` value instead of an answer that arrived after they
//! cancelled. Before this race the door returned `true` while a steel/python
//! turn ran to completion and answered normally.
//!
//! What this test proves: the caller stops waiting AND can tell this apart
//! from a failure. What it cannot prove: that the guest's work stopped — an
//! embedded VM is not interruptible, and the ADR says so.

use aura_booth::{BoothType, InstanceId, InstanceKey};
use aura_engine::Engine;
use std::time::Duration;

/// Sleeps far past the point where the test raises the stop, so a normal
/// answer cannot be mistaken for "the interrupt won".
const SLOW: &str = r#"
(define (execute args)
  (time/sleep-ms 5000)
  (hash "finished" #t))
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupting_a_script_call_returns_interrupted() {
    let engine = Engine::start(&aura_config::EngineConfig::default())
        .await
        .expect("engine boot");
    engine
        .register(BoothType::script("slow", "steel", SLOW))
        .await
        .expect("register");

    let target = InstanceId {
        booth_type: "slow".into(),
        key: InstanceKey::Named("a".into()),
    };
    let realm = engine.realm.clone();

    // The call runs on its own task, as a turn does.
    let call = {
        let target = target.clone();
        tokio::spawn(async move { engine.invoke(target, "execute", serde_json::json!(null)).await })
    };
    // Let the body enter its sleep: the slot is armed before the body runs.
    tokio::time::sleep(Duration::from_millis(200)).await;

    {
        let realm = realm.lock().await;
        assert!(
            realm.stop_interrupt(&target),
            "a call is running, so the door has something to interrupt"
        );
    }

    let err = call
        .await
        .expect("the call task joins")
        .expect_err("an interrupted call is an ERROR value, never a result");
    assert!(
        err.is::<aura_realm::stop::Interrupted>(),
        "the caller must be able to tell an interrupt from a failure: {err:?}"
    );
}