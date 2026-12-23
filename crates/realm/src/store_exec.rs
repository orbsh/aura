//! The `ctx.store.emit(op)` executor (ADR-0026 §3): one host-bridge entry
//! carrying okm Collection operations as data. The executor resolves the
//! booth type's registry-allocated ns (`meta::ns_of`), rebuilds the type's
//! declared collection from the schema persisted at upload, and executes
//! the op through okm-core `DynamicCollection` — the schema-driven
//! arm of the two-mode storage model (okm ADR-0025). The op protocol
//! types live in aura-booth (`store_emit.rs`); JSON is the wire currency,
//! converted to okm-value `Variant` at this seam.
//!
//! wasm (Rust source) booths do NOT pass through here: they compile the
//! static mode (derive + okm-core `Collection`) into the module and talk
//! engine calls over the host bridge — same bytes, compiled schema.

use crate::mq::MqStore;
use aura_booth::{StoreOp, StoreOpKind};
use okm_core::model::access_method::{AccessMethod, AccessMethodKind, scan_access_method};
use okm_core::model::byte_reduce::{ByteReduce, ReduceSpec, reduce_get};
use okm_core::model::dynamic_collection::DynamicCollection;
use okm_core::model::encode::{encode_fields, encode_key};
use okm_core::acc::Value as AccValue;
use okm_value::{Dict, Variant as Value};
use std::collections::BTreeMap;
use std::sync::Mutex;

/// ReduceSpec holds a host-object logic (not cloneable) — declared specs
/// register here at plan parse; execution looks them up. Single-process
/// single-writer discipline (embedded mode) makes the global registry
/// safe; the plan is the only writer.
/// One declared reduce: (slot, group fields, preset kind).
type ReduceSpecData = (u16, Vec<String>, PresetKind);

static REDUCE_SPECS: std::sync::LazyLock<Mutex<BTreeMap<(String, String), ReduceSpecData>>> =
    std::sync::LazyLock::new(|| Mutex::new(BTreeMap::new()));
static INDEX_SPECS: std::sync::LazyLock<Mutex<BTreeMap<(String, String), IndexSpecData>>> =
    std::sync::LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// The names the row carries: the PAYLOAD declaration, hot or cold. Key fields
/// are not among them — the identity is the key, and OKM is a KV store whose
/// value may hold a field that happens to share a key field's name (okm
/// MODELING, "the key is independent of the value"), so such a name belongs to
/// the dynamic half like any other.
fn declared_names(schema: &okm_core::schema::CollectionSchema) -> Vec<&str> {
    schema
        .hot_fields
        .iter()
        .chain(schema.cold_fields.iter())
        .map(|f| f.name.as_str())
        .collect()
}

