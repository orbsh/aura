//! ADR-0061 §2/§4 acceptance: a booth names its screens with bare paths; ONE transient address in
//! the venue's namespace reaches the table, and the page's answer is a frame addressed to the
//! screen that asked.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aura_booth::{Body, BoothType, Concurrency, Delivery, ReceiveDecl, RouteResolution};
use aura_engine::Engine;
use aura_realm::Realm;
use serde_json::json;

const SCRIPT: &str = r#"
@page("/chat")
def chat(where):
    return [set("counter.count", text(where.get("path")))]
"#;

fn sink(event: &str, seen: Arc<Mutex<Vec<serde_json::Value>>>) -> BoothType {
    BoothType {
        name: format!("sink_{}", event.replace(':', "_")),
        body: Body::Rust(Arc::new(move |_ctx, args| {
            let seen = seen.clone();
            Box::pin(async move {
                seen.lock().unwrap().push(args);
                Ok(json!(null))
            })
        })),
        idle_ttl: None,
        max_exec: None,
        hooks: BTreeMap::new(),
        receives: vec![ReceiveDecl {
            event: event.into(),
            entry: None,
            resolution: RouteResolution::Field("device".into()),
            wildcard: false,
            auth: false,
            delivery: Delivery::Durable,
            priority: 0,
        }],
        concurrency: Concurrency::Queued,
        emits: Vec::new(),
        dispatches: Vec::new(),
    }
}

async fn settle(seen: &Arc<Mutex<Vec<serde_json::Value>>>, want: usize) {
    for _ in 0..100 {
        if seen.lock().unwrap().len() >= want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the page never answered: {:?}", seen.lock().unwrap());
}

fn config() -> aura_config::EngineConfig {
    aura_config::EngineConfig {
        venue: Some(json!({"ui": "ui:"})),
        ..Default::default()
    }
}

#[cfg(feature = "python")]
#[tokio::test]
async fn a_location_lands_on_the_page_and_its_answer_is_addressed_back() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_pages", "python", SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/chat", "query": "?x=1"}}),
    )
    .await
    .unwrap();
    settle(&seen, 1).await;

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the page answered more than once: {seen:?}");
    let answer = &seen[0];
    assert_eq!(
        answer["device"], "d1",
        "the answer goes to the screen that asked"
    );
    let frames = answer["data"].as_array().expect("an action list");
    assert_eq!(frames[0]["action"], "set");
    assert_eq!(frames[0]["slot"], "counter.count");
    assert_eq!(frames[0]["data"]["slot"]["value"]["default"], "/chat");
}

const SIGNAL_SCRIPT: &str = r#"
count = signal(0)
count.at("counter.count", lambda v: text(str(v)))

@page("/chat")
def chat(where):
    return [set("chat.title", text("hi"))]

@on("ui:click", key="device")
def clicked(args):
    count.value += 1
"#;

#[cfg(feature = "python")]
#[tokio::test]
async fn a_signal_draws_on_open_and_again_when_it_changes() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_sig", "python", SIGNAL_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/chat"}}),
    )
    .await
    .unwrap();
    settle(&seen, 1).await;
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0]["device"], "d1");
        let frames = seen[0]["data"].as_array().expect("an action list");
        assert!(
            frames.iter().any(|f| f["slot"] == "chat.title"),
            "the page's own op rides the same frame: {frames:?}"
        );
        assert!(
            frames
                .iter()
                .any(|f| f["slot"] == "counter.count" && f["data"]["slot"]["value"]["default"] == "0"),
            "the bound signal draws on open: {frames:?}"
        );
    }

    Realm::emit(
        &engine.realm,
        None,
        "ui:click",
        json!({"device": "d1", "data": {}}),
    )
    .await
    .unwrap();
    settle(&seen, 2).await;
    {
        let seen = seen.lock().unwrap();
        let frames = seen[1]["data"].as_array().expect("an action list");
        assert_eq!(
            frames.len(),
            1,
            "a change redraws only what changed: {frames:?}"
        );
        assert_eq!(frames[0]["slot"], "counter.count");
        assert_eq!(frames[0]["data"]["slot"]["value"]["default"], "1");
    }
}

