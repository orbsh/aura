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
                DynamicValue::I64(i)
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

/// A payload (effector ADR-0009) → the storage currency.
///
/// The one thing JSON cannot say and CBOR can: a byte string. It lands as `DynamicValue::Bytes`
/// rather than as base64 text, because the store holds bytes natively and a display decision
/// belongs at the edge that displays — not at the seam that stores.
pub fn payload_to_dyn(v: &effector_protocol::Payload) -> anyhow::Result<DynamicValue> {
    use effector_protocol::PayloadValue as Cbor;
    match &v.0 {
        Cbor::Null => Ok(DynamicValue::Null),
        Cbor::Bool(flag) => Ok(DynamicValue::Bool(*flag)),
        Cbor::Integer(whole) => {
            let as_i128 = i128::from(*whole);
            match i64::try_from(as_i128) {
                Ok(small) => Ok(DynamicValue::I64(small)),
                Err(_) => match u64::try_from(as_i128) {
                    Ok(large) => Ok(DynamicValue::U64(large)),
                    Err(_) => anyhow::bail!("integer {as_i128} does not fit storage"),
                },
            }
        }
        Cbor::Float(number) => Ok(DynamicValue::F64(*number)),
        Cbor::Text(text) => Ok(DynamicValue::Str(text.clone())),
        Cbor::Bytes(bytes) => Ok(DynamicValue::Bytes(bytes.clone())),
        Cbor::Array(items) => Ok(DynamicValue::Array(
            items
                .iter()
                .map(|item| payload_to_dyn(&effector_protocol::Payload(item.clone())))
                .collect::<anyhow::Result<Vec<_>>>()?,
        )),
        Cbor::Map(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (key, item) in entries {
                let Cbor::Text(name) = key else {
                    anyhow::bail!("a payload key that is not text has no storage shape");
                };
                out.push((
                    name.clone(),
                    payload_to_dyn(&effector_protocol::Payload(item.clone()))?,
                ));
            }
            Ok(DynamicValue::Map(out.into_iter().collect()))
        }
        other => anyhow::bail!("{other:?} has no storage shape"),
    }
}

pub fn dyn_to_json(v: &DynamicValue) -> serde_json::Value {
    match v {
        DynamicValue::Null => serde_json::Value::Null,
        DynamicValue::Bool(b) => serde_json::Value::Bool(*b),
        // The widths are a Rust-side convenience: JSON has one number, so every
        // integer variant lands on it unchanged.
        DynamicValue::I64(i) => serde_json::Value::Number((*i).into()),
        DynamicValue::U8(u) => serde_json::Value::Number((*u).into()),
        DynamicValue::U16(u) => serde_json::Value::Number((*u).into()),
        DynamicValue::U32(u) => serde_json::Value::Number((*u).into()),
        DynamicValue::U64(u) => serde_json::Value::Number((*u).into()),
        DynamicValue::F64(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        DynamicValue::Str(s) => serde_json::Value::String(s.clone()),
        DynamicValue::Bytes(b) => {
            // Opaque bytes: try UTF-8 text, else base64 (JSON has no binary).
            std::str::from_utf8(b)
                .map(|s| serde_json::Value::String(s.to_string()))
                .unwrap_or_else(|_| {
                    use base64::engine::general_purpose::STANDARD as BASE64;
                    use base64::Engine as _;
                    serde_json::Value::String(BASE64.encode(b))
                })
        }
        DynamicValue::Array(items) => {
            serde_json::Value::Array(items.iter().map(dyn_to_json).collect())
        }
        DynamicValue::Map(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), dyn_to_json(v)))
                .collect(),
        ),
    }
}
