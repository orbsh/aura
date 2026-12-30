# 场域模型（设计细节）

> 自 `https://github.com/orbsh/wiki/blob/main/aura-architecture.md` §5 迁入的实现细节；wiki 保留综述。
> 相关：[存储架构](storage.md)、[事件流转（emit / on 全机制）](event-flow.md)、[数据分区](partitioning.md)、[摊位 API](booth-api.md)、[建模指南](modeling.md)。

## 1. 场域与摊位

Aura 的通信原语是**共享场域**（event realm）而不是 ActorRef 直发：摊位不持有彼此的地址，通过 `ctx.emit` 发布事件、通过 `@on` / `ctx.on` 订阅事件来协作——发射者不知道谁在听，接收者也不关心谁发射。事件寻址调用（`ctx.dispatch` / `ctx.dispatch_async`，ADR-0065 §4）是声明面约束的请求-响应路径；job 派发（`ctx.submit`，ADR-0056）另开临时 realm 干活。两者都不占事件队列。

外部世界（HTTP/WS）的协议处理不在引擎里：网关（如 prism）把外部请求翻成 `emit` 或 `call`，再把摊位的事件/结果翻回协议。Aura 核心只认识事件、调用、摊位与存储，不内建 HTTP/WS 服务器。

**摊位承诺的是调度语义**：按实例键串行、状态住在本类型声明的 collections、失败是值（ADR-0012、ADR-0026）。它不承诺传统 actor 的邮箱模型——per-摊位 mailbox 已退役（ADR-0014），事件投递是 MQ 形态：按 `(event, instance key)` 切分的持久队列加每个订阅类型各自的游标，多个订阅者共享一行事实。驻留也不同于永久邮箱：实例可睡、可驱逐，唤醒靠积压与游标（scale-to-zero）。一句话，参与者是 **MQ 投递、按实例键串行的状态消费者**。

事件名是引用，不是地址：`emit("order:created", data)` 写的是一个事实，接收者集合是运行时的事实（ADR-0012，产出面按 ADR-0065 §1–§2 修订：类型在 `interface_schema.emits` 声明可发布的名字或模式，未声明的 emit 被拒并记 `undeclared-emit`）。事件名是按段组成的序列（`:` 与 `/` 是同一分隔符，规范拼写 `:`；整段 `*` 匹配一段、`**` 任意深度，ADR-0065 §3）。没有任何路由匹配或无法投递的 emit 落入 realm 的 dead ring，那是可观测的审计面（§5）。

## 2. Realm：隔离边界

Realm 是隔离域：一个 realm 拥有自己的类型注册表、事件路由、队列与游标、摊位状态、持久定时器与资源授权。它的身份是一条 `RealmRow`（根 ns 256）、它的键前缀是 `[u32 BE id]`；`NamedRealm` 句柄在构造期绑定前缀，跨 realm 访问不可表达（ADR-0050，详见 [storage.md §4](storage.md)）。

- **`main` 是普通持久 realm**：空库首次启动时创建（id 1）；没有不带前缀的系统 realm。`EngineConfig.realm` 指定 `Engine::start` 打开哪一个（默认 `main`）；其余 realm 经 `RealmSet::open` 按名打开，或经 `register_in` / `call_in` / `emit_in` 等接口访问。
- **打开即创建**：`open(name)` 未命中就分配 id 并写 `realms` 行；销毁删行与整段前缀键，id 水位不回退，永不复用。realm 之间不嵌套。
- **临时 realm**：`RealmSet::create_ephemeral` 铸造 uuidv7，配一个独立的纯内存存储，不写任何行、不占 id 水位。Dispatch（§7）用它承载“定义随任务到达”的工作：声明作为数据进入，realm 建临时域、注册类型、执行 ops、销毁；除帧与 `JobOutcome` 外什么都不越过边界（ADR-0051）。临时 realm 没有 `ctx.submit` 门，不能再派发（ADR-0056）。

联邦裁决（ADR-0013）下节点各自自治：realm 与它的状态住在本节点，不跨节点复制，不做共识或全局放置。跨节点身份认证由部署面的 well-known 协议负责；需要批量交换的外部数据走资源授权（[storage.md §6](storage.md)）或明确的远端调用，不共享存储。

## 3. 摊位类型、实例与生命周期

