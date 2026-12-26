# 存储架构（设计细节）

> 自 `https://github.com/orbsh/wiki/blob/main/aura-architecture.md` §3 迁入的实现细节；wiki 保留综述。
> 相关：[场域模型](realm.md)、[事件流转 §7 键空间布局](event-flow.md)、[数据分区](partitioning.md)、[摊位 API](booth-api.md)；引擎对比见 wiki [`kv-storage-engine.md`](https://github.com/orbsh/wiki/blob/main/kv-storage-engine.md) 与 [`redis-critique.md`](https://github.com/orbsh/wiki/blob/main/redis-critique.md)。

## 1. 一个存储面：一个 okm 引擎，一个目录

Aura 不在 okm 之下再造一层存储抽象。`aura-realm` 只绑定 okm 的引擎句柄，往下的一切都走 okm 的 `VirtualStorage` / `Collection` 接口：事件平面、摊位定义与代码 blob、摊位状态、realm 表、持久定时器与资源授权全在这一个实例里（ADR-0025 Plan A、ADR-0037）。值是 okm 原生值（`okm_value::Variant`），不是序列化文本（ADR-0018）。

**引擎选项**：`memory`（测试与临时 realm）与 `fjall`（纯 Rust LSM，本地单目录）。`slate` 只有配置形状——`aura.kdl` 里 `data { engine "slate"; s3 { … } }` 能被解析，但 `EngineConfig::try_from` 按名拒绝（okm 的 S3 adapter 未落地），没有任何代码路径打开 SlateDB。`fjall` 需编译期 feature，未带 feature 时启动报错，不静默回退。

**一个 fjall 数据库，一个 keyspace**：所有持久 realm 共用同一个 okm 引擎（fjall 数据库里的 `aura_mq` keyspace），靠 realm id 的 `[u32 BE]` 前缀隔离，不打开第二个数据库——fjall 对同一目录按进程加锁，第二次 `open` 直接 `Locked`（ADR-0050 §2）。`MqStore` 的 realm / 类型句柄只是共享引擎句柄上带前缀的视图；句柄是共享的 cheap-clone，不套外层 `Mutex`（ADR-0030）。

**表定义住在代码里**：`#[derive(KeyEncode, DocumentEncode)]` + `#[ok_ns(N)]` + `#[ok_index]` / `#[ok_reduce]` / `#[ok_partition]`，schema 是编译期 DDL；脚本类型声明的 collections 走运行时 `StorePlan`（见 §5），与静态路径写同样的字节（okm ADR-0025 的 byte-equality 契约）。键/值布局的权威表在 [event-flow.md §7](event-flow.md)，权威定义住代码注解。

## 2. 为什么是嵌入式 KV

摊位状态是 KV 模式：点查、索引前缀扫描、声明的 reduce（同类型跨实例聚合就是类型 ns 内的普通 scan/reduce）。关系代数和查询优化器不在这条路径上，所以不引入 SQL 服务；把引擎嵌在进程内也免掉了外部进程边界、双重缓存、连接池和多一套运维面。

没有外部缓存/数据库（例如 Redis）的原因有三条，都是结构性的而不是偏好：状态要随计算同生并扛住 scale-to-zero——实例从内存驱逐后状态仍在磁盘（Fjall 的 SSTable），外部内存服务既背着账单又把淘汰权交给别人；外部进程把每次读写变成 RESP 与网络往返，而摊位状态本来在同一个进程里；外部服务多一条发布流水线、连接管理、缓存击穿与单线程事件循环的故障面。

**没有复制，也没有共识**：引擎是单节点自治的；联邦裁决（ADR-0013）下状态不跨节点复制，数据留在它的家节点，登录态与用户数据同理，不做全局同步。跨节点身份由 well-known 协议在部署面认证，批量数据交换走摊位与资源面（§6），不走共享存储。

**SlateDB + S3 是未落地的配置方向**：`data { engine "slate"; s3 { … } }` 的形状已定，adapter 未落，本仓库没有代码路径打开它；它不是默认路径。存入对象存储的设想是把复制交给 S3、冷数据退化到对象读，但目前的运行形态是本地 Fjall。

## 3. 数据放在哪里

| 数据 | 位置 | 说明 |
|:---|:---|:---|
| Realm 目录 | 根 ns 256 `RealmRow` | 每个持久 realm 一行：`id → (name, created_at)`，`by_name` 索引，`HighWater(id)` 发号（ADR-0050） |
| 事件平面 | realm 前缀下 ns 20–25、27 | `EventName`、`InstanceKeyRegistry`、`MqData`、`MqCursor`、`EventRoute`、`TimerEntry`；布局见 event-flow §7 |
| 布局版本标记 | ns 26 `PlaneVersion` | 单行标记，首 boot 种子、此后每次 boot 校验（ADR-0040 Update；后续裁定由 per-table faces 取代，该项尚未实施，当前代码仍校验此标记） |
| 摊位身份与定义 | ns 30 `BoothName`、31 `BoothDef`、32 `CodeBlob` | 类型 id 与数据 ns 的分配、定义行、内容寻址的代码字节（ADR-0026、ADR-0027） |
| 摊位状态 | 类型 ns `100 + booth_id` 内的 collections | 类型声明的 collection/document；所有实例共享类型 ns，实例只是 document（ADR-0026 §2） |
| 资源授权 | ns 36 `Grant`、38 `ResourceSecret` | 外部耐久数据的授权与凭据（ADR-0048/0049/0062；见 §6） |
| 物理分区注记 | `#[ok_partition(1)]` 只在 `MqData` 上 | okm 引擎的 compaction 分组，与事件面的“切片 = instance key”是两回事（ADR-0041） |

## 4. Realm：一行一个域，id 是键前缀

Realm 的身份是 `RealmId`：`Persisted(u32)` 来自 `realms` 表，单调分配、永不复用；`Ephemeral(u128)` 是进程内铸造的 uuidv7，从不写存储、没有前缀。两类 id 的 serde 形状是带 tag 的相邻枚举（`{"kind": …, "id": …}`）——标签在编码里，同一个数字落在两个 tag 下是两个不同的域（ADR-0050 §1）。

**根表**：`RealmRow` 住根 ns 256，`id → (name, created_at)`，`by_name` 文本索引供按名打开用，`HighWater(id)` 是持续向上的 id 水位——删掉 realm 的行后水位不回退，所以被销毁的 id 不会发给新 realm。`RealmSet::open(name)` 命中就返回已有句柄，未命中就分配下一个 id 并写行：**打开即创建**；`main` 是普通持久 realm（空库第一次启动分配 id 1），没有不带前缀的“系统 realm”（ADR-0050 §4）。

**前缀即隔离**：持久 realm 的键是 `[u32 BE id][ns 2B][slot…]`，一个 realm 的全部键是它 id 四字节下的一段连续区间。`NamedRealm` / `MqStore` 句柄在构造期绑定前缀，一个域里的代码拿不到另一个域的句柄；跨域访问在类型上不可表达。

**销毁**：`destroy` 先丢掉内存里的 realm 句柄（实例、executor、streams、在途调用随之结束），再删根表中的行与该前缀的整段键；id 水位仍记得它，因此永不复用（ADR-0050 Consequence）。临时 realm 的 destroy 只有前半步：它没有行也没有前缀，丢弃句柄就是全部。域之间不嵌套（ADR-0050 §7）：临时 realm 不能再建 realm。

**临时 realm（job 作用域）**：`RealmSet::create_ephemeral` 铸造 uuidv7、配一个独立的 `MqStore::mem()` 引擎；它没有行、不占 id 水位、没有任何持久化。Dispatch 用它承载“定义随任务到达”的工作（ADR-0051）：声明作为数据（类型名、body、storage、calls）随 job 进入，realm 建临时域、在其中注册类型、执行 ops、最后销毁，只有帧与 `JobOutcome` 越过边界。持久 realm 是唯一持有 `ctx.dispatch` 门的域；临时 realm 的门是 `None`，因此不能继续派发（ADR-0056）。

## 5. 摊位状态的存储：类型 ns 与 collections

**类型 ns 分配**：注册一个类型时，`BoothName`（ns 30）的唯一字典给它发 `booth_id`，并分配数据 ns `100 + booth_id`；号位单调、永不复用。类型定义写在 `BoothDef`（ns 31）一行里：`name`、`language`、`encoding`（0 = json、1 = acc）、`idle_ttl_secs`、`code_sha256` 指针，以及 introspected schema 的动态段；代码字节写 `CodeBlob`（ns 32），键是 `sha256` 的 32 字节，同码重注册去重，内容寻址即不可变的版本身份（ADR-0027）。

**schema 上传一次**：注册时 host 通过 `carrier::introspect` 调一次 `interface_schema()`（脚本声明的 receives、wildcard_receives、hooks、lifecycle、storage 都在里面），解析出的 schema 随 `BoothDef` 持久化；执行路径永不重新自省——boot 重载直接用存储里的 schema 行（行赢）。注册的副作用链在 `crates/realm/src/store_exec.rs` 的 `StorePlan::from_schema`：取类型 ns 与持久 schema 副本，把 `storage.collections` 解析成 collection schema、索引/reduce 槽位，组装成类型的存储路由表。

**ctx.store 的唯一接口**：摊位持久化只有 `ctx.store(op)` 一套指令，`op` 是一条 okm Collection 语义操作（collection 名 + 操作 + 参数），由 realm 在类型 ns 上重建 `DynamicCollection` 执行，返回 `DynamicValue`。操作集是 `put_document`、`get_document`、`delete_document`、`put_fields`、`get_fields`、`delete_fields`、`scan`（按声明的索引）、`reduce_get`（按声明的 reduce 组读）；寻址绑定本类型的 ns，跨类型访问不可表达（ADR-0026 §3）。没有第二套按实例点的状态 API，也没有摊位自定义的另一张表——集合名称必须在类型自己的 schema 里声明，否则执行报错。

**静态表与动态集合同字节**：框架自己的表（§3）是编译期 derive 的静态 collection；摊位类型的 collections 是运行时 `DynamicCollection`，两者遵循 okm ADR-0025 的 byte-equality——同样的 collection schema 写出的键/值字节完全一致。schema 在注册期上传并编译成 `StorePlan`，运行期只消费它；类型的所有实例共享一个 ns，同类型跨实例聚合就是该 ns 上的 `scan` / `reduce_get`，类型之间的隔离由 ns 前缀保证。

**状态与驻留分离**：实例的驻留内存（解释器、临时变量、流会话）可以丢弃；持久化的唯一承诺是类型 collections 里的行（以及框架自己的元数据表）。实例驱逐后下次激活从 collections 重建；定义与代码同样从 `BoothDef` / `CodeBlob` 读回。临时 realm 的类型 ns、定义与 collections 全部落在它的内存引擎里，销毁即消失。

## 6. 边界数据面：资源授权

外部耐久数据不写进 aura 的 okm 引擎——它在别处的 store 里（git 仓库、对象桶、归档库、远程 PostgreSQL）。aura 里只存**授权**与**凭据**：`Grant`（ns 36）按 kind 一行（行键 `disc + 序号`）描述 base、mode、desc、secret name；`ResourceSecret`（ns 38）存该授权指名的钥匙；两者分居不同 ns 使“读授权的代码读不到钥匙”成为 schema 事实（ADR-0048/0049）。

`KINDS = [git, object, archive, sql]`：前三个是文件类机制，节点负责传输，store 保存自己的历史（版本表已随 ADR-0049 退役）；`sql` 只支持远程 PostgreSQL，由节点执行语句并返回 `{columns, rows, rows_affected}`，不搬任何字节，本地数据库被视为部署面的 mount 而非 grant（ADR-0062）。文件类的租户前缀由框架按 `Instance.owner` 组合成 `<base>/<tenant>/<kind>/<remote>`，脚本不能自己指定前缀；`ctx.resource` 是摊位触碰这些外部数据的唯一面，凭据永不下发给脚本。

## 7. 键空间纪律

事件面与 meta 面的低位块是编译期固定号段：事件面 20–29、meta 面 30–39、摊位类型从 100 起；根表 256 在所有框架段与摊位段之上。号位永不复用：一个 ns 一旦属于某张表，就不再给另一张表；新框架表从空段取号并同步 [event-flow.md §7](event-flow.md)（双语）。任何 `#[ok_ns]` / `#[ok_partition]` 注解改动必须同步该页——权威定义住代码。

键是定宽二进制段、无文本分隔符；开放词汇（事件名、instance key）不占真实 ns，走代理 id 字典：`EventName`（ns 20）与 `InstanceKeyRegistry`（ns 21）；封闭词汇（摊位类型）才配真实 ns（`BoothName` ns 30）。字符串文本索引是无长度前缀的变长末位字段，查询按前缀扫行再逐行比较精确值。完整字段布局与发号/reduce 形态见 [event-flow.md §7](event-flow.md)。

`PlaneVersion`（ns 26）是当前代码里的布局版本闸门：首 boot 写入标记，此后每次 boot 校验，版本不匹配即拒绝启动并给出清库指引——低段重编号后旧行不能按新表读，这一失败必须是启动错误而不是静默误解码（ADR-0040 Update）。ADR-0040 后来裁定由 per-table 的 version face 取代这个标记（2026-11-09），该单位尚未落地，因此 boot 仍走此闸门。

## 8. 配置面：一个存储平面

```kdl
// aura.kdl
node {
    id "home-node"
    realm "main"
    code_base_url "https://files.example/aura/code"   // 可选；远端代码引用的前缀
}
data {
    engine "fjall"        // memory | fjall；slate 只在配置形状里存在
    path "/var/lib/aura"
}
mq {
    cursor_ttl "30d"      // 事件游标保留承诺，必须带单位 s/m/h/d
}
```

CLI 用 `aura --config <path>` 读这份文件；不带 `--config` 时用默认值（`memory` 引擎、realm `main`）。`node.realm` 由 `Engine::start` 打开为引擎的主 realm；其余 realm 经 `RealmSet::open` 按名打开，或经 `register_in` / `call_in` / `emit_in` 等带 realm 名的接口访问。`data.path` 对 `fjall` 是数据目录（缺省时落到临时目录下 `aura-{node_id}`）；`cursor_ttl` 缺省 30 天，写裸数字被拒绝。`venue` 事实不属于 KDL：它由拥有引擎的嵌入方（网关）以 `EngineConfig.venue` 程序化注入，引擎不读其内容（ADR-0061 §3）。`slate` 的 `s3` 块只为配置形状解析，`EngineConfig::try_from` 会按名拒绝该引擎。

## 9. 重启、恢复与销毁

**Boot**：按配置打开 okm 引擎（`memory` 或 `fjall`）→ 校验/写入 `PlaneVersion` → 打开配置的主 realm（空库时创建 `main` 行）→ 从该 realm 的 `BoothDef` 行重放全部类型注册（带存储的 schema，不再自省）→ 启动轮盘与驱逐器。事件路由、游标、队列、类型状态、持久定时器都在同样的表里，随引擎恢复。

**驱逐不是丢数据**：空闲实例（`idle_ttl`，类型可覆盖，默认 30 秒）或超出 `max_exec` 预算的作业会被收回驻留；收回只丢弃可重建的内存态，类型 collections 里的行与 `BoothDef`/`CodeBlob` 不受影响，下次激活再建实例。持久事件的整理由游标水位线与 `cursor_ttl` 的保留承诺约束（ADR-0039 §2）；瞬态投递（ADR-0058）本就不落行，不在恢复范围。

**存储清库**：布局版本不匹配时启动失败并提示清除数据目录后重新注册类型——旧布局的定义、代码 blob 与队列都不能按新表解读。没有跨版本的自动迁移路径。

**销毁**：销毁持久 realm 会删除它的行与整段前缀键；销毁临时 realm 只丢内存句柄。域外的外部数据（资源 grant 指向的 store）不属于 aura 的销毁范围。
