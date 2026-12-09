# 0062：`sql` grant 是远程 PostgreSQL，顺序归它自己

状态：已接受（2026-12-09）

## 问题

ADR-0048/0049 让资源成为一份 GRANT，覆盖一个耐久数据面，其 kind 都是「机制」——`git`、`object`、
`archive`——而它们全都在搬字节：脚本给出 `remote`，节点取回或发布一个路径，store 自己记历史。

数据库不是这个形状。没有传输，没有路径，我们这边也不记任何东西：booth 要的是跑一条语句、拿到行。
PLAN 里这一条一直挂着一个未答的问题——**顺序**：行级安全回答的是「谁能碰哪一行」，不是「两个 booth
同时写时谁先」。

## 决定

**1. `sql` 是一个 kind，且只支持 PostgreSQL。** 一个词、一种线协议。MySQL 明确拒绝：另一种协议，
一套没人愿意去调和的词汇，拒绝是按名字给的（`KINDS` 是平面与节点共读的那张表）。SQLite 与 DuckDB
是另一个理由拒绝：**本地**数据库是一次挂载。它的文件、表空间与 CPU 份额属于节点的环境，不属于一行
grant，而一个替每次调用管一个数据库文件的 venue，要在每台机器上为它付账。只做远程连接。

**2. 顺序不是 venue 的问题。** 这是让这条一直悬着的问题，答案是它从来就不归我们：这里的资源是
**外部资源**。`ctx.resource` 把 SQL 面交给 booth；拿到行之后怎么用是 booth 自己的业务逻辑，venue
不仲裁。两个 booth 写同一行本来就少见，真撞上时答案属于上游数据库——它的隔离级别、它的约束——和
booth 自己开一个客户端一模一样。venue 不承诺它没有实现的东西。

**3. 三个字段、一个动词、一种答案形状。** `ctx.resource({op: "query", kind: "sql", sql, params?})`：
语句与它的位置参数（JSON），答 `{columns, rows, rows_affected}`——行是按列名键的 object，因为生产
端按名字读，位置数组会让每个脚本自己数。没有列输出（`columns` 为空）的语句答 `rows_affected`
（扩展协议在那里给计数，别处给行）。对 `sql` grant 用 `get` / `publish` 按名字拒绝：数据库是被问的，
不是被搬的。

**4. 模式由数据库执行。** `ro` grant 上语句跑在 READ ONLY 事务里，写由服务器拒绝；这里不解析 SQL 去
猜它是不是写。`rw` 提交，`ro` 一律回滚。

**5. grant 的 base 不是桶路径。** 文件类的 material 的 base 是 `<base>/<tenant>/<kind>`；`sql` 的
就是声明时写的那个服务器，而凭据（DSN）是必需的——没有 DSN 的数据库够不到任何东西，且它在 mint 处
被拒，不是在驱动里才炸。租户之间的隔离是数据库自己的角色，不是这段代码拼出来的前缀。

## 代价

- 节点自己说协议（`crates/runtime/src/sql.rs`，`tokio-postgres` over rustls，Web PKI 根证书）。
  `psql` 外壳给不出带类型的行，而「装一个客户端」正是这份 grant 要取消的差事。
- 云数据库这一档的 TLS 覆盖了；私有 CA 需要一个 venue 目前没有的信任库。
- 常见类型都有映射（bool、整数、浮点、文本、json/jsonb、uuid、日期时间、bytea 以 base64）。
  其它类型按名字拒绝，并给出能用的转换（`…::text`），而不是答一个读起来像空列的空值。
- 参数跟着列的类型走：JSON 数字对上 `int4` 就按 `int4` 送。送 `i64` 是服务器的二进制格式错误，
  不是隐式转换——这是实测抓到的第一个 bug。
- `numeric` 会第一个撞上（金额列），而它是被拒的、不是被读出来的：`postgres-types` 根本没有
  NUMERIC 编解码器，换 feature 也够不到；另一条路要么是 `f64` 四舍五入（脚本看不出来的谎），要么是
  驱动用不上的依赖。拒绝句里点名 `::text`，而实测跑过那个转换，证明出口是真的。
- 走线一档（booth 向平面要 material、再向节点要 query）没有建——文件类也还没建，所以 `sql` 今天就是
  进程内 venue 这一类拿到的能力，已对一个真实 PostgreSQL 端到端验过。

## 验证（2026-12-09）

- effector：`select $1::int + 1, $2::text, null::text` 带参数答 `42 / "ok" / null`；`ro` 上的
  `create table` 被服务器拒绝（"cannot execute CREATE TABLE in a read-only transaction"）；同一条
  语句在 `rw` 上落地；插入两行报 `rows_affected: 2`；`ro` 上的 `count(*)` 读回 2。PostgreSQL 18.7，
  `PG_TEST_DSN` 指服务器。
- aura：同一条路走 `resource_bridge::ask`，grant 已声明、DSN 已存——
  `{op: "query", kind: "sql", sql: "select $1::int as n, current_database() as db", params: [7]}`
  答 7 与数据库名，而 `ro` grant 上的写是服务器的拒绝。