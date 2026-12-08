//! Bounded cross-language [`ScriptValue`] model and compact zero-panic binary codec.

use std::collections::BTreeMap;

use americasm_proto::BagValue;

use crate::ScriptError;

/// Maximum serialized script event payload size (64 KiB anti-DoS cap).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;

/// Maximum arguments per script event or export invocation.
pub const MAX_EVENT_ARGS: usize = 32;

/// Maximum container nesting depth to prevent stack-overflow payloads.
pub const MAX_VALUE_DEPTH: usize = 16;

/// Magic header prefixing binary-encoded structured [`ScriptValue`]s stored inside [`BagValue::Bytes`].
pub const BAG_STRUCTURED_MAGIC: &[u8; 6] = b"\x00CTAV1";

/// Dynamically typed value exchanged across Lua, Rust host APIs, exports, and NetEvents.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ScriptValue {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    Array(Vec<ScriptValue>),
    Map(BTreeMap<String, ScriptValue>),
}

impl ScriptValue {
    /// Converts a [`BagValue`] into a [`ScriptValue`], automatically decoding structured
    /// [`BAG_STRUCTURED_MAGIC`]-framed tables/arrays back into [`ScriptValue::Array`]/[`ScriptValue::Map`].
    pub fn from_bag_value(v: BagValue) -> Self {
        match v {
            BagValue::Null => Self::Null,
            BagValue::Bool(b) => Self::Bool(b),
            BagValue::Int(i) => Self::Int(i),
            BagValue::Float(f) => Self::Float(f),
            BagValue::Str(s) => Self::Str(s),
            BagValue::Bytes(b) => {
                if let Some(payload) = b.strip_prefix(BAG_STRUCTURED_MAGIC)
                    && let Ok(decoded) = decode_script_value(payload)
                {
                    return decoded;
                }
                Self::Bytes(b)
            }
        }
    }

    /// Converts a [`ScriptValue`] into a wire-safe [`BagValue`].
    pub fn to_bag_value(&self) -> Result<BagValue, ScriptError> {
        match self {
            Self::Null => Ok(BagValue::Null),
            Self::Bool(b) => Ok(BagValue::Bool(*b)),
            Self::Int(i) => Ok(BagValue::Int(*i)),
            Self::Float(f) if f.is_finite() => Ok(BagValue::Float(*f)),
            Self::Float(_) => Err(ScriptError::InvalidPayload(
                "non-finite float in BagValue".to_owned(),
            )),
            Self::Str(s) => Ok(BagValue::Str(s.clone())),
            Self::Bytes(b) => Ok(BagValue::Bytes(b.clone())),
            Self::Array(_) | Self::Map(_) => {
                // Serialize structured values compactly with a magic header for lossless round-trip!
                let encoded = encode_script_value(self)?;
                let total_len = BAG_STRUCTURED_MAGIC.len().saturating_add(encoded.len());
                if total_len > MAX_EVENT_PAYLOAD_BYTES {
                    return Err(ScriptError::PayloadTooLarge {
                        got: total_len,
                        max: MAX_EVENT_PAYLOAD_BYTES,
                    });
                }
                let mut framed = Vec::with_capacity(total_len);
                framed.extend_from_slice(BAG_STRUCTURED_MAGIC);
                framed.extend_from_slice(&encoded);
                Ok(BagValue::Bytes(framed))
            }
        }
    }
}

const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_INT: u8 = 2;
const TAG_FLOAT: u8 = 3;
const TAG_STR: u8 = 4;
const TAG_BYTES: u8 = 5;
const TAG_ARRAY: u8 = 6;
const TAG_MAP: u8 = 7;

/// Encodes a single [`ScriptValue`] into bounded binary bytes (`<= MAX_EVENT_PAYLOAD_BYTES`).
pub fn encode_script_value(val: &ScriptValue) -> Result<Vec<u8>, ScriptError> {
    let mut out = Vec::with_capacity(64);
    write_value(val, 0, &mut out)?;
    Ok(out)
}

