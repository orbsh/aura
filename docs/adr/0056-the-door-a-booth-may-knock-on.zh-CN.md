# 0056 — 摊位可以敲的那道门：`ctx.dispatch`

> **语言：** [English](0056-the-door-a-booth-may-knock-on.md)（主） · [中文](0056-the-door-a-booth-may-knock-on.zh-CN.md)

**状态：** 已采纳（2026-12-02；已落地，见「已落地」节）。在恰好一处放宽 ADR-0051 的边界 (c)；依赖 effector ADR-0005（job 信封）与 gravity ADR-0019（谁提交）。
**日期：** 2026-12-02

> **勘误（2026-12-30，ADR-0065）：** 桥键改名为 `ctx.submit(job)`，把 `dispatch` 这个词让给事件侧的调用；门的行径不变。改名随波牵动桥键、induction 的 `Arm::Dispatch`、effector 的 `BridgeOps::dispatch` 与 aura 的 `HostOp::Dispatch`。

## 背景

ADR-0051 裁定摊位不能造 realm：`RealmSet` 从摊位能调到的任何地方都不可达，因为一个能造 realm 的摊位就能造权力。ADR-0055 留了一个例外并把名字写下了 —— `job.submit` —— 并说它需要自己的记录，因为它是对每个载体都成立的权力放宽。

现在这个需求具体了。一次轮次的工作是一个 `Job`：一串有序的调用，外面套着 scope、resources 与 placement（effector ADR-0005）。跑轮次的摊位应该把这张清单交给 realm，然后被告知结果 —— 而不是自己背着引擎。gravity 是第一个这样的摊位，`schematic` 就是它现在背的东西。

## 裁决

**裁决 —— 只有一个键：`ctx.dispatch`。参数是一个 job，回答是这个 job 的结果。realm 造临时 realm、按序跑 ops、销毁它、并说出这一点。没有任何其它造 realm 的权力穿过桥。**

### 1. 这个调用

```rust
// 摊位看到的桥键
ctx.dispatch({ id, scope, ops, resources, placement })   ->  JobOutcome
```

- **参数就是那个信封**，不是我们自己另造的形状：`Job` 的字段已经是那套词汇（effector ADR-0005），再拼一次就是又一个要对齐的东西。
- **`booth` 由门来填**，取自调用者自己的实例键。调用者不指定"结果归谁" —— 它是一个摊位，这个问题它只有一个答案。
- **回答是 `JobOutcome`**：`job`、`booth`、`realm`、`placement`、`nodes`、`ops`、`destroyed`。想知道自己够得着什么的调用者拿到 `nodes`；想知道 realm 已经不在的调用者拿到 `destroyed`，而不是去猜。

### 2. 门保留的东西

- **预检是无条件的。** `Dispatch::run` 本来就在 realm 存在之前检查整个 job —— 声明、op 目标、`needs`、placement（dispatch.rs 第 1 步）。那正是组装方原本要用一个开关去要的检查；在这里它不是可选项，因为调用者是一个摊位，而半个 run 的代价是真的。
- **realm 的规则照旧。** `SharedScope` 被拒，op 命名未声明的类型在任何 op 跑之前被拒，够不到的 placement 被拒而不是悄悄放宽。dispatch 多了一个调用者，没有多一套策略。
- **scope、resources、placement 由调用者声明、由门执行。** 一个提交 `Placement::Machine { .. }` 的摊位，要么得到那台机器，要么得到拒绝。

### 3. 门拒绝的东西

- **job 的 realm 没有门。** 为 job 造的 realm 不带这个键：临时 realm 不能再造一个，这条拒绝正是嵌套不会失控的原因。错误说出这个事实 —— "this realm was minted for a job and cannot dispatch"。
- **经由常驻摊位的递归仍然可能** —— 提交一个 job，它的某个 op 又调用那个提交它的摊位。那是程序自己的循环，它像任何调用循环一样在调用方的深度上限和门的记账处停下。这里不阻止它，假装阻止就是门做不到的承诺。
- **job 怎么跑，一点都不过桥。** 没有进度、没有流、没有取消句柄：一次阻塞调用、一个结果。异步面属于执行器接缝（ADR-0034/0036），`Pending` 会从那里来（score ADR-0001 §5）。

### 4. 今天这个调用的形状

桥上的函数是同步的（`Fn(Value) -> Result<Value>`），门是 `async`，所以闭包把一条阻塞线程停在上面 —— 与 `ctx.invoke` 做的事相同，也正是载体要在阻塞线程上跑程序的原因。一次调用里 dispatch 很多 job 的摊位，会为此付一条线程；这是同步接缝的诚实代价，比起一个 realm 它很小。

## 后果

- **摊位能花工作量了。** 这就是放宽之处：此前摊位只能一次一个调用地去寻址别的摊位；现在它能把一张清单交出去，由 realm 以它自己的 scope 去跑。预算若要，就在这里执行 —— 门是 job 进入的唯一位置。
- **gravity 不必再背引擎。** 它的轮次以一次调用结束（gravity ADR-0019），`schematic` 退场。
- **一处放宽、一条记录。** ADR-0051 的边界保持形状；这是被点名的例外，连带着让它成为例外而不是窟窿的规则。
- **job 成为摊位工作可见的单位。** `JobOutcome` 就是一次轮次的审计要读的东西，比摊位内存里的 fold 更好的记录。

