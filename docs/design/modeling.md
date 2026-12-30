# Aura 建模指南（Booths Guide）

如何把一个业务域建模为 Aura 摊位：先选分区键（恒等归属判据），再定事件与 handler，状态只属于实例，跨实例协作走事件与投影。本文是应用侧的使用规范；机制细节见 [partitioning.md](partitioning.md)、[realm.md](realm.md)、[booth-api.md](booth-api.md)。

> **Languages:** 中文（本文）· [English](modeling-en.md)

## 第一步：为每种摊位选分区键

一个摊位类型 = 一份代码 + 按 instance key 展开的实例群。选键的判据是**实例的恒等归属**，不是请求碰巧携带的字段：

- **身份恒等于归属 → 用身份做键。** 用户级数据（购物车、session、user profile）按 user_id 分区。实例身份本身就编码了用户：handler 读 `ctx.self_id.key` 即得身份——这是构造级保证（实例按构造只属于自己的 key），比调用方自报身份更强，无需防伪造。
- **归属大于身份 → 用归属做键，身份走参数。** 群聊、房间、订单协作按 channel_id/room_id/order_id 分区：一个实例服务多个用户，user_id 不是实例的恒等属性。消息**自带归属键**（客户端知道发往哪个 channel，引擎无需查表），发送者身份作为请求参数携带（handler 内做成员校验、发言归因）。此时把 user_id 挂上 ctx 逻辑冲突——ctx 是 per-instance 的，挂上即意味着「本实例的 user」，而群聊实例没有「本实例的 user」。
- **单例（无键）→ 只用于全局观察者。** 通配订阅（`@on("order.*")`）与无键 handler 落单例实例——天然无状态分片意义，不要把可分区的数据放进来。

一句话：**分区键回答「这条消息该由谁串行处理」，请求参数回答「这次请求是谁发起的」**——两个问题各自独立作答，不互相挂载。

```
按 user_id 分区（购物车）           按 channel_id 分区（群聊）

emit("add_to_cart",               emit("channel_msg",
  { user_id: "u1", ... })           { channel_id: "c1",
       │                              caller: { user_id: "u1" }, ... })
       ▼                                   │
("cart", "u1") 实例                        ▼
handler 内 ctx.self_id.key = "u1"   ("channel", "c1") 实例
—— 身份来自实例，无需传             handler 参数里读 caller.user_id
                                       —— 归属来自分区键，
                                          身份来自请求参数
```

## 第二步：定事件与订阅面

事件是 Booth 之间的唯一协作通道（场域 pub/sub，见 booth-api.md）：

- **事件名是寻址名**：`@on(event, key=...)` 声明每个 handler 监听的事件；事件投递的分区键取自事件数据中的 key 字段（如 `key="channel_id"` 取 `data.channel_id`），取不到落 `__default__` 兜底实例——所以发出的事件**必须携带声明为 key 的字段**，否则全部堆进兜底实例。
- **emits 声明，未声明的 emit 被拒**（ADR-0065 §1–§2）：类型在 `interface_schema.emits` 声明可发布的名字或模式；接收者集合仍是运行时事实，无订阅者的事件落 dead-event ring（可观测审计面）。建模时不需要也不应该维护「谁在听」的清单。
- **一个队列多个订阅者**是结构性的：多个摊位类型可监听同一事件（如 `order.created` 同时被 `inventory` 和 `audit` 消费），各自有独立 cursor，互不干扰。
- **事件寻址调用（`ctx.dispatch` / `ctx.dispatch_async`）是例外路径**（ADR-0065 §4）：用于请求-响应形态，调用前要在类型上声明 `dispatches` 事件点（mode / required / reply）——能用发布-订阅表达的协作用事件，事件留下投递记录且天然多订阅。

## 第三步：状态是本类型的 collections

状态存储在类型层（ADR-0026 §3）：每个摊位类型占一个真实 okm ns，类型声明自己的 collections（schema 随 interface_schema 上传持久化），实例是类型 ns 内的 document；handler 经 `ctx.store.emit(op)` 读写。建模约束：

- **collection 里只放本类型恒等归属的数据**：购物车类型放条目 document；群聊类型放成员表、最近消息。把别的类型的数据复制进来会产生第二真相源。
- **跨类型读取不可表达**：这是设计而非限制——存储寻址在注册时绑定类型 ns，跨类型的数据协作走事件（对方摊位处理后 emit 结果），或直接调用取回。
- **同类型跨实例读取是普通 scan/reduce**：同类型的 collections 对全部实例可见——这正是类型级隔离的用意（该类型的代码是受信逻辑）。
- **状态不跨节点复制**（联邦裁决 ADR-0013）：数据跟随所属节点；节点级部署选择见 partitioning.md §5。

