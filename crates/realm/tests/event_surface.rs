//! ADR-0065: the declared event surface at the realm layer — `emits` / `dispatches` parsed
//! from the interface_schema, the undeclared-emit refusal, `priority` ordering on one
//! pattern node, and the static checks (`read` exclusivity, `required`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use aura_booth::{Body, BoothType, DispatchDecl, DispatchMode};
use aura_realm::mq::MqStore;
use aura_realm::{Realm, RealmId};
use std::collections::BTreeMap;
use std::sync::Arc;

fn typed(name: &str) -> BoothType {
    BoothType {
        name: name.into(),
        body: Body::Rust(Arc::new(|_ctx, args| Box::pin(async move { Ok(args) }))),
        idle_ttl: None,
        max_exec: None,
        hooks: BTreeMap::new(),
        receives: Vec::new(),
        concurrency: aura_booth::Concurrency::Queued,
        emits: Vec::new(),
        dispatches: Vec::new(),
    }
}

fn realm() -> Realm {
    let root = MqStore::mem();
    let store = MqStore::for_realm(&root, RealmId::Persisted(1)).unwrap();
    Realm::with_mq(RealmId::Persisted(1), store).unwrap()
}

fn point(event: &str, mode: DispatchMode, required: bool, reply: Option<&str>) -> DispatchDecl {
    DispatchDecl {
        event: event.into(),
        mode,
        required,
        reply: reply.map(str::to_string),
    }
}

#[test]
fn schema_declares_the_event_surface_and_emits_match_their_patterns() {
    let mut r = realm();
    let schema = serde_json::json!({
        "emits": ["cart/added", "ui:*:id:*"],
        "dispatches": {
            "skill:filter": { "mode": "all", "required": false, "reply": "on_skill_filter" },
            "ui:theme": { "mode": "read" }
        }
    });
    r.register_definition(typed("front"), Some(schema)).unwrap();
    let t = r.booth_type("front").unwrap();
    assert_eq!(
        t.emits,
        vec!["cart:added".to_string(), "ui:*:id:*".to_string()],
        "the schema spelling is canonicalised into segments"
    );
    assert!(t.declares_emit_of("cart/added"), "`/` and `:` name one event");
    assert!(t.declares_emit_of("ui:panel:id:7"), "a wildcard admits its matches");
    assert!(!t.declares_emit_of("cart:removed"));
    let filter = t
        .dispatches
        .iter()
        .find(|d| d.event == "skill:filter")
        .expect("the dispatch point");
    assert_eq!(filter.mode, DispatchMode::All);
    assert!(!filter.required);
    assert_eq!(filter.reply.as_deref(), Some("on_skill_filter"));
    let theme = t
        .dispatches
        .iter()
        .find(|d| d.event == "ui:theme")
        .unwrap();
    assert_eq!(theme.mode, DispatchMode::Read);
}

#[test]
fn a_dispatch_mode_that_is_not_all_first_read_is_a_declaration_error() {
    let mut r = realm();
    let schema = serde_json::json!({
        "dispatches": { "skill:filter": { "mode": "sometimes" } }
    });
    let err = r
        .register_definition(typed("front"), Some(schema))
        .unwrap_err()
        .to_string();
    assert!(err.contains("sometimes"), "{err}");
    assert!(r.booth_type("front").is_none(), "nothing was registered");
}

#[test]
fn priority_orders_subscribers_sharing_one_pattern() {
    let mut r = realm();
    // hi registers (declaration order) FIRST; priority must reorder the node's list.
    let hi = typed("hi").on("ui:add", "device").with_priority(10);
    let lo = typed("lo").on("ui:add", "device").with_priority(1);
    r.register_definition(hi, None).unwrap();
    r.register_definition(lo, None).unwrap();
    let names: Vec<String> = r
        .router
        .matches("ui:add")
        .into_iter()
        .map(|route| route.booth_type)
        .collect();
    assert_eq!(names, vec!["lo".to_string(), "hi".to_string()]);
}

