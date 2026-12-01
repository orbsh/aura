#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]
//! ADR-0047, stage two (the INTERRUPT slot): a running call is not a bit anybody reads
//! later — it is a waiter, and the door notifies it. What these tests lock is the
//! lifetime rule (a slot belongs to ONE call) and the answer the door gives when
//! there is nothing to interrupt (a cancel arriving after its turn ended).

use aura_booth::{InstanceId, InstanceKey};
use aura_realm::stop::Stops;
use std::time::Duration;

fn at(booth: &str, key: &str) -> InstanceId {
    InstanceId {
        booth_type: booth.into(),
        key: InstanceKey::Named(key.into()),
    }
}

#[tokio::test]
async fn an_interrupt_wakes_the_call_that_armed_the_slot() {
    let stops = Stops::default();
    let a = at("turn", "device-a");
    let armed = stops.begin_interrupt(&a);

    // Armed and not yet raised: the future must still be pending.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), armed.notified())
            .await
            .is_err(),
        "nothing asked yet"
    );

    assert!(stops.interrupt(&a), "the slot is live, so the door has something to interrupt");
    tokio::time::timeout(Duration::from_millis(200), armed.notified())
        .await
        .expect("the interrupt reaches the call that armed the slot");
}

#[tokio::test]
async fn an_interrupt_with_no_call_running_says_so_instead_of_arming_one() {
    let stops = Stops::default();
    let a = at("turn", "device-a");
    // A page's cancel can arrive after its turn ended. That is not an error, and
    // it must not leave a slot behind that interrupts the NEXT turn.
    assert!(!stops.interrupt(&a));

    let armed = stops.begin_interrupt(&a);
    drop(armed);
    assert!(
        !stops.interrupt(&a),
        "the slot died with its call: an interrupt now has nothing to notify"
    );
}

#[tokio::test]
async fn every_running_call_hears_the_interrupt_and_a_drop_disarms_only_its_own() {
    let stops = Stops::default();
    let a = at("turn", "device-a");
    let first = stops.begin_interrupt(&a);
    let second = stops.begin_interrupt(&a);

    // ADR-0046 lets one instance run several calls at once, and the door names
    // the INSTANCE — so a stop reaches every call of it. A per-instance slot
    // overwrote the older call's entry and left that call uninterruptible.
    assert!(stops.interrupt(&a));
    tokio::time::timeout(Duration::from_millis(200), first.notified())
        .await
        .expect("the older call is reached");
    tokio::time::timeout(Duration::from_millis(200), second.notified())
        .await
        .expect("the newest call is reached");

    // Dropping one call's guard disarms only its own entry.
    let third = stops.begin_interrupt(&a);
    drop(third);
    assert!(
        stops.interrupt(&a),
        "the earlier calls' slots are untouched by another call's drop"
    );
}