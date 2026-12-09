# 0061 — MVVM 的 API 是摊位语言的库

> **语言：** [English](0061-the-mvvm-api-is-the-booths-language.md)（主） · [中文](0061-the-mvvm-api-is-the-booths-language.zh-CN.md)

**状态：** 已采纳（2026-12-08）。部分落地。
**日期：** 2026-12-08

## 背景

ADR-0058 让 UI 运行时可以住进摊位（会话驻留、瞬态投递）；ADR-0059 把页面路由与 MVVM 作用域拆开，把 API 本身留了下来。这个 API 必须有家：引擎、载体的 Rust 层、或者摊位自己的语言。reflux 已经有这套机制（slot、signal、view、闭包落点），是个 Python 库——它是参照，不是场地。

## 决定

**MVVM 的 API 是摊位语言里的库，由载体（effector）发布，只建在 ctx 上。引擎不学任何东西；载体不增加 MVVM 语义。**

### 1. 家在会话里

视图函数跑在摊位的驻留会话里，挨着它读的状态，所以一帧不跨边界。状态的家跟着函数走（ADR-0058 §2）：会话持有它，驱逐丢掉它，翻页重画。

### 2. 两层，只有一层认识线

- **MVVM 核心**——状态、信号、视图、落点。不认识事件名、前缀、网关。
- **场地适配层**——事件名、`ui:` 前缀、页表、瞬态的位置门。它把核心的输出降到底座 prism 的线上。

effector 承载这个库，并把它注入会话（先做 Python 模块；steel prelude 以后）。它不增加 Rust 词汇：载体的表面仍然只有 ctx 与 receive 声明。

### 3. `ui:` 前缀是场地的，适配层由场地喂

拼写归网关（ADR-0059 §2），所以 SDK 不能把它焊死。适配层随会话收到命名空间这条**场地事实**——由加载摊位的宿主提供，今天是 prism——只在**一处**持有它，紧挨着它生成的页面门。它不是 MVVM 的选项，也不是应用配置项：应用自己的名字活在命名空间**之下**，从不在旁边。没有内置默认值；会话里没有这条事实，注册期就明确失败——因为网关不共享的名字在运行期是静默失败。换一个场地、或者前缀改了，改的是场地的声明，effector 的源码不动。

### 4. 应用没要求的话

对事件的回答是帧。当核心有话要说而没有事件可答（定时器、流），适配层发 `ui:<name>`，prism 把它写进页面的槽。名字由适配层生成；核心从不拼它。

## 后果

- reflux 不再是场地的运行时：它留在快速开发那条路，和机制的参照。
- 摊位的 UI 可以用语言自己的测试跑，ctx 是唯一的缝。
- 场地的协议事实（前缀、页面门）只有一个拼写，在适配层里，挨着它的使用处。

## 本记录不决定

- **帧的降法：** slot、signal、view 编译成什么 op（fluxen 的 `Content`）。
- **认领字段的名字与形状**（ADR-0060）。
- **先做哪种语言：** python（载体的驻留会话）还是 steel（prelude）。

## 已落地