## 已落地（2026-12-02）

- `dispatch::Door` —— `Weak<RealmSet>` 加 `Arc<dyn Registrar>`，`run(&Job) -> Result<JobOutcome>` 阻塞在 `Dispatch::run_attached` 上。set 用弱引用，因为 realm 就活在她来自的那个 set 里，强句柄会成环。
- `Realm.door: Option<Arc<Door>>` —— 由 `Engine::start` 装在摊位实际所在的那个 realm 上，别处不装。`Dispatch` 造出来的 realm 构造时就是 `None`，所以"job 的 realm 没有门"是一条性质，不是一个检查。
- `engine::Declaring` —— 门持有的那个注册者：引擎的注册路径（`register_decl`）减去引擎本身。`register_decl` 不读 `Engine` 的任何字段，这正是环不闭合的原因。
- 这个键：`host_bridge_for` 多一个 `door: Option<&Arc<Door>>` 参数，无条件插入 `dispatch` —— 在 job 的 realm 里也在，只是按名拒绝。`booth` 由 `ctx.self_id` 覆盖，绝不取自参数。
- **A0，job 里的类型可能本来就有。** 门从摊位所在的那个 realm 给新造的 realm 播种：每个 op 的 `type` 先去调用者自己的注册表里查，先注册进 job 的 realm（`Realm::declaration` 连 schema 一起克隆——没有 schema 的播种类型没有 store plan、也没有路由）。于是 `boothset` 附件变成可选的，并且在它开口的地方胜出：job 带来的定义覆盖播种的那份。以"命名了没声明的类型"为由拒绝一个 job 是错规则——调用一个宿主已经在跑的 mount 不是背声明，是调用。
- **A1，代码按地址或内联。** `PersistedBooth` 多一个 `code: Option<CodeAddress{url, sha256}>`，`source` 变成"可为空"。两者只能有一个：都带的声明会让"哪个才是程序"变成一条看不见的规则，而字节与地址不符时它已经是另一个程序。
- **A2，门去取。** `DeclIn::into_decl` 在工作线程上解析 `code`（`ureq`，`CODE_CAP` 与附件上限相同），字节的 sha256 与地址不符就拒绝——报文里带摊位名、URL、实际拿到的和期望的。内联代码不取件，所以两种形态都是一等公民，而不是一种从另一种里掉出来。
- **C3，引擎打开的每个 realm 都有门。** 门在 `Engine::install_door` 里按 realm 造，`Engine::realm_named`（`register_in` / `call_in` / `emit_in` 按名打开 realm 的唯一入口）负责装上，于是"引擎让它可达的 realm 里的摊位能 dispatch"成了一条性质。一个 realm 一道门而不是一个共享句柄：门用调用者所在的 realm 给 job 的 realm 播种，共享句柄会让每个 job 都从最后安装的那个 realm 播种。直接在 `realm_set` 上打开的 realm 仍然没有门——那不是引擎让它可达。
- **线上那一面（2026-12-04）**：`HostOp::Dispatch` 把同一个键送到体在别的节点上运行的摊位（effector `a527926`）——信封作为**数据**出门（job 有哪些字段是控制端的规则，不是节点的），resolver 在交给门之前用**被路由到的实例**填 `booth`，所以线上形态不会削弱 §1 的第一条。`Door::run` 按设计阻塞（§4），因此 resolver 让它在阻塞线程上跑，而不是占住一个 runtime worker。为 job 铸出的 realm 没有门，回的是同一句拒绝——这是两个面唯一不许有差别的地方。由 `crates/engine/tests/remote_effector.rs::a_remote_booth_dispatches_a_job_through_the_door` 锁住。
- `JobOutcome::to_json` —— 加它是因为这个结果**根本过不了 JSON 边界**：`RealmId::Ephemeral(u128)` 超出 JSON 的数字宽度，于是桥说 id 自己的渲染（`ephemeral:0197…`），与日志行里那句相同。

## 测试

```
cargo test -p aura-engine --test dispatch_door
cargo test -p aura-realm --test dispatch_realm
```

五种情形：steel 摊位到达这个键，拿到的结果的 `booth` 是它自己的实例、realm 已经不在了；job 命名自己 realm 已声明的类型时，**不带** `boothset` 也能跑；同一个摊位在 `Dispatch` 造的 realm 里被拒，报文是 "this realm was minted for a job and cannot dispatch"；引擎照旧从自己那道门注册；job 的 op 清单不带任何边信息。realm 侧的测试覆盖代码按地址：取回并校验成功、sha256 不符按名拒绝、既不带 source 也不带 code（或两者都带）在 realm 存在之前就被拒。

## 相关记录

- ADR-0051 —— 入口，以及本记录为其点名例外的边界 (c)。
- ADR-0055 —— 桥，以及 `score` 摊位拿到的那张方法表。
- effector ADR-0005 —— job 信封；`0a77ce3` 撤回了 `JobSource::Plan`。
- gravity ADR-0019 —— 第一个调用者：一次轮次就是一个 job。