const LANDING_SCRIPT: &str = r#"
@page("/list")
def listing(where):
    name = land(lambda value: [set("list.echo", text(str(value)))])
    return [set("list.n", text(name))]
"#;

#[cfg(feature = "python")]
#[tokio::test]
async fn a_landing_answers_one_screen_and_a_turn_ends_it() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_land", "python", LANDING_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    // The page draws a control whose sink is the landing's bare name.
    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/list"}}),
    )
    .await
    .unwrap();
    settle(&seen, 1).await;
    {
        let seen = seen.lock().unwrap();
        let frames = seen[0]["data"].as_array().expect("an action list");
        assert!(
            frames
                .iter()
                .any(|f| f["slot"] == "list.n" && f["data"]["slot"]["value"]["default"] == "land:1"),
            "the page drew the landing's name: {frames:?}"
        );
    }

    // The click names it; the venue prefixes it; the closure answers its own screen.
    Realm::emit(
        &engine.realm,
        None,
        "ui:land:1",
        json!({"name": "ui:land:1", "device": "d1", "data": "x"}),
    )
    .await
    .unwrap();
    settle(&seen, 2).await;
    {
        let seen = seen.lock().unwrap();
        let frames = seen[1]["data"].as_array().expect("an action list");
        assert_eq!(frames[0]["slot"], "list.echo");
        assert_eq!(frames[0]["data"]["slot"]["value"]["default"], "x");
    }

    // A turn re-draws the page: the old landing is gone, the new one is live.
    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/list"}}),
    )
    .await
    .unwrap();
    settle(&seen, 3).await;
    Realm::emit(
        &engine.realm,
        None,
        "ui:land:1",
        json!({"name": "ui:land:1", "device": "d1", "data": "stale"}),
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        seen.lock().unwrap().len(),
        3,
        "a landing from the previous turn must not answer: {:?}",
        seen.lock().unwrap()
    );
    Realm::emit(
        &engine.realm,
        None,
        "ui:land:2",
        json!({"name": "ui:land:2", "device": "d1", "data": "fresh"}),
    )
    .await
    .unwrap();
    settle(&seen, 4).await;
    let seen = seen.lock().unwrap();
    assert_eq!(seen[3]["data"][0]["data"]["slot"]["value"]["default"], "fresh");
}

#[cfg(feature = "python")]
#[tokio::test]
async fn a_path_the_booth_did_not_register_answers_nothing() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_pages", "python", SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/nowhere"}}),
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "an unknown path must answer nothing: {:?}",
        seen.lock().unwrap()
    );
}
const ISLAND_SCRIPT: &str = r#"
pool = []

@island
def card(scope, props):
    count = signal(0)
    pool.append(count)
    count.at(scope / "count", lambda value: text(str(value)))
    return frame(text(props["title"]))

@page("/islands")
def listing(where):
    return [create(frame(mount(card, key="row-1", props={"title": "one"})))]

@on("ui:click", key="device")
def clicked(args):
    i = (args or {}).get("data")
    if isinstance(i, int) and 0 <= i < len(pool):
        pool[i].value = pool[i].value + 1
"#;