#[test]
fn a_second_subscriber_to_a_read_point_is_refused_naming_both() {
    let mut r = realm();
    let caller = typed("caller").declare_dispatch(point(
        "skill:filter",
        DispatchMode::Read,
        false,
        None,
    ));
    r.register_definition(caller, None).unwrap();
    // One exclusive subscriber: legal.
    let first = typed("skill_a").on("skill:filter", "user");
    r.register_definition(first, None).unwrap();
    // A second one: refused, both named, and nothing of it left behind.
    let second = typed("skill_b").on("skill:filter", "user");
    let err = r.register_definition(second, None).unwrap_err().to_string();
    assert!(
        err.contains("read") && err.contains("skill_a") && err.contains("skill_b"),
        "{err}"
    );
    assert!(r.booth_type("skill_b").is_none());
    assert_eq!(r.router.matches("skill:filter").len(), 1);
}

#[test]
fn a_required_point_with_no_subscriber_is_refused_until_one_registers() {
    let mut r = realm();
    let caller = typed("caller").declare_dispatch(point(
        "skill:filter",
        DispatchMode::First,
        true,
        None,
    ));
    let err = r.register_definition(caller, None).unwrap_err().to_string();
    assert!(
        err.contains("required") && err.contains("skill:filter"),
        "{err}"
    );
    assert!(r.booth_type("caller").is_none());

    // With a subscriber in place the same declaration lands.
    let sub = typed("skill_a").on("skill:filter", "user");
    r.register_definition(sub, None).unwrap();
    let caller = typed("caller").declare_dispatch(point(
        "skill:filter",
        DispatchMode::First,
        true,
        None,
    ));
    r.register_definition(caller, None).unwrap();
}

#[test]
fn a_read_point_and_an_overlapping_wildcard_subscriber_count_as_one_subscriber() {
    let mut r = realm();
    let caller = typed("caller").declare_dispatch(point(
        "ui:theme",
        DispatchMode::Read,
        false,
        None,
    ));
    r.register_definition(caller, None).unwrap();
    // `ui:*` overlaps `ui:theme` (ADR-0065 §4 overlap, not string equality).
    let broad = typed("broad").on_wildcard("ui:*");
    r.register_definition(broad, None).unwrap();
    let second = typed("exact").on("ui:theme", "device");
    let err = r.register_definition(second, None).unwrap_err().to_string();
    assert!(
        err.contains("broad") && err.contains("exact"),
        "a wildcard subscriber already holds the read point: {err}"
    );
}

#[tokio::test]
async fn an_undeclared_emit_is_refused_and_recorded_in_the_dead_ring() {
    let mut r = realm();
    let cart = typed("cart").declares_emit("cart:updated");
    r.register_definition(cart, None).unwrap();
    let shared = r.shared_async().await.unwrap();

    // Declared, nobody subscribed: the receiver set is a runtime fact — Ok, NoRoute.
    Realm::emit(
        &shared,
        Some("cart"),
        "cart:updated",
        serde_json::json!({ "event": "cart:updated" }),
    )
    .await
    .unwrap();

    // Undeclared: refused before routing, and recorded with its own reason.
    let err = Realm::emit(
        &shared,
        Some("cart"),
        "cart:ghost",
        serde_json::json!({ "event": "cart:ghost" }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("cart:ghost") && err.contains("cart"), "{err}");

    let r = shared.lock().await;
    let dead = r.dead_events.detailed();
    assert_eq!(dead.len(), 2, "{dead:?}");
    assert_eq!(dead[0].0, "cart:updated");
    assert_eq!(dead[0].2, aura_realm::event::DeadReason::NoRoute);
    assert_eq!(dead[1].0, "cart:ghost");
    assert_eq!(dead[1].2, aura_realm::event::DeadReason::UndeclaredEmit);
}
