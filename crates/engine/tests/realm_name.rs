#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]
//! The realm an engine works against is the CONFIG's (ADR-0028 §1: a
//! deployment names it), and the default is `main`. Until this test, the field
//! had no reader: every boot opened `MAIN_REALM` whatever the config said.

use aura_booth::BoothType;
use aura_engine::Engine;

#[tokio::test]
async fn the_engine_opens_the_realm_the_config_names() {
    let engine = Engine::start(&aura_config::EngineConfig {
        realm: "tenant-a".into(),
        ..Default::default()
    })
    .await
    .expect("boot");

    // A second, independently named realm proves the boot realm was NOT `main`:
    // if the field were ignored, this would hit the same realm and `live` would
    // hold one entry instead of two.
    engine
        .register_in(
            "main",
            BoothType::script("echo", "steel", "(define (execute args) args)"),
        )
        .await
        .expect("register in main");

    let live = engine.realm_set.live().await.expect("live");
    assert_eq!(
        live.len(),
        2,
        "boot opened `tenant-a` and `main` is a different realm: {live:?}"
    );
}