/// ADR-0059 §4: the island owns the slot prefix (page path + key), and a page turn disposes the
/// instances the previous drawing mounted — a disposed instance must not draw into a slot nobody
/// owns any more.
#[cfg(feature = "python")]
#[tokio::test]
async fn an_island_owns_its_slots_and_a_turn_ends_them() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_islands", "python", ISLAND_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    let location = |path: &str| {
        json!({"device": "d1", "data": {"path": path}})
    };
    Realm::emit(&engine.realm, None, "ui:location", location("/islands"))
        .await
        .unwrap();
    settle(&seen, 1).await;
    {
        let seen = seen.lock().unwrap();
        let frames = seen[0]["data"].as_array().expect("an action list");
        let drawn = frames
            .iter()
            .find(|f| f["slot"] == "__islands__.islands.row-1.count")
            .unwrap_or_else(|| panic!("the island's slot is namespaced: {frames:?}"));
        assert_eq!(drawn["data"]["slot"]["value"]["default"], "0");
    }

    // A second turn mounts a new instance; the first one is disposed with the drawing.
    Realm::emit(&engine.realm, None, "ui:location", location("/islands"))
        .await
        .unwrap();
    settle(&seen, 2).await;

    // The disposed signal no longer draws…
    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1", "data": 0}))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "a disposed island must not draw: {:?}",
        seen.lock().unwrap()
    );

    // …and the live one does, into the same namespaced slot.
    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1", "data": 1}))
        .await
        .unwrap();
    settle(&seen, 3).await;
    let seen = seen.lock().unwrap();
    assert_eq!(seen[2]["data"][0]["slot"], "__islands__.islands.row-1.count");
    assert_eq!(seen[2]["data"][0]["data"]["slot"]["value"]["default"], "1");
}

const PATCH_SCRIPT: &str = r#"
label = signal("a")

@page("/patch")
def patched(where):
    return [create(frame(text(label)))]

@on("ui:click", key="device")
def bump(args):
    label.value = "b"
"#;

/// Fine-grained update (the frame lowering's first half): a value node built from a signal is
/// addressed by JSON Pointer when the drawing is compiled, so a change rewrites THAT field — the
/// subtree is not resent, and the renderer keeps the nodes it already has.
#[cfg(feature = "python")]
#[tokio::test]
async fn a_signal_in_a_drawn_field_patches_that_field_alone() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_patch", "python", PATCH_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/patch"}}),
    )
    .await
    .unwrap();
    settle(&seen, 1).await;
    {
        let seen = seen.lock().unwrap();
        let ops = seen[0]["data"].as_array().expect("an action list");
        assert_eq!(ops[0]["action"], "create");
        assert_eq!(ops[0]["data"]["children"][0]["slot"]["value"]["default"], "a");
    }

    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    settle(&seen, 2).await;
    let seen = seen.lock().unwrap();
    let ops = seen[1]["data"].as_array().expect("an action list");
    assert_eq!(ops.len(), 1, "one field, one op: {ops:?}");
    assert_eq!(ops[0]["action"], "patch");
    assert_eq!(ops[0]["slot"], "");
    assert_eq!(ops[0]["path"], "/children/0/slot/value/default");
    assert_eq!(ops[0]["op"], "replace");
    assert_eq!(ops[0]["value"], "b");
}

const ROWS_SCRIPT: &str = r#"
rows = signal([{"id": "a", "label": "one"}, {"id": "b", "label": "two"}])
step = signal(0)

@page("/rows")
def listing(where):
    return [create(frame(tiles(rows=rows, view=lambda row: entry(text(row["label"]), id=row["id"]))))]

@on("ui:click", key="device")
def swap(args):
    step.value += 1
    if step.value == 1:
        rows.value = [{"id": "b", "label": "two"}, {"id": "c", "label": "three"}]
    else:
        rows.value = [{"id": "c", "label": "three"}, {"id": "b", "label": "two"}]
"#;

/// Structural lowering (the frame lowering's second half), first shape: rows enter and leave by
/// keyed ops — `append` names the node, `remove` names the id — so a row that stayed is the node
/// the renderer already drew, and only the rows that changed travel.
#[cfg(feature = "python")]
#[tokio::test]
async fn rows_enter_and_leave_by_keyed_ops() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_rows", "python", ROWS_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/rows"}}),
    )
    .await
    .unwrap();
    settle(&seen, 1).await;
    let slot;
    {
        let seen = seen.lock().unwrap();
        let ops = seen[0]["data"].as_array().expect("an action list");
        assert_eq!(ops.len(), 3, "two rows then the tree: {ops:?}");
        assert_eq!(ops[0]["action"], "append");
        assert_eq!(ops[0]["data"]["id"], "a");
        assert_eq!(ops[1]["action"], "append");
        assert_eq!(ops[1]["data"]["id"], "b");
        assert_eq!(ops[2]["action"], "create");
        slot = ops[2]["data"]["children"][0]["slot"]["value"]["name"]
            .as_str()
            .expect("the tiles reads a list slot")
            .to_string();
        assert_eq!(ops[0]["slot"], slot, "the rows went into the slot the tree reads");
    }

    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    settle(&seen, 2).await;
    let seen = seen.lock().unwrap();
    let ops = seen[1]["data"].as_array().expect("an action list");
    assert_eq!(ops.len(), 2, "one row left, one arrived: {ops:?}");
    assert_eq!(ops[0]["action"], "remove");
    assert_eq!(ops[0]["id"], "a");
    assert_eq!(ops[0]["slot"], slot);
    assert_eq!(ops[1]["action"], "append");
    assert_eq!(ops[1]["data"]["id"], "c");
    assert_eq!(ops[1]["slot"], slot);
}

