//! A run that asks a person: the carrier hands it out as a journal and takes it back with the
//! answer (effector ADR-0007 §5; score ADR-0016 §2, §7).
//!
//! score's ADR says the engine knows one half of a park — a firing that produces no value, a
//! token that is the engine's, a `Park` and an `Answer` in the journal — and that "who keeps the
//! suspended run and who collects the answer is the venue's business". The carrier's answer is
//! that the venue keeps nothing: the run leaves as a journal (`{"parked": {tokens, journal}}`)
//! and comes back as one (`{"resume": {journal, answers}}`). So no new realm primitive is needed
//! to hold a waiting turn — the holder is a caller with somewhere to put bytes, which is what
//! makes a person's answer survivable across processes.
//!
//! The `ask` booth here stands where the venue will be: a real one answers `{"$park": …}` while
//! the person has not answered and the value once they have. `$park` is the bridge's one reserved
//! shape — everything else a host function answers is a value.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use aura_booth::{BoothType, InstanceId, InstanceKey};
use aura_engine::Engine;
use serde_json::json;

/// `ask` is a name, not an operator: it resolves to a booth (ADR-0055 §1), and the booth's answer
/// is what the bridge reads.
const PROGRAM: &str = "f = lit(value: \"which one?\")\nq = ask(form: f)\nout = id(v: q)\n";

fn id() -> InstanceId {
    InstanceId {
        booth_type: "sc-park".into(),
        key: InstanceKey::Named("p1".into()),
    }
}

#[tokio::test]
async fn a_run_that_asks_a_person_leaves_as_a_journal_and_comes_back_with_the_answer() {
    let engine = Engine::start(&Default::default())
        .await
        .expect("engine boot");
    engine
        .register(BoothType::script(
            "ask",
            "exec",
            // No spaces: an `exec` source is split into argv, and this booth's answer IS the
            // park marker (the venue's stand-in until a real one answers forms).
            r#"printf {"$park":{"key":"form-1"}}"#,
        ))
        .await
        .unwrap();
    engine
        .register(BoothType::script("sc-park", "score", PROGRAM))
        .await
        .unwrap();

    let first = engine
        .invoke(id(), "out", json!({}))
        .await
        .expect("the first call runs the graph and finds a step waiting");

    let tokens = first["parked"]["tokens"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        tokens.len(),
        1,
        "one step is waiting on a person: {first}"
    );
    let token = tokens[0].as_u64().expect("a token is a number");
    let journal = first["parked"]["journal"]
        .as_str()
        .expect("the run leaves as a journal")
        .to_string();
    assert!(!journal.is_empty(), "the journal carries the run");

    // The answer arrives in ANOTHER call — nothing of the run survived in the carrier, so this
    // is the whole of what a venue has to keep between the question and the answer.
    let second = engine
        .invoke(
            id(),
            "out",
            json!({ "resume": { "journal": journal, "answers": { token.to_string(): "yes" } } }),
        )
        .await
        .expect("the answer resumes the run");

    assert_eq!(
        second, "yes",
        "the answered step's value is the run's answer"
    );
}