**类型与实例**。`BoothType` 是类型（蓝图）：名字、body（脚本或远端 body）、订阅声明 `receives`、生命周期与并发声明、钩子表。实例由 `InstanceId { booth_type, key }` 定位，其中 `key: InstanceKey` 是 `Singleton` 或 `Named(String)`（ADR-0042）——不是可被 payload 别名的字符串。**实例键只回答“谁串行处理这条消息”**；存储隔离在类型层（一个类型占一个 ns，见 storage.md §5），实例是类型 ns 里的 document。实例键的选择原则（恒等归属用身份，归属大于身份用归属）见 [partitioning.md §2.1](partitioning.md)。

**body 的形态**。用户面是脚本 body（python、steel、nushell 与 induction 原生子进程）与 `Body::Remote`（摊位运行在 effector 节点，经节点池投递）。Rust 闭包 body 不是用户面，只供引擎内部与测试使用（ADR-0044）：不通过公开接口引入进程内摊位。进程载体可声明帧编码 `json` / `acc`（BoothDef 的 encoding 0 / 1；`cbor` 是退役输入别名，ADR-0064）；嵌入式载体没有链路，声明不生效。

**注册与发布**。`Engine::register`（以及带 realm / 已自省 schema 的变体、`register_decl`）完成一次上传：

1. Host 调一次 `interface_schema()`（或脚本 carrier 从装饰器 / `on` 内建推导并合并显式声明），得到 `receives` / `wildcard_receives` / `emits` / `dispatches` / `hooks` / `lifecycle` / `storage`。
2. 类型身份经 `BoothName`（ns 30）发 id、得到类型 ns `100 + id`；定义行写 `BoothDef`（ns 31），脚本字节写内容寻址的 `CodeBlob`（ns 32，`sha256` 去重，同码同 blob）。
3. 订阅装配进持久 `EventRoute`（ns 25）与内存 `EventRouter`；`storage` 解析成 `StorePlan`（§4）。
4. 同名再注册是热替换：旧版本的路由被撤、驻留实例被回收，下一条消息按新代码冷启动；`interface_schema` 只在上传时自省一次，boot 重载直接用 `BoothDef` 里的 schema 副本，不再问载体。

**生命周期与驻留**。实例按需激活：

| 阶段 | 行为 |
|:---|:---|
| 激活 | 目标实例不存在时创建，绑本类型的订阅路由，运行 `__wake` 钩子 |
| 运行 | 按实例串行执行队列/调用作业；持久状态经 `ctx.store` 落类型 collections |
| 空闲 / 超时 | `idle_ttl` 到期（类型 `lifecycle.idle_ttl` 覆盖，realm 默认 30 秒）或作业超过 `max_exec` 预算时，运行 `__sleep` 钩子、收回驻留执行器并丢弃实例内存 |
| 再激活 | 下一次投递从 collections / `BoothDef` / `CodeBlob` 重建，`__wake` 再跑一次 |

**并发是摊位的声明**（ADR-0046）：`Concurrency::Queued`（默认，一次一个作业，按到达顺序）、`Pool { slots }`（最多 `slots` 个执行器并行，超出排队）、`Unbounded`（一个执行器承载任意多并发；只有能把回复与请求按请求 id 配对的载体——如 induction 子进程——才能用它）。脚本可在 `lifecycle.concurrency` 写数字或字符串 `"unbounded"`；宿主 builder 的声明优先于脚本自省。

**失败是值**。脚本异常、调用超时、作业缺失的 entry 都以错误值回到调用方或被记录；投递到缺失 entry 的队列事件进 dead ring（`DeliveryFailed`）。框架不在宿主里 panic 掉一个作业。

## 4. interface_schema：统一声明面

`interface_schema` 是可选脚本函数，Host 在**上传 / 注册时**调用一次——方向是 Host ← 脚本，纯函数、无 ctx、不反向访问引擎。脚本不写时由 carrier 从装饰器 / `on` 内建推导；显式声明与推导按字段合并，得到一个 schema 值。执行路径不再调用它；`ctx.schema` 读的是 `BoothDef` 里持久化的副本。

schema 的字段（各语言写法见 [booth-api.md](booth-api.md)）：

