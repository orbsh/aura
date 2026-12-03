//! ADR-0055 §1: the names a score program asks the world for, resolved to the
//! booth each one addresses.
//!
//! These are the resolution's own rules — which names exist, and which key each
//! one is addressed at. Running a score body end to end (a name reaching a real
//! booth, `emit` reaching the ctx, an unregistered name failing where it fires)
//! needs the score carrier under a realm harness, which is the next layer of
//! test to build.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use aura_booth::InstanceKey;
use aura_realm::mq::MqStore;
use aura_realm::realm_set::RealmSet;
use aura_realm::Realm;

/// A program from score's own examples (`attrs.score`), trimmed: two steps that
/// ask for names, one of which the language does not have.
const PROGRAM: &str = r#"# 语言里没有 `recall` 这一步：它是这次 run 带来的绑定
# score 不知道它做什么，只知道端口是什么形状、值进 journal 后不再重算
hits = recall(query: "上周的预算")
n = len(x: hits)
n -> print"#;

async fn realm() -> (RealmSet, aura_realm::realm_set::NamedRealm) {
    let set = RealmSet::with_mq(MqStore::mem());
    let eph = set.create_ephemeral().await.expect("a temporary realm");
    (set, eph)
}

#[tokio::test]
async fn the_programs_names_are_the_asks_and_each_names_itself() {
    let (_set, eph) = realm().await;
    let shared = eph.realm();
    let guard = shared.lock().await;

    let asks = Realm::asks_of(&guard, &InstanceKey::Singleton, PROGRAM);
    let names: Vec<&str> = asks.iter().map(|(name, _)| name.as_str()).collect();

    assert_eq!(
        names,
        vec!["recall"],
        "the language has `lit` and `print`; `recall` is the name it asks the world for"
    );
    // One entry per DISTINCT name: a graph that adds in two places still
    // addresses one booth.
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(names, sorted, "names are distinct and in order: {names:?}");
    // The address is the name: ADR-0055 §1's simple rule.
    for (name, target) in &asks {
        assert_eq!(&target.booth_type, name, "a booth's key is its name");
    }
}

#[tokio::test]
async fn a_name_with_no_live_instance_falls_to_the_singleton() {
    let (_set, eph) = realm().await;
    let shared = eph.realm();
    let guard = shared.lock().await;

    // Nothing is live in a fresh realm, so step one of the resolution finds
    // nothing and every name lands on the stateless shape.
    let asks = Realm::asks_of(&guard, &InstanceKey::Named("conv-1".into()), PROGRAM);
    assert!(!asks.is_empty(), "the program asks for something");
    for (name, target) in &asks {
        assert_eq!(
            target.key,
            InstanceKey::Singleton,
            "`{name}` has no instance under the caller's key, so it is addressed stateless"
        );
    }
}

#[tokio::test]
async fn a_program_that_does_not_parse_asks_nothing() {
    let (_set, eph) = realm().await;
    let shared = eph.realm();
    let guard = shared.lock().await;

    // The carrier refuses the program in its own words, with its own line
    // number; the bridge does not invent names for text it could not read.
    assert!(Realm::asks_of(&guard, &InstanceKey::Singleton, "this is not a graph").is_empty());
}