/// A turn ends the previous drawing, its slots included: the slot it appended into is read by a
/// tree that is gone, so the NAME leaves the renderer's table (fluxen ADR 0058) — rows went with
/// the tree, but the entry would otherwise stay for the whole session.
#[cfg(feature = "python")]
#[tokio::test]
async fn a_turn_drops_the_previous_drawings_slots() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_rows2", "python", ROWS_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    let go = |path: &'static str| {
        let realm = engine.realm.clone();
        async move {
            Realm::emit(
                &realm,
                None,
                "ui:location",
                json!({"device": "d1", "data": {"path": path}}),
            )
            .await
            .unwrap();
        }
    };
    go("/rows").await;
    settle(&seen, 1).await;
    let first = {
        let seen = seen.lock().unwrap();
        let ops = seen[0]["data"].as_array().expect("an action list");
        (
            ops[0]["slot"].as_str().expect("the list slot").to_string(),
            ops[0]["data"]["id"].as_str().unwrap().to_string(),
        )
    };

    go("/rows").await;
    settle(&seen, 2).await;
    let seen = seen.lock().unwrap();
    let ops = seen[1]["data"].as_array().expect("an action list");
    assert_eq!(ops[0]["action"], "drop");
    assert_eq!(ops[0]["slot"], first.0, "the slot it named leaves the table");
    assert_eq!(ops[0]["kind"], "list");
    assert_eq!(ops[1]["action"], "append", "then the new drawing fills its own: {ops:?}");
    let second = ops[1]["slot"].as_str().unwrap();
    assert_ne!(second, first.0, "a drawing takes a name nothing else used");
    assert_eq!(ops[3]["action"], "create");
    assert_eq!(ops[3]["data"]["children"][0]["slot"]["value"]["name"], second);
    assert_eq!(first.1, "a");
}

/// The same rule for the LOCAL plane: a `scope: local` channel builds a signal in the renderer's
/// `vals` table, and nothing else ever names it again — so the drawing that asked gives the name
/// back when the next turn replaces it (fluxen ADR 0058, aura ADR-0061 §lowering).
const VALS_SCRIPT: &str = r#"
@page("/card")
def card(where):
    return [create(frame(text("held"),
                         slot={"value": {"name": "card.state", "scope": "local"}}))]
"#;

#[cfg(feature = "python")]
#[tokio::test]
async fn a_turn_drops_the_local_names_the_drawing_asked_for() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_vals", "python", VALS_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    let go = || {
        let realm = engine.realm.clone();
        async move {
            Realm::emit(
                &realm,
                None,
                "ui:location",
                json!({"device": "d1", "data": {"path": "/card"}}),
            )
            .await
            .unwrap();
        }
    };
    go().await;
    settle(&seen, 1).await;
    // The first drawing asks for the name and names it in the tree it sends.
    {
        let seen = seen.lock().unwrap();
        let ops = seen[0]["data"].as_array().expect("an action list");
        assert!(
            ops.iter().all(|op| op["kind"] != json!("value")),
            "nothing was retired on the first turn: {ops:?}"
        );
        let tree = ops
            .iter()
            .find(|op| op["action"] == "create")
            .expect("the drawing creates its layout");
        assert_eq!(tree["data"]["slot"]["value"]["scope"], json!("local"));
        assert_eq!(tree["data"]["slot"]["value"]["name"], json!("card.state"));
    }

    go().await;
    settle(&seen, 2).await;
    let seen = seen.lock().unwrap();
    let ops = seen[1]["data"].as_array().expect("an action list");
    assert_eq!(ops[0]["action"], "drop", "the previous drawing's name leaves: {ops:?}");
    assert_eq!(ops[0]["kind"], "value");
    assert_eq!(ops[0]["slot"], "card.state");
}

