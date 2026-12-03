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
/// Where a booth's code can be fetched from, by content address (ADR-0027):
/// the bytes live under their hash, and a fetch that disagrees with `sha256`
/// is a different program than the one the job meant.
///
/// Declared here rather than borrowed from `effector_protocol` because this
/// crate stays effector-free (ADR-0037 §2); `crate::Encoding` is the same
/// ruling, and the wire values are the protocol's own (`url`, `sha256`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CodeAddress {
    pub url: String,
    pub sha256: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PersistedBooth {
    pub name: String,
    pub language: String,
    /// The program itself. Empty is legal ONLY when `code` says where to fetch
    /// it: the two are alternatives, and a declaration with neither is refused
    /// by the door that tried to register it.
    #[serde(default)]
    pub source: String,
    /// Fetch the program instead of carrying it (ADR-0056 §A1). Both forms are
    /// supported on purpose: a small script travels well inside the envelope,
    /// and a body too large to attach — or one the caller never held — travels
    /// as a reference.
    #[serde(default)]
    pub code: Option<CodeAddress>,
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
            code: None,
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
