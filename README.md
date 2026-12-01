# Aura

State-in-one distributed Actor engine. Design: [aura-architecture.md](https://github.com/orbsh/wiki/blob/main/aura-architecture.md) (wiki).

Compute-storage-unified modern distributed Actor engine: no SQL, no external cache lock, no multi-DB sync. State managed by Actors automatically — modify context in memory, the Rust runtime handles concurrency; the state stays on its home node (federation ruling, ADR-0013 — nothing replicates).

- Single binary, zero runtime dependencies (no Docker, no etcd, no database)
- Rust shell + Steel/Python embedded carriers, induction/Exec out-of-process — all imported from the effector runtime (one carrier set serves embedded booths and the remote effector)
- Definitions and engine metadata per-node (single okm instance, ADR-0025; control-plane single-writer, no consensus); booth state in type-scoped okm collections (ADR-0026) on Fjall (local); the SlateDB option is a settled CONFIG shape whose adapter has not landed (PLAN, Phase 4) — keyspace map: [docs/design/event-flow.md §7](docs/design/event-flow.md)
- Single-node start; federation via well-known protocol authentication, user data stays on its home node

Agent components on top: Gravity (turn executor, Actor type), Effector (execution base / remote effector), Prism (entry: WS gateway + CLI over WS).

## Running tests

The test suite is feature-gated: script carriers (steel/python) and
storage engines (fjall) compile in via Cargo features — the `nushell` feature
retired with the PTY carrier, `wasmtime` with the wasm channel (nu booths ride
`induction`, as do compiled-language guests). A bare `cargo test`
compiles NO carriers — script-booth tests fail with `language not
resident-carried by this effector build`. Run the default combo:

```sh
cargo test -p aura-engine -p aura-realm --features steel,python,fjall
```

Single acceptance file (pass the same feature combo):

```sh
cargo test -p aura-engine --test timer_reclaim --features steel,python,fjall
```

Note: full compile with all features takes several minutes; `cargo check --all-features --workspace` is the fast loop.
