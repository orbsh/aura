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
const VARIANT: &str = r#"
def execute(args):
    return text("hi", variant="muted")
"#;

const UNKNOWN_VARIANT: &str = r#"
def execute(args):
    return text("hi", variant="loud")
"#;

/// The token lane end to end: the venue's table is a fact like the namespace, so a page names a
/// variant and the class comes from the venue — never from the booth's source.
#[cfg(feature = "python")]
#[tokio::test]
async fn the_venues_table_turns_a_variant_into_a_class() {
    let config = aura_config::EngineConfig {
        venue: Some(json!({
            "ui": "ui:",
            "tokens": {"text": {"muted": "muted", "danger": "danger"}}
        })),
        ..Default::default()
    };
    let engine = Engine::start(&config).await.unwrap();
    engine
        .register(BoothType::script("py_variant", "python", VARIANT))
        .await
        .unwrap();

    let out = engine
        .call(
            InstanceId {
                booth_type: "py_variant".into(),
                key: InstanceKey::Named("v".into()),
            },
            "execute",
            json!(null),
        )
        .await
        .unwrap();
    match out {
        Waited::Done(Ok(v)) => {
            assert_eq!(v["type"], "text");
            assert_eq!(v["attrs"], json!({"class": ["muted"]}), "the class is the venue's: {v}");
        }
        other => panic!("expected Done, got {other:?}"),
    }
}

/// A name the venue did not declare fails in the session, with the set listed — the failure is the
/// booth's, not a page that draws without its emphasis.
#[cfg(feature = "python")]
#[tokio::test]
async fn a_variant_the_venue_never_declared_is_a_session_error() {
    let config = aura_config::EngineConfig {
        venue: Some(json!({
            "ui": "ui:",
            "tokens": {"text": {"muted": "muted", "danger": "danger"}}
        })),
        ..Default::default()
    };
    let engine = Engine::start(&config).await.unwrap();
    engine
        .register(BoothType::script("py_loud", "python", UNKNOWN_VARIANT))
        .await
        .unwrap();

    let out = engine
        .call(
            InstanceId {
                booth_type: "py_loud".into(),
                key: InstanceKey::Named("v".into()),
            },
            "execute",
            json!(null),
        )
        .await
        .unwrap();
    match out {
        Waited::Done(Err(e)) => {
            let text = format!("{e:#}");
            assert!(text.contains("not a variant"), "the error says what failed: {text}");
            assert!(text.contains("danger, muted"), "and lists the set: {text}");
        }
        other => panic!("expected a failed call, got {other:?}"),
    }
}
