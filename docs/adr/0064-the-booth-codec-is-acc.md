# 0064 — The booth frame codec and the declaration envelope are acc

> **Languages:** [English](0064-the-booth-codec-is-acc.md) (primary) · [中文](0064-the-booth-codec-is-acc.zh-CN.md)

**Status:** Accepted (2026-12-26), landed — `crates/realm/src/meta.rs` (`BoothDef.encoding` 1 = acc), `crates/realm/src/dispatch.rs` (`application/acc` attachment), realm/engine manifests. Supersedes ADR-0037 §2's "`json | cbor`" codec declaration and the `application/cbor` BOOTHSET attachment of ADR-0051; induction ADR-0004 owns the codec vocabulary.
**Date:** 2026-12-26

## Context

ADR-0037 §2 made the booth channel's frame codec a per-booth declaration (`json | cbor`) with `aura_booth::Encoding` as a re-export of `induction_protocol::Encoding`, and ADR-0051 made a job's declarations arrive as a `boothset` attachment whose `application/cbor` media decoded with ciborium.

induction retired CBOR for acc in v0.3.0 (induction ADR-0004): `Encoding { Json, Acc }`, `cbor` parsed as a retired alias and never emitted. Effector followed in v0.5.0 (effector ADR-0012). Aura's dependency on `induction_protocol::Encoding` then stopped compiling: the `Cbor` variant is gone.

## Decision

1. **`aura_booth::Encoding` is `{Json, Acc}`** (the induction protocol's enum, re-exported as before). `BoothDef.encoding` stores 0 = json, 1 = acc; `cbor` is the retired serde spelling, parsed as `Acc` and never written. A row persisted with 1 restores as acc (a store that held a cbor-declared script booth re-registers it).
2. **The `boothset` attachment media is `application/acc`**: one unframed acc variant value of `Vec<PersistedBooth>` — the JSON-shaped document through `induction_protocol::encode_acc_value` on the way out and `decode_acc_value` (with `FrameBytes::embed` for any byte cell) on the way in. `application/json` stays the text alternative; any other media is refused by name, as before.
3. **ciborium leaves aura.** `crates/realm/Cargo.toml` replaces it with `induction-protocol` (git, main); `crates/engine/Cargo.toml`'s dev-dependency does the same. The attachment tests encode `PersistedBooth` sets through `encode_acc_value` (`application/acc`).
4. **Nothing else on the envelope changes.** The payload stays an `acc::Value` (effector ADR-0011), the control link stays acc (effector ADR-0010/0012), the declaration wire form stays `PersistedBooth`.

## Consequences

- One binary value format (acc) across induction, effector, aura, gravity, prism, fluxen and okm; ciborium is gone from aura's realm and tests.
- gravity and prism move in the same wave: an old cbor sender's `application/cbor` attachment is refused by name at the door, and gravity's content envelope `{"$cbor": …}` becomes `{"$acc": …}` decoded by prism through the same protocol helper.
- The persisted `BoothDef.encoding` tag keeps its width; only its 1 value changed meaning (cbor → acc), noted here rather than versioned.
