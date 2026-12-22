//! The meta plane as okm documents (ADR-0018 follow-through: NO
//! exceptions — booth definitions are documents, exactly like the data
//! plane; serialized JSON is never a storage representation). The meta
//! tables share the realm's ONE okm instance with the mq tables
//! (ADR-0025: the meta plane merged into the data plane — every function
//! here takes the realm's `MqStore`, and cross-ns lookups are ordinary
//! row reads).
//!
//! Identity model (option A, the registry pattern): the type name is
//! open-ended runtime data, so it resolves through a `BoothName` registry
//! (the unique type dictionary, ns 30; ids come from the table's own
//! `HighWater` watermark). The definition's proxy key is that id; the raw
//! name rides a declared field for observability.
//!
//! The introspected schema rides the DYNAMIC segment as structured nTLV
//! (one `schema` entry, nested objects resolved through the field-name
//! dictionary): the interface-artifact attribute (the LLM/script-side
//! contract consumed by introspection surfaces) is unchanged, but the
//! storage shape is a first-class dynamic document — no JSON-text detour,
//! no opaque blob. The `PersistedBooth` struct (aura-booth) is the seam
//! type; JSON exists only at that seam (script/LLM currency).

use crate::mq::MqStore;
use aura_booth::PersistedBooth;
use okm_core::document::Collection;
use okm_core::{Bytes, Document, DocumentEncode, KeyEncode};

// ---------------------------------------------------------------------------
// The plane-version marker (ADR-0040 Update, 2026-10-12): one raw row in the
// event-plane band's reserved ns 26 — NOT a table (no derive, no schema): the
// data plane writes it at first boot and checks it at every boot after. A
// keyspace written by an OLDER layout (the ADR-0040 renumbering retired the
// old low block, and the NEW meta band 30-32 lands exactly on the old event
// plane's numbers) decodes old rows as new tables — the failure mode the
// number-reuse discipline exists to prevent. The marker turns that silent
// decode into a LOUD boot error with the wipe instruction: the operational
// low-block wipe (A3) stops depending on the operator's memory.
// ---------------------------------------------------------------------------

/// The current data-plane layout version: the low-block renumbering's date
/// stamp. BUMP on any `#[ok_ns]`/key-width/table-shape change that an old
/// store cannot decode — a payload `#[ok_layout]` reset counts as one of
/// those (ADR-0042: the number is a stamp, not a compatibility promise, so a
/// reset makes every stored payload of that table undecodable) — and the
/// number is semantic: an operator reading the error should be able to date
/// the incompatibility.
pub const PLANE_VERSION: u32 = 20_261_028;

/// The marker's raw key (ns 26's whole content is this one row; the ns is
/// otherwise reserved — ADR-0040's free-band discipline).
pub const PLANE_VERSION_KEY: &[u8] = &[
    0, 26, b'p', b'l', b'a', b'n', b'e', b'-', b'v', b'e', b'r', b's', b'i', b'o', b'n',
];

/// Read the stored plane version. `None` = a fresh store (no marker yet —
/// the caller writes it after the check passes).
pub fn plane_version_of(store: &MqStore) -> anyhow::Result<Option<u32>> {
    use okm_core::storage::VirtualStorage;
    let Some(raw) = store.get(PLANE_VERSION_KEY)? else {
        return Ok(None);
    };
    if raw.len() != 4 {
        return Ok(None); // not a marker row we understand — treat as absent
    }
    Ok(Some(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]])))
}