/// Decodes a single [`ScriptValue`] with bounds and nesting-depth checks.
pub fn decode_script_value(bytes: &[u8]) -> Result<ScriptValue, ScriptError> {
    if bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
        return Err(ScriptError::PayloadTooLarge {
            got: bytes.len(),
            max: MAX_EVENT_PAYLOAD_BYTES,
        });
    }
    let mut cursor = 0usize;
    let val = read_value(bytes, &mut cursor, 0)?;
    if cursor != bytes.len() {
        return Err(ScriptError::InvalidPayload(
            "trailing bytes after ScriptValue".to_owned(),
        ));
    }
    Ok(val)
}

/// Validates an argument list (`<= MAX_EVENT_ARGS`, depth `<= MAX_VALUE_DEPTH`, finite floats,
/// encoded wire size `<= MAX_EVENT_PAYLOAD_BYTES`) with **zero heap allocations**.
///
/// Returns the exact byte length that [`encode_script_args`] would produce.
pub fn validate_script_args(args: &[ScriptValue]) -> Result<usize, ScriptError> {
    if args.len() > MAX_EVENT_ARGS {
        return Err(ScriptError::InvalidPayload(format!(
            "too many args ({} > {MAX_EVENT_ARGS})",
            args.len()
        )));
    }
    let mut total = 1usize;
    for arg in args {
        measure_value(arg, 0, &mut total)?;
    }
    Ok(total)
}

fn add_checked_size(total: &mut usize, add: usize) -> Result<(), ScriptError> {
    let next = total.saturating_add(add);
    if next > MAX_EVENT_PAYLOAD_BYTES {
        Err(ScriptError::PayloadTooLarge {
            got: next,
            max: MAX_EVENT_PAYLOAD_BYTES,
        })
    } else {
        *total = next;
        Ok(())
    }
}

