# 0055 — 名字就是地址：realm 把一次调用变成一次 booth 调用

> **语言：** [English](0055-the-table-is-the-hosts.md)（主）· [中文](0055-the-table-is-the-hosts.zh-CN.md)

**状态**：提案（2026-12-02）。依赖 score ADR-0001（接缝）与 effector ADR-0007（载体）。只改动 ADR-0051 的预检。
**日期**：2026-12-02

## 背景

一段 score 程序作为代码行到达，由 `score` 载体用 realm 建的桥来跑。score 对 realm 只有一个要求，每次发火一个：**`call(op, ports)`——回答这一步**。它不持有表、不持有接口清单、没有 id 空间。

所以 realm 只有一件事要做：给程序写的那个字符串和接到它上面的值，给出一个答案。本记录裁决两件事：那个字符串指向什么，以及谁保证它指向了东西。

今天 `host_bridge_for`（`crates/realm/src/ctx.rs:174`）把 ctx 面——`self`、`origin`、`invoke`、`emit`、`resource`、`store`、`schema`、`store.frame`、`timer.register`、`timer.cancel`、`stop.poll`、`stop.clear`、`queue.depth`、`queue.skip_to_head`——注册成有名字的宿主函数。那些是**脚本**本来就会说的词。技能图说的是 `recall(query: q)`、`search_web(query: q)`：模型写图时看到的工具名。

## 裁决

**裁决 —— 名字就是地址。程序每一步要外面回答的，realm 在桥里挂一个同名的函数，函数体把这次调用变成一次到"键就是这个名字"的 booth 的调用。没有接口清单经过 realm，也不校验签名——score 无从校验，部署方也不需要。**

### 1. realm 往桥里加什么

booth 实例化时，从载体即将装载的那段程序取 `score::needs(&graph)`——语言没有的每个 op，连同它被接上的端口——然后为每个不同的名字加一个闭包：

```rust
for name in needs.iter().map(|n| &n.op) {
    // realm 已经会答的名字是 realm 的：ctx 面在前，程序不能重新定义 `emit`。
    if fns.contains_key(name) { continue; }
    let (dispatch, target) = (handle.clone(), address(name));
    fns.insert(name.clone(), Arc::new(move |arg: Value| {
        dispatch.block_on(dispatch_call(target.clone(), "execute", arg))
            .map_err(|e| anyhow::anyhow!("{e}"))
    }));
}
```

`address(name)` 是部署的寻址规则，而最简单的那条就是全部：**booth 的键就是它的名字**。于是 `search_web` 指向注册在键 `search_web` 上的 booth——gravity 的 mounts 本来就一个（别名 × 语言）注册一个 booth、`entry: "execute"`，正是这个形状。需要别名表的部署把那张表放进 `address`；score 两个都看不见。

闭包的实参是程序写了 `args` 端口时的那个值，否则是 `{}`——与 score 载体的规则一致（effector ADR-0007 §3），两半不需要第三套约定。

### 2. 检查属于门，不属于一个开关

没有 `check_tools` 这个字段，也没有逐 job 的开关。realm 只在一个地方检查一次：job 进门时。`Dispatch::run` 在 realm 存在之前预检整个信封——声明、op 目标、`needs`、placement（ADR-0056 §2）。job 的缺陷因此不花代价、留不下半个 run，组织方也关不掉这个检查。

**不**提前查的是程序的内部：图里写的名字有没有地址。那仍是 score 的立场——没有方法的名字在发火处失败，用表的话，点名节点与行号。两个检查问的是不同的问题，谁也不可选：

- **job** 由门检查（调用一个没人注册的摊位、一条没人做过的声明）；
- **程序**在发火时由它拿到的那张表检查（没有层回答的步骤）。

一个解析出地址、但调用时地址错了的名字，在调用处失败，带 realm 的错误——不静默，也不是预检猜出来的。

### 3. realm 不做什么

- **不收接口清单。** 签名、参数类型、描述都不进 realm。部署想持有带类型的工具、想渲染 schema，那是它的自由——`score::Interface` 与两个渲染就是为此留在 score 里的——但 realm 的桥只收一个名字与一个值，门不因此改变。
- **不按声明校验实参。** score 的接缝没有类型可校验；想校验的宿主在自己的闭包里做。
- **不创建 realm。** 桥里的函数可以指向一个 booth，不能造一个。ADR-0051 的边界（c）照旧，只有一个被点名的例外：`ctx.dispatch`，摊位把 job 交出去跑的那扇门（ADR-0056）。它对所有载体的效果一样，是权限的扩大，所以有自己的记录，而不是桥里的一行。
- **没有按调用的桥。** 桥在 booth 实例化时建好。能在两次调用之间换答案的程序，意味着同一份代码行在两次调用上行为不同，而只有一本 journal。