- **场地事实（§3）。** `EngineConfig.venue` 到达每个 carrier（`HostBridge.venue`）与 introspection；会话把它绑成 `venue`，适配层在声明页面时读取它。prism 启动时声明 `{"ui": "ui:"}`。测试：effector `py_venue`、aura `venue_facts`。
- **适配层的页门（§2）。** `@page("/chat")` 建立摊位自己的页表，只挂一条 receive——`<namespace>location`，按 `device` 取实例键，瞬态——按位置事实命中的页面调用；未登记路径什么都不跑；没有命名空间的页面在加载期带名字报错。测试：effector `py_page`、aura `page_door`。
- **帧的答案（§4，第一刀）。** 页面返回渲染端动作列表（`create`/`set`/`append`/`remove`/`move`/`patch`/`tmpl`/`empty`，在构建处校验形状），门把它发成 `<namespace>view`、地址是问它的那台设备；没有地址就不发——一个摊位的视图不会广播到全场屏幕。fluxen 的 `ui_core` 本来就能应用这些操作；在页面应用声明槽位之前，没人画它。测试：effector `py_frames`、aura `page_door`。
- **核心（§2）。** `signal`（读即订阅、写即通知）、`computed`（源变则重算，值不同才往下传）、`effect`、`batch`——纯 Python 预置，不认识任何名字，所以不挂引擎也能验。适配层的 `Signal.at(slot, view)` 在页面打开时画一次、之后每次变化再画，地址是会话自己的设备；值相等什么都不画。测试：effector `py_core`、aura `page_door` 的信号用例。
- **落点（§2）。** `land(fn)` 登记一个由这次绘制产生的闭包并返回它的裸名，控件把它写进 `sink`；唯一一条通配地址（`<namespace>land.*`，瞬态，按 `device` 取实例键）在会话的落点表里找到它，答案发给点它的那块屏幕。翻页丢掉上一次绘制的落点、保留状态。通配声明现在带着自己的地址和它绑定的名字：模式就是一条普通的路由。测试：effector `py_page`、aura `page_door` 的落点用例。
- **节点词汇（§4）。** 渲染端自己的节点形状做成构造器（`text`、`button`、`image`、`input`、`frame`、`panel`、`tiles`、`entry`……），逐个从 reflux 的参照 SDK 移植：一棵带 tag 的树、缺就整个键缺（而不是 null）、`source=`/`sink=` 折进 wire 的通道形状。`sink=` 接落点名或可调用对象（现场变成落点名）。测试：effector `py_nodes`、aura `page_door`（页面用构造器画）。
- **令牌通道（§4）。** 每个构造器都收 `variant=`，表本身是场地事实——`venue["tokens"]`，与命名空间同一条通道。prism 声明这张表（`ui::tokens`），列的就是 fluxen 样式表真正画得出来的词（`heading-1..3`、`muted`、`danger`、`is-card`；见那边的 ADR 0057），所以页面只说意图、永不写类串；未声明的名字在会话里当场失败并列出集合。测试：effector `py_nodes`、prism `venue_facts`、aura `venue_facts`。
- **场地第一个页面（prism）。** 二进制自带一个页面摊位：`/hello` 是一条 claim、一道位置门和一棵帧树，文本变体取自场地的表。`pages::PAGES` 是唯一的一张表（摊位、语言、源码）——加一个页面就是加一行——`pages::install` 在启动时逐个源码做 introspection——脚本摊位注册时不读 schema，所以加载不了的页面必须在这里失败，而不是等到第一次导航。测试：prism `page_app`。
- **岛屿作用域（§2，ADR-0059 §4）。** `@island` 标记组件、`mount(component, key=…)` 渲染一个实例；槽前缀是页面路径加上实例键（嵌套岛接在父岛名下），所以同一个组件挂两次不会共用槽。`dispose()` 终止这个实例的绘制，翻页时上一版绘制所挂的岛随之销毁——落点也是这么处理的。测试：effector `py_islands`、aura `page_door`（销毁的实例不再绘制，活着的仍写自己那个命名空间下的槽）。
- **字段级更新（effector + fluxen）。** 由 signal 供给的值节点在 wire 形状里留当时的值并记住那个 signal；对页面答案的树走一遍，把这种字段变成 `(槽, JSON Pointer)` 加一个订阅。变更只发一条落在该字段上的 `patch`——渲染端就地应用，所以子树不重发，节点保留焦点、滚动与动画。这里没有比较；编译时就知道地址。翻页时丢掉这一版绘制的绑定。测试：aura `page_door`（`a_signal_in_a_drawn_field_patches_that_field_alone`）、fluxen `a_field_patch_rewrites_one_value_inside_the_layout`。
- **行按 id 增删（effector）。** `tiles(rows=signal, view=…)` 是列表形态：槽名由场地给，绘制阶段在读它的树之前逐行 `append`，行的 signal 变化时，离开的 id 发 `remove`、到达的 id 发 `append`——留下来的行就是渲染端已经画过的那个节点。测试：aura `page_door`（`rows_enter_and_leave_by_keyed_ops`）。
- **一次绘制的槽随它结束（effector + fluxen）。** 翻页时把它创建的列表槽 `drop` 掉（fluxen ADR 0058）：行本来就随树走了，现在名字也离开渲染端的表，所以一次会话不会每个导航留一个条目。测试：aura `page_door`（`a_turn_drops_the_previous_drawings_slots`）、fluxen `a_drop_ends_a_slots_life`。
- **一次绘制写了什么，就收回什么（effector）。** 绑定记录自己是不是「绘制期间」建的：翻页时丢掉这类绑定及其槽，保留模块级的 `at`（那是会话的，每次翻页重画一次），并把页面自己 `set` 过的槽记下来，下一次翻页一并丢弃。测试：aura `page_door`（`a_turn_retires_the_slots_the_drawing_wrote`）。
- **重排就是 `move`（effector）。** 行的增量先排出「wire 自己的操作跑完之后」的顺序，再对每个位置不对的行发一条 `move`——按表头计位、计数在「把该行抬出去之后」的列表上。其余什么也不发，所以渲染端复用那个节点。测试：aura `page_door`（`a_reorder_compiles_to_one_move`）。
- **岛拥有它画出来的东西（effector）。** SDK 自己发明的名字——列表的槽、条件的区域——挂在**实例**前缀下而不是页面下，所以 `dispose()` 能停掉全部四类绑定（普通绑定、字段、列表、区域），翻页时也按名字逐个 `drop`。测试：aura `page_door`（`an_island_owns_the_region_and_the_list_it_draws`）。
- **条件就是一块区域（effector）。** `when(cond, then, otherwise=…)` 在页面编译时分配一个槽，先把它填成选中的分支，再让读它的树出现；切换就是对这个槽的一条 `set`。两个分支都必填——没有 else 的条件是「有时追加」，是另一种编译——而没被选中的分支在线上不花任何字节。测试：aura `page_door`（`a_conditional_swaps_one_slot`）。
- **`vals` 表的名字跟着它所属的那张画走（effector）。** `scope: local` 的 source 或 sink 是唯一会摸到渲染器 `vals` 表的请求，而这份请求住在树里、不在任何 op 里——所以绘制那一遍记下它见到的名字，下一次翻页把它们一并 `drop`（`kind: "value"`），与列表、data 的退休排在同一个批次。新的一次画要用某个名字，读第一下就重新建出它。测试：aura `page_door`（`a_turn_drops_the_local_names_the_drawing_asked_for`）。
- **未落地：** claim 索引的 not-found 视图。