fn measure_value(val: &ScriptValue, depth: usize, total: &mut usize) -> Result<(), ScriptError> {
    if depth > MAX_VALUE_DEPTH {
        return Err(ScriptError::MaxDepthExceeded(MAX_VALUE_DEPTH));
    }
    match val {
        ScriptValue::Null => add_checked_size(total, 1),
        ScriptValue::Bool(_) => add_checked_size(total, 2),
        ScriptValue::Int(_) => add_checked_size(total, 9),
        ScriptValue::Float(f) => {
            if !f.is_finite() {
                return Err(ScriptError::InvalidPayload(
                    "non-finite float in ScriptValue".to_owned(),
                ));
            }
            add_checked_size(total, 9)
        }
        ScriptValue::Str(s) => {
            let _ = u32::try_from(s.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: s.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            add_checked_size(total, 5usize.saturating_add(s.len()))
        }
        ScriptValue::Bytes(b) => {
            let _ = u32::try_from(b.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: b.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            add_checked_size(total, 5usize.saturating_add(b.len()))
        }
        ScriptValue::Array(items) => {
            let _ = u32::try_from(items.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: items.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            add_checked_size(total, 5)?;
            for item in items {
                measure_value(item, depth + 1, total)?;
            }
            Ok(())
        }
        ScriptValue::Map(map) => {
            let _ = u32::try_from(map.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: map.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            add_checked_size(total, 5)?;
            for (k, v) in map {
                let _ = u32::try_from(k.len()).map_err(|_| ScriptError::PayloadTooLarge {
                    got: k.len(),
                    max: MAX_EVENT_PAYLOAD_BYTES,
                })?;
                add_checked_size(total, 4usize.saturating_add(k.len()))?;
                measure_value(v, depth + 1, total)?;
            }
            Ok(())
        }
    }
}

/// Encodes an argument list (`<= MAX_EVENT_ARGS`, `<= MAX_EVENT_PAYLOAD_BYTES`).
pub fn encode_script_args(args: &[ScriptValue]) -> Result<Vec<u8>, ScriptError> {
    if args.len() > MAX_EVENT_ARGS {
        return Err(ScriptError::InvalidPayload(format!(
            "too many args ({} > {MAX_EVENT_ARGS})",
            args.len()
        )));
    }
    let mut out = Vec::with_capacity(64);
    out.push(args.len() as u8);
    for arg in args {
        write_value(arg, 0, &mut out)?;
    }
    Ok(out)
}

/// Decodes an argument list previously produced by [`encode_script_args`].
pub fn decode_script_args(bytes: &[u8]) -> Result<Vec<ScriptValue>, ScriptError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() > MAX_EVENT_PAYLOAD_BYTES {
        return Err(ScriptError::PayloadTooLarge {
            got: bytes.len(),
            max: MAX_EVENT_PAYLOAD_BYTES,
        });
    }
    let count = usize::from(bytes[0]);
    if count > MAX_EVENT_ARGS {
        return Err(ScriptError::InvalidPayload(format!(
            "too many args ({count} > {MAX_EVENT_ARGS})"
        )));
    }
    let mut cursor = 1usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(read_value(bytes, &mut cursor, 0)?);
    }
    if cursor != bytes.len() {
        return Err(ScriptError::InvalidPayload(
            "trailing bytes after ScriptValue args".to_owned(),
        ));
    }
    Ok(out)
}

fn ensure_cap(out: &[u8], add: usize) -> Result<(), ScriptError> {
    let next = out.len().saturating_add(add);
    if next > MAX_EVENT_PAYLOAD_BYTES {
        Err(ScriptError::PayloadTooLarge {
            got: next,
            max: MAX_EVENT_PAYLOAD_BYTES,
        })
    } else {
        Ok(())
    }
}

fn write_value(val: &ScriptValue, depth: usize, out: &mut Vec<u8>) -> Result<(), ScriptError> {
    if depth > MAX_VALUE_DEPTH {
        return Err(ScriptError::MaxDepthExceeded(MAX_VALUE_DEPTH));
    }
    match val {
        ScriptValue::Null => {
            ensure_cap(out, 1)?;
            out.push(TAG_NULL);
        }
        ScriptValue::Bool(b) => {
            ensure_cap(out, 2)?;
            out.push(TAG_BOOL);
            out.push(u8::from(*b));
        }
        ScriptValue::Int(i) => {
            ensure_cap(out, 9)?;
            out.push(TAG_INT);
            out.extend_from_slice(&i.to_le_bytes());
        }
        ScriptValue::Float(f) => {
            if !f.is_finite() {
                return Err(ScriptError::InvalidPayload(
                    "non-finite float in ScriptValue".to_owned(),
                ));
            }
            ensure_cap(out, 9)?;
            out.push(TAG_FLOAT);
            out.extend_from_slice(&f.to_le_bytes());
        }
        ScriptValue::Str(s) => {
            let len = u32::try_from(s.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: s.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            ensure_cap(out, 5 + s.len())?;
            out.push(TAG_STR);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        ScriptValue::Bytes(b) => {
            let len = u32::try_from(b.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: b.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            ensure_cap(out, 5 + b.len())?;
            out.push(TAG_BYTES);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(b);
        }
        ScriptValue::Array(items) => {
            let len = u32::try_from(items.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: items.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            ensure_cap(out, 5)?;
            out.push(TAG_ARRAY);
            out.extend_from_slice(&len.to_le_bytes());
            for item in items {
                write_value(item, depth + 1, out)?;
            }
        }
        ScriptValue::Map(map) => {
            let len = u32::try_from(map.len()).map_err(|_| ScriptError::PayloadTooLarge {
                got: map.len(),
                max: MAX_EVENT_PAYLOAD_BYTES,
            })?;
            ensure_cap(out, 5)?;
            out.push(TAG_MAP);
            out.extend_from_slice(&len.to_le_bytes());
            for (k, v) in map {
                let klen = u32::try_from(k.len()).map_err(|_| ScriptError::PayloadTooLarge {
                    got: k.len(),
                    max: MAX_EVENT_PAYLOAD_BYTES,
                })?;
                ensure_cap(out, 4 + k.len())?;
                out.extend_from_slice(&klen.to_le_bytes());
                out.extend_from_slice(k.as_bytes());
                write_value(v, depth + 1, out)?;
            }
        }
    }
    Ok(())
}

fn read_bytes<'a>(buf: &'a [u8], cursor: &mut usize, n: usize) -> Result<&'a [u8], ScriptError> {
    let end = cursor
        .checked_add(n)
        .filter(|&e| e <= buf.len())
        .ok_or_else(|| ScriptError::InvalidPayload("truncated ScriptValue".to_owned()))?;
    let slice = &buf[*cursor..end];
    *cursor = end;
    Ok(slice)
}

fn read_u32(buf: &[u8], cursor: &mut usize) -> Result<u32, ScriptError> {
    let b = read_bytes(buf, cursor, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_value(buf: &[u8], cursor: &mut usize, depth: usize) -> Result<ScriptValue, ScriptError> {
    if depth > MAX_VALUE_DEPTH {
        return Err(ScriptError::MaxDepthExceeded(MAX_VALUE_DEPTH));
    }
    let tag = read_bytes(buf, cursor, 1)?[0];
    match tag {
        TAG_NULL => Ok(ScriptValue::Null),
        TAG_BOOL => Ok(ScriptValue::Bool(read_bytes(buf, cursor, 1)?[0] != 0)),
        TAG_INT => {
            let b = read_bytes(buf, cursor, 8)?;
            let arr: [u8; 8] = b.try_into().unwrap();
            Ok(ScriptValue::Int(i64::from_le_bytes(arr)))
        }
        TAG_FLOAT => {
            let b = read_bytes(buf, cursor, 8)?;
            let arr: [u8; 8] = b.try_into().unwrap();
            let f = f64::from_le_bytes(arr);
            if !f.is_finite() {
                return Err(ScriptError::InvalidPayload(
                    "non-finite float in ScriptValue".to_owned(),
                ));
            }
            Ok(ScriptValue::Float(f))
        }
        TAG_STR => {
            let len = read_u32(buf, cursor)? as usize;
            let raw = read_bytes(buf, cursor, len)?;
            let s = std::str::from_utf8(raw)
                .map_err(|_| ScriptError::InvalidPayload("invalid UTF-8 string".to_owned()))?;
            Ok(ScriptValue::Str(s.to_owned()))
        }
        TAG_BYTES => {
            let len = read_u32(buf, cursor)? as usize;
            let raw = read_bytes(buf, cursor, len)?;
            Ok(ScriptValue::Bytes(raw.to_vec()))
        }
        TAG_ARRAY => {
            let count = read_u32(buf, cursor)? as usize;
            if count > MAX_EVENT_PAYLOAD_BYTES {
                return Err(ScriptError::InvalidPayload("array too large".to_owned()));
            }
            let mut items = Vec::with_capacity(count.min(256));
            for _ in 0..count {
                items.push(read_value(buf, cursor, depth + 1)?);
            }
            Ok(ScriptValue::Array(items))
        }
        TAG_MAP => {
            let count = read_u32(buf, cursor)? as usize;
            if count > MAX_EVENT_PAYLOAD_BYTES {
                return Err(ScriptError::InvalidPayload("map too large".to_owned()));
            }
            let mut map = BTreeMap::new();
            for _ in 0..count {
                let klen = read_u32(buf, cursor)? as usize;
                let kraw = read_bytes(buf, cursor, klen)?;
                let k = std::str::from_utf8(kraw)
                    .map_err(|_| ScriptError::InvalidPayload("invalid UTF-8 map key".to_owned()))?;
                let v = read_value(buf, cursor, depth + 1)?;
                map.insert(k.to_owned(), v);
            }
            Ok(ScriptValue::Map(map))
        }
        other => Err(ScriptError::InvalidPayload(format!(
            "unknown ScriptValue tag {other}"
        ))),
    }
}