/// A turn replaces the drawing, so it ends what THAT DRAWING wrote: the slots the page's own `set`
/// ops named leave the renderer's table. A module-level `at` binding is the session's, not the
/// drawing's — it is kept and repainted once, however many navigations went by.
#[cfg(feature = "python")]
#[tokio::test]
async fn a_turn_retires_the_slots_the_drawing_wrote() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_sig2", "python", SIGNAL_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    let go = || {
        let realm = engine.realm.clone();
        async move {
            Realm::emit(
                &realm,
                None,
                "ui:location",
                json!({"device": "d1", "data": {"path": "/chat"}}),
            )
            .await
            .unwrap();
        }
    };
    go().await;
    settle(&seen, 1).await;
    go().await;
    settle(&seen, 2).await;

    let seen = seen.lock().unwrap();
    let ops = seen[1]["data"].as_array().expect("an action list");
    let dropped: Vec<&str> = ops
        .iter()
        .filter(|op| op["action"] == "drop")
        .map(|op| {
            assert_eq!(op["kind"], "data", "these are data slots: {op:?}");
            op["slot"].as_str().unwrap_or_default()
        })
        .collect();
    assert!(
        dropped.contains(&"chat.title"),
        "the slot the page wrote leaves with its drawing: {ops:?}"
    );
    assert!(
        !dropped.contains(&"counter.count"),
        "a module-level binding is the session's, so its slot stays: {ops:?}"
    );
    let repainted = ops
        .iter()
        .filter(|op| op["action"] == "set" && op["slot"] == "counter.count")
        .count();
    assert_eq!(
        repainted, 1,
        "the new drawing paints its binding once, not once per navigation: {ops:?}"
    );
}

/// A reorder is a `move`, not a re-send: the row is lifted out of the list and put back at its new
/// place, so the renderer reuses the node — its focus and scroll come along. A negative position
/// counts inward from the head, and the count is taken with the row already lifted out.
#[cfg(feature = "python")]
#[tokio::test]
async fn a_reorder_compiles_to_one_move() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_rows3", "python", ROWS_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/rows"}}),
    )
    .await
    .unwrap();
    settle(&seen, 1).await;
    // [a, b] → [b, c]: one leaves, one arrives.
    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    settle(&seen, 2).await;
    // [b, c] → [c, b]: nothing enters or leaves, so the only op is the move.
    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    settle(&seen, 3).await;

    let seen = seen.lock().unwrap();
    let ops = seen[2]["data"].as_array().expect("an action list");
    assert_eq!(ops.len(), 1, "a reorder is one move: {ops:?}");
    assert_eq!(ops[0]["action"], "move");
    assert_eq!(ops[0]["id"], "c");
    assert_eq!(ops[0]["position"], -1, "the head, counted from the head");
}

const REGION_SCRIPT: &str = r#"
show = signal(True)

@page("/region")
def one(where):
    return [create(frame(when(show, text("yes"), otherwise=text("no"))))]

@on("ui:click", key="device")
def flip(args):
    show.value = not show.value
"#;

