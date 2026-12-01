//! Phase 4 acceptance: engine=fjall — state is durable across engine
//! restart (the Phase 1 test proved eviction survival; this proves
//! process-restart survival, which is what a real storage engine adds).
//!
//! Requires the `fjall` feature.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

#[cfg(feature = "fjall")]
mod fjall_tests {
    use aura_booth::{BoothType, InstanceId, InstanceKey};
    use aura_config::{Engine as EngineKind, EngineConfig};
    use aura_engine::Engine;

    fn fjall_config(data_dir: &std::path::Path) -> EngineConfig {
        EngineConfig {
            engine: EngineKind::Fjall,
            data_dir: Some(data_dir.to_path_buf()),
            ..Default::default()
        }
    }

    // Counter into the type's declared collection (ADR-0026 §3). Reads go
    // through the `count` handler (the booth's observable output).
    const COUNTER: &str = r#"
(define (schema) (hash "storage" (hash "collections" (hash "counters" (hash "schema"
  (hash "key_len" 8
        "key_fields" (list (hash "name" "id" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
        "layout_version" 1 "hot_width" 8 "payload_header_len" 3
        "hot_fields" (list (hash "name" "count" "ty" "U64" "width" 8 "offset" 0 "tag" 0))
        "cold_fields" (list)
        "slots" (hash "primary" 0 "dynamic" 1 "dict_id" 2 "dict_name" 3 "declared_index_base" 16385 "declared_reduce_base" 20481 "junction_base" 12288)))))))
(define (interface_schema args) (schema))
(define (count args)
  (let* ((cur (ctx.store (hash "collection" "counters" "op" "get_document" "key" (hash "id" 1)))))
    (hash "count" (if (void? cur) 0 (hash-ref cur "count" 0)))))
(define (execute args)
  (let* ((cur (ctx.store (hash "collection" "counters" "op" "get_document" "key" (hash "id" 1))))
         (c (if (void? cur) 0 (hash-ref cur "count"))))
    (ctx.store (hash "collection" "counters" "op" "put_document"
                          "key" (hash "id" 1) "doc" (hash "count" (+ c 1))))
    (hash "count" (+ c 1))))
"#;
    fn counter() -> BoothType {
        BoothType::script("counter", "steel", COUNTER)
    }

    #[test]
    fn boot_error_without_fjall_feature() {
        // engine=fjall without the feature compiled in = boot error, never
        // a silent fallback (PLAN Phase 4 matrix rule). This test runs in
        // the default (feature-less) build only.
        #[cfg(not(feature = "fjall"))]
        {
            let config = EngineConfig {
                engine: EngineKind::Fjall,
                data_dir: None,
                ..Default::default()
            };
            let err = Engine::start(&config).await.unwrap_err();
            assert!(err.to_string().contains("fjall feature"));
        }
    }

    
/// In-process "restart": dropping the previous `Engine` releases the fjall
/// directory ASYNCHRONOUSLY — its timer driver, evictor and consumer tasks finish
/// on their own schedule — so a second `Engine::start` on the same path can meet
/// `FjallError: Locked` for a short window. A real process restart has no such
/// race; a test that stays in one process has to wait for it.
async fn boot_after_drop(cfg: &aura_config::EngineConfig) -> aura_engine::Engine {
    for _ in 0..60 {
        match aura_engine::Engine::start(cfg).await {
            Ok(engine) => return engine,
            Err(e) if e.to_string().contains("Locked") => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            Err(e) => panic!("boot: {e}"),
        }
    }
    panic!("boot: the store was never released");
}

#[cfg(feature = "fjall")]
    #[tokio::test]
    async fn state_survives_engine_restart() {
        let dir = tempfile::tempdir().unwrap();

        // Engine #1: two calls → count = 2, persisted in fjall (WAL).
        {
            let engine = Engine::start(&fjall_config(dir.path())).await.unwrap();
            engine.register(counter()).await.unwrap();
            let target = InstanceId {
                booth_type: "counter".into(),
                key: InstanceKey::Named("k".into()),
            };
            engine
                .invoke(target.clone(), "execute", serde_json::json!(null))
                .await
                .unwrap();
            engine
                .invoke(target, "execute", serde_json::json!(null))
                .await
                .unwrap();
        } // Engine dropped — process-restart semantics.

        // Engine #2: fresh engine over the same data dir; state restored
        // lazily from the store on first touch → count continues at 3.
        let engine = boot_after_drop(&fjall_config(dir.path())).await;
        engine.register(counter()).await.unwrap();
        let out = engine
            .invoke(
                InstanceId {
                    booth_type: "counter".into(),
                    key: InstanceKey::Named("k".into()),
                },
                "execute",
                serde_json::json!(null),
            )
            .await
            .unwrap();
        assert_eq!(out, serde_json::json!({"count": 3}));
    }
}
