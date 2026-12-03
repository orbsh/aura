//! ADR-0056: the door a booth may knock on.
//!
//! Two cases, and they are the whole rule. A booth in the realm it lives in hands
//! the realm a job and is told what happened — the submitting booth filled by the
//! door, not by the caller. A booth inside a realm minted FOR a job gets the
//! refusal: a temporary realm has no door, so nesting cannot go unbounded.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use aura_booth::{Body, BoothType, InstanceId, InstanceKey};
use aura_engine::Engine;
use aura_realm::dispatch::{BoothDecl, Dispatch};
use effector_protocol::{Job, Op};
use serde_json::{json, Value};
use std::sync::Arc;

const ECHO: &str = r#"
(define (execute args) args)
"#;

/// A booth whose one job is to hand the realm a job and read the outcome.
///
/// The work list is empty on purpose: a job that NAMES a type must carry its
/// declarations in a `boothset` attachment (the door reads nothing else), and
/// what this case is about is the doorway — the key, the filled booth, the
/// minted realm and its destruction — not the op surface, which `dispatch_job`
/// already covers op by op. `bytes` is the JSON text `[]`: one attachment, no types.
const KNOCK: &str = r#"
(define (execute args)
  (ctx.dispatch
    (hash "id" "job-from-a-booth"
          "ops" (list)
          "attachments" (list (hash "name" "boothset"
                                    "media" "application/json"
                                    "bytes" "[]")))))
"#;

fn id(ty: &str, key: &str) -> InstanceId {
    InstanceId {
        booth_type: ty.into(),
        key: InstanceKey::Named(key.into()),
    }
}

fn one_op_job(target: &str) -> Job {
    serde_json::from_value(json!({
        "id": "the-job",
        "booth": "nobody/ignored",
        "ops": [{
            "call": {
                "call_id": "c1",
                "executor": target,
                "entry": "execute",
                "language": "steel",
                "args": { "v": 7 },
                "code": { "url": "", "sha256": "" }
            }
        }]
    }))
    .expect("a job")
}

#[tokio::test]
async fn a_booth_hands_the_realm_a_job_and_hears_what_came_of_it() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    engine
        .register(BoothType::script("echo", "steel", ECHO))
        .await
        .unwrap();
    engine
        .register(BoothType::script("knock", "steel", KNOCK))
        .await
        .unwrap();

    let out = match engine
        .call(id("knock", "k1"), "execute", json!({}))
        .await
        .expect("the call answers")
    {
        aura_booth::call::Waited::Done(Ok(v)) => v,
        other => panic!("expected Done, got {other:?}"),
    };

    // The door filled the submitting booth — the script said nothing about it.
    assert_eq!(out["booth"], "knock/k1", "{out}");
    // The job ran in a realm of its own and that realm is gone.
    assert_eq!(out["destroyed"], true, "{out}");
    // A job with no work is a job: no ops, no half-run.
    assert_eq!(out["ops"], json!([]), "{out}");
}

/// A typing job: one op against a type THIS realm already declares, and no
/// `boothset` at all (ADR-0056 §A0). The door seeds the job's realm from the
/// realm the booth lives in, so a caller that merely calls a mount does not ship
/// that mount's definition back to the host that owns it.
const KNOCK_TYPED: &str = r#"
(define (execute args)
  (ctx.dispatch
    (hash "id" "job-seeded"
          "ops" (list (hash "call" (hash "call_id" "c1"
                                         "executor" "echo/seed"
                                         "entry" "execute"
                                         "language" "steel"
                                         "args" (hash "v" 7)
                                         "code" (hash "url" "" "sha256" "")))))))
"#;

#[tokio::test]
async fn a_job_may_name_a_type_its_own_realm_declares() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    engine
        .register(BoothType::script("echo", "steel", ECHO))
        .await
        .unwrap();
    engine
        .register(BoothType::script("knock", "steel", KNOCK_TYPED))
        .await
        .unwrap();

    let out = match engine
        .call(id("knock", "k2"), "execute", json!({}))
        .await
        .expect("the call answers")
    {
        aura_booth::call::Waited::Done(Ok(v)) => v,
        other => panic!("expected Done, got {other:?}"),
    };

    assert_eq!(out["ops"].as_array().map(Vec::len), Some(1), "{out}");
    assert_eq!(
        out["ops"][0]["result"]["value"],
        json!({ "v": 7 }),
        "the op ran in the job's realm against the type the caller's realm declares: {out}"
    );
}

/// ADR-0056 §C3: a realm the engine makes reachable BY NAME gets a door too,
/// and the door seeds from THAT realm — not from whichever realm the engine
/// happens to hold as its main one.
#[tokio::test]
async fn a_booth_in_any_realm_the_engine_opened_can_knock() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    engine
        .register_in("other", BoothType::script("echo", "steel", ECHO))
        .await
        .unwrap();
    engine
        .register_in("other", BoothType::script("knock", "steel", KNOCK_TYPED))
        .await
        .unwrap();

    let out = match engine
        .call_in("other", id("knock", "k3"), "execute", json!({}))
        .await
        .expect("the call answers")
    {
        aura_booth::call::Waited::Done(Ok(v)) => v,
        other => panic!("expected Done, got {other:?}"),
    };

    assert_eq!(
        out["ops"][0]["result"]["value"],
        json!({ "v": 7 }),
        "the job's realm was seeded from `other`, where the caller lives: {out}"
    );
}

#[tokio::test]
async fn a_realm_minted_for_a_job_has_no_door() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    // The knocking booth is DECLARED into the job's realm, so the script runs
    // there — in a realm `Dispatch` minted, which is built without a door.
    let decl = BoothDecl::new(
        "knock",
        Body::Script {
            language: "steel".into(),
            source: KNOCK.into(),
            encoding: Default::default(),
        },
    );
    let job = one_op_job("knock/k1");

    let out = Dispatch::new(engine.realm_set.as_ref(), &engine)
        .run(&job, &[decl])
        .await
        .expect("the job runs; the refusal is the op's, not the job's");

    let result = &out.ops[0].result;
    let text = serde_json::to_string(result).unwrap();
    assert!(
        text.contains("minted for a job"),
        "the refusal names the reason: {text}"
    );
}

/// The engine's own registration path stays reachable where it always was —
/// the door's registrar is a value of its own, not a second route.
#[tokio::test]
async fn the_engine_registers_the_way_it_always_did() {
    let engine = Engine::start(&Default::default()).await.unwrap();
    engine
        .register(BoothType::script("echo", "steel", ECHO))
        .await
        .unwrap();
    let out = match engine
        .call(id("echo", "a"), "execute", json!({ "v": 1 }))
        .await
        .unwrap()
    {
        aura_booth::call::Waited::Done(Ok(v)) => v,
        other => panic!("expected Done, got {other:?}"),
    };
    assert_eq!(out, json!({ "v": 1 }));
}

#[test]
fn the_ops_list_is_the_dependency() {
    // The envelope has no edge list: an `Op` carries a call and nothing about
    // what came before it (effector ADR-0005, gravity ADR-0019).
    let job = one_op_job("echo/a");
    let ops: &Vec<Op> = &job.ops;
    assert_eq!(ops.len(), 1);
    let _ = Arc::new(Value::Null);
}