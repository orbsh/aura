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
// ---------------------------------------------------------------------------
// End to end: the graph runs, asks `recall`, and the booth answers (ADR-0055 §1)
// ---------------------------------------------------------------------------

/// `examples/bound.score` from score's own tree: the step the language lacks is
/// `recall`, wired with the port `query`.
const BOUND: &str = r#"hits = recall(query: "上周的预算")
n = len(x: hits)
n -> print"#;

/// IGNORED, with the finding it produced (2026-12-03): the job runs, the op is
/// routed to the booth, and the carrier refuses to start it with "language not
/// resident-carried by this effector build: score". The cause is NOT this
/// crate's spawn path: aura's `Cargo.lock` pinned an effector revision whose
/// `executor.rs` has no `"score"` arm at all, while effector's `main` carries it
/// unconditionally. Remedy is the lock (`cargo update -p effector-runtime`,
/// which needs a network this machine did not have on the day), then unignore.
#[tokio::test]
async fn a_name_the_graph_lacks_reaches_the_booth_that_answers_it() {
    use aura_booth::Body;
    use aura_realm::dispatch::{BoothDecl, DeclaredRegistrar, Dispatch};
    use std::sync::{Arc, Mutex};

    let set = RealmSet::with_mq(MqStore::mem());
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));

    // The booth the graph asks for. A Rust body is legitimate HERE and only
    // here: an in-process caller linking a function (ADR-0044 — no wire form
    // can carry it, so a deployment cannot ship one).
    let heard = seen.clone();
    let echo = BoothDecl::new(
        "recall",
        Body::Rust(Arc::new(move |_ctx, args: serde_json::Value| {
            let heard = heard.clone();
            Box::pin(async move {
                heard.lock().expect("lock").push(args.clone());
                Ok(serde_json::json!([1, 2, 3]))
            })
        })),
    );

    // The graph itself: a score body, seeded beside the booth it asks for.
    let graph = BoothDecl::new(
        "graph",
        Body::Script {
            language: "score".into(),
            source: BOUND.to_string(),
            encoding: Default::default(),
        },
    );

    let job: effector_protocol::Job = serde_json::from_value(serde_json::json!({
        "id": "bind-1",
        "booth": "gravity/turn-1",
        "ops": [{ "call": {
            "call_id": "step-0",
            "executor": "graph/singleton",
            // The carrier's answer node is the entry's name: this graph ends at
            // `print` (bound.score's own shape), so that is what it answers.
            "entry": "n",
            "language": "score",
            "args": {},
            "code": { "url": "", "sha256": "" }
        }}]
    }))
    .expect("a valid envelope");

    let out = Dispatch::new(&set, &DeclaredRegistrar)
        .with_seed(vec![echo, graph])
        .run_attached(&job)
        .await
        .expect("the job runs");
    assert!(format!("{out:?}").contains("Done"), "the job: {out:?}");

    let heard = seen.lock().expect("lock");
    assert_eq!(heard.len(), 1, "the graph asked once: {heard:?}");
    assert_eq!(
        heard[0],
        serde_json::json!({ "query": "上周的预算" }),
        "the argument is the port the graph wired"
    );
}
