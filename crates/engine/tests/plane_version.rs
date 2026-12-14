//! The plane-version gate (ADR-0040 Update, PLAN A3): a store written by an
//! older layout must fail the boot LOUDLY — the renumbering placed the new
//! meta band (30-32) on the old event plane's numbers, so an old store's rows
//! decode as the new tables (the silent-decode failure mode the number-reuse
//! discipline exists to prevent). Locks: fresh store seeds the marker; a
//! matching marker boots; a stale marker is a boot error naming the version
//! and the wipe.
#![cfg(feature = "fjall")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

#[tokio::test]
#[cfg(feature = "fjall")]
async fn fresh_store_seeds_the_marker_and_boots() {
    let dir = tempfile::tempdir().unwrap();
    let config = aura_config::EngineConfig {
        engine: aura_config::Engine::Fjall,
        data_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    // First boot: seeds the marker, completes, and is STOPPED before the second boot. A dropped
    // engine stops nothing (its realm tasks hold the store, and fjall is one writer per path), so
    // the restart this test exists to prove is impossible without `Engine::stop`.
    let first = aura_engine::Engine::start(&config).await.unwrap();
    first.stop().await;
    // Second boot: marker matches, boots again (the durable path).
    let second = boot_when_free(&config).await;
    second.stop().await;
}

#[tokio::test]
#[cfg(feature = "fjall")]
async fn stale_marker_is_a_boot_error_with_the_wipe_instruction() {
    let dir = tempfile::tempdir().unwrap();
    let config = aura_config::EngineConfig {
        engine: aura_config::Engine::Fjall,
        data_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    };
    // The engine holds the store while it runs; stopped first, so the marker can be rewritten by
    // this process and the next boot is the one that has to notice.
    let engine = aura_engine::Engine::start(&config).await.unwrap();
    engine.stop().await;
    // Simulate an older-layout store: rewind the marker.
    {
        let db = open_when_free(dir.path()).await;
        let store = okm_core::FjallStore::from_db(db, "aura_mq").unwrap();
        use okm_core::storage::VirtualStorage;
        store
            .put(
                aura_realm::meta::PLANE_VERSION_KEY.to_vec(),
                2026_10_02u32.to_be_bytes().to_vec(),
            )
            .unwrap();
    }
    let msg = match try_boot(&config).await {
        Err(e) => format!("{e:#}"),
        Ok(_) => panic!("stale marker must fail the boot"),
    };
    assert!(msg.contains("layout mismatch"), "{msg}");
    assert!(msg.contains("plane version 20261002"), "{msg}");
    assert!(msg.contains("WIPE"), "{msg}");
}

/// A store's file lock is released on fjall's own flush thread, not in the drop that asked for it,
/// so a reopen right after `stop` can still answer `Locked`. Waiting out that hand-off is the
/// caller's job — this is the wait, bounded so a real leak fails instead of hanging.
async fn try_boot(config: &aura_config::EngineConfig) -> anyhow::Result<aura_engine::Engine> {
    for _ in 0..80 {
        match aura_engine::Engine::start(config).await {
            Err(e) if format!("{e:#}").contains("Locked") => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            other => return other,
        }
    }
    aura_engine::Engine::start(config).await
}

async fn boot_when_free(config: &aura_config::EngineConfig) -> aura_engine::Engine {
    try_boot(config).await.expect("the store must be free once the engine stopped")
}

async fn open_when_free(path: &std::path::Path) -> fjall::Database {
    for _ in 0..80 {
        match fjall::Database::create_or_recover(fjall::Config::new(path)) {
            Ok(db) => return db,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
        }
    }
    fjall::Database::create_or_recover(fjall::Config::new(path)).expect("the store must be free")
}