/// The document's dynamic half (the segment): `fetch` answers both slots
/// (ADR-0035 — the document is one map), so the declared names are dropped.
fn dynamic_half(schema: &okm_core::schema::CollectionSchema, doc: &Dict) -> Dict {
    let declared = declared_names(schema);
    doc.iter()
        .filter(|(name, _)| !declared.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The document's declared half: what `replace` needs to rebuild the row
/// unchanged while leaving no segment at all.
fn declared_half(schema: &okm_core::schema::CollectionSchema, doc: &Dict) -> Dict {
    let declared = declared_names(schema);
    doc.iter()
        .filter(|(name, _)| declared.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The cloneable schema data of one declared index — a fresh
/// `AccessMethod` is constructed per execution (the non-cloneable kinds
/// carry host objects; schema data is data).
#[derive(Clone, Debug)]
struct IndexSpecData {
    slot: u16,
    fields: Vec<String>,
    includes: Vec<String>,
}

impl IndexSpecData {
    fn access_method(&self) -> AccessMethod {
        AccessMethod {
            slot: self.slot,
            fields: self.fields.clone(),
            includes: self.includes.clone(),
            kind: AccessMethodKind::Plain,
            // ADR-0048: the caller's claim that what this face produces changed
            // for a reason the structure cannot show. Schema-declared plain
            // indexes have no such reason — a renumbering moves the slot, which
            // the fingerprint already covers — so the claim stays unset.
            version: 0,
        }
    }
}

/// The type's storage plan: ns + per-collection schemas (parsed from the
/// persisted interface_schema's `storage` block at upload).
#[derive(Clone, Debug)]
pub struct StorePlan {
    pub ns: u16,
    /// collection name → schema (serde form carried in interface_schema).
    pub collections: BTreeMap<String, okm_core::schema::CollectionSchema>,
    /// collection name → the RAW interface_schema entry (parsed from
    /// `storage.collections[name]`, kept verbatim). The python
    /// injection face (ADR-0037 4.16a) consumes exactly this shape —
    /// no re-serialization back from the parsed schema: the entry IS
    /// the single source, `collections` is its parsed half.
    pub entries: BTreeMap<String, serde_json::Value>,
    /// collection name → (index name → slot) — the spec data lives in
    /// the INDEX_SPECS registry.
    pub indexes: BTreeMap<String, BTreeMap<String, u16>>,
    /// collection name → (reduce name → declared preset spec).
    pub reduces: BTreeMap<String, BTreeMap<String, (u16, Vec<String>)>>,
}

impl StorePlan {
    /// Parse the `storage` block of an interface_schema value:
    /// `{ "storage": { "collections": { "<name>": <CollectionSchema serde>, ... } } }`.
    pub fn from_schema(ns: u16, schema: &serde_json::Value) -> anyhow::Result<Self> {
        let mut collections = BTreeMap::new();
        let mut entries: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        let mut indexes: BTreeMap<String, BTreeMap<String, u16>> = BTreeMap::new();
        let mut reduces: BTreeMap<String, BTreeMap<String, (u16, Vec<String>)>> = BTreeMap::new();
        if let Some(block) = schema.get("storage").and_then(|s| s.get("collections")) {
            let map = block.as_object().ok_or_else(|| {
                anyhow::anyhow!("interface_schema.storage.collections must be an object")
            })?;
            for (name, raw) in map {
                let cs: okm_core::schema::CollectionSchema =
                    serde_json::from_value(raw.get("schema").cloned().unwrap_or(raw.clone()))
                        .map_err(|e| anyhow::anyhow!("collection `{name}` schema parse: {e}"))?;
                collections.insert(name.clone(), cs);
                // Keep the RAW entry verbatim for the injection face
                // (ADR-0037 4.16a): it is already the `{schema, indexes,
                // reduces}` shape `Collection::with_store` reads.
                entries.insert(name.clone(), raw.clone());
                let mut idx = BTreeMap::new();
                if let Some(list) = raw.get("indexes").and_then(|x| x.as_array()) {
                    let mut specs = INDEX_SPECS
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for e in list {
                        let (n, am) = build_access_method(e)
                            .map_err(|e| anyhow::anyhow!("collection `{name}` index: {e}"))?;
                        idx.insert(n.clone(), am.slot);
                        specs.insert(
                            (name.clone(), n),
                            IndexSpecData {
                                slot: am.slot,
                                fields: am.fields,
                                includes: am.includes,
                            },
                        );
                    }
                }
                indexes.insert(name.clone(), idx);
                let mut red = BTreeMap::new();
                if let Some(list) = raw.get("reduces").and_then(|x| x.as_array()) {
                    for e in list {
                        let (n, spec, kind) = build_reduce(e)
                            .map_err(|e| anyhow::anyhow!("collection `{name}` reduce: {e}"))?;
                        red.insert(n.clone(), (spec.slot, spec.group_fields.clone()));
                        REDUCE_SPECS
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .insert(
                                (name.clone(), n.clone()),
                                (spec.slot, spec.group_fields.clone(), kind),
                            );
                    }
                }
                reduces.insert(name.clone(), red);
            }
        }
        Ok(Self {
            ns,
            collections,
            entries,
            indexes,
            reduces,
        })
    }
}

/// json → okm-value `Variant` (the executor seam; realm/value.rs is the
/// `DynamicValue` alias over the same type — two modes, one currency).
fn json_to_value(v: &serde_json::Value) -> Result<Value, String> {
    Ok(match v {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Value::Uint(u)
            } else if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else {
                Value::F64(n.as_f64().ok_or("non-finite number")?)
            }
        }
        serde_json::Value::String(s) => Value::Str(s.clone()),
        serde_json::Value::Array(items) => {
            // All-byte arrays are the JSON view of FixedBytes key fields;
            // anything else is a heterogeneous composite (legitimate in
            // the dynamic segment — schema-declared paths reject it).
            let bytes: Result<Vec<u8>, _> = items
                .iter()
                .map(|i| {
                    i.as_u64()
                        .map(|x| x as u8)
                        .ok_or_else(|| "not a byte".to_string())
                })
                .collect();
            match bytes {
                Ok(b) => Value::Bytes(b),
                Err(_) => {
                    let mut out = Vec::with_capacity(items.len());
                    for i in items {
                        out.push(json_to_value(i)?);
                    }
                    Value::Array(out)
                }
            }
        }
        serde_json::Value::Object(map) => {
            // Nested object: legitimate as a dynamic-segment field value;
            // schema-declared fixed-width paths reject it downstream.
            let mut m = Dict::new();
            for (k, v) in map {
                m.insert(k.clone(), json_to_value(v)?);
            }
            Value::Map(m)
        }
    })
}

fn json_map(v: &serde_json::Value, what: &str) -> Result<Dict, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| format!("{what} must be an object"))?;
    let mut m = Dict::new();
    for (k, v) in obj {
        m.insert(k.clone(), json_to_value(v)?);
    }
    Ok(m)
}