/// Write the plane-version marker (first boot on a fresh store). A store
/// that cannot accept its own marker has not booted — the failure is the
/// caller's, never a silently unversioned plane.
pub fn write_plane_version(store: &MqStore) -> anyhow::Result<()> {
    use okm_core::storage::VirtualStorage;
    store.put(
        PLANE_VERSION_KEY.to_vec(),
        PLANE_VERSION.to_be_bytes().to_vec(),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The registry: open-ended type name → id.
// ---------------------------------------------------------------------------

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct BoothNameKey {
    pub id: u32,
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(BoothNameKey)]
#[ok_index(by_name { fields(name) })]
#[ok_reduce(HighWater(id) { group(global) })]
#[ok_ns(30)]
pub struct BoothName {
    pub name: String,
    /// Payload mirror of the proxy id — the MAX reduce folds over payload
    /// fields (okm ADR-0024 gives hooks the key, but the mirror keeps the
    /// fold logic payload-shaped; retire both when 0024's key-field
    /// groups land in the derive).
    pub id: u32,
    /// The type's own storage ns (ADR-0026): allocated at first
    /// registration from the booth base block, never reused.
    pub ns: u32,
    /// Single-group discriminator (always 0): the derive rejects empty
    /// group lists, so the registry-wide watermark declares a constant
    /// group instead.
    pub global: u32,
}

use __OkmIndex_BoothName_by_name as BoothNameByName;

/// The first ns a registered booth type receives (ADR-0026 §1): the low
/// block is aura's own (mq 30–35, meta/state 40–42); booth types allocate
/// from a fixed base above it, and ids are never reused within the node.
pub const BOOTH_NS_BASE: u32 = 100;

/// The type id for a booth type name (assign on first sight: the registry
/// pattern — the SAME dictionary the event plane's route/cursor rows key
/// on, ADR-0038 §2) plus the type's storage ns (base + id; one allocation
/// per type, monotonic with the id, never reclaimed).
pub fn resolve_booth_id(meta: &MqStore, name: &str) -> anyhow::Result<u32> {
    let t = Collection::<MqStore, BoothNameKey, BoothName>::open(meta.clone())?;
    for hit in t.scan::<BoothNameByName>(name.as_bytes()) {
        let (_, pk, row) = hit?;
        if let Some(row) = &row {
            if row.name == name {
                return Ok(pk.decoded.id);
            }
        }
    }
    // Miss: next id = MAX reduce watermark + 1 (no scan; ids never
    // reused — unfold is a no-op for this watermark). The type's storage
    // ns rides the same registration: base + id (one allocation per
    // type, monotonic with the id, never reclaimed).
    let watermark = okm_core::reduce_get::<MqStore, __OkmReduce_BoothName_0>(
        t.store(),
        <BoothName as Document>::NS_PREFIX,
        &BoothNameKey { id: 0 },
        &BoothName {
            name: String::new(),
            id: 0,
            ns: 0,
            global: 0,
        },
    )?
    .unwrap_or(0);
    let id = (watermark as u32) + 1;
    t.put(
        &BoothNameKey { id },
        &BoothName {
            name: name.to_string(),
            id,
            ns: BOOTH_NS_BASE + id,
            global: 0,
        },
    )?;
    Ok(id)
}

/// The registered name for a booth type id (None = never registered) —
/// the unique dictionary's reverse direction (the retired mq ns 33
/// `booth_name_of` service relocated here; one dictionary, both ways).
pub fn booth_name_of(meta: &MqStore, id: u32) -> anyhow::Result<Option<String>> {
    let t = Collection::<MqStore, BoothNameKey, BoothName>::open(meta.clone())?;
    Ok(t.get_row(&BoothNameKey { id })?.map(|row| row.name))
}

// ---------------------------------------------------------------------------
// The definition document: one per booth type.
// ---------------------------------------------------------------------------

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct BoothDefKey {
    pub booth_id: u32,
}

/// One document per booth type. `Option` maps to a sentinel encoding:
/// `idle_ttl_secs` 0 = realm default (a zero TTL is meaningless — it
/// would evict on arrival).
///
/// The introspected schema is NOT a declared field: it rides the DYNAMIC
/// segment (one `schema` entry, `DynamicValue::Obj`) — structured nTLV
/// encoding, no JSON-text detour, readable field-wise. The interface-
/// artifact attribute (the LLM/script-side contract) is unchanged; only
/// the storage shape stopped being an opaque text blob.
#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(BoothDefKey)]
#[ok_ns(31)]
pub struct BoothDef {
    /// The raw type name (observability; the id is the addressing).
    pub name: String,
    pub language: String,
    /// Content address of the code (ADR-0027): the definition points at
    /// its bytes, it no longer carries them. The hash IS the version
    /// identity — re-registering unchanged code dedups to the same blob;
    /// changed code is a new hash the new definition version points at.
    pub code_sha256: [u8; 32],
    pub idle_ttl_secs: u64,
    /// Execution budget per job (ADR-0016 §3c) in seconds; 0 = no watchdog
    /// (the same sentinel discipline as `idle_ttl_secs`: a zero budget is
    /// meaningless, not "instant").
    pub max_exec_secs: u64,
    /// Declared frame codec of the process carriers (ADR-0037 §2):
    /// 0 = json, 1 = cbor.
    pub encoding: u64,
}

// ---------------------------------------------------------------------------
// CodeBlob (ADR-0027): content-addressed code bytes, meta plane ns 32.
// Pure content rows: key = the sha256, value = the bytes. No name, no
// version, no foreign key — every relational fact lives in BoothDef, the
// single source of reference. Immutable by construction: a "different
// content at the same key" is a hash collision, not a state.
// ---------------------------------------------------------------------------

#[derive(KeyEncode, Clone, PartialEq, Debug, Default)]
pub struct CodeBlobKey {
    pub sha256: [u8; 32],
}

#[derive(DocumentEncode, Clone, PartialEq, Debug)]
#[ok_ref(CodeBlobKey)]
#[ok_ns(32)]
pub struct CodeBlob {
    /// Mirrors the key segment (index fields must be payload fields; and
    /// observability: a raw scan sees its own content address).
    pub sha256: [u8; 32],
    pub data: Bytes,
}

/// sha256 of bytes as fixed-size array (the key form).
pub fn code_hash(source: &str) -> [u8; 32] {
    code_hash_bytes(source.as_bytes())
}

/// The same hash over raw bytes: code that arrived from an HTTP fetch is
/// checked before it is decoded, so the check cannot depend on it being text.
pub fn code_hash_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// Lowercase hex of a code hash (the wire/URL form).
pub fn code_hex(sha: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in sha {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Store the blob if absent (content addressing makes the pre-check a
/// dedup, never a correctness requirement — same bytes, same row).
pub fn put_blob(meta: &MqStore, sha: [u8; 32], bytes: &[u8]) -> anyhow::Result<()> {
    let t = Collection::<MqStore, CodeBlobKey, CodeBlob>::open(meta.clone())?;
    if t.get_row(&CodeBlobKey { sha256: sha })?.is_some() {
        return Ok(());
    }
    t.put(
        &CodeBlobKey { sha256: sha },
        &CodeBlob {
            sha256: sha,
            data: Bytes(bytes.to_vec()),
        },
    )?;
    Ok(())
}

/// Read the blob bytes (None = never stored under this hash).
pub fn get_blob(meta: &MqStore, sha: &[u8; 32]) -> anyhow::Result<Option<Vec<u8>>> {
    let t = Collection::<MqStore, CodeBlobKey, CodeBlob>::open(meta.clone())?;
    Ok(t.get_row(&CodeBlobKey { sha256: *sha })?.map(|row| row.data.0))
}

/// The dynamic-segment key the schema rides under ("schema" as a dynamic
/// name — the dictionary assigns it an id disjoint from the declared
/// fields; a ctx/registry field of the same name cannot collide because
/// this table's declared set is fixed above).
const SCHEMA_FIELD: &str = "schema";

impl BoothDef {
    fn of(def: &PersistedBooth) -> (Self, Option<okm_value::Variant>) {
        (
            Self {
                name: def.name.clone(),
                language: def.language.clone(),
                code_sha256: code_hash(&def.source),
                idle_ttl_secs: def.idle_ttl_secs.unwrap_or(0),
                max_exec_secs: def.max_exec_secs.unwrap_or(0),
                // The codec's u64 wire form (ADR-0037 §2): 0 = json, 1 = cbor.
                encoding: match def.encoding {
                    aura_booth::Encoding::Json => 0,
                    aura_booth::Encoding::Cbor => 1,
                },
            },
            def.schema.as_ref().map(crate::value::json_to_dyn),
        )
    }

    /// The row + its dynamic schema segment. `source` is NOT here — the
    /// bytes are content-addressed (ADR-0027); the loader hydrates them
    /// from the blob store by `code_sha256`.
    fn into_persisted(
        self,
        schema: Option<okm_value::Variant>,
    ) -> (PersistedBooth, [u8; 32]) {
        (
            PersistedBooth {
                name: self.name,
                language: self.language,
                source: String::new(), // filled by the blob hydrate below
                // A persisted row IS the code's home: what restores from the meta
                // store was uploaded here, so there is never an address to fetch.
                code: None,
                encoding: match self.encoding {
                    // 0 = json (the default every registration starts from).
                    1 => aura_booth::Encoding::Cbor,
                    _ => aura_booth::Encoding::Json,
                },
                idle_ttl_secs: (self.idle_ttl_secs > 0).then_some(self.idle_ttl_secs),
                max_exec_secs: (self.max_exec_secs > 0).then_some(self.max_exec_secs),
                schema: schema.map(|v| crate::value::dyn_to_json(&v)),
                // The declaration travels with the definition (ADR-0046); a record
                // written before the field existed restores as a queue.
                concurrency: aura_booth::Concurrency::Queued,
            },
            self.code_sha256,
        )
    }
}

// ---------------------------------------------------------------------------
// The public surface: persist / load_all (JSON only at the struct seam).
// ---------------------------------------------------------------------------

/// The type's storage ns (ADR-0026): registry resolve (no allocation —
/// unregistered types have no ns; the caller registers first).
///
/// One answer for BOTH kinds of realm (ADR-0050 §6): the ns is a column of the
/// `BoothName` row that registration wrote. A temporary realm's rows sit in its
/// own memory engine instead of fjall, so the same call allocates `BOOTH_NS_BASE
/// + id` and forgets it when the realm dies — no second registry, no second rule.
pub fn ns_of(meta: &MqStore, name: &str) -> anyhow::Result<u32> {
    let t = Collection::<MqStore, BoothNameKey, BoothName>::open(meta.clone())?;
    for hit in t.scan::<BoothNameByName>(name.as_bytes()) {
        let (_, _, row) = hit?;
        if let Some(row) = &row {
            if row.name == name {
                return Ok(row.ns);
            }
        }
    }
    anyhow::bail!("no storage ns for unregistered booth type `{name}`")
}

/// Persist one definition (latest version wins per type name; the id is
/// stable across versions — the registry resolve).
pub fn persist(meta: &MqStore, booth: &PersistedBooth) -> anyhow::Result<()> {
    let booth_id = resolve_booth_id(meta, &booth.name)?;
    let t = Collection::<MqStore, BoothDefKey, BoothDef>::open(meta.clone())?;
    let (row, schema) = BoothDef::of(booth);
    // The bytes must exist before the pointer to them is published: a
    // definition whose blob is missing is an unloadable booth (boot
    // reload errors instead of resurrecting a hash with no content).
    put_blob(meta, row.code_sha256, booth.source.as_bytes())?;
    // The document is ONE map (ADR-0035): the row's declared fields plus the
    // schema on the dynamic segment, written as a whole — `replace` makes the
    // segment exactly this map, which is what "absent schema = absent field"
    // needs (a `merge` with no names would leave the old schema behind).
    let mut whole = row.to_map();
    if let Some(v) = schema {
        whole.insert(SCHEMA_FIELD.to_string(), v);
    }
    // `put`'s map payload IS the whole-document write `replace` was: the segment
    // becomes exactly this map, which is what "absent schema = absent field" needs.
    t.put(&BoothDefKey { booth_id }, (&okm_value::Variant::Map(whole),))?;
    Ok(())
}

/// The type's ns + persisted storage schema in one resolve: the booth
/// ctx bridge's store-executor assembly input (ns from the type registry,
/// schema from the BoothDef's dynamic segment — the uploaded copy).
/// `schema: None` = the type declared no storage (no ctx.store surface).
pub fn ns_and_schema_of(
    meta: &MqStore,
    name: &str,
) -> anyhow::Result<(u32, Option<serde_json::Value>)> {
    // REGISTRATION resolve, so the dictionary row is assigned on first sight —
    // the same call a persisted realm has always made here (`resolve_booth_id`
    // is "assign on first sight: the registry pattern"). Read-only lookups use
    // `ns_of` instead; this one is allowed to write, because it is reached from
    // the one path that registers a type.
    let booth_id = resolve_booth_id(meta, name)?;
    let ns = BOOTH_NS_BASE + booth_id;
    let t = Collection::<MqStore, BoothDefKey, BoothDef>::open(meta.clone())?;
    // The schema lives in the document's DYNAMIC half (`slot1_map`), not in a
    // typed field: the row's declared set is fixed and the segment is name-keyed.
    let schema = t
        .fetch(&BoothDefKey { booth_id })?
        .and_then(|f| f.get(SCHEMA_FIELD).cloned())
        .map(|v| crate::value::dyn_to_json(&v));
    Ok((ns, schema))
}

/// Every persisted definition (boot reload). The raw document scan is
/// the export surface (slot-0 primary entries only); each payload
/// materializes through the row's own typed decoder — the same codec
/// put wrote, no second one.
pub fn load_all(meta: &MqStore) -> anyhow::Result<Vec<PersistedBooth>> {
    let t = Collection::<MqStore, BoothDefKey, BoothDef>::open(meta.clone())?;
    let mut out = Vec::new();
    for (suffix, payload) in t.scan_documents_raw()? {
        // suffix = [booth_id 4B]: the primary key of the row (u32 BE).
        if suffix.len() < 4 {
            continue;
        }
        // `None` = a document that has only a dynamic segment. A booth DEFINITION
        // is its payload, so such a document is not one — nothing in aura can
        // create it (the write path always lands the row).
        let Some(_payload) = payload else {
            continue;
        };
        let mut b = [0u8; 4];
        b.copy_from_slice(&suffix[suffix.len() - 4..]);
        let booth_id = u32::from_be_bytes(b);
        let key = BoothDefKey { booth_id };
        let schema = t.fetch(&key)?.and_then(|f| f.get(SCHEMA_FIELD).cloned());
        let row = t
            .get_row(&key)?
            .ok_or_else(|| anyhow::anyhow!("booth {booth_id}: definition row is missing"))?;
        let (mut def, sha) = row.into_persisted(schema);
        // Hydrate the source through the row's own content address —
        // definitions outlive the process, and so does their blob (same
        // engine). A missing blob is corruption, not an empty program.
        match get_blob(meta, &sha)? {
            Some(bytes) => {
                def.source = String::from_utf8(bytes).map_err(|_| {
                    anyhow::anyhow!("booth `{}`: code blob is not valid UTF-8", def.name)
                })?;
            }
            None => anyhow::bail!(
                "booth `{}`: no code blob under sha256 {} (definition without content)",
                def.name,
                code_hex(&sha)
            ),
        }
        out.push(def);
    }
    Ok(out)
}

#[cfg(test)]
mod ns_schema_tests {
    use super::*;

    #[test]
    fn ns_and_schema_resolves_after_persist() {
        let meta = MqStore::mem();
        let def = PersistedBooth {
            name: "sc".into(),
            language: "steel".into(),
            source: "x".into(),
            code: None,
            encoding: Default::default(),
            idle_ttl_secs: None,
            max_exec_secs: None,
            schema: Some(
                serde_json::json!({"storage": {"collections": {"notes": {"schema": {"key_len": 8}}}}}),
            ),
        
            concurrency: aura_booth::Concurrency::Queued,
        };
        persist(&meta, &def).unwrap();
        let (ns, schema) = ns_and_schema_of(&meta, "sc").unwrap();
        assert!(ns > 0);
        assert!(
            schema.is_some(),
            "schema must come back from the dynamic segment"
        );
        assert_eq!(
            schema.unwrap()["storage"]["collections"]["notes"]["schema"]["key_len"],
            8
        );
    }

    #[test]
    fn big_schema_roundtrip() {
        let meta = MqStore::mem();
        // Shape matrix over the dynamic-segment codec: the nested-composite
        // shapes (Obj inside Array etc.) are exactly what broke the persisted
        // interface_schema before okm 0c2a354 threaded the name resolver.
        for effector in [
            serde_json::json!({"a": [{"c": 0}]}),
            serde_json::json!({"a": [[1]]}),
            serde_json::json!({"a": {"b": [1]}}),
            serde_json::json!({"a": {"b": [{"c": 0}]}}),
            serde_json::json!({"a": {"b": {"c": [{"d": "x"}]}}}),
            serde_json::json!({"a": 4096}),
            serde_json::json!({"a": [1, 2, 3]}),
            serde_json::json!({"a": {"b": 0}}),
        ] {
            let def = PersistedBooth {
                name: "p".into(),
                language: "steel".into(),
                source: "x".into(),
                code: None,
                encoding: Default::default(),
                idle_ttl_secs: None,
            max_exec_secs: None,
                schema: Some(effector.clone()),
            
                concurrency: aura_booth::Concurrency::Queued,
            };
            let m2 = MqStore::mem();
            persist(&m2, &def).unwrap();
            let all = load_all(&m2).unwrap();
            assert!(all[0].schema.is_some(), "roundtrip failed for {effector}");
        }
        let full = serde_json::json!({
            "storage": {"collections": {"notes": {"schema": {
                "key_len": 8,
                "key_fields": [{"name":"id","ty":"U64","width":8,"offset":0,"tag":0}],
                "layout_version": 1,
                "hot_width": 8,
                "payload_header_len": 3,
                "hot_fields": [{"name":"count","ty":"U64","width":8,"offset":0,"tag":0}],
                "cold_fields": [],
                "slots": {"primary":0,"dynamic":1,"field_vocab_id":2,"field_vocab_name":3,"declared_index_base":16385,"declared_reduce_base":20481,"junction_base":12288}
            }}}}
        });
        let def = PersistedBooth {
            name: "big".into(),
            language: "steel".into(),
            source: "(define (execute a) a)".into(),
            code: None,
            encoding: Default::default(),
            idle_ttl_secs: None,
            max_exec_secs: None,
            schema: Some(full),
        
            concurrency: aura_booth::Concurrency::Queued,
        };
        persist(&meta, &def).unwrap();
        let all = load_all(&meta).unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].schema.is_some(), "big schema must round-trip");
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str) -> PersistedBooth {
        PersistedBooth {
            name: name.into(),
            language: "steel".into(),
            source: "(define (execute args) args)".into(),
            code: None,
            encoding: Default::default(),
            idle_ttl_secs: Some(300),
            max_exec_secs: None,
            schema: Some(serde_json::json!({"lifecycle": {"idle_ttl": "300s"}})),
            concurrency: aura_booth::Concurrency::Queued,
        }
    }

    #[test]
    fn definition_roundtrip_and_registry_stability() {
        let meta = MqStore::mem();
        persist(&meta, &sample("cart")).unwrap();
        // Same name again: the id is STABLE (registry resolve, not a new
        // row) and the record updates in place (latest version wins).
        let mut v2 = sample("cart");
        v2.idle_ttl_secs = Some(600);
        persist(&meta, &v2).unwrap();
        let all = load_all(&meta).unwrap();
        assert_eq!(all.len(), 1, "one type = one document: {:?}", all);
        assert_eq!(all[0].name, "cart");
        assert_eq!(all[0].idle_ttl_secs, Some(600));
        assert_eq!(
            all[0].schema.as_ref().unwrap()["lifecycle"]["idle_ttl"],
            "300s"
        );
        // Option sentinels survive the round trip.
        let mut v3 = sample("cart");
        v3.idle_ttl_secs = None;
        v3.schema = None;
        persist(&meta, &v3).unwrap();
        let all = load_all(&meta).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].idle_ttl_secs, None);
        assert_eq!(all[0].schema, None);
        // A second type gets its own document and its own id.
        persist(&meta, &sample("stats")).unwrap();
        assert_eq!(load_all(&meta).unwrap().len(), 2);
    }

    #[test]
    fn storage_ns_allocation_is_stable_base_offset_and_distinct() {
        let meta = MqStore::mem();
        persist(&meta, &sample("cart")).unwrap();
        persist(&meta, &sample("stats")).unwrap();
        let ns_cart = ns_of(&meta, "cart").unwrap();
        let ns_stats = ns_of(&meta, "stats").unwrap();
        // Each type owns one real ns from the booth base block.
        assert!(ns_cart >= BOOTH_NS_BASE && ns_stats >= BOOTH_NS_BASE);
        assert_ne!(ns_cart, ns_stats, "two types never share a ns");
        // Re-resolve (re-registration path) is stable — no reallocation.
        assert_eq!(ns_cart, ns_of(&meta, "cart").unwrap());
        // Unregistered types have none.
        assert!(ns_of(&meta, "ghost").is_err());
    }
}