## 第四步：跨实例聚合走投影摊位跨分区查询（统计部门所有用户的购物车、某用户在哪些群）不能 JOIN 也不该全扫——用**投影摊位**：

- 一个普通的事件接收摊位，按自己的维度分区（如按 dept_id 或 user_id），`@on` 监听上游实例 emit 的事件，持续把事件聚合进自己的 collections。**同类型实例间的聚合不再需要投影**（ADR-0026 §3：类型 ns 内的普通 scan/reduce）；投影只剩跨类型预计算一个用途。
- 查询时直接读投影实例的状态（直接调用）——原理与流计算预聚合一致：不查询时计算。
- 投影是**可重建的衍生数据**：源头事件流是真相，投影状态丢失可从事件回放重建（mq 队列保留活跃订阅者水位线之上的数据）。

```
("cart","u1") ──emit cart_updated──► 事件队列
("cart","u2") ──emit cart_updated──►    │
                                        ▼
                        ("dept_stats", "d7")  ← 按 dept_id 分区的投影
                        dept_totals collection: { dept_total, ... }
                                        ▲
                            查询：ctx.dispatch(dept:stats, {dept: "d7"})
```

## 词汇：一个概念一个词

执行侧有一组相邻概念，各占一个词，不靠修饰词区分（判据见 Fractal「一概念一词」）：

| 词 | 是什么 | 它回答什么 |
|---|---|---|
| `effector` | 执行平面：`effector-{runtime,protocol,config}`、可拨入的节点进程、帧编码与沙箱策略 | 在哪跑、用什么编码、谁能拨入、沙箱怎么关 |
| `carrier` | 执行机制：python / steel / induction，为平面提供 executor | 这份逻辑用什么方式跑起来 |
| `executor` | 执行单元：绑定一个摊位实例 `(type, key)`，加载一次逻辑，按原子执行，驱逐即 drop | 这个实例的模块活着吗、状态在哪、这次调用谁答 |
| `pool` | 同一 executor 的并发槽，数量由摊位的 concurrency 声明决定 | 这个实例能同时处理几个调用 |
| `residency` | 策略：executor 留多久（旋钮是 `idle_ttl`） | 热多久合算 |
| `instance` | 身份：`(booth_type, key)` | 这是谁 |
| `body` | 被执行的逻辑：Rust / Script / Remote | 跑的是什么 |

三条纪律。effector 拥有 N 个 executor，反向不成立：问"帧编码、节点握手、沙箱、部署配置"归 effector，问"模块装进去没有、`call()` 谁答、驱逐谁"归 executor；写成"effector 跑在 executor 里"就是词用错了。生命周期是策略不是对象：`residency` 不得用来命名执行单元（它回答"热多久合算"，不回答"谁在执行"）。`session` 只指对话——krystallizer 的 session as data，键 `(channel, member)`；执行单元不叫 session，加载它的那条帧通道也不叫 session（那是 `link`）。

## 驻留（retention）：留不留，算三笔账

实例休眠不丢数据（状态落盘、事件留在队列），驻留省的是**下次激活的成本**：重新拉起 VM/effector、重载脚本、重建内存态。`idle_ttl` 按摊位类型声明（`with_idle_ttl` builder，声明于 `interface_schema` 的 lifecycle 段），不驻留是默认——留不留按激活成本与使用模式的对比判断：

- **状态修改类（加购物车、改密码）→ 不驻留**：下次操作何时出现无法预计，驻留是纯浪费。状态已落盘，激活重建即可。
- **无状态高扇出查询（商品列表）→ 看共享性**：每次查询内容不重复、无可缓存时，留的只是 effector/VM 启动开销。列表 per-user 不同，单用户刷新频率远低于启动成本 → 不驻留；列表全用户共享（实例是单例或按列表分区的少数实例），请求不断则实例常在 → 短驻留（如 10s idle_ttl）——效果即传统架构的缓存，但缓存的就是活实例本身，无需第二套缓存设施。
- **长驻会话（gravity 对话、chat channel）→ 长驻留**：实时流式应用，活跃 channel 的消息几乎不间断，驻留窗口内零激活开销。LLM 调用成本远高于实例驻留成本时，驻留是显然的选择——这正是 turn-executor（Phase 6.5）的形态：per-type 长 TTL，同 executor 连续调用走内存 oneshot，turn 结束或窗口到期才释放。