| 字段 | 形状 | 作用 |
|:---|:---|:---|
| `receives` | `{ "<event>": { "key"?: "<payload 字段>", "resolve"?: {"collection", "index", "probe_field"}, "entry"?, "auth"?, "transient"?, "priority"? } }` | 精确事件订阅；`key` 取 payload 字段定位实例，`resolve` 用索引扫描扇出，两者皆无 = 单例投递（ADR-0038 §3）；`priority` 定同一模式内的订阅者次序 |
| `wildcard_receives` | 模式字符串或 `{ "pattern", "key"?, "entry"?, "auth"?, "transient"?, "priority"? }` 的数组 | 分段通配订阅（ADR-0065 §3：整段 `*` 匹配一段、`**` 任意深度；`prefix.*`、`ui:land*` 这类非整段写法注册期拒绝），默认单例；对象形态可声明 key 寻址、entry 绑定、门禁/瞬态开关与 priority |
| `emits` | 字符串数组（事件名或模式） | 本类型可以发布的事件（ADR-0065 §1）；未声明的 emit 被拒并记 `undeclared-emit`（§2） |
| `dispatches` | `{ "<event>": { "mode": "all" \| "first" \| "read", "required"?, "reply"? } }` | 本类型可以调用的事件点（ADR-0065 §4）；`ctx.dispatch` / `ctx.dispatch_async` 的声明面，`read` 至多一订阅者、`required` 必须有人听（注册面每次变更后校验） |
| `hooks` | 字符串数组 | 保留生命周期钩子：`__sleep`、`__wake`、`__on_timer`；与订阅分开，不进 `receives`，外部不能作为事件发射 |
| `lifecycle` | `{ "idle_ttl"?, "max_exec"?, "concurrency"? }` | 驻留 TTL、单作业执行预算、并发模式；TTL 与预算接受带单位字符串（`300s` / `5m` / `2h`）或秒数 |
| `storage` | `{ "collections": { "<name>": <CollectionSchema 及其 indexes / reduces> } }` | 类型声明的 collections；解析成 `StorePlan` 后才可 `ctx.store`，见 [storage.md §5](storage.md) |

`entry` 表示“订阅的事件名”与“body 里被调用的函数名”不同（如 `ui:add-to-cart` 绑定到 `add_to_cart`）；`auth` 标记只服务有绑定用户的发送方；`transient` 把投递从持久 MQ 改成实例队列（§5）；`priority` 排同一模式内的订阅者。`emits` 由类型声明且未声明的 emit 被拒（ADR-0065 §1–§2）；寻址调用是事件寻址的 `ctx.dispatch` / `ctx.dispatch_async`（§4），场域面 `engine.invoke` 仍可按 `handler` 直达。

## 5. 事件投递

完整机制（声明 → 登记 → 匹配 → 投递 → 消费 → 保留、键空间布局与行形状）在 [event-flow.md](event-flow.md)；这里只列场域层的约束与语义：

- **队列先于消费者**：一次 emit 按匹配到的路由解析出切片（`InstanceKey::Singleton` 或 `Named(key)`），按 `(具体事件名, 切片)` 去重写入 `MqData`（ns 22）；多个类型订阅同一事件是 `EventRoute` 多行、各自游标读同一行，事件只落一份。
- **路由解析三形状**：单例、payload 字段（`key`）、访问方法扫描（`resolve`：按 collection/index 用 `probe_field` 值扫索引，命中行主键逐个成为目标实例，天然一对多）。字段缺失或类型不对是畸形事件，落 dead ring（`MissingKeyField`），没有 `__default__` 兜底（ADR-0038 §4）。
- **消费位置主语是类型**：`MqCursor`（ns 23）的主键第三段是 `booth_id`（ns 30 的唯一类型字典），不是实例键；一个类型的全部实例共享该类型的订阅配置，各实例各读自己的切片。同一实例串行、异实例并行。
- **保留承诺**：水位线是**活跃订阅者游标的最小值**，分母由持久 `EventRoute` 注册表决定；写入路径做压缩（删水位线之下的行）。游标超过全局 `cursor_ttl`（默认 30 天）未活跃则退出分母、其积压作废；游标行不删，避免重放。`ctx.queue.depth(event)` 读 MqData 上 live `Count` reduce 的计数；`ctx.queue.skip_to_head(event)` 把本实例游标跳到写头（泄压阀）。
- **持久 vs 瞬态投递**（ADR-0058 §1）：默认 `durable` 走上面的 MQ（有行、有游标、可重放）；声明 `transient` 的路由不写 `MqData`、不推进水位、没有游标，直接把作业交给目标实例自己的队列（at-most-once，按实例保序，找不到目标只计数/记日志）。一次 emit 可以同时命中持久订阅者和瞬态订阅者，各按自己的声明保留。
- **通配**：模式是前缀加 `*`（如 `order.*` 匹配以 `order.` 开头的名字，不匹配 `order` 本身；`ui:*` 同形）；消费循环每轮把前缀展开成已注册的具体事件名，新事件名自动加入。通配声明默认投递到类型单例实例；对象形态带 `key` 时按字段寻址。
- **dead ring**：realm 内的有界内存环形缓冲，重启即空，收“没送达的事实”作诊断输出，如 `NoRoute`、`BrokenRoute`、`MissingKeyField`、`NoTarget`、`AppendFailed`、`DeliveryFailed`。它不是可重试队列。

