# 0063 — 信封有声明，payload 保持动态

> **语言：** [English](0063-the-envelope-is-declared.md)（主） · [中文](0063-the-envelope-is-declared.zh-CN.md)

**状态：** 已采纳（2026-12-23）。
**日期：** 2026-12-23

## 背景

effector ADR-0009 让 aura 自己拥有的跳的载荷成为 CBOR（`Payload` 建立在 `ciborium::Value` 上），effector ADR-0010 又把控制面 ↔ 节点的帧放上 acc 的声明布局。两个决定之间还留着一个问题：事件的 payload 是否也要有 acc 声明布局——类型化的事件行——而不是住在存储文档的开放半区里？

今天的样子：

- 飞行中，事件是 `Payload`，路由就按它读：字段解析读 `Payload::get_str(key_field)`，扫描解析读 `Payload::field_json(probe_field)`（`crates/realm/src/events.rs`），两者都不构造整棵 payload 的 JSON 树。
- 落盘时，一行 `MqData` 是一份 acc v10 合并文档：声明半来自表的声明（ns 22，键 `[event_id][instance_key_id][seq]`），payload 是开放半——根 variant segment，以字段名为键，字节串保持为字节（okm `docs/MODELING.md` 的「Dynamic fields and the merged document」）。
- 事件在任何地方都没有 payload schema：`EventName`（ns 20）只存名字；订阅（`EventRoute`，ns 25）只声明哪个 payload 字段装实例键或扫描探针，从不声明其余字段是什么。生产者是任意的摊位脚本。
- 投递给摊位时在 guest 边界拼成 JSON，因为 guest 的语言是 JSON 形状的（effector ADR-0009 §5）。

被提出的方案是：让事件声明它的 payload 字段并存储类型化行（按位置排的格 + 一张在场位图），这样路由和存储都能按位置取字段，行里也不必带逐行的字段键。

## 裁决

**裁决 —— 不做类型化事件 payload：payload 保持动态。acc 的声明层属于编译期共享的封闭词表；事件 payload 的词表是开放的，所以它的 acc 形态就是动态形态——飞行中是 `Payload`（CBOR），落盘是根 variant segment，只有 guest 边界才拼 JSON。**

1. **事件没有可声明的 schema，发明一个是为单一收益加的新概念。** 今天事件的全部就是：一个名字、一个路由字段、一份 payload。类型化 payload 需要事件 schema 注册表、每个事件的归属者、以及两个生产者以不同字段发同一事件时的漂移规则——新增的模型面，换来的只是逐行字段键。
2. **行是追加写的，活得比写它的代码长。** 声明布局是按位置的；payload 形状一变布局就变，旧行要能读就需要逐行 schema 版本和一份历史布局注册表。variant segment 靠构造自描述；生产者和代码怎么变它都不需要迁移。
3. **声明层要求封闭词表，这就是那条线。** 帧（`effector-protocol`，两端编译进同一份 Rust 类型）、okm 静态表（derive 期 DDL）以及由它编译出的 plan 是封闭的。事件 payload 是开放的：任何摊位、任何脚本、任何版本都可以是生产者。让开放形状住在 variant segment 里不是退路，那正是 variant segment 的用途。
4. **已经没有热读取需要声明布局来伺候。** 路由直接读内存里的 `Payload` 字段；需要索引的动态字段可以走已有的 path index 路径；投递无论如何都要给 guest 拼成 JSON。声明布局省的是存储行里的字段键，不是跳上的开销。
5. **封闭、热、框架形状的事件另立类型化表，而不是在 `MqData` 里加一种类型化行形状。** 如果某个内部事件（例如 `job.frame`）体量涨到行大小被实测在意，做法是给它一张声明表（derive 期 DDL、类型化行、自己的 ns），不是给事件加一种按事件配 schema 的第二种存储形状。

## 后果

- `MqData` 保持一种形状：键与空行结构来自表声明，payload 在开放半区（`docs/design/event-flow.md` §2 原文成立）。不存在事件 schema 注册表。
- 携带 acc 声明布局的地方是：控制链路（effector ADR-0010）、由 okm 声明建出的类型化表、以及那些表写出的存储行。开放数据用 acc 的值/variant 层或 CBOR——绝不从约定反推一份声明布局。
- 客户端链路保持协商形态（prism `accrete-acc` / `accrete-json`）：那个编解码器是 acc 的值层套在帧的 JSON 形状值上，是客户端协议选择，不是 payload 的声明 schema。

## 本次未决定

- 某个具体的内部事件是否应成为自己的类型化表。
- 事件将来是否要声明式校验；那会连带一个 schema 声明，到时再定。

## 相关记录

effector ADR-0009（payload 是 CBOR）、effector ADR-0010（控制链路的帧是 acc）、aura ADR-0037（类型化存储面）、`docs/design/event-flow.md` §2。