判据一句话：**驻留省的钱（激活成本 × 窗口内预期到达量）大于驻留花的钱（内存 × 窗口时长）就留**——per-type TTL 是把这个判断变成一处声明的机制。

## 高频状态形态：游戏房间（fjall 直写 vs executor 内存）

实时游戏房间是状态频率的极端案例，它逼出一个此前不明确的边界——**collection 直写 fjall 能扛到什么频率，超过之后才需要 executor 内存**。

先算账：100 玩家 × 20Hz tick = 2000 字段写/s/房间。fjall 直写（进程内，无序列化协议往返、无 socket、无 RTT）单条成本 ~1µs，一个房间占单核 ~0.2%——**fjall 直写在休闲/中度房间规模下完全可行**。对比外置 Redis（同量级写要付 ~100µs RTT + 全部房间排队在一个单线程 event loop 上），进程内引擎快两个量级；这是「层级是物理约束」的又一层应用：状态消费方（handler）和存储在同一个进程里时，跨进程存储（Redis/Kafka）结构性劣势，不是调优问题。

直写路径上的真实成本不是 fjall 本身，是两处次要开销：

- **JSON ↔ DynamicValue 转换**（value.rs seam）：每字段一次。tick 内合并整帧写一次（一条快照），不要 per-field 100 次小写。
- **文档粒度的语义错配**：okm 文档模型的 per-field write 为低频字段设计；「一帧一个整体快照」要合并成单次 put，保持快照语义。

超过这个规模（tick 更密、字段更多、房间数更大），才切到 **executor 内存**形态：

```
fjall 直写（默认，休闲/中度）              executor 内存（重度：更高 tick / 更多字段）
  每帧整帧快照 put 进 collection             热状态活在 executor（进程内存）
  = 单次原生编码写，~µs 级                  = 零序列化、零编码，内存数组访问
  崩溃恢复免费（状态永远在引擎里）           崩溃恢复走事件回放（MQ 分区回放输入流
  无双权威问题                              重建）或低频 checkpoint 进 collection（丢 N 秒）
```

选择判据（按优先序）：

1. **默认 fjall 直写**——它是结构上更干净的形态：单一真相源（状态永远在引擎）、崩溃恢复免费、运维面为零。先确认预算（写频率 × 字段数 × 房间数 vs 0.2%/房间的实测），不要凭直觉跳到内存方案。
2. **executor 内存只在 fjall 直写预算超限时切**——且切过去要同步引入恢复方案（事件回放优先：输入事件已在 MQ 分区里持久化，回放 = 现有 backlog scan + cursor，snapshot 只是回放加速），并接受双权威边界（executor 内存是热权威、collection 是低频真相）。
3. **无论哪种形态，输入事件按 tick 合帧**（客户端 20Hz 上行、服务端同 tick 输入合并成一条事件落 MQ）——这是实时网游的 input sampling 标准做法，MQ 持久写路径的量级由此决定。

踩线判据一句话：**fjall 直写是默认；executor 内存是为「帧预算超限 + 已有回放/检查点方案」准备的升级，不是起点**。

游戏服务端三层（prism 连接/aura 逻辑/effector 执行）与房间制的对应、以及帧驱动 vs 消息驱动的缺口，见 PLAN Phase 8 与 partitioning.md §5。

## 外发投递：场域的边界在哪里

场域的事件投递覆盖 Booth ↔ Booth；把消息送到场域外的连接（用户的 WS 长连接）是**外发投递**，由外层的连接平面（prism，Phase 8）承担——aura 不知道 WS 的存在：

```
群聊 channel booth (分区键 c1)
  │  handler 处理完一条群消息后，要发给 channel 内每个在线用户
  ▼
emit("outbound_message", { user_id: "u1", payload: ... })   ← 每个目标用户一条
emit("outbound_message", { user_id: "u2", payload: ... })
  │
  ▼  订阅：连接平面的 outbound 桥（单例消费者，prism 侧装配）
prism 按 payload.user_id 找到该用户的 WS 连接，逐一下发
  │  连接不存在（离线）→ 桥侧落 per-user 离线队列 / 丢弃（应用语义决定）
  ▼
用户浏览器收到推送
```

要点：