没有内建的 join / batch / debounce 触发原语：需要跨事件窗口的逻辑由摊位的持久状态与多入口 handler 自己组织；投递语义只有 durable（队列重放）与 transient（即时作业）两种。

## 6. ctx：ambient 执行上下文

`ctx` 是一个在装载期绑定一次的 ambient 名称空间（ADR-0043）——宿主提供给脚本的名字都住在 `ctx` 里，脚本提供给宿主的东西（handler、`interface_schema`）住在模块命名空间，只通过 `@on` / `ctx.on` / 导出约定到达宿主。处理函数的载荷走参数位，`ctx` 不是要手动穿线的参数；处理函数内部按裸名引用 `ctx`。

| 成员 | 语义 |
|:---|:---|
| `ctx.self` | 本次激活的身份 `{ booth_type, key }`；单例的 key 渲染为空字符串（结构变体，不是哨兵串） |
| `ctx.origin` | 这条队列投递的 emitter（说话人）；调用方直接寻址的作业没有这个成员——缺失表示“没有人”，不是空串 |
| `ctx.receives` | 本激活绑定的订阅表（只读自省） |
| `ctx.emit({"event", "data"})` | 发布事件进场域 MQ 面；emitter = 本摊位类型名，fire-and-forget |
| `ctx.on(event, handler)` | 订阅原语，**仅激活期合法**；`@on` / `on` 是它的糖；`__` 前缀保留给生命周期钩子 |
| `ctx.store(op)` | 一条 okm Collection 指令，作用于本类型声明的 collections（storage.md §5） |
| `ctx.schema(arg)` | 本类型持久化的 `interface_schema` 副本（反射用） |
| `ctx.resource({...})` | 外部耐久数据的授权面（git / object / archive / sql；[storage.md §6](storage.md)） |
| `ctx.dispatch({"event", "args"})` / `ctx.dispatch_async({"event", "args"})` | 事件寻址调用（ADR-0065 §4）：同步返回 `{booth_type, instance_key, ok\|err}` 条目列表；异步立即返回 realm 铸的 call id，完成作为新作业落到调用方的 `reply` 入口 |
| `ctx.queue.depth(event)` / `ctx.queue.skip_to_head(event)` | 本实例在该事件队列上的积压点读 / 游标跳到写头 |
| `ctx.timer.register({"at_ms", "tag", "durable"})` / `ctx.timer.cancel({"timer_id"})` | 命令式定时；`durable: true` 落 `TimerEntry`（ns 27）并跨重启重建，触发以 `__on_timer` 作业携带 tags 列表 |
| `ctx.iterate.start` / `next` / `dispose` | 拉取类型化的流（ADR-0034 / 0036），`stream_id` 只归发起实例可见 |
| `ctx.submit(job)` | 场域唯一允许摊位派发 job 的门（ADR-0056，ADR-0065 §5 改名）；见 §7 |
| `ctx.stop.poll` / `ctx.stop.clear` | 协作式停止位（ADR-0047）：激活在自带边界上读，决定是否提前结束本次作业 |

不在 `ctx` 上的能力：`interface_schema()` 是上传期契约（执行中的摊位只读 `ctx.schema`）；函数的 return 是语言原生行为，Host 把它作为调用的结果；HTTP/WS 属于网关或资源面；`sleep` 与事件组合模式没有专用原语，定时用 `ctx.timer`，跨事件聚合用持久状态。各语言函数签名、参数编码与 carrier 差异见 [booth-api.md](booth-api.md)。

## 7. 直接调用、流与 job 派发

**`ctx.dispatch` / `engine.call`**。调用是点对点的请求-响应，不进事件队列：脚本面按事件寻址（`ctx.dispatch(event, args)` / `ctx.dispatch_async`，目标是本类型 `dispatches` 声明的事件与订阅它的路由，见 ADR-0065 §4；`ctx.invoke({type,key,handler})` 已退役）；场域面 `engine.call` 仍按 `{type, key, handler, args}` 直达 handler，作业入目标实例的队列或并行槽位，由该实例的并发声明决定排队还是重叠。热路径（`CallSpec` 默认 `Hot`）在调用方任务上等 oneshot，超时是失败值；冷路径（`Cold`）登记一个 `Pending` 调用 id 后立即返回，结果以后经 `resolve_call` 回来——realm 只做关联，不保存会话/续体快照（恢复由上层如 gravity 的会话负责）。超时与中断都作为失败值返回，不 panic；`stop_interrupt`（ADR-0047 阶段二）可以把正在等待的调用变成终局的中断值。

