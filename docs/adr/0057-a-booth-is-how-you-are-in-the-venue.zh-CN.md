# 0057 — 摊位是进入场的方式：没有裸订阅

> **Languages:** [English](0057-a-booth-is-how-you-are-in-the-venue.md)（主） · [中文](0057-a-booth-is-how-you-are-in-the-venue.zh-CN.md)

**Status:** Accepted（2026-12-04）。记录一个自 ADR-0012 起就如此的形状，并拒绝更便宜的那个；论证所依据的两个案例在 prism ADR-0023 与 gravity ADR-0020。
**Date:** 2026-12-04

## 背景

这个家族里有两个部署在收事件，而它们都没有为此做什么特别的事：prism 的 renderer 拿走每一帧 UI 并送上 socket（prism ADR-0023），gravity 回答一个人的轮次（gravity ADR-0020）。两者都是普通摊位——用 `Engine::register` 注册的 Rust 体，各自只有一条 `receives`。

这条记录要回答的是为什么除此之外没有别的路。只做回调的订阅看起来更简单：`engine.on("ui:*", |event, data| …)`，一个通道，没有摊位类型、没有体、没有声明。如果一个部署就需要这些，为什么先让它学会一个摊位？

## 裁决

**RULING —— 接收是一个带体的摊位声明。没有宿主级订阅，也不打算加。**

`Engine` 的公开面本身就是证据：`start`、`register` / `register_in` / `register_into` / `register_decl`、`call` / `call_in`、`emit_in`、`invoke`、`resolve_call`、`dispatch`、`job_frames`，以及 grant 那一族。没有任何叫 `on`、`subscribe` 或 `listen` 的东西；而路由表是注册时从每个类型的 `receives` 建起来的——一个匹配不到路由的事件不会交给某个叫不出名字的监听者，它带着 `DeadReason::NoRoute` 落进 realm 的死信环（`crates/realm/src/events.rs`）。

### 1. 一条声明说了什么

```rust
// 糖：往同一个 `receives` 里 push，和直接写字面量填的是同一个字段
BoothType::script("gravity_turn", "induction", spec)
    .on_as("ui:turn.submit", "device", "turn")  // 事件、实例键字段、入口
    .gated()                                    // 需要已绑定用户
    .on_as("ui:run.answer", "device", "answer")
    .gated()

// 字面量：形状不在糖的覆盖里时
ReceiveDecl {
    event: "ui:*".into(),                        // 结尾的 `*` 是唯一的通配写法
    entry: None,
    resolution: RouteResolution::Singleton,
    wildcard: true,
    auth: false,
}
```

一条声明同时携带四件事：**听什么**（确切名字，或前缀加 `*`——消费方靠 `event.ends_with('*')` 认出通配）、**哪个实例来服务**（`RouteResolution::Field(key)` 从信封里取键，`Singleton` 是全场一个）、**用体内的哪个处理器**（`entry`）、**是否要求已绑定身份**（`auth`，由 `.gated()` 打在这条上）。

### 2. 裸绑定得自己重新发明什么

回调这四样都没有，而它们在这里都是承重的，不是装饰：

- **寻址。** 谁收是信封里的 `device` 或 `user`（prism ADR-0018）。没有解析规则，发方就得知道收方的实例身份——而那恰好是摊位不会被告诉的事实。
- **门。** `auth` 骑在声明上，因为声明本来就已经写了事件名；回调需要第二张按事件名索引的表，而两张能互相矛盾的桌子，正是未认证的发送者被服务的来路。
- **生命周期。** `concurrent` / `unbounded`、`idle_ttl`、`max_exec` 是接收实例的性质。裸监听者要么自己长出一套回答，要么接受无界工作量与超时缺席。
- **记录里的身份。** 被路由的事件激活一个实例，而实例键正是结果、死信环与运维视图的索引。回调有一个事后没人叫得出的地址。

更便宜的接口只在那四样都不需要之前便宜，而这个家族里每个部署第一天就至少需要其中三样。

### 3. 两个案例

都在树里，而且引擎对它们都没有特判。

**prism 的 renderer**（prism ADR-0023）是一条 `ReceiveDecl`：`event: "ui:*"`、`resolution: Singleton`、`wildcard: true`、`auth: false`。它闭包持有 venue 的连接表——`Arc<Mutex<HashMap<u64, UiConn>>>`，每个 `UiConn` 里是一个无界 `mpsc` 发送端、一个设备、一个用户——处理器解析收件面、剔掉发送者自己的回声、把操作列表变成帧或把数据塞进一个 `set`、给 island 的 slot 加命名空间，然后给每个命中的连接发一条列表。它没有 socket：socket 由写任务拥有。之所以是 `Singleton`，因为 venue 就是一个进程，扇出本来就是它的事。

**gravity 的轮次**（gravity ADR-0020）是同一个脚本摊位上的四条 `on_as(...).gated()`：人的一条消息（键 `device`，入口 `turn`）、一次 run 的答案、管理屏幕、以及渲染端来要的 shell。`unbounded` 因为轮次在一个进程里互相重叠；消息那条带门，因为匿名页面没有可跑的轮次。

### 4. 发是它的镜像

摊位用 `ctx.emit(event, data)` 发；宿主用 `Engine::emit_in(realm, event, data)` 发。两者都到 `Realm::emit`，在本地路由；当这个 realm 属于某个 job 时，同一帧还带着说这话的 job 与 op 的路径回家（ADR-0051 §4）。

这个家族里的 `ui:` 前缀是**标记，不是绕道**：每一个面向 UI 的 emit 都以它开头，好让 venue 分得清页面自己的词汇与内部事件；通配路由则是订阅方无需预先知道名字就能拿走整个命名空间的方式。它仍然由 realm 路由，与任何别的事件一样——在 realm 看到之前没有任何东西被拦下。

## 后果

- **一张表，一个机制。** 想收的部署注册一个类型；糖和字面量写的是同一个 `receives` 字段，`.gated()` 改的就是里面最后一条。不存在第二张会漂的表。
- **引擎对 UI 一无所知。** aura 里没有任何东西认识 prism、`ui:` 或 socket；renderer 是摊位，因为那是唯一的入口，不是因为引擎有这个概念。
- **叫不出名字的监听者也没法被调试。** 这条裁决的代价是：一次性的消费者也得声明一个类型和一个体才能收到东西。换来的是每个订阅方都能从 venue 里被看清：类型、键、门与预算。
- **体不是免费的。** Rust 体只在进程内（ADR-0044）：没有线上形态能携带它，所以想让别的节点上也有订阅者的部署，要写脚本体或远程体。

## 测试

```
cargo test -p aura-engine --test dispatch_door       # 声明才是摊位可达的原因
cargo test -p aura-realm                             # 路由、通配、死信
cargo test -p gravity-booth                          # 订阅链与带门的条目
```

## 相关记录

- ADR-0012 —— 路由，以及没有路由命中时的死信环。
- ADR-0044 —— 引擎不内置摊位，所以 Rust 体不是对外面，也永不过线。
- ADR-0051 —— realm 属于某个 job 时帧走的那道边界。
- ADR-0055 / ADR-0056 —— 图发问的那张表，以及摊位可以敲的门。
- prism ADR-0018 —— 设备、用户，以及摊位为什么不能枚举它们。
- prism ADR-0023 —— renderer 是一个普通摊位，与它的案例。
- gravity ADR-0020 —— 一个轮次的订阅，与它的案例。