fn value_to_json(v: &Value) -> serde_json::Value {
    match v.as_acc() {
        AccValue::Uint(x) => serde_json::json!(x),
        AccValue::Int(x) => serde_json::json!(x),
        AccValue::Float(x) => serde_json::json!(x),
        AccValue::Bool(x) => serde_json::json!(x),
        AccValue::Null => serde_json::Value::Null,
        AccValue::Bytes(b) => {
            serde_json::Value::Array(b.iter().map(|&x| serde_json::json!(x)).collect())
        }
        AccValue::Str(s) => serde_json::json!(s),
        AccValue::Map(_) => match v.as_map() {
            Some(m) => map_to_json(m),
            None => serde_json::Value::Null,
        },
        AccValue::List(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| value_to_json(Value::from_ref(item)))
                .collect(),
        ),
    }
}

fn map_to_json(m: &Dict) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for (k, v) in m {
        out.insert(k.clone(), value_to_json(v));
    }
    serde_json::Value::Object(out)
}

/// Resolve a scan route's targets (Phase 4.13, event-flow.md §8.1): the
/// effector comes from the event payload, the reference (collection/index)
/// from the route row — resolved against the OWNING TYPE's plan (the
/// 4.16 DynamicCollection face; the scan path is free). Each hit row's
/// primary key IS a target instance key. The collection's primary key
/// must be a SINGLE key field — the instance key is one String, a
/// composite row key has no honest rendering, so multi-key collections
/// are a named error at resolve time (the registration surface should
/// reject them first; this is the enforced backstop).
pub fn resolve_scan_targets(
    store: &MqStore,
    plan: &StorePlan,
    collection: &str,
    index: &str,
    effector: &serde_json::Value,
) -> Result<Vec<String>, String> {
    let schema = plan.collections.get(collection).ok_or_else(|| {
        format!("resolve: collection `{collection}` is not declared by this type")
    })?;
    if schema.key_fields.len() != 1 {
        return Err(format!(
            "resolve: collection `{collection}` has a {}-field primary key; scan routes take a single-key collection",
            schema.key_fields.len()
        ));
    }
    let key_field = &schema.key_fields[0].name;
    let specs = INDEX_SPECS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let am = specs
        .get(&(collection.to_string(), index.to_string()))
        .ok_or_else(|| {
            format!("resolve: index `{index}` is not declared on collection `{collection}`")
        })?
        .access_method();
    drop(specs);
    let mut key_values = Dict::new();
    key_values.insert(
        am.fields[0].clone(),
        json_to_value(effector).map_err(|e| format!("resolve: effector: {e}"))?,
    );
    let encoded = encode_fields(schema, &am.fields, &key_values)
        .map_err(|e| format!("resolve: effector encode: {e}"))?;
    let ns_prefix = plan.ns.to_be_bytes().to_vec();
    let rows = scan_access_method(store, schema, &ns_prefix, &am, &encoded)
        .map_err(|e| format!("resolve: scan: {e}"))?;
    // Each hit's primary key map → the instance key string. Single key
    // field, so exactly one entry; rendered in its canonical string form.
    rows.into_iter()
        .map(|pk| {
            let v = pk
                .get(key_field)
                .ok_or_else(|| format!("resolve: hit row key missing `{key_field}`"))?;
            Ok(value_to_key_string(v))
        })
        .collect()
}

