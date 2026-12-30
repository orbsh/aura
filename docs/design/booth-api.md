# 摊位 API（脚本语言参考）

> 每种语言的脚本契约与 host 函数。中文为主，英文版成对：[English](booth-api-en.md)。
> 执行模型与设计背景见 [realm.md](realm.md)；自省机制见 [interface_schema](realm.md#4-interface_schema统一声明面)。

## 生命周期（三条线分离）

```
上传（set）     独立生命周期，可以永远不执行
  └─ Host 自省一次（调 interface_schema()，或从 @on 装饰器推导）
  └─ 元数据（receives/wildcard_receives/lifecycle）提取后持久化（BoothDef 表，数据面 okm 实例——ADR-0025）
  └─ receives 派生投递路由（事件 → 类型 + key 字段）
执行            每条消息：加载脚本（最新版本）→ 按事件名寻址 handler → 执行
  └─ 永不调用 interface_schema —— schema 已是 BoothDef 表里的静态记录
版本变更        新 set 重新自省一次、更新持久化元数据与路由；此前旧元数据治理
```

## 事件驱动模型（多入口）

一个 Booth 类型是**多入口**的：`@on` 装饰器（steel 为 `on` 函数，induction 为 schema 手写）声明每个 handler 监听的事件，事件名就是 handler 的寻址名。没有单一入口——单入口模型下 emits 是多出口而入口只有一个，不对称；多个 handler 的事件共享逻辑被迫拆成多个摊位复制底层代码。

```python
@on("add_to_cart", key="user_id")   # instance key 在装饰器上声明
def add(args): ...

@on("remove_from_cart")             # 无 key → 单例消费者
def remove(args): ...

@on("order:*")                      # 整段通配符 → wildcard_receives，单例
def audit(args): ...

@on("ui:*", auth=True)              # 带门禁的通配符：{"pattern": "ui:*", "auth": true}
def draw(args): ...
```

通配符是**分段整段**（ADR-0065 §3）：事件名按 `:` 或 `/` 分段（两者同一分隔符，规范拼写 `:`；`.`、`-`、`_` 是段内普通字符，`order.created` 是一个段），整段 `*` 匹配恰好一段，`**` 匹配任意深度（零或更多段）；`ui:land*`、`*foo`、`order.*` 这类非整段写法在注册期拒绝。它在 `wildcard_receives` 里的条目是一个自带开关的对象——`{"pattern": …, "auth": true}`——于是「只服务有绑定用户的发送方」这个门禁在通配符上也表达得出来，不只能挂在精确事件上；只写模式字符串仍按「零开关的声明」读取。

**投递语义：事件队列，不是实例内的 queue**。事件不属于任何 Booth——`emit("add_to_cart", data)` 把事件写入 `add_to_cart` 事件的队列；`@on` 声明了 `key` 的队列按 `(event, partition)` 分区（key 字段值取自事件数据），没声明 key 的队列按 event 单队列。一个队列可以有**多个订阅者**（多个摊位类型监听同一事件——一对多是结构性的，不是 fan-out 模拟）。摊位实例按自己的 `@on` 声明订阅队列，per-subscription cursor 保证同一实例串行消费，实例不拥有队列。

**emits 声明，未声明的 emit 被拒（ADR-0065 §1–§2）**：类型在 `interface_schema` 的 `emits` 数组声明它可以发布的事件名或模式；`ctx.emit` 一个未声明的名字不路由（无队列行、无投递），脚本面看到错误值，dead ring 记一条 `undeclared-emit`。接收者集合仍是运行时事实——声明了却没人订阅的 emit 是 dead ring 的 `NoRoute`。载体从源码推导字面 emit 调用点（python 由 AST 收 `ctx.emit` 的字面 event 并入 schema，steel 只收 `@on`、其余靠显式声明）并与显式 schema、SDK 自己的声明合并。宿主侧发布（`Engine::emit_in`、作业帧、定时器的 `__on_timer`）不在声明之内。

**interface_schema 隐式生成 + 显式合并**：carrier 在模块组装时生成隐式的 `interface_schema`（`receives` 从 `@on` 参数收集、通配符入 `wildcard_receives`、`emits` 收字面 emit），与脚本显式声明的部分 schema 按字段合并——装饰器提供 receives，手写部分提供 lifecycle 等装饰器表达不了的元数据，两者共存不互斥。合并后的单一函数就是 aura 唯一调用的入口。Rust 经 induction-guest 的 Guest builder 从同一注册表装配（`.on`/`.hook` 声明即 schema——ADR-0043 §5，PLAN 4.21）；steel/python 由 carrier 收集器装配；nushell/induction 原生子进程手写应答。

**dispatches 与两个调用面（ADR-0065 §4）**：`interface_schema.dispatches` 声明本类型可以调用的事件点——`{event: {mode: all|first|read, required?: bool, reply?: entry}}`（`mode` 必填；`read` 点注册期至多一个订阅者，`required` 点在每次注册面变更后必须有人听，否则拒绝并点名）。订阅者按模式特异度（精确名 → 含 `*` 无 `**` → 含 `**`，逐段字面优先）、再 `priority`、再声明顺序排序；`all` 收集每个回答、`first` 在首个非 null 成功处停、`read` 是唯一实现点。异步完成是一条新激活（局部变量不保留，状态在 `ctx.store`；中途驱逐不丢持久状态，session 类型丢隐式状态）。

## 通用契约（所有语言）

一个脚本摊位 = **一个源文件** + **handler 函数集**：

| 函数 | 必需 | 作用 |
|------|------|------|
| handler（多个 `@on` 函数） | 是 | 消息处理入口；事件名映射为函数参数。事件投递与 `ctx.dispatch` 都按声明的事件/entry 寻址 handler；场域面 `engine invoke(target, handler, args)` 仍按 handler 名直达 |
| `interface_schema(args)` | 可选 | 手写元数据（lifecycle）；缺省时由装饰器推导 |

**执行契约**：JSON 参数进（单参数，已解码的结构化值），JSON 可序列化值出；失败以错误值上抛（各语言原生异常/error），Host 转为 error value，绝不 panic。

**Host 函数**（ctx bridge，Phase 2.5）：脚本内可调用以下名字的函数——每个接受一个 JSON 参数，返回 JSON 值：

- `ctx.emit({"event": ..., "data": ...})` → 发布事件进 MQ 面（ADR-0043 §2；emitter = 类型名，实例无关；fire-and-forget——成功返回 Null，坏形状/引擎已停是错误值）
- `ctx.on(event, handler)` → 注册原语（ADR-0043 §3；`@on`/`on` 是它的糖）：**仅激活期合法**（body 运行期），handler 相位调用 = 错误值。`__` 前缀事件是保留 lifecycle 钩子（仅 `__sleep`/`__wake`），入 schema 的 `hooks` 数组、不进 receives
- `ctx.receives` → 激活注册表（只读，任意相位可读——"我绑了什么"的自省）
- `ctx.store(op)` → 操作结果（一条存储指令：collection 名 + 操作 + 参数，作用于**本类型声明的 collection**——ADR-0026 §3；存储寻址绑定类型的 ns，跨类型访问不可表达；类型未声明 storage schema 时报错——没有 ctx.store 面）
- `ctx.schema(arg)` → 本类型持久化的 interface_schema 副本（handler 对自身声明形状的反射）
- `ctx.self` → 本次激活的身份，`{"booth_type": ..., "key": ...}`；单例的 key 渲染为空串（ADR-0043 §2、ADR-0042——是结构，不是可被 payload 别名的字符串）
- `ctx.origin` → 这条投递的说话人（队列行里记录的 emitter）；调用方直接寻址的作业**没有**这个名字——缺失表示「没有人」，不是空串
- `ctx.resource({"op": ..., "kind": ..., "remote": ...})` → 本类型可用的耐久数据面（ADR-0048/0049）：`kind ∈ git | object | archive`（这三个是文件类——数据库用下面的 `query` 问），租户来自 `Instance.owner`、脚本不能命名；返回路径或 store 的引用，凭据永不下发
- `ctx.resource({"op": "query", "kind": "sql", "sql": ..., "params": [...]})` → 在已声明的远程数据库上跑一条语句（ADR-0062，只支持 PostgreSQL），答 `{columns, rows, rows_affected}`，行按列名键；`ro` 让它跑在 READ ONLY 事务里，写由服务器拒绝。不搬任何东西、也不回路径——数据库是被问的，不是被搬的
- `ctx.dispatch({"event": ..., "args": ...})` → 事件寻址调用（ADR-0065 §4）：事件必须在本文类型的 `dispatches` 里声明；同步跑一轮，返回 `{booth_type, instance_key, ok|err}` 条目列表（失败是 `err` 条目，不是省略；截止期到了未答条目是 `err`；模式 `first` 在首个非 null 成功处停止）。`ctx.dispatch_async({"event", "args"})` → 立即返回 realm 铸的 call id（字符串），完成作为新作业落到调用方实例的 `reply` 入口（载荷 `{call_id, event, entries}`；声明没有 `reply` 时按名字拒绝）
- `ctx.submit(job)` → 把 job 信封交给 realm 的门（ADR-0056，ADR-0065 §5 改名；job 的 realm 不能再派发），返回 `JobOutcome`
- `ctx.queue.depth(event)` → 本实例在该事件队列上的积压深度（mq-data 上实时 Count 计数的点读，不扫描——水位线 compaction 的 unfold 同步维护）；队列经持久路由注册表解析（与消费循环同源），本类型无路由的事件=错误值
- `ctx.queue.skip_to_head(event)` → 把本实例游标推到分区头部，丢弃陈旧积压（泄压阀；游标单调——被跳过的积压不会在下一轮 drain 复活；后续事件照常投递）
- `ctx.timer.register({"at_ms": ..., "tag": ..., "durable": false})` → `{"timer_id": n}`（ADR-0016 §3b——命令式定时：从现在起 `at_ms` 毫秒后投递一个 `__on_timer` 队列作业，payload 是 `{"tags": [...]}`（这次唤醒里全部到期的 tag，按到期顺序；单个定时就是单元素列表——ADR-0016 §1 的合并契约）；唤醒时刻由摊位在运行时算出，非静态声明。两档，由每次注册自己选：默认留在轮子里、随进程存活；`durable: true` 则在 ns 27 写一行 `TimerEntry`（ADR-0040），启动时 driver 凭它重建轮子——给那些长过摊位自身驻留期的窗口）
- `ctx.timer.cancel({"timer_id": n})` → 取消一个未触发的定时器；未知 id（已触发/已取消）是幂等 no-op，不是错误

**语言能力差异**：

| | python | steel | nushell (induction) | induction（native 子进程） |
|---|---|---|---|---|
| 进程内 | ✅ | ✅ | ❌ | ❌ |
| ctx host 函数 | ✅ ctx 对象 | ✅ dotted 符号 | 帧上抛（fifo） | typed host 帧 |
| VM 驻留（Phase 2.6） | ✅ | ✅ | ✅（子进程驻留） | ✅ |
| 注册入口 | `@on` 装饰器 / `ctx.on` | `on` 内建 / `ctx.on` | schema 手写（interface_schema 应答） | induction-guest builder / schema 手写 |
| 生命周期钩子 | `ctx.on("__sleep", h)` | `ctx.on("__sleep", h)` | schema `hooks` 数组 | schema `hooks` 数组 |
| 相位门（ADR-0043 §3） | 激活后 ctx.on 报错 | 激活后 on/ctx.on 报错 | 无运行时注册面 | builder 闭册（结构性） |
| 适用 | 业务逻辑 | AI 生成操作 | 管道/CLI 形态 | 编译型语言（Rust/C/C++/Zig/Go…） |

**`interface_schema` 对执行路径透明**：effector 的执行 carrier 只负责"加载源码 → 调 entry → 序列化结果"，从不触碰 `interface_schema`。声明收集（python `@on` 注入、steel `on` 内建）是语言形态，组装与合并语义在 `carrier::introspect` 一层——aura 上传时调用它一次并持久化。同一个脚本交给 effector 执行时，`interface_schema` 只是一个没人调用的函数；交给 aura 上传时，它成为类型定义的元数据来源。

---

## Python

[English](#python-1)

```python
@on("add_to_cart", key="user_id")
def add(args):
    # args: 解码后的 JSON 值（dict/list/...），非字符串
    ctx.store(json.dumps({"collection": "counters", "op": "put_document",
                               "key": {"id": 1}, "doc": {"visits": 1}}))   # host 函数传 JSON 字符串
    got = ctx.store(json.dumps({"collection": "counters", "op": "get_document", "key": {"id": 1}}))
    entries = ctx.dispatch(json.dumps({"event": "echo:call", "args": {"k": "k1", "x": 1}}))
    return {"stored": got["visits"], "echo": entries[0]["ok"]["x"]}

@on("remove_from_cart")
def remove(args):
    return {"removed": True}

@on("order:*")          # 整段通配符：监听一类事件，单例实例
def audit(args):
    return None

# 生命周期钩子（ADR-0043 §3）：ctx.on 的保留名形态——装饰器与 ctx.on 是
# 同一原语；__ 前缀入 schema 的 hooks 数组，不进 receives
ctx.on("__sleep", lambda args: None)

# 可选的显式部分声明：与 @on 装饰器推导的 receives 按字段合并
# （装饰器管 receives，这里管 lifecycle 等其它元数据）
def interface_schema(args=None):
    return {"lifecycle": {"idle_ttl": "5m"}}   # 数字=秒；字符串必须带单位 s/m/h
```

注意：

- host 函数的参数是**一个 JSON 字符串**（carrier 边界解码），脚本内用 `json.dumps(...)` 构造；返回值已是原生 dict（无需再 `json.loads`）
- `@on` 装饰器由 carrier 注入，脚本不需要（也不应该）自己定义 `on`；装饰器是恒等变换，函数照常可直接调用。`ctx.on(event, handler)` 是同一原语的别名（装饰器就是它的糖）——**仅 body 运行期（激活期）合法**，handler 相位调用是错误值（ADR-0043 §3 相位门）
- 通配符是分段整段（ADR-0065 §3）：`:` / `/` 分段，整段 `*` 匹配一段、`**` 任意深度；没有 key 声明的通配 handler 路由到单例实例
- **调用走事件寻址**：脚本用 `ctx.dispatch` / `ctx.dispatch_async` 调本类型 `dispatches` 声明的事件点（`ctx.invoke({type,key,handler})` 已退役）；engine `invoke(target, handler, args)` 是场域面，仍按 handler 名直达；无 entry 注册时源码顶层 `result` 变量亦可

## Steel

[English](#steel-1)

```scheme
;; 多入口：on 内建声明事件监听（carrier 注入，body 运行时收集）
;; 参数：事件名、key 字段（空字符串 = 单例）、handler
(on "add_to_cart" "user_id"
  (lambda (args)
    (ctx.store (hash "collection" "counters" "op" "put_document"
                          "key" (hash "id" 1) "doc" (hash "visits" 1)))
    (let* ((got (ctx.store (hash "collection" "counters" "op" "get_document" "key" (hash "id" 1))))
           (echoed (ctx.dispatch (hash "event" "echo:call" "args" (hash "k" "k1" "x" 1)))))
      (hash "visits" (hash-ref got "visits")
            "echo" (hash-ref echoed "x")))))

(on "order:*" "" (lambda (args) #t))   ;; 整段通配符 → wildcard_receives

;; 生命周期钩子：ctx.on 是 on 内建的别名（同一原语，ADR-0043 §3）；
;; __ 保留名入 hooks 数组，不进 receives
(ctx.on "__sleep" "" (lambda (args) #t))

;; 可选的显式部分声明：与 on 收集的 receives 按字段合并
;; （收集器管 receives，这里管 lifecycle 等其它元数据）
;; ——用 hash，不用 alist（alist 的 pair 无 JSON 映射）
(define (interface_schema args)
  (hash "lifecycle" (hash "idle_ttl" "5m")))
```

host 函数参数为 JSON 字符串（可传原生 steel 值，自动 marshal）；**返回值是原生 steel 值**——hash/number/bool 直接可用，不需要再解析 JSON 字符串。alist（`'((k . v))`）不支持 JSON marshal——声明结构一律用 `hash`。

无 entry 语义：源码定义 `*result*` 变量。

## Nushell

[English](#nushell-1)

```nu
# induction 双 fifo 形态（ADR-0035 §8；PTY 载体已退役）：spawn spec 是
# `nu <author.nu>`，`def main [req rep]` 就是循环——父侧逐帧写 req（写关
# 即批次 EOF 唤醒）、ctx 应答走第二条通道 rep（单 fifo 双读者实测死锁）、
# 结果打 stdout。跨调用内存态住 `$env`（for 批次循环作用域存活，`each`
# 闭包吞写）。
def --env dispatch [m] {
    match ($m.event? | default "") {
        "sum" => { {sum: ($m.args.items | math sum)} }
        # … 其余 handler 手写臂（nu 无 eval、source 拒动态路径——分派表
        # 裁决：没有运行时查表的语言就手写 match 字面名）
    }
}
def main [req: string, rep: string] { … loop { for line in (open --raw $req | lines) { … } } }
```

- 入口是 `def main [req rep]`（nu 对脚本参数自动调用 main）；handler 派发在作者脚本内按事件名 match——无查表回落，未知事件回错误值
- 参数是一个解析后的值（record/list），不是字符串；返回值必须可 `to json --raw`
- 信封统一形态（ADR-0036）：plain handler 答裸值即可，载体包 `{done:true,value}`；流动词（iterate_start/next）才要显式写 `done`
- ctx 调用经 `ctx-invoke` / `ctx-store-emit` 等字面名 def（作者自带 helper；操作名是载体的固定词汇）——与其余 carrier 同操作集
- 实测坑（勿重新发明，PLAN 2026-09-29 有档）：非 TTY stdin 不能阻塞读、`open` 在写方 EOF 交付、`else` 须与分支 `}` 同行、`$env` 写不出 `each` 闭包

## Wasm（已退役，Phase 4.21）

[English](#wasm-rust-1)

> **已退役（2026-10-12）**：wasm 通道已从引擎移除（effector 无 wasmtime carrier、actor-guest 委托已删、引擎测试的 wasm e2e 随之退场）。裁决与理由见 PLAN Phase 4.21 与 ADR-0044：跨语言承诺未兑现、细粒度 import 拒绝不是本系统的安全边界（隔离在部署层）、无真实消费者、wasmtime 体积沉重。Rust 摊位的通道是 **induction**（原生子进程讲帧协议），用户面是 **induction-guest** crate（`Guest` builder + typed `Ctx`，零 aura 依赖）。「编译进 host 会让平台退化成框架」的边界裁决（ADR-0044）不变——只是进程外通道从 wasm 换成了 induction。

---

## 与 effector 的关系（再述）

effector = **操作执行面**：`ToolCall` 进 → `execute()` → `ToolResult` 出。它不知道摊位、不知道事件、不知道 `interface_schema` 的语义——所有这些是 **aura 的场域层概念**。同一个 python 文件：作为 effector 操作时只有 `execute` 被调用；作为 aura 摊位上传时自省先行、每个 `@on` handler 成为实例的一个消息入口。一个文件，两种宿主，契约透明。
