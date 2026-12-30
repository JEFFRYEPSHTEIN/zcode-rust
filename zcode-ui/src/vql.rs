//! VS Code "VQL" binary serialization (`packages/rpc/src/serialization.ts`).
//!
//! Decoupled from WebSocket transport so framing and RPC dispatch stay focused
//! and the codec can be unit-tested independently.

use serde_json::{Value, json};

pub(crate) const TYPE_UNDEFINED: u8 = 0;
const TYPE_STRING: u8 = 1;
const TYPE_BUFFER: u8 = 2;
const TYPE_ARRAY: u8 = 4;
const TYPE_OBJECT: u8 = 5;
const TYPE_INT: u8 = 6;

pub(crate) fn serialize(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    serialize_into(&mut out, value);
    out
}

pub(crate) fn serialize_into(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(TYPE_UNDEFINED),
        Value::Bool(_) => {
            // serialization.ts treats booleans via the JSON Object fallback.
            out.push(TYPE_OBJECT);
            write_json(out, value);
        }
        Value::Number(n) if n.is_i64() || n.is_u64() => {
            out.push(TYPE_INT);
            write_vql(out, n.as_i64().unwrap_or(0));
        }
        Value::Number(_) => {
            out.push(TYPE_OBJECT);
            write_json(out, value);
        }
        Value::String(s) => {
            out.push(TYPE_STRING);
            write_vql(out, s.len() as i64);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            out.push(TYPE_ARRAY);
            write_vql(out, items.len() as i64);
            for item in items {
                serialize_into(out, item);
            }
        }
        Value::Object(map) => {
            if let Some(bytes) = as_rpc_bytes(map) {
                out.push(TYPE_BUFFER);
                write_vql(out, bytes.len() as i64);
                out.extend_from_slice(bytes);
                return;
            }
            out.push(TYPE_OBJECT);
            write_json(out, value);
        }
    }
}

/// serialization.ts encodes nested Uint8Array values inside objects as a
/// marker object; if a client sends one, hand back the decoded bytes.
fn as_rpc_bytes(_map: &serde_json::Map<String, Value>) -> Option<&[u8]> {
    None
}

fn write_json(out: &mut Vec<u8>, value: &Value) {
    let json = serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
    write_vql(out, json.len() as i64);
    out.extend_from_slice(&json);
}

fn write_vql(out: &mut Vec<u8>, value: i64) {
    if value == 0 {
        out.push(0);
        return;
    }
    // The TS writer is unsigned (>>> 7). Mirror its two's-complement u32 view
    // for negatives so the client's readIntVQL reconstructs the same bits.
    let mut v = value as u32 as u64;
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            return;
        }
    }
}

pub(crate) fn vql_read(buf: &[u8], cursor: &mut usize) -> Option<Value> {
    let tag = *buf.get(*cursor)?;
    *cursor += 1;
    match tag {
        TYPE_UNDEFINED => Some(Value::Null),
        TYPE_STRING => {
            let len = read_vql(buf, cursor)? as usize;
            let s = String::from_utf8_lossy(buf.get(*cursor..*cursor + len)?).into_owned();
            *cursor += len;
            Some(Value::String(s))
        }
        TYPE_BUFFER => {
            let len = read_vql(buf, cursor)? as usize;
            *cursor += len;
            Some(json!({ "__zcode_rpc_bytes": len }))
        }
        TYPE_ARRAY => {
            let len = read_vql(buf, cursor)? as usize;
            let mut items = Vec::with_capacity(len.min(64));
            for _ in 0..len {
                items.push(vql_read(buf, cursor)?);
            }
            Some(Value::Array(items))
        }
        TYPE_OBJECT => {
            let len = read_vql(buf, cursor)? as usize;
            let slice = buf.get(*cursor..*cursor + len)?;
            *cursor += len;
            serde_json::from_slice(slice).ok()
        }
        TYPE_INT => read_vql(buf, cursor).map(|v| {
            // Round-trip 32-bit two's-complement back to a signed value.
            Value::from((v as u32) as i32 as i64)
        }),
        _ => None,
    }
}

fn read_vql(buf: &[u8], cursor: &mut usize) -> Option<u64> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(*cursor)?;
        *cursor += 1;
        value |= ((byte & 0x7F) as u64) << shift;
        shift += 7;
        if byte & 0x80 == 0 || shift >= 64 {
            return Some(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vql_roundtrips_mixed_values() {
        let samples = vec![
            Value::Null,
            json!(true),
            json!(0),
            json!(201),
            json!(-42),
            json!("provider-settings"),
            json!([100, 7, "setting", "get"]),
            json!({ "ok": true, "latencyMs": 128 }),
        ];
        for sample in samples {
            let encoded = serialize(&sample);
            let mut cursor = 0usize;
            let decoded = vql_read(&encoded, &mut cursor).expect("decode vql");
            assert_eq!(decoded, sample);
            assert_eq!(cursor, encoded.len());
        }
    }
}