/// The canonical string form of a key-field value (U64 → decimal, string →
/// itself, bytes → hex). Scan routes need the row key as the instance-key
/// String; this is the single rendering rule (single-key collections only).
fn value_to_key_string(v: &Value) -> String {
    match v.as_acc() {
        AccValue::Str(s) => s.clone(),
        AccValue::Uint(x) => x.to_string(),
        AccValue::Int(x) => x.to_string(),
        AccValue::Float(x) => x.to_string(),
        AccValue::Bool(x) => x.to_string(),
        AccValue::Bytes(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        // Non-scalar key fields are rejected by the schema's fixed-width
        // key encoding long before this point; Null cannot be a key.
        _ => String::new(),
    }
}

/// Execute one op against the type's declared collections.
pub fn execute(
    store: &MqStore,
    plan: &StorePlan,
    op: &StoreOp,
) -> Result<serde_json::Value, String> {
    let schema = plan.collections.get(&op.collection).ok_or_else(|| {
        format!(
            "collection `{}` is not declared by this type (declared: {:?})",
            op.collection,
            plan.collections.keys().collect::<Vec<_>>()
        )
    })?;
    let indexes: Vec<AccessMethod> = plan
        .indexes
        .get(&op.collection)
        .map(|m| {
            let specs = INDEX_SPECS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.keys()
                .filter_map(|n| {
                    specs
                        .get(&(op.collection.clone(), n.clone()))
                        .map(IndexSpecData::access_method)
                })
                .collect()
        })
        .unwrap_or_default();
    let reduces: Vec<ReduceSpec> = plan
        .reduces
        .get(&op.collection)
        .map(|m| {
            let specs = REDUCE_SPECS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            m.keys()
                .filter_map(|n| {
                    specs
                        .get(&(op.collection.clone(), n.clone()))
                        .map(|(slot, group, kind)| ReduceSpec {
                            slot: *slot,
                            group_fields: group.clone(),
                            logic: Box::new(PresetLogic { kind: kind.clone() }),
                        })
                })
                .collect()
        })
        .unwrap_or_default();
    let coll =
        DynamicCollection::with_reduces(store.clone(), plan.ns, schema.clone(), indexes, reduces);
    match &op.op {
        StoreOpKind::PutDocument { key, doc } => {
            let k = encode_key(schema, &json_map(key, "key")?)
                .map_err(|e| e.to_string())?;
            let d = json_map(doc, "doc")?;
            // `merge` is the document write (ADR-0035): declared names rebuild
            // the row, the rest ride the dynamic segment.
            coll.put(&k, &d)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreOpKind::GetDocument { key } => {
            let k = encode_key(schema, &json_map(key, "key")?)
                .map_err(|e| e.to_string())?;
            match coll.fetch(&k)? {
                Some(m) => Ok(map_to_json(&m)),
                None => Ok(serde_json::Value::Null),
            }
        }
        StoreOpKind::DeleteDocument { key } => {
            let k = encode_key(schema, &json_map(key, "key")?)
                .map_err(|e| e.to_string())?;
            coll.purge(&k)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        // Field-level ops speak the DYNAMIC half of the document: name-keyed
        // values outside the schema's declared vocabulary. okm's segment-only
        // verbs are gone (ADR-0035 — the document is one map), so this arm
        // reads the whole document and keeps the names the schema does not
        // declare, and writes through `merge` (a delta) or `replace` (the map
        // is the document). Scalar values only — an object is a document, not
        // a field value.
        StoreOpKind::PutFields { key, fields } => {
            let k = encode_key(schema, &json_map(key, "key")?)
                .map_err(|e| e.to_string())?;
            // `merge` is the whole point of the arm split: it classifies these
            // names first — declared ones go through the row RMW (read, then
            // overwrite), everything else through the segment arm — so a
            // fields-only write touches no row at all. Reading the document
            // here first would throw that away.
            coll.put(&k, &json_map(fields, "fields")?)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreOpKind::GetFields { key, fields } => {
            let k = encode_key(schema, &json_map(key, "key")?)
                .map_err(|e| e.to_string())?;
            // An empty dynamic half is "no segment" — the same answer the
            // retired segment-only read gave (null, not an empty object).
            let segment = coll
                .fetch(&k)?
                .map(|m| dynamic_half(schema, &m))
                .filter(|m| !m.is_empty());
            match segment {
                Some(m) => {
                    if fields.is_empty() {
                        return Ok(map_to_json(&m));
                    }
                    let mut out = serde_json::Map::new();
                    for name in fields {
                        // Absent name: omitted from the result (the
                        // caller distinguishes by key presence).
                        if let Some(v) = m.get(name) {
                            out.insert(name.clone(), value_to_json(v));
                        }
                    }
                    Ok(serde_json::Value::Object(out))
                }
                None => Ok(serde_json::Value::Null),
            }
        }
        StoreOpKind::DeleteFields { key } => {
            let k = encode_key(schema, &json_map(key, "key")?)
                .map_err(|e| e.to_string())?;
            // Dropping the segment means the document IS its declared half: the
            // whole-document payload (`(&Value,)`) rebuilds the row from that map and
            // leaves no segment. Absent document → an empty map → a no-op purge.
            let doc = coll.fetch(&k)?.unwrap_or_default();
            let declared = declared_half(schema, &doc);
            coll.put(&k, (&declared,))?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreOpKind::Scan {
            index,
            value,
            limit,
        } => {
            let slots = plan
                .indexes
                .get(&op.collection)
                .ok_or_else(|| format!("collection `{}` declares no indexes", op.collection))?;
            let _slot = *slots.get(index).ok_or_else(|| {
                format!(
                    "index `{index}` is not declared (declared: {:?})",
                    slots.keys().collect::<Vec<_>>()
                )
            })?;
            // The encoded prefix: the indexed fields' values, in the
            // access method's field order, encoded by the schema
            // (fixed-width fields only — key or hot).
            let vals = value
                .as_array()
                .ok_or("scan value must be an array (one value per indexed field, in order)")?;
            let (index_fields, _index_slot) = {
                let specs = INDEX_SPECS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let am = specs
                    .get(&(op.collection.clone(), index.clone()))
                    .ok_or_else(|| format!("index `{index}` spec missing"))?;
                (am.fields.clone(), am.slot)
            };
            let mut key_values = Dict::new();
            for (fname, v) in index_fields.iter().zip(vals.iter()) {
                key_values.insert(fname.clone(), json_to_value(v)?);
            }
            let encoded = encode_fields(schema, &index_fields, &key_values)
                .map_err(|e| format!("scan prefix encode: {e}"))?;
            let ns_prefix = plan.ns.to_be_bytes().to_vec();
            let am = INDEX_SPECS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&(op.collection.clone(), index.clone()))
                .ok_or("index spec missing")?
                .access_method();
            let mut rows =
                scan_access_method(store, schema, &ns_prefix, &am, &encoded)?;
            if let Some(_n) = limit {
                rows.truncate(limit.unwrap_or(u64::MAX) as usize);
            }
            Ok(serde_json::Value::Array(
                rows.iter().map(map_to_json).collect(),
            ))
        }
        StoreOpKind::ReduceGet { reduce, group } => {
            let slots = plan
                .reduces
                .get(&op.collection)
                .ok_or_else(|| format!("collection `{}` declares no reduces", op.collection))?;
            let (slot, spec_group) = slots
                .get(reduce)
                .ok_or_else(|| {
                    format!(
                        "reduce `{reduce}` is not declared (declared: {:?})",
                        slots.keys().collect::<Vec<_>>()
                    )
                })?
                .clone();
            let g = json_map(group, "group")?;
            // Entry key: [ns 2B][slot u16 BE][group fields in declaration order].

            let mut key_values = Dict::new();
            for fname in &spec_group {
                let v = g
                    .get(fname.as_str())
                    .ok_or_else(|| format!("group value `{fname}` missing"))?;
                key_values.insert(fname.clone(), v.clone());
            }
            let mut entry = plan.ns.to_be_bytes().to_vec();
            entry.extend_from_slice(&slot.to_be_bytes());
            entry.extend_from_slice(
                &encode_fields(schema, &spec_group, &key_values)
                    .map_err(|e| e.to_string())?,
            );
            match reduce_get(store, &entry)? {
                Some(bytes) => {
                    if bytes.len() == 8 {
                        // The width check above makes the conversion
                        // total: copy into a fixed buffer instead of
                        // asking `try_into` for an error we just ruled out.
                        let mut buf = [0u8; 8];
                        buf.copy_from_slice(&bytes);
                        Ok(serde_json::json!(u64::from_be_bytes(buf)))
                    } else {
                        Ok(serde_json::Value::Array(
                            bytes.iter().map(|&b| serde_json::json!(b)).collect(),
                        ))
                    }
                }
                None => Ok(serde_json::Value::Null),
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::mq::MqStore;

    /// A minimal valid CollectionSchema: key = one U64 field, one hot U64
    /// payload field. Built as serde JSON (the interface_schema's cargo).
    pub(super) fn schema_json() -> serde_json::Value {
        serde_json::json!({
            "key_len": 8,
            "key_fields": [
                { "name": "id", "ty": "U64", "width": 8, "offset": 0, "tag": null }
            ],
            "layout_version": 1,
            "hot_width": 8,
            "payload_header_len": 3,
            "hot_fields": [
                { "name": "count", "ty": "U64", "width": 8, "offset": 0, "tag": null }
            ],
            "cold_fields": [],
            "slots": { "primary": 0, "dynamic": 1, "field_vocab_id": 2, "field_vocab_name": 3, "declared_index_base": 16385, "declared_reduce_base": 20481, "junction_base": 12288 }
        })
    }

    #[test]
    fn put_get_roundtrip_through_emit() {
        let store = MqStore::mem();
        let plan = StorePlan::from_schema(
            700,
            &serde_json::json!({
                "storage": { "collections": { "counters": schema_json() } }
            }),
        )
        .unwrap();
        let op = StoreOp {
            collection: "counters".into(),
            op: StoreOpKind::PutDocument {
                key: serde_json::json!({ "id": 7 }),
                doc: serde_json::json!({ "count": 42 }),
            },
        };
        execute(&store, &plan, &op).unwrap();
        let get = StoreOp {
            collection: "counters".into(),
            op: StoreOpKind::GetDocument {
                key: serde_json::json!({ "id": 7 }),
            },
        };
        let out = execute(&store, &plan, &get).unwrap();
        assert_eq!(out["count"], 42);
        // Distinct ns = no cross-talk.
        let other = StorePlan::from_schema(
            701,
            &serde_json::json!({
                "storage": { "collections": { "counters": schema_json() } }
            }),
        )
        .unwrap();
        let out = execute(&store, &other, &get).unwrap();
        assert!(out.is_null());
    }

    #[test]
    fn undeclared_collection_is_an_error() {
        let store = MqStore::mem();
        let plan = StorePlan::from_schema(700, &serde_json::json!({})).unwrap();
        let op = StoreOp {
            collection: "ghost".into(),
            op: StoreOpKind::GetDocument {
                key: serde_json::json!({ "id": 1 }),
            },
        };
        assert!(execute(&store, &plan, &op).is_err());
    }
}

// ---------------------------------------------------------------------
// Schema-declared access methods and preset reduces (from the
// interface_schema's storage block, as data):
//   "indexes":  [ { "name": "by_user", "slot": 16385, "fields": [...],
//                   "includes": [...], "kind": "plain" } ]
//   "reduces":  [ { "name": "total", "slot": 20481, "group": [...],
//                   "kind": "count" | {"high_water": "field"} | {"low_water": "field"} } ]
// Preset logics implement okm-core's ByteReduce in Rust (the acc is
// u64 BE — the same layout okm-core's presets use); host-language logic
// objects (python/steel callables) register through the bindings, not
// through schema data.

fn build_access_method(v: &serde_json::Value) -> Result<(String, AccessMethod), String> {
    let obj = v.as_object().ok_or("index entry must be an object")?;
    let name = obj
        .get("name")
        .and_then(|x| x.as_str())
        .ok_or("index missing name")?
        .to_string();
    let slot = obj
        .get("slot")
        .and_then(|x| x.as_u64())
        .ok_or("index missing slot")? as u16;
    let fields = obj
        .get("fields")
        .and_then(|x| x.as_array())
        .ok_or("index missing fields")?
        .iter()
        .map(|x| {
            x.as_str()
                .map(String::from)
                .ok_or_else(|| "index field not a string".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let includes = match obj.get("includes").and_then(|x| x.as_array()) {
        Some(a) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(String::from)
                    .ok_or_else(|| "includes field not a string".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?,
        None => Vec::new(),
    };
    let kind = match obj.get("kind").and_then(|x| x.as_str()).unwrap_or("plain") {
        "plain" => AccessMethodKind::Plain,
        other => return Err(format!("unsupported index kind `{other}`")),
    };
    Ok((
        name,
        AccessMethod {
            slot,
            fields,
            includes,
            kind,
            // Same reasoning as `IndexSpecData::access_method`: the declaration
            // carries no version, so the fingerprint compares structure alone.
            version: 0,
        },
    ))
}

/// Preset reduce logics over the u64 BE accumulator.
#[derive(Clone)]
enum PresetKind {
    Count,
    HighWater(String),
    LowWater(String),
}

struct PresetLogic {
    kind: PresetKind,
}

impl PresetLogic {
    fn field_u64(doc: &Dict, field: &str) -> Result<u64, String> {
        match doc.get(field).map(|v| v.as_acc()) {
            Some(AccValue::Uint(v)) => Ok(*v),
            Some(other) => Err(format!("reduce field `{field}` is not U64: {other:?}")),
            None => Err(format!("reduce field `{field}` missing from document")),
        }
    }
}

impl ByteReduce for PresetLogic {
    /// Fallible since okm 0d312693: a reduce's seed is the one thing the engine
    /// cannot derive, so the trait now lets a reduce refuse instead of handing
    /// back bytes it cannot vouch for. This one has a fixed answer per kind and
    /// never refuses.
    fn seed(&self) -> Result<Vec<u8>, String> {
        Ok(match self.kind {
            PresetKind::Count | PresetKind::HighWater(_) => 0u64.to_be_bytes().to_vec(),
            PresetKind::LowWater(_) => u64::MAX.to_be_bytes().to_vec(),
        })
    }
    fn fold(&self, acc: &mut Vec<u8>, _key: &Dict, document: &Dict) -> Result<(), String> {
        let mut cur = u64::from_be_bytes(acc.as_slice().try_into().unwrap_or([0u8; 8]));
        match &self.kind {
            PresetKind::Count => cur += 1,
            PresetKind::HighWater(f) => cur = cur.max(Self::field_u64(document, f)?),
            PresetKind::LowWater(f) => cur = cur.min(Self::field_u64(document, f)?),
        }
        *acc = cur.to_be_bytes().to_vec();
        Ok(())
    }
    fn unfold(
        &self,
        acc: &mut Vec<u8>,
        _key: &Dict,
        _document: &Dict,
    ) -> Result<(), String> {
        match &self.kind {
            PresetKind::Count => {
                let mut cur = u64::from_be_bytes(acc.as_slice().try_into().unwrap_or([0u8; 8]));
                cur = cur.saturating_sub(1);
                *acc = cur.to_be_bytes().to_vec();
                Ok(())
            }
            // Watermark: never falls.
            PresetKind::HighWater(_) | PresetKind::LowWater(_) => Ok(()),
        }
    }
}

fn build_reduce(v: &serde_json::Value) -> Result<(String, ReduceSpec, PresetKind), String> {
    let obj = v.as_object().ok_or("reduce entry must be an object")?;
    let name = obj
        .get("name")
        .and_then(|x| x.as_str())
        .ok_or("reduce missing name")?
        .to_string();
    let slot = obj
        .get("slot")
        .and_then(|x| x.as_u64())
        .ok_or("reduce missing slot")? as u16;
    let group_fields = match obj.get("group").and_then(|x| x.as_array()) {
        Some(a) => a
            .iter()
            .map(|x| {
                x.as_str()
                    .map(String::from)
                    .ok_or_else(|| "group field not a string".to_string())
            })
            .collect::<Result<Vec<_>, _>>()?,
        None => Vec::new(),
    };
    let kind_v = obj.get("kind").ok_or("reduce missing kind")?;
    let kind_name = kind_v.as_str().map(String::from).unwrap_or_default();
    let (logic, _field) = if kind_name == "count" {
        (PresetKind::Count, None)
    } else if let Some(f) = kind_v.get("high_water").and_then(|x| x.as_str()) {
        (PresetKind::HighWater(f.to_string()), Some(f.to_string()))
    } else if let Some(f) = kind_v.get("low_water").and_then(|x| x.as_str()) {
        (PresetKind::LowWater(f.to_string()), Some(f.to_string()))
    } else {
        return Err(format!("unsupported reduce kind `{kind_name}`"));
    };
    let spec = ReduceSpec {
        slot,
        group_fields: group_fields.clone(),
        logic: Box::new(PresetLogic {
            kind: logic.clone(),
        }),
    };
    Ok((name, spec, logic))
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    use super::tests::schema_json;
    #[test]
    fn scan_and_reduce_through_emit() {
        let store = MqStore::mem();
        let plan = StorePlan::from_schema(710, &serde_json::json!({
            "storage": { "collections": { "orders": {
                "schema": schema_json(),
                "indexes": [ { "name": "by_count", "slot": 16385, "fields": ["count"], "kind": "plain" } ],
                "reduces": [ { "name": "n", "slot": 20481, "group": ["id"], "kind": "count" },
                             { "name": "peak", "slot": 20482, "group": ["id"], "kind": { "high_water": "count" } } ]
            } } }
        }))
        .unwrap();
        for (id, count) in [(1u64, 10u64), (2, 20)] {
            execute(
                &store,
                &plan,
                &StoreOp {
                    collection: "orders".into(),
                    op: StoreOpKind::PutDocument {
                        key: serde_json::json!({ "id": id }),
                        doc: serde_json::json!({ "count": count }),
                    },
                },
            )
            .unwrap();
        }
        // Index scan by count value.
        let scan = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "orders".into(),
                op: StoreOpKind::Scan {
                    index: "by_count".into(),
                    value: serde_json::json!([20]),
                    limit: None,
                },
            },
        )
        .unwrap();
        assert_eq!(scan.as_array().unwrap().len(), 1, "one order with count=20");
        assert_eq!(
            scan[0]["id"], 2,
            "scan results are KEY maps (the id of the count=20 order)"
        );
        // Preset reduce: count = 1 per group; high_water = the count.
        let rg = |name: &str, id: u64| {
            execute(
                &store,
                &plan,
                &StoreOp {
                    collection: "orders".into(),
                    op: StoreOpKind::ReduceGet {
                        reduce: name.into(),
                        group: serde_json::json!({ "id": id }),
                    },
                },
            )
            .unwrap()
        };
        assert_eq!(rg("n", 1), serde_json::json!(1u64));
        assert_eq!(rg("peak", 2), serde_json::json!(20u64));
        // Absent group → null.
        assert!(rg("n", 99).is_null());
    }

    #[test]
    fn field_level_ops_through_emit() {
        let store = MqStore::mem();
        let plan = StorePlan::from_schema(
            720,
            &serde_json::json!({
                "storage": { "collections": { "notes": schema_json() } }
            }),
        )
        .unwrap();
        let put = |id: u64| StoreOp {
            collection: "notes".into(),
            op: StoreOpKind::PutDocument {
                key: serde_json::json!({ "id": id }),
                doc: serde_json::json!({ "count": 1 }),
            },
        };
        execute(&store, &plan, &put(1)).unwrap();

        // Field write + read-back (whole map).
        execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::PutFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: serde_json::json!({ "note": "hello", "weight": 9 }),
                },
            },
        )
        .unwrap();
        let get_all = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: vec![],
                },
            },
        )
        .unwrap();
        assert_eq!(get_all["note"], "hello");
        assert_eq!(get_all["weight"], 9);

        // Selective read: present names returned, absent omitted.
        let get_some = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: vec!["note".into(), "ghost".into()],
                },
            },
        )
        .unwrap();
        assert_eq!(get_some.as_object().unwrap().len(), 1);
        assert_eq!(get_some["note"], "hello");

        // A delta: `weight` moves, `note` (not given) stays — that is what
        // `merge` means now; dropping a name is a whole-document `replace`.
        execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::PutFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: serde_json::json!({ "weight": 10 }),
                },
            },
        )
        .unwrap();
        let get_all = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: vec![],
                },
            },
        )
        .unwrap();
        assert_eq!(
            get_all.as_object().unwrap().len(),
            2,
            "merge keeps the names it was not given"
        );
        assert_eq!(get_all["note"], "hello");
        assert_eq!(get_all["weight"], 10);

        // Field map is independent of the primary document (dynamic
        // segment REPLACES the slot-1 entry only; declared fields RMW).
        let doc = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetDocument {
                    key: serde_json::json!({ "id": 1 }),
                },
            },
        )
        .unwrap();
        assert_eq!(doc["count"], 1);

        // Delete drops the whole field entry; document survives.
        execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::DeleteFields {
                    key: serde_json::json!({ "id": 1 }),
                },
            },
        )
        .unwrap();
        let gone = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: vec![],
                },
            },
        )
        .unwrap();
        assert!(gone.is_null(), "no dynamic entry = null");
        let doc = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetDocument {
                    key: serde_json::json!({ "id": 1 }),
                },
            },
        )
        .unwrap();
        assert_eq!(
            doc["count"], 1,
            "primary document untouched by delete_fields"
        );

        // Composite values (nested object / heterogeneous array) round-trip
        // through the dynamic segment.
        execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::PutFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: serde_json::json!({
                        "meta": { "depth": 2, "kind": "auto" },
                        "tags": ["a", 3]
                    }),
                },
            },
        )
        .unwrap();
        let comp = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetFields {
                    key: serde_json::json!({ "id": 1 }),
                    fields: vec![],
                },
            },
        )
        .unwrap();
        assert_eq!(comp["meta"]["depth"], 2);
        assert_eq!(comp["meta"]["kind"], "auto");
        assert_eq!(comp["tags"][0], "a");
        assert_eq!(comp["tags"][1], 3);

        // Distinct keys have distinct field maps.
        execute(&store, &plan, &put(2)).unwrap();
        let empty = execute(
            &store,
            &plan,
            &StoreOp {
                collection: "notes".into(),
                op: StoreOpKind::GetFields {
                    key: serde_json::json!({ "id": 2 }),
                    fields: vec![],
                },
            },
        )
        .unwrap();
        assert!(empty.is_null(), "other documents have no dynamic entry");
    }
}
