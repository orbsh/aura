//! `ctx.resource` over the WIRE (ADR-0049 + effector ADR-0003 §1): the plane MINTS.
//!
//! The in-process face hands over path and bytes together because the venue is its own node. A
//! node is a different machine, so the wire carries the MATERIAL and the node does the moving.
//! That split is exactly where a mistake would be quiet: minting is tenant-scoped, and getting
//! the tenant wrong does not fail — it materialises somebody else's slice. So the cases here are
//! an owned activation, an activation with no account, and a kind nobody granted.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_in_result,
    clippy::panic_in_result_fn
)]

use aura_booth::{InstanceId, InstanceKey};
use aura_config::EngineConfig;
use aura_engine::Engine;
use effector_protocol::HostOp;

fn instance() -> InstanceId {
    InstanceId {
        booth_type: "cart".into(),
        key: InstanceKey::Named("c1".into()),
    }
}

#[tokio::test]
async fn the_plane_mints_material_for_the_turns_own_account() {
    let base = std::env::temp_dir().join(format!("aura-wire-res-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("a dir");

    let engine = Engine::start(&EngineConfig::default())
        .await
        .expect("engine boot");
    engine
        .declare_grant(
            "git",
            aura_realm::resources::Grant {
                desc: "the test's repositories".into(),
                base: base.display().to_string(),
                mode: aura_realm::resources::Mode::ReadOnly,
                secret_name: "res-secret".into(),
            },
            None,
        )
        .await
        .expect("the grant is declared");

    let realm = engine.realm.clone();
    let id = instance();
    {
        let mut r = realm.lock().await;
        r.instance(realm.clone(), &id).await.expect("an instance");
    }

    // Before the entrance claims it, there is no account — and a resource minted "for somebody"
    // would be a grant nobody asked for, so this is a refusal and not a default.
    let ask = HostOp::ResourceMaterial {
        kind: "git".into(),
        verb: "get".into(),
    };
    let err = aura_engine::host_wire::resolve_host_call(&realm, &id, &ask)
        .await
        .expect_err("no account, no material");
    assert!(err.contains("no account"), "{err}");

    {
        let mut r = realm.lock().await;
        assert!(r.claim(&id, "alice"), "the instance is live");
    }

    let material = aura_engine::host_wire::resolve_host_call(&realm, &id, &ask)
        .await
        .expect("the plane mints");
    let minted = material["base"].as_str().expect("a base");
    assert!(
        minted.ends_with("/alice/git"),
        "the slice is the turn's own: {minted}"
    );
    assert_eq!(
        material["mode"], "ro",
        "the mode text is the protocol's (`ro`/`rw`), not a letter"
    );

    // A kind nobody granted is refused BY NAME: the node must hear which mechanism is missing
    // rather than receive an empty base and fail somewhere further along.
    let err = aura_engine::host_wire::resolve_host_call(
        &realm,
        &id,
        &HostOp::ResourceMaterial {
            kind: "object".into(),
            verb: "get".into(),
        },
    )
    .await
    .expect_err("no grant, no material");
    assert!(err.contains("no `object` grant"), "{err}");
}