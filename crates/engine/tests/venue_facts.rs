//! ADR-0061 §3: the venue's facts travel from the embedder (the gateway) to the booth's session.
//! The engine never reads them — the carrier hands them to the language, where the booth-side SDK
//! builds the names it must speak.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use aura_booth::call::Waited;
use aura_booth::{BoothType, InstanceId, InstanceKey};
use aura_engine::Engine;
use serde_json::json;

const SCRIPT: &str = r#"
def execute(args):
    return {"ui": venue["ui"]}
"#;

#[cfg(feature = "python")]
#[tokio::test]
async fn a_booth_reads_the_venues_facts() {
    let config = aura_config::EngineConfig {
        venue: Some(json!({"ui": "ui:"})),
        ..Default::default()
    };
    let engine = Engine::start(&config).await.unwrap();
    engine
        .register(BoothType::script("py_venue", "python", SCRIPT))
        .await
        .unwrap();

    let out = engine
        .call(
            InstanceId {
                booth_type: "py_venue".into(),
                key: InstanceKey::Named("v".into()),
            },
            "execute",
            json!(null),
        )
        .await
        .unwrap();
    match out {
        Waited::Done(Ok(v)) => assert_eq!(v["ui"], "ui:", "the session must read {v}"),
        other => panic!("expected Done, got {other:?}"),
    }
}