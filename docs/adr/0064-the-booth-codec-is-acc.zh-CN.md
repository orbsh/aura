# 0064 —— 摊位帧 codec 与声明信封都是 acc

> **Languages:** [English](0064-the-booth-codec-is-acc.md) (primary) · [中文](0064-the-booth-codec-is-acc.zh-CN.md)

**状态：** Accepted（2026-12-26），已落地 —— `crates/realm/src/meta.rs`（`BoothDef.encoding` 1 = acc）、`crates/realm/src/dispatch.rs`（`application/acc` 附件）、realm/engine manifest。取代 ADR-0037 §2 的"`json | cbor`" codec 声明与 ADR-0051 的 `application/cbor` BOOTHSET 附件；codec 词汇归 induction ADR-0004。
**Date:** 2026-12-26

## Context

ADR-0037 §2 把摊位通道的帧 codec 定为按摊位的声明（`json | cbor`），`aura_booth::Encoding` 重导出 `induction_protocol::Encoding`；ADR-0051 让 job 的声明随 `boothset` 附件到达，其 `application/cbor` media 用 ciborium 解码。

induction 在 v0.3.0 用 acc 退役了 CBOR（induction ADR-0004）：`Encoding { Json, Acc }`，`cbor` 作为退役拼写被解析、永不写出。effector 在 v0.5.0 跟进（effector ADR-0012）。aura 对 `induction_protocol::Encoding` 的依赖随即无法编译：`Cbor` 变体不存在了。

## Decision

1. **`aura_booth::Encoding` 是 `{Json, Acc}`**（induction protocol 的枚举，照旧重导出）。`BoothDef.encoding` 存 0 = json，1 = acc；`cbor` 是退役的 serde 拼写，解析为 `Acc`、永不写出。持久化为 1 的行恢复为 acc（存着 cbor 声明脚本摊位的 store 需重新注册）。
2. **`boothset` 附件的 media 是 `application/acc`**：`Vec<PersistedBooth>` 的一个无帧头 acc variant 值——写出走 `induction_protocol::encode_acc_value`，读入走 `decode_acc_value`（字节格由 `FrameBytes::embed` 放回）。`application/json` 保留为文本替代；其他 media 照旧按名拒绝。
3. **ciborium 离开 aura。** `crates/realm/Cargo.toml` 用 `induction-protocol`（git, main）替换它；`crates/engine/Cargo.toml` 的 dev 依赖同样替换。附件测试经 `encode_acc_value` 编 `PersistedBooth` 集合（`application/acc`）。
4. **信封其余部分不变。** payload 仍是 `acc::Value`（effector ADR-0011），控制链路仍是 acc（effector ADR-0010/0012），声明线上形态仍是 `PersistedBooth`。

## Consequences

- induction、effector、aura、gravity、prism、fluxen、okm 共用一种二进制值格式（acc）；ciborium 从 aura 的 realm 与测试中移除。
- gravity 与 prism 同批推进：旧 cbor 发送方的 `application/cbor` 附件在门处按名拒绝；gravity 的内容信封 `{"$cbor": …}` 变为 `{"$acc": …}`，由 prism 经同一个 protocol 助手解码。
- 持久化的 `BoothDef.encoding` tag 宽度不变；只有 1 的含义变了（cbor → acc），记在这里而不做版本号。
