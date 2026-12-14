//! A schema-less protobuf wire-format walker (D25).
//!
//! The Pocket 4 Pro's `djmd` samples are protobuf messages whose `.proto` we don't have.
//! [`parse`] decodes the wire format into a tree: every length-delimited field that itself
//! parses cleanly as a message is kept as a nested message (its raw bytes stay available
//! too, for fields that turn out to be strings or packed arrays). Fields are addressed by
//! dash-separated paths of field numbers, the same notation as ExifTool's generic dump
//! (`3-2-9-1`), and repeated fields simply yield several values.

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    /// Length-delimited: raw bytes, plus the nested message if they parse as one.
    Bytes(Vec<u8>, Option<Message>),
}

impl Value {
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Varint(v) | Value::Fixed64(v) => Some(*v),
            Value::Fixed32(v) => Some(*v as u64),
            Value::Bytes(..) => None,
        }
    }
    /// A `float` field (wire type fixed32).
    pub fn as_f32(&self) -> Option<f32> {
        match self {
            Value::Fixed32(v) => Some(f32::from_bits(*v)),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Fixed32(v) => Some(f32::from_bits(*v) as f64),
            Value::Fixed64(v) => Some(f64::from_bits(*v)),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Bytes(b, _) => std::str::from_utf8(b).ok(),
            _ => None,
        }
    }
    pub fn as_message(&self) -> Option<&Message> {
        match self {
            Value::Bytes(_, m) => m.as_ref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Message {
    pub fields: Vec<(u32, Value)>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WireError {
    #[error("truncated varint")]
    Varint,
    #[error("truncated field")]
    Truncated,
    #[error("bad wire type {0}")]
    WireType(u8),
    #[error("field number 0")]
    FieldZero,
    #[error("nesting too deep")]
    TooDeep,
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, WireError> {
    let mut v: u64 = 0;
    for shift in (0..64).step_by(7) {
        let b = *buf.get(*pos).ok_or(WireError::Varint)?;
        *pos += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(WireError::Varint)
}

const MAX_DEPTH: usize = 12;

/// Parse one message. Fails if the bytes are not a well-formed message (used to decide
/// whether a length-delimited field is a sub-message).
pub fn parse(buf: &[u8]) -> Result<Message, WireError> {
    parse_depth(buf, 0)
}

fn parse_depth(buf: &[u8], depth: usize) -> Result<Message, WireError> {
    if depth > MAX_DEPTH {
        return Err(WireError::TooDeep);
    }
    let mut pos = 0;
    let mut fields = Vec::new();
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let wire = (key & 7) as u8;
        let num = key >> 3;
        if num == 0 || num > u32::MAX as u64 {
            return Err(WireError::FieldZero);
        }
        let v = match wire {
            0 => Value::Varint(read_varint(buf, &mut pos)?),
            1 => {
                let b = buf.get(pos..pos + 8).ok_or(WireError::Truncated)?;
                pos += 8;
                Value::Fixed64(u64::from_le_bytes(b.try_into().expect("8 bytes")))
            }
            2 => {
                let len = read_varint(buf, &mut pos)? as usize;
                let end = pos.checked_add(len).ok_or(WireError::Truncated)?;
                let b = buf.get(pos..end).ok_or(WireError::Truncated)?;
                pos = end;
                let nested = if b.is_empty() {
                    None
                } else {
                    parse_depth(b, depth + 1).ok()
                };
                Value::Bytes(b.to_vec(), nested)
            }
            5 => {
                let b = buf.get(pos..pos + 4).ok_or(WireError::Truncated)?;
                pos += 4;
                Value::Fixed32(u32::from_le_bytes(b.try_into().expect("4 bytes")))
            }
            w => return Err(WireError::WireType(w)),
        };
        fields.push((num as u32, v));
    }
    Ok(Message { fields })
}

impl Message {
    /// All values at a dash-separated path (`"3-2-9-1"`), in order. Repeated fields at any
    /// level contribute every occurrence.
    pub fn get_all(&self, path: &str) -> Vec<&Value> {
        let nums: Vec<u32> = path.split('-').filter_map(|p| p.parse().ok()).collect();
        let mut out = Vec::new();
        self.collect(&nums, &mut out);
        out
    }

    fn collect<'a>(&'a self, nums: &[u32], out: &mut Vec<&'a Value>) {
        let Some((first, rest)) = nums.split_first() else {
            return;
        };
        for (n, v) in &self.fields {
            if n != first {
                continue;
            }
            if rest.is_empty() {
                out.push(v);
            } else if let Some(m) = v.as_message() {
                m.collect(rest, out);
            }
        }
    }

    /// The first value at `path`.
    pub fn get(&self, path: &str) -> Option<&Value> {
        self.get_all(path).into_iter().next()
    }

    /// Flatten to `(path, value)` leaves for debugging / oracle comparisons. Nested messages
    /// are descended; their own raw bytes are not listed.
    pub fn leaves(&self) -> Vec<(String, &Value)> {
        let mut out = Vec::new();
        self.leaves_into("", &mut out);
        out
    }

    fn leaves_into<'a>(&'a self, prefix: &str, out: &mut Vec<(String, &'a Value)>) {
        for (n, v) in &self.fields {
            let p = if prefix.is_empty() {
                n.to_string()
            } else {
                format!("{prefix}-{n}")
            };
            match v.as_message() {
                // A printable string that happens to parse as a message stays a string.
                Some(m) if v.as_str().is_none_or(|s| !is_printable(s)) => m.leaves_into(&p, out),
                _ => out.push((p, v)),
            }
        }
    }
}

fn is_printable(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| !c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_nested_and_repeated() {
        // field 1 varint 150; field 2 = { field 1 = float 100.0, field 1 = float 2.5 }; field 3 = "hi"
        let mut inner = vec![0x0d];
        inner.extend(100f32.to_le_bytes());
        inner.push(0x0d);
        inner.extend(2.5f32.to_le_bytes());
        let mut buf = vec![0x08, 0x96, 0x01, 0x12, inner.len() as u8];
        buf.extend(&inner);
        buf.extend([0x1a, 2, b'h', b'i']);
        let m = parse(&buf).unwrap();
        assert_eq!(m.get("1").unwrap().as_u64(), Some(150));
        let floats: Vec<f32> = m.get_all("2-1").iter().filter_map(|v| v.as_f32()).collect();
        assert_eq!(floats, vec![100.0, 2.5]);
        assert_eq!(m.get("3").unwrap().as_str(), Some("hi"));
        assert!(parse(&[0x08]).is_err());
        assert!(parse(&[0x0b]).is_err()); // wire type 3 (groups) unsupported
    }
}
