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

### 2. 查不查是 Job 的选择

```rust
pub struct Job {
    // … id, booth, scope, ops, resources, placement, attachments
    /// realm 建起来之前，把程序要的每个名字解析成地址；有一个解析不出来就拒掉这个 job。
    #[serde(default)]
    pub check_tools: bool,
}
```

- **`check_tools: false`**（默认，也是 score 自己的立场）：什么都不提前验。没有地址的名字在那一步发火时被发现，失败点名节点、行号与名字——和 score 本地那句"this run binds nothing under that name"是同一句。
- **`check_tools: true`**：dispatch 走一遍 `score::needs(&graph)` 逐个解析。解析不出来的，在任何 realm 存在之前就拒掉整个 job，并列出那一步。这是平台对"不是它自己组织的活"想要的双保险。
- **两种都一样**：解析出来的地址后来错了（调用时 booth 不在），在调用处失败，带 realm 的错误，不静默。

谁设：组织方。k10r 与 gravity 拿着工具表写图，本来就知道；手工拼的 job、或工具表来源不可信的那种，设 `check_tools: true`。

### 3. realm 不做什么

- **不收接口清单。** 签名、参数类型、描述都不进 realm。部署想持有带类型的工具、想渲染 schema，那是它的自由——`score::Interface` 与两个渲染就是为此留在 score 里的——但 realm 的桥只收一个名字与一个值，门不因此改变。
- **不按声明校验实参。** score 的接缝没有类型可校验；想校验的宿主在自己的闭包里做。
- **不创建 realm。** 桥里的函数可以指向一个 booth，不能造一个。ADR-0051 的边界（c）照旧：`RealmSet` 在任何 booth 手里都够不着。`job.submit` 如果将来要加，是唯一那扇被批准的门，并且要有自己的记录——它对所有载体的效果一样，而且是权限的扩大，不是桥里的一行。
- **没有按调用的桥。** 桥在 booth 实例化时建好。能在两次调用之间换答案的程序，意味着同一份代码行在两次调用上行为不同，而只有一本 journal。

## 后果

- **工具的名字就是它的地址，全部署一致。** 两个 booth 不能共用一个键，所以一张图不会在这里一个意思、在那里另一个意思——图是可移植的，部署先生决定那个名字通到哪。
- **aura 不学任何工具词汇。** 它把 `needs` 里的字符串搬进一张表，然后调用字符串指向的东西。加一个工具是部署动作：注册那个 booth。
- **解析不出来的名字，错误是语言自己那句**，因为是同一条代码路径——载体推迟了，那一步发火了，没人回答。
- **realm 已经会答的名字优先。** ctx 面是 realm 的；一个程序写 `emit`，到的是 realm 的 `emit`，不是同名的 mount。

## 已落地 / 未做

- **已落地**：`host_bridge_for` 里的 ctx 层；调用模型（`ctx.invoke`）；score 的 `needs` 与 `Host`。
- **待做**：`host_bridge_for` 里由 `needs` 驱动的这一层；对着 booth 注册表的 `address(name)`；`Job.check_tools` 与它的预检；effector ADR-0007 的 `score` 载体；下面的测试。

## 测试

```
cargo test -p aura-realm --test dispatch_bindings
```

四个用例：程序写 `search_web`，到的是注册在键 `search_web` 上的那个 booth，参数是图里写的那些；`check_tools: true` 且有一个名字没有地址，在 realm 存在之前拒掉 job 并点名那一步；`check_tools: false` 且同一个名字挂在死路径上，整次跑完；程序写 `emit`，到的是 realm 的 `emit` 而不是同名的 booth。

## 相关记录

- ADR-0051 —— dispatch 创建 realm（预检、边界）。
- ADR-0043 —— ctx 对象；桥里排在前面的那些名字。
- score `docs/adr/0001-a-name-is-a-method.md` —— 这里去填的接缝。
- effector `docs/adr/0007-a-carrier-gets-a-table.md` —— 查名字的那个载体。
- gravity `docs/adr/0019-schematic-becomes-score.md` —— 写图、并注册它要寻址的那些 booth 的组织方。

## 勘误（2026-12-02）—— 接缝是一叠方法表

score 的出口不是一张宿主函数表，而是 `Methods::invoke(name, ports)`：run 把名字交给一叠 `MethodTable` 层，第一个声称拥有该名字的层作答——`std` 只是最底一层，而索引为 `*` 的那一层回答前面都没答的。上面所有裁决的实质不变：载体仍然查一个名字、相信那个答案。两条后果值得写下来。

- 载体拿到的是**整叠**，不是一张表。它是怎么叠起来的——哪个环境装了哪些层、黑名单去掉了什么——是宿主的事；节点既不组装也不检查。
- 任何地方都不再有"存在与否"这个问题。score 的解析接受任何名字，校验一个都不查，没有层声称的名字在发火时以表的话失败（"no method `x` in this table"），由 run 的驱动层补上节点与行号。
