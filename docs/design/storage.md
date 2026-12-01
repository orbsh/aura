# 存储架构（设计细节）

> 自 `https://github.com/orbsh/wiki/blob/main/aura-architecture.md` §3 迁入的实现细节；wiki 保留综述。
> 综述：wiki [Aura 架构 §3](https://github.com/orbsh/wiki/blob/main/aura-architecture.md)。

## 3. 存储架构

### 3.1 存储面：一个 okm 引擎，一个目录

Aura 不在 okm 之下再造一层存储抽象。`aura-realm` 只绑定 okm 的引擎句柄，往下的一切都走 okm 的 `VirtualStorage` / `Collection` 接口——单实例（ADR-0025 Plan A）、值是原生 `DynamicValue` 而非序列化文本（ADR-0018）。

**引擎选项只有两个**：`memory`（测试与临时 realm）与 `fjall`（本地单目录）。`slate` 只有配置形状：`Engine` 的 `TryFrom` 对它的回答是「随 okm adapter 落地」，PLAN Phase 4 记着这一项，没有任何代码路径打开它。

**一个 realm 一个前缀，不是一个实例。** 所有 realm 共享同一个 okm 引擎与同一个 fjall 目录，靠 realm id 的 `[u32 BE]` 前缀隔离（ADR-0050 §2）。`MqStore { prefix, inner }` 的 `for_realm` / `namespaced` 只在 `inner` 上拼前缀，不打开第二个数据库——fjall 对同一目录是按进程加锁的，第二次 `open` 直接 `Locked`（见本页 §3.7 的配置面）。

**表的定义住在代码里**：`#[derive(KeyEncode, DocumentEncode)]` + `#[ok_ns(N)]` + `#[ok_index]` / `#[ok_reduce]`，schema 是编译期 DDL；脚本声明的 collections 走运行时路径（okm-dynamic 的 `DynamicCollection`），与静态路径写同样的字节（okm ADR-0025 的 byte-equality 契约）。键/值布局的权威表在 `event-flow.md` §7。

**为什么没有并行存储抽象**：okm 本身就是那层封装。再造一个 `ByteStore` 只会把「绑定哪个引擎」变成两处决定，而 ADR-0030 已经把句柄语义（`&self` 写、无外层 Mutex）钉在 okm 上。旧版本节描述的 `AuraStorage` trait、`FjallEngine`/`SlateEngine` 双轨、`AuraCollection` 与 bincode 值编码从未落地，随 ADR-0025 Plan A 一并作废。

### 3.2 为什么不用 SQL/Redis

摊位状态是 KV 模式（点查 + 前缀扫描），SQL 的关系代数和查询优化器是多余开销。嵌入式 KV 相比 SQL 的三个系统性优势：C 语言依赖与交叉编译地狱、双重缓存与内存浪费、写锁线程阻塞。详见 [KV 存储引擎 §9.6 SQLite vs 嵌入式 KV](https://github.com/orbsh/wiki/blob/main/kv-storage-engine.md#106-sqlite-vs-嵌入式-kv开源项目的隐形代价)。

**分层选择**：

| 数据类型 | 默认方案 | 备选 | 理由 |
|:---|:---|:---|:---|
| 摊位状态（用户数据） | SlateDB + S3 | Fjall（单机/离线） | S3 自动复制，无需手动同步 |
| 摊位状态（延迟敏感 + 需强一致复制） | TiDB 模式（每个摊位 = Region） | — | **数据级 Raft 复制**，属 TiDB/TiKV 范畴（外部现成方案，非本架构默认路径） |
| 配置/引擎内部元数据 | 本节点存储（控制平面单写，ADR-0025 后即数据面 okm 实例） | — | 单一逻辑写入者使共识失去必要性；见 §分发层 |
| 脚本/图片（静态资产） | 文件系统同步（git / S3） | — | 静态资产不是数据，不需要共识 |

**摊位状态的 TiDB 模式**：每个摊位天然是一个 shard 边界。摊位:user:alice 独立一个 Raft Group（3 副本），摊位:user:bob 独立另一个。写放大始终 3x，不随摊位数量增长。这和 TiDB 的 Region 模型一致——摊位是天然的分片边界。**但属数据级 Raft 复制**——此分支需要摊位数据跨节点复制，是「分片 + Raft」强一致路径，应直接落现成的 TiKV / TiDB 分片机制（或 FoundationDB 得全局事务），非此架构的默认路径（默认 SlateDB+S3 / Fjall+落湖；元数据每节点独立，不引入共识）。

**大部分场景用 SlateDB + S3**：除非真的需要 <1ms 写延迟 + 强一致，否则 SlateDB + S3 更简单。S3 处理复制，成本低 20 倍，运维无 Raft/PD/Region 调度。

通过将 Fjall + 多模态嵌入式运行时揉进同一个单体二进制文件中，消除了现代架构中常见的冗余和嵌套。如果把这套架构里的 Fjall 剔除换成 Redis，整个系统将发生严重的**底层架构退化（Structural Regression）**：

| 核心维度 | Fjall + 多模态嵌入沙箱（原架构） | 替换为 Redis 的退化形态 |
|---------|---------------------------------------------|---------------------------|
| **集群内聚度** | 纯 Rust 单体。摊位注册/路由的元数据由控制平面单写 + 节点缓存（数据落 Fjall+湖 或 SlateDB+S3）。 | 割裂的应用服务器矩阵 + 外部独立的 Redis 实例 + 复杂的 Redis Sentinel/Cluster 运维线。 |
| **计算局部性** | 计算紧贴存储（Compute Near Data）。多语言虚拟机内存指针直接映射磁盘 Buffer。零网络 RTT，走 CPU 总线速度。 | 计算远离存储。网关每次收请求必须打开 TCP 连接，数据打包成文本型 RESP 协议跨进程传输，重新背负 1.0ms–3.0ms 的网络往返延迟（RTT）。 |
| **零拷贝** | Rust 生命周期系统（`serde(borrow)`）让多语言虚拟机直接用指针读取磁盘 Buffer，无新内存申请。 | 数据必须在 Redis 侧打包、经 Socket 传输、在 Rust 客户端解包，在堆内存申请新空间大块拷贝。高频内存分配与 GC 开销。 |
| **多线程并行** | 元数据单写 + Tokio 异步协程多核高并发，Fjall 多线程 LSM 异步刷盘，Steel/PyO3 各走独立 OS 线程，全网无中心化吞吐卡死。 | Redis 单线程事件循环，一旦运行复杂 Lua 脚本或重度 CPU 计算，全球所有其他读写请求瞬间死锁卡死。 |
| **Scale-to-Zero** | Fjall LSM-Tree 将不活跃冷状态高度压缩为磁盘 SSTables。Agent 睡着时 RAM 消耗 0 字节。百万级 Agent 也无内存压力。 | Redis 纯内存数据库，所有数据全量躺在物理内存里。智能体扩大到 1 万或 100 万个时，硬件账单指数级爆炸。 |
| **Token 优化** | 后台静默触发"环境梦境整理（Ambient Consolidation）"，自动将长时文本 Sink 进 S3。 | 必须在应用端写复杂的定时任务（Cron Jobs），高频跨网络去捞内存数据再执行归档。 |
| **系统复杂度** | 极致极简。1 个可执行文件，0 个外部数据库配置文件，解压即组网。 | 高运维负荷。需要维护多套发布流水线、外部连接池监控以及缓存击穿/雪崩的防御代码。 |

**一句话总结**：把 Fjall 换成 Redis，是用系统长期的"运行期高延迟、带宽开销、内存账单膨胀以及单线程死锁风险"，去仅仅换取"在第一周开发时少写几行存储适配代码"的短暂偷懒。没有 Redis 集群的心跳同步紊乱，没有 PostgreSQL 昂贵的连接池耗尽与 SQL 树解析开销，没有 JavaScript（Rivet）运行时的冗余与弱类型妥协。在 Rust 语言的底层安全原语之上，构建了一套元数据单写自治、数据存算分离（Fjall+湖 / SlateDB+S3）的分布式智能体系统。

**Lua 脚本的工程断层**：Redis 为挽救吞吐量引入的 Lua 脚本，除了单线程死锁风险外，还导致主技术栈（Rust/Go）与脚本层发生工程学与调试断层——失去强类型保护、单元测试和 IDE 感知提示。

### 3.3 摊位读写 API：ctx.store.emit（单 API）

摊位的持久化面只有一套 API——`ctx.store.emit(op)`，携带 okm Collection 指令作用于**本类型声明的 collections**（ADR-0026 §3）：存储隔离在类型层，每个摊位类型占一个真实 okm ns，类型声明的 collections 的 schema 随 interface_schema 上传持久化；实例是类型 ns 内的 document。旧的 `ctx.state` 每实例一份平铺字段文档（`ctx_state_get/set/delete` 点读写）已退役——点模型无法承载 scan/index/reduce，被 collection 接口面取代。独立 meta 实例与 `ctx.metadata` 已随 ADR-0025 撤销：摊位定义是数据面 okm 实例里的 `BoothDef` 表（ns 31，ADR-0040 分段后），注册表/分片映射等是引擎内部结构，不对摊位暴露读写面。**登录状态不在别处**：用户数据（含登录态/历史）绑定所属节点，登录其它节点 = 该节点没有此用户的数据，不做全局同步——跨节点只按 well-known 协议认证身份。

```rust
// Booth 状态（数据面 okm 实例：本地 Fjall 或 SlateDB+S3）
// handler 经 ctx bridge 发一条存储指令（wire 上是 JSON，realm 转成 DynamicValue）
ctx.store.emit(put_document("counters", key, doc))   // 写一个 document
ctx.store.emit(get_document("counters", key))        // 读一个 document
// 还有 scan（schema 声明的 AccessMethod）与 reduce（count/high_water/low_water 预设）
//——同类型跨实例聚合 = 类型 ns 内的普通 scan/reduce，不再需要 projection booth
```

| API | 数据类型 | 存储 | 复制 |
|:---|:---|:---|:---|
| `ctx.store.emit` | 摊位状态（类型声明的 collections） | 数据面 okm 实例：SlateDB + S3（默认）/ Fjall | S3 自动处理 / 无复制 |

### 3.4 分布式架构拓扑

```
┌─────────────────────────────────────────────┐
│ ctx.store.emit (Booth 状态) ──► 数据面 okm 实例 │ ← 本地 Fjall 或 SlateDB+S3
│ booth 定义/注册表等内部元数据 ──► 同一实例      │ ← 控制平面单写（ADR-0025）
└─────────────────────────────────────────────┘
            │
            ▼
┌─────────────────────────────────────────────┐
│ Fjall/SlateDB 存储（单一 okm 实例，一个目录）   │
└─────────────────────────────────────────────┘

联邦节点之间：well-known 协议认证身份，无共享存储、无共识日志、无全局登录同步
```

### 3.5 Fjall 与 SlateDB 的现状

- **Fjall 是唯一建成的引擎**：纯 Rust LSM-Tree，进程内嵌入，零网络开销；单节点、单目录、单 okm 实例（ADR-0025 Plan A：booth 定义并入数据面）。
- **SlateDB + S3 只有配置形状**：okm 侧的 adapter 未落，`engine "slate"` 能在 kdl 里解码，`Engine` 的 `TryFrom` 会拒绝它并指向 okm adapter。它不是默认路径，也还不能运行。
- **强一致复制不在本架构内**：ADR-0013 的联邦裁决下，状态不跨节点复制，数据留在它的家节点；确实需要 TiDB/FoundationDB 语义的场景是另一套系统，不在这里自建。
- **单 API**：`ctx.store.emit` 是摊位唯一的持久化面（ADR-0026 §3），定义与注册表住在同一实例，不对摊位暴露第二套 API。

→ 引擎对比的立场见 wiki：`kv-storage-engine.md`（Fjall / SlateDB / SurrealKV）与 `redis-critique.md`。

### 3.6 SlateDB + S3：形状已定，adapter 未落

```
[Client] → [无状态 gRPC Pod] → [SlateDB] → [S3 桶]
                ↑
          任意 Pod 可服务（S3 是真理源）
```

这张图是**目标形态**，不是现状：本仓库没有任何代码路径打开 SlateDB。它成立的前提是 okm 提供 S3-backed 引擎，届时 `ctx.store.emit` 的指令形态不变（存储隔离在类型 ns，与引擎无关）。

选它的理由仍成立：写入与 Fjall 同为 MemTable 攒批，复制交给 S3；命中 Block Cache 的热数据仍是 μs 级，冷数据退化为 S3 Range Get 的 ms 级——Agent 场景（最近对话热、历史冷）可接受。代价要写明：SlateDB 的 WAL 在本地盘，flush 到 S3 之前的窗口丢失即真丢失。

### 3.7 配置面：一个存储平面

```kdl
// aura.kdl：node / data 两个块；没有 meta 块（ADR-0025 Plan A 撤了第二实例）
node {
    id "home-node"
    realm "main"
}
data {
    engine "fjall"      // memory | fjall；slate 会在 TryFrom 处被拒绝
    path "/var/lib/aura"
}
```

**状态**：`RootConfig` 的解析器已落地（knus），但 CLI 目前恒用 `EngineConfig::default()`、不读配置文件，`Engine::start` 也恒开 `main` realm——`node.realm` 这个字段还没有消费者。PLAN Phase 4 记着这条。

| 任务 | 状态 | 说明 |
|:--|:--|:--|
| okm 引擎绑定（`VirtualStorage` / `Collection`） | ✅ 已落地 | 单实例、单目录、realm 前缀隔离 |
| Distribution / Raft | ❌ 已删除 | ADR-0013：联邦架构里没有通向共识的路径 |
| `aura.kdl` 解析器 | ✅ 已落地 | `RootConfig`；无 `meta` 块 |
| CLI 读取配置 / `node.realm` 生效 | ❌ 未落 | CLI 恒用默认配置；改 realm 需先接这条 |
| 摊位层适配 | 0 | `ctx.store.emit` 指令形态不变 |

### 3.8 用户意志主导的多模态路由机制（User-Driven Polyglot Routing）

在传统的 FaaS（如 Windmill）或重型智能体框架中，通常是由"系统架构或框架"死板地规定："这个步骤必须用 Python 跑，那个步骤必须用 JS 跑"。这本质上是对 AI 自由度和人类开发意志的束缚。

在本架构（Fjall + Polyglot Core）中，我们彻底打破这种死板的框架绑架。**用什么语言来执行决策、重构代码或处理数据，完全由"用户下达的指令"或"AI 智能体自发生成的策略"动态决定。** Rust 的主摊位控制台只负责提供一个没有任何偏见的、纯粹的多语言执行沙箱（Polyglot Engine Room）。

#### 用户驱动的状态指令协议

```rust
// src/store.rs - 用户驱动的多语言执行提案
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum EngineType {
    Steel,  // 嵌入式脚本：Lisp 策略引擎
    PyO3,   // 嵌入式脚本：Python AI/数据引擎
    Wasm,   // 沙箱运行时：第三方不信任代码（通常用 Rust 编写 .wasm）
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum EngineCommand {
    UpdateBoothState {
        agent_id: String,
        serialized_context: Vec<u8>,
    },
    TerminateBooth {
        agent_id: String,
    },
    // 用户或 AI 动态发起的任意语言执行提案
    DispatchUserScript {
        agent_id: String,
        engine: EngineType,      // 用户决定的语言类型
        script: String,          // 用户提交的动态脚本
        target_function: String, // 要调用的目标函数
        input_payload: Vec<u8>,  // CBOR 编码的动态输入数据
    },
}
```

当用户提交 `DispatchUserScript` 时，本地状态机根据用户选择，将物理内存指针映射到对应的语言虚拟机。运行期交接棒流程为：从 Fjall LSM-Tree 中读出 CBOR 编码的摊位状态（零网络延迟）→ 解码为 `ciborium::Value` → 根据用户选择的 EngineType 拉起对应的嵌入式虚拟机（Steel/PyO3/Wasm），Host 从 CBOR Value 中取出字段注入虚拟机执行 → 更新结果状态 → 写回本地 Fjall。摊位状态不走网络路径。具体的多语言执行逻辑已在 [§2.2](#22-多语言网关纯-rust-混合-摊位-实现) 的 `exec_steel_lisp` 和 `exec_embedded_python` 中完整实现，此处不再重复。

#### 用户驱动模式的工程爽点

1. **用户拥有"语法免冲突权"**：
   如果你要写一段需要跟大模型频繁交互、且在 Neovim 里进行深度协作的核心控制策略，你可以立刻下达指令："这一步我用 Steel Lisp 跑"。这能保证你的大脑完全沉浸在括号的几何边界里，彻底免受 Koto 那种隐式空格语义地雷的折磨。

2. **AI 智能体拥有"生态自选权"**：
   当你托管在云端的 Hermes 大脑发现："接下来的任务需要去读取一个复杂的深度学习 .bin 权重文件，或者分析一段遗留的 PyTorch 矩阵"时，AI 会自己在分布式提案里写明：`engine: EngineType::PyO3`。它通过纯粹的内存指针，直接在当前 Rust 进程里无缝吃掉 Python 的 AI 生态。

3. **多语言在 Fjall 磁盘里的统一**：
   不管用户刚才任性地选了 Lisp 还是 Python，它们对智能体状态的修改（Mutation），最终都会被反序列化回最基础的二进制内存块（`Vec<u8>`），写回本地 Fjall。

**框架不再是法官，框架只提供执行能力；用户和 AI 的动态意志决定哪种语言在这一毫秒登上多模态内存舞台。**


## 4. 序列化协议分析对比