## 后果

- **工具的名字就是它的地址，全部署一致。** 两个 booth 不能共用一个键，所以一张图不会在这里一个意思、在那里另一个意思——图是可移植的，部署先生决定那个名字通到哪。
- **aura 不学任何工具词汇。** 它把 `needs` 里的字符串搬进一张表，然后调用字符串指向的东西。加一个工具是部署动作：注册那个 booth。
- **解析不出来的名字，错误是语言自己那句**，因为是同一条代码路径——载体推迟了，那一步发火了，没人回答。
- **realm 已经会答的名字优先。** ctx 面是 realm 的；一个程序写 `emit`，到的是 realm 的 `emit`，不是同名的 mount。

## 已落地 / 未做

- **已落地**：`host_bridge_for` 里的 ctx 层；调用模型（`ctx.invoke`）；score 的 `needs`、`Interface` 与分层表；effector ADR-0007 的 `score` 载体——它把 `host_bridge_for` 注册的东西包成 `std` 之上的一层。
- **此后落地（2026-12-04）**：由 `needs` 驱动的那一层。`Instance::asks_of`（`crates/realm/src/instance.rs`）解析程序、取 `score::needs`，为每个名字定址——调用方自己的键（当那个实例存在时），否则用单例；`host_bridge_for` 为每条装一个闭包（`crates/realm/src/ctx.rs`），参数是程序的 `args` 端口或 `{}`，而 ctx 面已经回答的名字跳过。`ctx.dispatch` 也已落地，两个面都在：进程内体的桥键，和别的节点上体的 `HostOp::Dispatch`（ADR-0056）。
- **未做——也是别名表唯一可能待的地方**：`address(name)` 是 `asks_of` 里的内联规则，不是一张表。想让一个名字到达另一个名字的摊位的部署，改的就是那个函数；score、载体和桥键都不动，这正是这条裁决的要点——图是可移植的，部署决定名字到达什么。

## 测试

```
cargo test -p aura-realm --test dispatch_bindings
```

解析本身的规则：程序问到的名字正是语言缺少的那些（`examples/bound.score` 问 `recall`，语言自带的 `lit` / `print` 不算问）；每个名字的地址就是它自己，因为摊位的键就是名字；一个实例都没活时，名字一律落 Singleton。解析不了的文本什么也不问——载体用它自己的话拒掉，桥不为读不懂的东西编名字。

这个文件仍欠的（卡在一套跑载体的 realm harness，不卡在这条裁决上）：名字真的到某个 booth 且参数是图里写的那些；`emit` 到的是 realm 的 `emit` 而不是同名摊位；一个没人注册的名字在发火那一刻失败。

## 相关记录

- ADR-0051 —— dispatch 创建 realm（预检、边界）。
- ADR-0043 —— ctx 对象；桥里排在前面的那些名字。
- score `docs/adr/0001-a-name-is-a-method.md` —— 这里去填的接缝。
- effector `docs/adr/0007-a-carrier-gets-a-table.md` —— 查名字的那个载体。
- gravity `docs/adr/0019-gravity-submits-a-job.md` —— 组装 job 并提交的组织方。
- `docs/adr/0056-the-door-a-booth-may-knock-on.md` —— `ctx.dispatch`，摊位唯一拥有的造 realm 的权力。

## 勘误（2026-12-02）—— 接缝是一叠方法表

score 的出口不是一张宿主函数表，而是 `Methods::invoke(name, ports)`：run 把名字交给一叠 `MethodTable` 层，第一个声称拥有该名字的层作答——`std` 只是最底一层，而索引为 `*` 的那一层回答前面都没答的。上面所有裁决的实质不变：载体仍然查一个名字、相信那个答案。两条后果值得写下来。

- 载体拿到的是**整叠**，不是一张表。它是怎么叠起来的——哪个环境装了哪些层、黑名单去掉了什么——是宿主的事；节点既不组装也不检查。
- 任何地方都不再有"存在与否"这个问题。score 的解析接受任何名字，校验一个都不查，没有层声称的名字在发火时以表的话失败（"no method `x` in this table"），由 run 的驱动层补上节点与行号。
