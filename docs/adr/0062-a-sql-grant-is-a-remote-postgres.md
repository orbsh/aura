# 0062: A `sql` grant is a remote PostgreSQL, and the ordering belongs to it

Status: Accepted (2026-12-09)

## Problem

ADR-0048/0049 made a resource a GRANT over a durable data plane whose kinds are mechanisms — `git`,
`object`, `archive` — and every one of them transfers bytes: the script names a `remote`, the node
fetches or publishes a path, and the store keeps its own history.

A database is not that. Nothing is transferred, there is no path, and nothing is remembered on our
side: what a booth wants is to run a statement and read rows. PLAN carried the idea with one
unanswered question — *ordering*: row-level security says who may touch a row, not who goes first
when two booths write through SQL.

## Decision

**1. `sql` is a kind, and it is PostgreSQL only.** One word, one wire protocol. MySQL is refused: a
different protocol and a vocabulary nobody wants to reconcile, and the refusal is by name
(`KINDS` is the list both the plane and the node read). SQLite and DuckDB are refused for a different
reason: a LOCAL database is a mount. Its file, its tablespace and its CPU share belong to the node's
environment, not to a grant row, and a venue that managed a database file per call would be paying
for it on every machine. Remote connections only.

**2. Ordering is not a venue question.** This is the question that kept the item open and the answer
is that we never had it: a resource here is an EXTERNAL resource. `ctx.resource` hands the booth a
SQL surface; what the booth does with the rows is its own business logic, and the venue does not
arbitrate it. Two booths writing one row is rare, and when it happens the answer belongs to the
upstream database — its isolation level, its constraints — exactly as it would for a client the booth
had opened itself. The venue promises nothing it does not implement.

**3. Three fields, one verb, one answer shape.** `ctx.resource({op: "query", kind: "sql", sql,
params?})`: the statement and its positional values as JSON, answered with
`{columns, rows, rows_affected}` — rows as objects keyed by column name, because a producer reads by
name and a positional array would make every script count. A statement with no columns answers
`rows_affected` (the extended protocol gives a count there and rows everywhere else). `get` and
`publish` against a `sql` grant are refused by name: a database is asked, not moved.

**4. The mode is enforced by the database.** On an `ro` grant the statement runs inside a READ ONLY
transaction, so the server refuses the write; nothing here parses SQL to guess whether it is one. On
`rw` the transaction commits, and `ro` always rolls back.

**5. The grant's base is not a bucket path.** For the file kinds a material's base is
`<base>/<tenant>/<kind>`; for `sql` it is the server exactly as declared, and the credential (the
DSN) is mandatory — a database with no DSN reaches nothing, and it is refused where the grant is
minted rather than inside a driver. Isolation between tenants is the database's own roles, not a
prefix this code composes.

## Consequences

- The node speaks the protocol itself (`crates/runtime/src/sql.rs`, `tokio-postgres` over rustls with
  Web PKI roots). A `psql` shell-out could not answer typed rows, and "install a client" is the
  chore the grant exists to undo.
- TLS is covered for the cloud case; a private CA would need a trust store the venue does not have.
- Column types map for the ordinary set (bool, integers, floats, text, json/jsonb, uuid, date/time/
  timestamp, bytea as base64). Anything else is refused BY NAME with the cast that would work
  (`…::text`) rather than answered as a silent null.
- Parameters follow the column: a JSON number against `int4` is sent as an `int4`. Sending an `i64`
  is a binary-format error at the server, not a coercion — the first bug the live test found.
- `numeric` is the one that will come up first (a money column), and it is refused rather than read:
  `postgres-types` ships no NUMERIC codec at all, so no feature flag reaches it, and the alternatives
  were a rounded `f64` (a lie the script cannot see) or a dependency the driver cannot use. The
  refusal names `::text`, and the live test runs that cast to prove the way out works.
- The node face for WIRE booths (a booth asking the plane for a material and then the node for a
  query) is not built — it is not built for the file kinds either, so `sql` is what the in-process
  venue class has today, verified end to end against a real PostgreSQL.

## Verification (2026-12-09)

- effector: `select $1::int + 1, $2::text, null::text` with params answers `42 / "ok" / null`; a
  `create table` on `ro` is refused by the server ("cannot execute CREATE TABLE in a read-only
  transaction"); the same statement on `rw` lands; an insert of two rows reports `rows_affected: 2`;
  a `count(*)` on `ro` reads 2 back. PostgreSQL 18.7, `PG_TEST_DSN` names the server.
- aura: the same path through `resource_bridge::ask`, with the grant declared and the DSN stored —
  `{op: "query", kind: "sql", sql: "select $1::int as n, current_database() as db", params: [7]}`
  answers 7 and a database name, and a write on the `ro` grant is the server's refusal.