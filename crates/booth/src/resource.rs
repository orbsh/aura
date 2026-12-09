//! The `ctx.resource` protocol (ADR-0048, revised by ADR-0049 — a resource is a GRANT, not a
//! snapshot): durable data asked for at RUN time. A booth's need is not knowable before it runs, so
//! nothing rides the call — the script names a kind and a remote name when it gets there.
//!
//! WHO answers is the only difference between a node and the venue. Over the wire the plane mints the
//! grant and the NODE moves the bytes; in-process the venue is both (`effector` ADR-0003 §1: the node
//! is what contains the code, and the venue contains its own code). So this file declares the ASK and
//! nothing else — no transport, no credential, no path policy. Each host answers with what it is.
//!
//! The credential never crosses this boundary: the script is told a path on the machine that will hold
//! the bytes, never the key that reached them. That is the same rule as `EFFECTOR_RESOURCE_CREDENTIAL`
//! on the node side, and it is why `ask` returns one string rather than a struct.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One ask, as a script makes it: `{op, kind, remote, mount?, ref?}` for the file kinds, and
/// `{op: "query", kind: "sql", sql, params?}` for a database.
///
/// The verbs are not symmetric and there are exactly three: `get` brings the data here (`mount` may
/// name where), `publish` sends what is here back and answers with the store's own reference, and
/// `query` runs a statement on a granted database and answers rows. Nothing is "listed" or
/// "deleted": the registry is not a bucket listing, and a store already has its own tools.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ResourceOp {
    /// `get` or `publish`. Defaulted so a missing field is refused by THIS file's words rather than
    /// serde's ("missing field `op`"), which name the wrong party: the script forgot a name, and the
    /// sentence should say which.
    #[serde(default)]
    pub op: String,
    /// The mechanism: `git`, `object` or `archive` (the venue's `KINDS`).
    #[serde(default)]
    pub kind: String,
    /// The caller's own name under the grant's base, the way an S3 client names a key.
    #[serde(default)]
    pub remote: String,
    /// Where to put it locally. `None` = `<root>/<remote>`.
    #[serde(default)]
    pub mount: Option<String>,
    /// For `git`: the ref to land on or start from. Empty and absent mean the same thing.
    #[serde(default, rename = "ref")]
    pub at: Option<String>,
    /// For `query`: the statement. Named `sql` because it IS SQL — the name tells the script which
    /// granted kind will run it, and a `query` with nothing in it is refused here.
    #[serde(default)]
    pub sql: Option<String>,
    /// For `query`: the positional `$1..$n` values, as JSON. A JSON value is exactly what a script can
    /// write; the node turns each one into the type its column asked for.
    #[serde(default)]
    pub params: Vec<Value>,
}

impl ResourceOp {
    /// Parse the host-bridge argument. The refusals name the field a script forgot, because the script
    /// is the party that can fix it.
    pub fn parse(arg: &Value) -> anyhow::Result<Self> {
        let op: Self = serde_json::from_value(arg.clone())
            .map_err(|e| anyhow::anyhow!("ctx.resource: malformed op: {e}"))?;
        // The verb is answered first: an unknown one is refused before anything is minted, and the
        // two shapes below can then assume a verb that exists.
        op.write()?;
        if op.kind.is_empty() {
            anyhow::bail!("a resource op names `kind`");
        }
        if op.op == "query" {
            if op.sql.as_deref().unwrap_or("").trim().is_empty() {
                anyhow::bail!("a `query` op names the statement in `sql`");
            }
            if op.kind != "sql" {
                anyhow::bail!(
                    "`{}` is not asked with `query` — `query` is for a `sql` grant, and a file \
                     resource is `get` or `publish`",
                    op.kind
                );
            }
            return Ok(op);
        }
        if op.remote.is_empty() {
            anyhow::bail!(
                "`{}` names `remote` — the caller's own name under the grant's base",
                op.op
            );
        }
        if op.sql.is_some() {
            anyhow::bail!("`sql` is a `query` field; `{}` moves a `remote`", op.op);
        }
        Ok(op)
    }

    /// Whether this ask wants to publish. An unknown verb is refused by name: it is not "not a get",
    /// it is a mistake the script should see.
    pub fn write(&self) -> anyhow::Result<bool> {
        match self.op.as_str() {
            "get" => Ok(false),
            "publish" => Ok(true),
            // A query may write, so it is not "not a write" — the MODE answers, and the database is
            // what enforces it: `ro` runs the statement in a READ ONLY transaction, so a write fails
            // at the server instead of in a guess about the SQL text.
            "query" => Ok(false),
            other => anyhow::bail!(
                "`{other}` is not a resource op; a resource is `get`, `publish` or `query`"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_verbs_and_nothing_else() {
        let get = ResourceOp::parse(&serde_json::json!({
            "op": "get", "kind": "git", "remote": "demo"
        }))
        .expect("a get parses");
        assert!(!get.write().unwrap());
        assert!(get.mount.is_none() && get.at.is_none());

        let publish = ResourceOp::parse(&serde_json::json!({
            "op": "publish", "kind": "object", "remote": "a/b.txt", "ref": "main"
        }))
        .expect("a publish parses");
        assert!(publish.write().unwrap());
        assert_eq!(publish.at.as_deref(), Some("main"));

        let err = ResourceOp::parse(&serde_json::json!({
            "op": "list", "kind": "object", "remote": "a"
        }))
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a resource op"), "{err}");
    }

    #[test]
    fn a_missing_name_is_refused_before_anything_is_minted() {
        let err = ResourceOp::parse(&serde_json::json!({ "op": "get", "kind": "git" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("names `remote`"), "{err}");
    }

    /// A database is asked, not moved: `query` takes a statement and params, and the refusals keep the
    /// two shapes from bleeding into each other.
    #[test]
    fn a_query_is_a_statement_not_a_remote_name() {
        let query = ResourceOp::parse(&serde_json::json!({
            "op": "query", "kind": "sql",
            "sql": "select $1::int as n", "params": [7]
        }))
        .expect("a query parses");
        assert_eq!(query.sql.as_deref(), Some("select $1::int as n"));
        assert_eq!(query.params, vec![serde_json::json!(7)]);
        assert!(
            !query.write().unwrap(),
            "the mode, not the verb, decides whether it may write"
        );

        let blank = ResourceOp::parse(&serde_json::json!({
            "op": "query", "kind": "sql", "sql": "   "
        }))
        .unwrap_err()
        .to_string();
        assert!(blank.contains("names the statement"), "{blank}");

        let wrong_kind = ResourceOp::parse(&serde_json::json!({
            "op": "query", "kind": "object", "sql": "select 1"
        }))
        .unwrap_err()
        .to_string();
        assert!(wrong_kind.contains("is for a `sql` grant"), "{wrong_kind}");

        let sql_with_get = ResourceOp::parse(&serde_json::json!({
            "op": "get", "kind": "sql", "remote": "x", "sql": "select 1"
        }))
        .unwrap_err()
        .to_string();
        assert!(
            sql_with_get.contains("is a `query` field"),
            "{sql_with_get}"
        );
    }
}