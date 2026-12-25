//! The JSON ↔ DynamicValue seam (ADR-0018): serde_json::Value is the
//! booth-API's currency; okm DynamicValue is the storage currency. The
//! conversion happens EXACTLY here, once — no storage path may carry
//! JSON, no API path may carry DynamicValue.
//!
//! Numbers widen to i64/f64 on the way in; the dynamic reader narrows on
//! consumption. Opaque bytes map to UTF-8 text when possible, else
//! base64 (JSON has no binary — that encoding is a display decision at
//! the seam, never a storage shape).

// The dynamic value moved out of okm-core into its own crate (okm-value); the
// realm's word for it is unchanged, so the alias carries the migration.
use okm_value::Variant as DynamicValue;

pub fn json_to_dyn(v: &serde_json::Value) -> DynamicValue {
    match v {
        serde_json::Value::Null => DynamicValue::Null,
        serde_json::Value::Bool(b) => DynamicValue::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                DynamicValue::Int(i)
            } else {
                DynamicValue::F64(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => DynamicValue::Str(s.clone()),
        serde_json::Value::Array(items) => {
            DynamicValue::Array(items.iter().map(json_to_dyn).collect())
        }
        serde_json::Value::Object(map) => DynamicValue::Map(
            map.iter()
                .map(|(k, v)| (k.clone(), json_to_dyn(v)))
                .collect(),
        ),
    }
}

/// A payload (effector ADR-0011) → the storage currency.
///
/// Both sides are acc's value tree since okm-value wraps it directly, so this is a move/clone of the
/// same shape — no arm-by-arm rebuild.
pub fn payload_to_dyn(v: &effector_protocol::PayloadValue) -> anyhow::Result<DynamicValue> {
    Ok(DynamicValue::from_acc(v.clone()))
}

pub fn dyn_to_json(v: &DynamicValue) -> serde_json::Value {
    match v.as_acc() {
        effector_protocol::PayloadValue::Null => serde_json::Value::Null,
        effector_protocol::PayloadValue::Bool(b) => serde_json::Value::Bool(*b),
        // The widths are a Rust-side convenience: JSON has one number, so every
        // integer variant lands on it unchanged.
        effector_protocol::PayloadValue::Int(i) => serde_json::Value::Number((*i).into()),
        effector_protocol::PayloadValue::Uint(u) => serde_json::Value::Number((*u).into()),
        effector_protocol::PayloadValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        effector_protocol::PayloadValue::Str(s) => serde_json::Value::String(s.clone()),
        effector_protocol::PayloadValue::Bytes(b) => {
            // Opaque bytes: try UTF-8 text, else base64 (JSON has no binary).
            std::str::from_utf8(b)
                .map(|s| serde_json::Value::String(s.to_string()))
                .unwrap_or_else(|_| {
                    use base64::engine::general_purpose::STANDARD as BASE64;
                    use base64::Engine as _;
                    serde_json::Value::String(BASE64.encode(b))
                })
        }
        effector_protocol::PayloadValue::List(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| dyn_to_json(DynamicValue::from_ref(item)))
                .collect(),
        ),
        effector_protocol::PayloadValue::Map(_) => v
            .as_map()
            .map(|map| {
                serde_json::Value::Object(
                    map.iter()
                        .map(|(k, value)| (k.clone(), dyn_to_json(value)))
                        .collect(),
                )
            })
            .unwrap_or(serde_json::Value::Null),
    }
}