- **booth 只 emit，不寻址连接**：`emit` 的载荷带目标 user_id，WS 连接的注册表在连接平面——摊位层永远不需要知道「谁在线、连接在哪」，这同样是「分区键答路由、参数答身份」的边界应用。
- **outbound 桥是普通订阅者**：单例 wildcard 消费 `outbound.*`，无特殊通道——与投影摊位同构，只是它把「投」作为副作用而不是写状态。
- **反向（入站）已解**：客户端消息经 prism 按事件名投进场域（`emit("channel_msg", ...)`，分区键 channel_id 自带在消息里），见第一步的群聊例子。
- **离线用户**：emit 落在持久队列，per-user 的会话/离线逻辑由一个按 user_id 分区的普通摊位（或连接平面的离线队列）承接——是应用建模决策，不是引擎机制。

## 第五步：业务数据导入导出走专用摊位引擎不提供业务数据面通道；与外部存储（S3、文件、外部数据库）的批量数据交互，用一个普通摊位承担：`@on("import_users")` 收一批数据 → handler 内经外部通道写入 → emit 完成事件。与投影摊位同构——同一套事件模型覆盖，不引入第二类基础设施。

## 流式调用：iterate（生成器语义，ADR-0034；一套信封，ADR-0036）

需要顺序输出的工作（token 流、分页拉取、长扫描），生产方用 `iterate` handler——python 里就是一个 `yield` 生成器；无宿主可驱动生成器的语言（steel、nushell、wasm——Rust 写的 wasm guest 在模块状态内映射自己的 `Iterator`，耗尽时在 ABI 边缘投影为信封）写成可重复调用的函数、显式返回信封（ADR-0036 §1：每个 handler 应答同一形状——`done` 恒为布尔，非终止轮带 `item`，终止轮可带 `value`；python 生成器的 `return x` 投影进终止轮的 `value`——宿主语言本就把两者统一）。plain handler 回裸值即可：载体把它包成 `{done: true, value}`（0036 §2）——invoke 就是首轮即终止的流，同一 handler 因此能骑两个动词。python 消费方 `for` 循环原生 `ctx_iterate(...)`（break 经 GeneratorExit 自动 dispose）；Rust 摊位经 `ctx.iterate(target, handler, args)` 拿游标；无析构钩子的 carrier 必须显式 `dispose`。终止/背压/消费方活性由拉取结构内建，不靠约定——这与逐条 emit 的 WS 式形状相对立（sentinel 靠协调、无消费方绑定、无背压）。驻留计时与常规一致：每次拉取重置 idle 计时，流停止（耗尽/dispose）时重武装，`idle_ttl` 照常驱逐。流不是持久的、不可重放；中途驱逐 = 拉取失败（错误值，ADR-0012——失败走 Result，信封内没有第二通道）；需要 at-least-once 的需求属于事件，不属于本原语。典型应用：provider 摊位（python 经 `httpx.stream` 消费 OpenAI SSE → `yield` per token）供 gravity-as-wasm 消费——wasm 侧对外 HTTP 由消费兄弟摊位解决（ADR-0031 的裁决形状）。

## 选型速查

| 需求 | 形态 |
|---|---|
| 用户自己的数据 | 按 user_id 分区的摊位，身份读 `ctx.self_id.key` |
| 多人共享的协作空间 | 按 channel_id/room_id 分区；归属键自带在消息里，发起者身份走参数 |
| 全局观察/审计 | 通配订阅单例摊位 |
| 跨分区统计/反查 | 投影摊位（按聚合维度分区） |
| 请求-响应 | `ctx.dispatch` / `ctx.dispatch_async`（事件点声明），事件优先 |
| 流式顺序输出（token/分页/扫描） | `ctx.iterate` 生产方生成器/信封 handler，消费方原生可迭代对象（ADR-0034）；不是持久流——要 at-least-once 用事件 |
| 外部数据导入导出 | 专用摊位包装 |
| 长时等待外部结果 | timer wheel / 事件回投，不占驻留 |
| 驻留决策 | per-type `idle_ttl`：改状态类不留；共享高频查询短留（缓存形态）；长会话/LLM 调用长留 |
| 推送给在线用户 | emit `outbound_message`（载荷带 user_id）→ 连接平面的 outbound 桥下发 WS；离线走 per-user 队列 |
| 每帧高频状态（游戏房间） | 默认 fjall 直写（整帧合并单次 put）；预算超限才切 executor 内存 + 事件回放恢复 |