/// A conditional is a region (the replace unit chosen when the page is written): both branches are
/// built up front, the slot is filled with the chosen one before the tree that reads it, and a swap
/// is one `set` of that slot — no re-derived tree, no comparison.
#[cfg(feature = "python")]
#[tokio::test]
async fn a_conditional_swaps_one_slot() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_region", "python", REGION_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    Realm::emit(
        &engine.realm,
        None,
        "ui:location",
        json!({"device": "d1", "data": {"path": "/region"}}),
    )
    .await
    .unwrap();
    settle(&seen, 1).await;
    let slot;
    {
        let seen = seen.lock().unwrap();
        let ops = seen[0]["data"].as_array().expect("an action list");
        assert_eq!(ops[0]["action"], "set", "the chosen branch is in its slot first: {ops:?}");
        slot = ops[0]["slot"].as_str().expect("a named region slot").to_string();
        assert_eq!(ops[0]["data"]["slot"]["value"]["default"], "yes");
        assert_eq!(ops[1]["action"], "create");
        assert_eq!(ops[1]["data"]["children"][0]["slot"]["value"]["name"], slot);
    }

    Realm::emit(&engine.realm, None, "ui:click", json!({"device": "d1"}))
        .await
        .unwrap();
    settle(&seen, 2).await;
    let seen = seen.lock().unwrap();
    let ops = seen[1]["data"].as_array().expect("an action list");
    assert_eq!(ops.len(), 1, "a swap is one op: {ops:?}");
    assert_eq!(ops[0]["action"], "set");
    assert_eq!(ops[0]["slot"], slot, "the same region, the other branch");
    assert_eq!(ops[0]["data"]["slot"]["value"]["default"], "no");
}

const OWNED_SCRIPT: &str = r#"
show = signal(True)
rows = signal([{"id": "a", "label": "one"}, {"id": "b", "label": "two"}])

@island
def panel(scope, props):
    return frame(
        when(show, text("yes"), otherwise=text("no")),
        tiles(rows=rows, view=lambda row: entry(text(row["label"]), id=row["id"])),
    )

@page("/area")
def area(where):
    return [create(frame(mount(panel, key="k", props={})))]

@page("/elsewhere")
def elsewhere(where):
    return [create(frame(text("moved on")))]
"#;

/// An island owns everything drawn under it, not just the slots it named itself: a conditional's
/// region and a list's slot hang off the instance's prefix, so the ops name them that way — and a
/// turn drops them the same way it drops the rest of that drawing.
#[cfg(feature = "python")]
#[tokio::test]
async fn an_island_owns_the_region_and_the_list_it_draws() {
    let engine = Engine::start(&config()).await.unwrap();
    engine
        .register(BoothType::script("py_owned", "python", OWNED_SCRIPT))
        .await
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    engine.register(sink("ui:view", seen.clone())).await.unwrap();

    let go = |path: &'static str| {
        let realm = engine.realm.clone();
        async move {
            Realm::emit(
                &realm,
                None,
                "ui:location",
                json!({"device": "d1", "data": {"path": path}}),
            )
            .await
            .unwrap();
        }
    };
    go("/area").await;
    settle(&seen, 1).await;
    let (region, list) = {
        let seen = seen.lock().unwrap();
        let ops = seen[0]["data"].as_array().expect("an action list");
        let region = ops
            .iter()
            .find(|op| op["action"] == "set")
            .and_then(|op| op["slot"].as_str())
            .unwrap_or_else(|| panic!("a region set: {ops:?}"))
            .to_string();
        let list = ops
            .iter()
            .find(|op| op["action"] == "append")
            .and_then(|op| op["slot"].as_str())
            .unwrap_or_else(|| panic!("a list append: {ops:?}"))
            .to_string();
        (region, list)
    };
    let prefix = "__islands__.area.k.";
    assert!(region.starts_with(prefix), "the region hangs off the instance: {region}");
    assert!(list.starts_with(prefix), "so does the list: {list}");

    go("/elsewhere").await;
    settle(&seen, 2).await;
    let seen = seen.lock().unwrap();
    let ops = seen[1]["data"].as_array().expect("an action list");
    let dropped: Vec<&str> = ops
        .iter()
        .filter(|op| op["action"] == "drop")
        .filter_map(|op| op["slot"].as_str())
        .collect();
    assert!(
        dropped.contains(&region.as_str()) && dropped.contains(&list.as_str()),
        "the turn drops both, by the name the instance gave them: {ops:?}"
    );
}
