//! Booth definition persistence (Phase 4.5b): script-booth definitions and
//! their introspected metadata survive node restart.
//!
//! Lifecycle (PLAN 4.5b): UPLOAD is its own lifecycle — `set` persists the
//! definition (source, language) plus the introspected metadata;
//! EXECUTION never reads the schema part — message handling loads source +
//! Boot reloads every persisted script type back
//! into the realm.
//!
//! The PERSISTENCE TABLES live in aura-realm (`realm/src/meta.rs`) over the
//! meta okm instance (ADR-0018 follow-through: no JSON storage anywhere;
//! this struct is the seam type — JSON only as the interface artifact for
//! the introspected schema). Rust-closure booths (`Body::Rust`) are
//! compile-time constructs — they are not persistable and not restored.

use crate::BoothType;
use serde::{Deserialize, Serialize};

/// The persistable slice of an `BoothType`: script body + declared
/// metadata. Rust-closure bodies are NOT persistable (compile-time).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PersistedBooth {
    pub name: String,
    pub language: String,
    pub source: String,
    /// Declared frame codec of the process carriers (ADR-0037 §2).
    pub encoding: crate::Encoding,
    /// Per-type idle TTL, seconds; absent = realm default.
    pub idle_ttl_secs: Option<u64>,
    /// Execution budget per job (ADR-0016 §3c), seconds; absent = no watchdog.
    /// Defaulted so a record written before the field existed restores as a
    /// type with no budget — the behaviour it actually had.
    #[serde(default)]
    pub max_exec_secs: Option<u64>,
    /// Metadata extracted from `interface_schema()` introspection at
    /// upload (receives/emits/lifecycle), kept verbatim (interface
    /// artifact — the LLM/script-side JSON contract).
    pub schema: Option<serde_json::Value>,
    /// How one instance serves calls that arrive together (ADR-0046).
    /// Defaulted so a record written before the field existed restores as a
    /// queue — the behaviour it actually had.
    #[serde(default)]
    pub concurrency: crate::Concurrency,
}

impl PersistedBooth {
    pub fn from_type(booth: &BoothType) -> Option<Self> {
        let crate::Body::Script {
            language,
            source,
            encoding,
        } = &booth.body
        else {
            return None; // Rust handlers are compile-time; nothing to persist
        };
        Some(Self {
            name: booth.name.clone(),
            language: language.clone(),
            source: source.clone(),
            encoding: *encoding,
            idle_ttl_secs: booth.idle_ttl.map(|d| d.as_secs()),
            max_exec_secs: booth.max_exec.map(|d| d.as_secs()),
            schema: None,
            concurrency: booth.concurrency,
        })
    }

    /// Rebuild the runtime type from the persisted record.
    pub fn to_type(&self) -> BoothType {
        let mut t = BoothType::script(
            self.name.clone(),
            self.language.clone(),
            self.source.clone(),
        )
        .encoded(self.encoding);
        t.idle_ttl = self.idle_ttl_secs.map(std::time::Duration::from_secs);
        t.concurrency = self.concurrency;
        t
    }
}
