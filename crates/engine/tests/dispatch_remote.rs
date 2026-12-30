//! A job's op against a mount that lives on a NODE, not in this process.
//!
//! The two paths a booth's `ctx.dispatch` can take are the same op list, and the venue smoke is
//! the only place they have been compared — where the job path stopped on a call the node never
//! answered. What this file pins is the part of that outage aura owns: a job's realm is minted
//! fresh, seeded with the declarations the CALLING realm already has, and an op that names a
//! `Body::Remote` type must still reach the node and come back with the node's value.
//!
//! It is deliberately the same shape the smoke produces (`type/key` executor, `execute` entry,
//! the program as an argument, a one-shot host node), because the question the smoke raised is
//! whether the job's realm can address a mount at all.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use aura_booth::{Body, BoothType};
use aura_engine::{effectors, Engine};
use effector_protocol::Job;
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Duration;

#[tokio::test]
async fn a_jobs_op_reaches_a_remote_mount_and_its_value_comes_back() {
    // The runner convention: the handler is handed the whole call argument map, so the op's own
    // parameters are one level in (`args.args`) and the program itself is `args.code`.
    const SRC: &str =
        r#"(define (execute args) (hash "seen" (hash-ref (hash-ref args "args") "x")))"#;
    let http_port = serve_code_source(SRC);
    let engine = Engine::start(&aura_config::EngineConfig {
        code_base_url: Some(format!("http://127.0.0.1:{http_port}")),
        ..Default::default()
    })
    .await
    .expect("engine boot");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(effectors::serve_effectors_listener(
        engine.realm.clone(),
        listener,
    ));

    // The mount, declared where a venue declares it: in the realm the dispatcher speaks from.
    engine
        .register(BoothType {
            name: "remote-mount".into(),
            body: Body::Remote {
                encoding: aura_booth::Encoding::Json,
                node_alias: "test-node".into(),
                language: "steel".into(),
                source: SRC.into(),
                requires: Some(aura_booth::Requires::Host),
            },
            idle_ttl: Some(Duration::from_secs(60)),
            max_exec: None,
            hooks: BTreeMap::new(),
            receives: vec![],
            concurrency: aura_booth::Concurrency::Queued,
            emits: Vec::new(),
            dispatches: Vec::new(),
        })
        .await
        .unwrap();

    std::env::set_var("PROBE_E2E_CREDENTIAL", "tok");
    let effector = tokio::spawn(effector_runtime::remote::run(effector_config_shim(port)));
    for _ in 0..50 {
        if engine.realm_set.pool().contains("test-node") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        engine.realm_set.pool().contains("test-node"),
        "the node must have dialled in before a job can address it"
    );

    // One op, in the wire shape gravity builds it: the program rides `args.code`, the mount is
    // the executor, and the entry is the convention every runner serves.
    let job: Job = serde_json::from_value(json!({
        "id": "job-remote-1",
        "booth": "gravity/turn-1",
        "ops": [{
            "call": {
                "call_id": "step-0",
                "executor": "remote-mount/k1",
                "entry": "execute",
                "language": "steel",
                "args": { "code": SRC, "args": { "x": 7 } },
                "code": { "url": "", "sha256": "" }
            }
        }]
    }))
    .expect("the job is a valid envelope");

    // Through the DOOR, which is the path a booth takes and the only one that seeds a job's
    // realm from the realm its caller lives in (ADR-0056 §A0). Entering one layer down, at
    // `Dispatch::run`, hands the declarations over by hand and would prove nothing about
    // whether a venue's mount is visible to a job at all.
    let door = {
        let realm = engine.realm.lock().await;
        realm.door.clone().expect("the venue's realm has a door")
    };
    let out = tokio::task::spawn_blocking(move || door.run(&job))
        .await
        .expect("the blocking door returns")
        .expect("a job whose op names a declared mount is not refused");

    let op = out.ops.first().expect("the outcome lists the op");
    match &op.result {
        aura_realm::dispatch::OpResult::Done { value } => {
            assert_eq!(value, &json!({"seen": 7}), "the node's value came home");
        }
        other => panic!("the op did not run: {other:?}"),
    }
    effector.abort();
}

/// Serve `src` bytes at any path over plain HTTP for as many requests as the test makes (the
/// node fetches by hash; a per-test source is the simplest stand-in for the /code export).
fn serve_code_source(src: &str) -> u16 {
    use std::io::{Read as _, Write as _};
    let bytes = src.as_bytes().to_vec();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = bytes.clone();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    port
}

fn effector_config_shim(port: u16) -> effector_config::EffectorConfig {
    effector_config::EffectorConfig {
        class: effector_config::Class::Host,
        control_plane_url: format!("ws://127.0.0.1:{port}"),
        token: "test-token".into(),
        capabilities: effector_config::CapabilitySurface {
            node_alias: "test-node".into(),
            carriers: vec!["steel".into()],
            machine: Some("box-a".into()),
        },
        lease: Default::default(),
    }
}