**停止位**。停止不是又一条事件：`stop_set` 给一个激活置位，运行中的脚本通过 `ctx.stop.poll` 在自选边界读到并收尾；`ctx.stop.clear` 清位，避免残留到下一次激活。它是协作式信号，不抢占正在执行的宿主调用。

**流（iterate）**。`ctx.iterate.start / next / dispose` 把生产者的生成器/游标拉成逐个值；流动词也是请求帧，与 `invoke` 共用同一套信封（ADR-0036）。`stream_id` 属于发起它的实例，流不跨实例；实例驱逐或 realm 销毁时流随之失效（ADR-0034）。

**job 派发（`ctx.submit`）**。工作没有预注册定义时，摊位把一份 job 交给 realm 的门：参数就是 effector 的 job 信封（id、scope、ops、resources、placement），门用调用者的 `ctx.self` 回填 `booth`，realm 先做整体预检，再铸造临时 realm、在其中注册随任务带来的声明（调用者 realm 已注册的同名类型会被种子化进来，调用方不必重复上传），按顺序执行 ops，最后销毁临时 realm，返回 `JobOutcome`（job、booth、realm、placement、nodes、ops、destroyed）。job 的 realm 没有门，不能再派发；这条桥只有一个阻塞调用、一个结果，没有进度、流式或取消句柄。

**远端摊位与节点池**。`Body::Remote` 的摊位由节点的 effector 执行，节点是部署连入 venue 的节点池成员（ADR-0053；机器身份即地址，ADR-0054）；每个引擎一个节点池，所有 realm 共享，job 的临时 realm 只看到其 placement 允许的节点（ADR-0051）。远端调用的等待与关联挂在节点的连接上，按调用 id 配对，跨 realm 共享不丢回包；代码引用由 `code_base_url` + `sha256` 组成（ADR-0027），在 realm 的 `code_base_url` 未配置时远端类型在派发时返回错误值。

## 8. 状态、隔离与跨分区查询

摊位状态属于类型，不属于实例的内存：同一类型的所有实例共享类型 ns，可以互相 scan / reduce（[storage.md §5](storage.md)），所以**同类型的跨实例聚合是普通查询**，不再需要专门的投影摊位；跨类型的聚合仍用投影摊位（订阅事件流维护聚合视图）。

没有跨分区的通用 JOIN：实例之间不能直接读彼此的 collections（跨类型被 ns 隔离，同类型实例间的“实例隔离”只是路由串行化而非存储隔离——存储隔离的单位是类型）。需要在查询时发散再汇总的 scatter-gather 不推荐（不知道参与者集合、延迟取最慢者）；偶发的 ad-hoc 分析不在引擎内建路径，引擎只有单个 okm/fjall 实例，没有列式导出通道。外部批量数据的导入导出由普通摊位承担（读/写资源或外部通道），与投影摊位同构，是同一套事件模型里的参与者，不是第二类基础设施（见 [modeling.md](modeling.md)）。

## 9. 设计定位

**既不是传统 Actor 框架，也不是 CSP**：没有 ActorRef 一等收件箱（事件队列 + 按类型游标是路由之下的串行化与保留机制，不可寻址）；没有显式类型化 channel 与 rendezvous；没有监督树、Stash 或跨分区全局顺序。保留的是摊位的封装性——状态按实例键隔离路由、单实例串行、失败是值——并把**事件总线升格为主通信原语**（ADR-0012/0014）。

**与外部 MQ/缓存/数据库的关系**：事件平面是同一 okm 引擎内的表（`MqData` / `MqCursor` / `EventRoute`），不是外部 MQ 组件；保留由游标水位线与 `cursor_ttl` 的承诺约束，没有外部 broker 的消费组、重平衡或死信队列。摊位状态与定义在同一存储面（[storage.md](storage.md)），所以没有外部缓存或数据库与引擎之间的状态同步；边界上的耐久数据是显式的资源授权：文件类 store 由节点传输，SQL 是远程 PostgreSQL 查询（ADR-0062），字节不经过 aura 的引擎。

**运行形态**：单二进制、嵌入式存储、多语言载体（python / steel / induction / 远端 effector），单节点自治；联邦节点之间不复制数据、不跑共识，身份由 well-known 协议认证。网关负责 HTTP/WS 与连接生命周期，引擎只处理 realm 内的事件、调用、派生 realm 与存储。
