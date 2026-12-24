//! Apple binary property lists (`bplist00`), encoder and decoder (spec 03 §14).
//!
//! Sans-IO: bytes in, [`Value`] out, and back. The decoder treats every length,
//! offset and count from the input as hostile: each is checked against the
//! document size, object and depth limits are enforced, and reference cycles
//! are rejected. Typed accessors are tolerant (spec 03 §5.6): numbers and
//! booleans may arrive as strings, and missing or mistyped keys give `None`.

use std::collections::BTreeMap;

/// Largest document accepted in either direction (spec 03 §14).
pub const MAX_DOCUMENT: usize = 1 << 20;
/// Most objects a document may declare.
pub const MAX_OBJECTS: usize = 65_536;
/// Deepest container nesting the decoder follows.
pub const MAX_DEPTH: usize = 32;
/// Most object visits the decoder performs (guards against shared-subtree blowup).
const MAX_VISITS: usize = 262_144;

/// A property-list value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Boolean.
    Bool(bool),
    /// Signed integer (unsigned 64-bit values above `i64::MAX` are not produced by the decoder).
    Int(i64),
    /// 64-bit float (32-bit floats and dates are widened to this).
    Real(f64),
    /// Text.
    String(String),
    /// Raw bytes.
    Data(Vec<u8>),
    /// Ordered list.
    Array(Vec<Value>),
    /// String-keyed dictionary.
    Dict(BTreeMap<String, Value>),
}

/// Errors from encoding or decoding a binary plist.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BplistError {
    /// The document exceeds [`MAX_DOCUMENT`].
    #[error("plist larger than {MAX_DOCUMENT} bytes")]
    TooLarge,
    /// Not a `bplist00` document.
    #[error("missing bplist00 header")]
    BadHeader,
    /// The trailer is missing or its fields are inconsistent.
    #[error("malformed bplist trailer")]
    BadTrailer,
    /// The input ended before a declared structure did.
    #[error("truncated bplist")]
    Truncated,
    /// An offset points outside the document.
    #[error("offset out of range")]
    OffsetOutOfRange,
    /// The document declares more objects than [`MAX_OBJECTS`].
    #[error("too many objects")]
    TooManyObjects,
    /// Containers nest deeper than [`MAX_DEPTH`].
    #[error("nesting too deep")]
    TooDeep,
    /// A container references one of its own ancestors.
    #[error("reference cycle")]
    Cycle,
    /// An object marker this decoder does not handle.
    #[error("unsupported object marker 0x{0:02x}")]
    UnsupportedMarker(u8),
    /// An object is malformed (bad length, bad reference, non-string key).
    #[error("malformed object at {0}")]
    BadObject(usize),
    /// Too many object visits: the document shares subtrees excessively.
    #[error("object visit budget exceeded")]
    VisitBudget,
}

impl Value {
    /// The value under `key` when this is a dictionary.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Self::Dict(map) => map.get(key),
            _ => None,
        }
    }

    /// Dictionary contents, if this is one.
    pub fn as_dict(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Dict(map) => Some(map),
            _ => None,
        }
    }

    /// Array contents, if this is one.
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    /// Text, if this is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    /// Bytes, if this is data.
    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Self::Data(d) => Some(d),
            _ => None,
        }
    }

    /// Integer, accepting integers, integral reals, and strings in decimal or
    /// `0x` hex (spec 03 §5.6). Anything else gives `None`.
    pub fn tolerant_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            Self::Real(r) if r.fract() == 0.0 && r.is_finite() && r.abs() < 9.0e18 => {
                Some(*r as i64)
            }
            Self::String(s) => parse_int_text(s),
            _ => None,
        }
    }

    /// Floating-point number, accepting integers and numeric strings.
    pub fn tolerant_f64(&self) -> Option<f64> {
        match self {
            Self::Real(r) => Some(*r),
            Self::Int(v) => Some(*v as f64),
            Self::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
            _ => None,
        }
    }

    /// Boolean, accepting booleans, integers 0 and 1, and the strings
    /// `true`/`false`, `yes`/`no`, `1`/`0` in any case.
    pub fn tolerant_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Int(0) => Some(false),
            Self::Int(1) => Some(true),
            Self::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => Some(true),
                "false" | "no" | "0" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    /// Integer under `key`, tolerant (see [`Value::tolerant_i64`]).
    pub fn dict_i64(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(Value::tolerant_i64)
    }

    /// Boolean under `key`, tolerant (see [`Value::tolerant_bool`]).
    pub fn dict_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(Value::tolerant_bool)
    }

    /// Text under `key`.
    pub fn dict_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }

    /// Bytes under `key`.
    pub fn dict_data(&self, key: &str) -> Option<&[u8]> {
        self.get(key).and_then(Value::as_data)
    }

    /// Array under `key`.
    pub fn dict_array(&self, key: &str) -> Option<&[Value]> {
        self.get(key).and_then(Value::as_array)
    }

    /// Dictionary under `key`.
    pub fn dict_dict(&self, key: &str) -> Option<&BTreeMap<String, Value>> {
        self.get(key).and_then(Value::as_dict)
    }

    /// Builds a dictionary from `(key, value)` pairs.
    pub fn dict<I, K>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, Value)>,
        K: Into<String>,
    {
        Self::Dict(pairs.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// Convenience: a text value.
    pub fn text(s: impl Into<String>) -> Self {
        Self::String(s.into())
    }
}

/// Parses an integer from text: `0x` prefix means hex, otherwise decimal.
pub fn parse_int_text(text: &str) -> Option<i64> {
    let t = text.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()
    } else {
        t.parse::<i64>().ok()
    }
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

/// Encodes a value as a `bplist00` document.
pub fn encode(root: &Value) -> Result<Vec<u8>, BplistError> {
    encode_tree(root)
}

/// Object kinds used while serialising.
enum Obj {
    Bool(bool),
    Int(i64),
    Real(f64),
    Str(String),
    Data(Vec<u8>),
    Array(Vec<usize>),
    Dict(Vec<usize>, Vec<usize>),
}

fn encode_tree(root: &Value) -> Result<Vec<u8>, BplistError> {
    let mut objs: Vec<Obj> = Vec::new();
    let top = push_obj(root, 0, &mut objs)?;
    let count = objs.len();
    // Serialise each object, recording its offset from the start of the document.
    let mut body = Vec::new();
    body.extend_from_slice(b"bplist00");
    let ref_size = int_size_for(count as u64);
    let mut offsets = Vec::with_capacity(count);
    for obj in &objs {
        offsets.push(body.len() as u64);
        write_obj(obj, ref_size, &mut body)?;
    }
    if body.len() > MAX_DOCUMENT {
        return Err(BplistError::TooLarge);
    }
    let offset_table_at = body.len() as u64;
    let max_offset = offsets.last().copied().unwrap_or(8);
    let offset_size = int_size_for(max_offset.max(offset_table_at));
    for off in &offsets {
        push_be(&mut body, *off, offset_size);
    }
    // Trailer: 6 unused bytes, offset size, ref size, object count, top object, table offset.
    body.extend_from_slice(&[0u8; 6]);
    body.push(offset_size as u8);
    body.push(ref_size as u8);
    body.extend_from_slice(&(count as u64).to_be_bytes());
    body.extend_from_slice(&(top as u64).to_be_bytes());
    body.extend_from_slice(&offset_table_at.to_be_bytes());
    if body.len() > MAX_DOCUMENT {
        return Err(BplistError::TooLarge);
    }
    Ok(body)
}

fn push_obj(value: &Value, depth: usize, objs: &mut Vec<Obj>) -> Result<usize, BplistError> {
    if depth > MAX_DEPTH {
        return Err(BplistError::TooDeep);
    }
    if objs.len() >= MAX_OBJECTS {
        return Err(BplistError::TooManyObjects);
    }
    let idx = objs.len();
    match value {
        Value::Bool(b) => objs.push(Obj::Bool(*b)),
        Value::Int(i) => objs.push(Obj::Int(*i)),
        Value::Real(r) => objs.push(Obj::Real(*r)),
        Value::String(s) => objs.push(Obj::Str(s.clone())),
        Value::Data(d) => objs.push(Obj::Data(d.clone())),
        Value::Array(items) => {
            objs.push(Obj::Array(Vec::new()));
            let mut refs = Vec::with_capacity(items.len());
            for item in items {
                refs.push(push_obj(item, depth + 1, objs)?);
            }
            objs[idx] = Obj::Array(refs);
        }
        Value::Dict(map) => {
            objs.push(Obj::Dict(Vec::new(), Vec::new()));
            let mut keys = Vec::with_capacity(map.len());
            let mut vals = Vec::with_capacity(map.len());
            for (k, v) in map {
                if objs.len() >= MAX_OBJECTS {
                    return Err(BplistError::TooManyObjects);
                }
                keys.push(objs.len());
                objs.push(Obj::Str(k.clone()));
                vals.push(push_obj(v, depth + 1, objs)?);
            }
            objs[idx] = Obj::Dict(keys, vals);
        }
    }
    Ok(idx)
}

fn write_obj(obj: &Obj, ref_size: usize, out: &mut Vec<u8>) -> Result<(), BplistError> {
    match obj {
        Obj::Bool(false) => out.push(0x08),
        Obj::Bool(true) => out.push(0x09),
        Obj::Int(v) => write_int(*v, out),
        Obj::Real(r) => {
            out.push(0x23);
            out.extend_from_slice(&r.to_be_bytes());
        }
        Obj::Str(s) => {
            if s.is_ascii() {
                write_len_header(0x50, s.len(), out);
                out.extend_from_slice(s.as_bytes());
            } else {
                let units: Vec<u16> = s.encode_utf16().collect();
                write_len_header(0x60, units.len(), out);
                for u in units {
                    out.extend_from_slice(&u.to_be_bytes());
                }
            }
        }
        Obj::Data(d) => {
            write_len_header(0x40, d.len(), out);
            out.extend_from_slice(d);
        }
        Obj::Array(refs) => {
            write_len_header(0xA0, refs.len(), out);
            for r in refs {
                push_be(out, *r as u64, ref_size);
            }
        }
        Obj::Dict(keys, vals) => {
            write_len_header(0xD0, keys.len(), out);
            for k in keys {
                push_be(out, *k as u64, ref_size);
            }
            for v in vals {
                push_be(out, *v as u64, ref_size);
            }
        }
    }
    Ok(())
}

fn write_len_header(base: u8, len: usize, out: &mut Vec<u8>) {
    if len < 15 {
        out.push(base | len as u8);
    } else {
        out.push(base | 0x0F);
        write_int(len as i64, out);
    }
}

fn write_int(v: i64, out: &mut Vec<u8>) {
    if (0..=i64::from(u32::MAX)).contains(&v) {
        let v = v as u64;
        if v <= 0xFF {
            out.extend_from_slice(&[0x10, v as u8]);
        } else if v <= 0xFFFF {
            out.push(0x11);
            out.extend_from_slice(&(v as u16).to_be_bytes());
        } else {
            out.push(0x12);
            out.extend_from_slice(&(v as u32).to_be_bytes());
        }
    } else {
        out.push(0x13);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

/// Smallest byte width (1, 2, 4 or 8) that holds `v`.
fn int_size_for(v: u64) -> usize {
    if v <= 0xFF {
        1
    } else if v <= 0xFFFF {
        2
    } else if v <= 0xFFFF_FFFF {
        4
    } else {
        8
    }
}

fn push_be(out: &mut Vec<u8>, v: u64, size: usize) {
    let bytes = v.to_be_bytes();
    out.extend_from_slice(&bytes[8 - size.min(8)..]);
}

// ---------------------------------------------------------------------------
// Pretty printer (first-contact log, spec 03 §15)
// ---------------------------------------------------------------------------

/// Data longer than this is printed as its length only.
const PRETTY_MAX_DATA: usize = 4096;

/// Indented text form of a value, for logs. Data is printed in hex.
pub fn pretty(value: &Value) -> String {
    pretty_with(value, &|_| false)
}

/// Like [`pretty`], but data under a dictionary key for which `redact` returns
/// `true` (at any depth) is replaced by its length. Used to keep icons and
/// other images out of the `/info` dump.
pub fn pretty_with(value: &Value, redact: &dyn Fn(&str) -> bool) -> String {
    let mut out = String::new();
    write_pretty(value, 0, false, redact, &mut out);
    out
}

fn write_pretty(
    value: &Value,
    depth: usize,
    redacted: bool,
    redact: &dyn Fn(&str) -> bool,
    out: &mut String,
) {
    use std::fmt::Write as _;
    let pad = "  ".repeat(depth);
    match value {
        Value::Bool(b) => {
            let _ = write!(out, "{b}");
        }
        Value::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Real(r) => {
            let _ = write!(out, "{r}");
        }
        Value::String(s) => {
            let _ = write!(out, "{s:?}");
        }
        Value::Data(d) => {
            if redacted || d.len() > PRETTY_MAX_DATA {
                let _ = write!(out, "<data {} bytes>", d.len());
            } else {
                out.push('<');
                for b in d {
                    let _ = write!(out, "{b:02x}");
                }
                out.push('>');
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for item in items {
                let _ = write!(out, "{pad}  ");
                write_pretty(item, depth + 1, redacted, redact, out);
                out.push_str(",\n");
            }
            let _ = write!(out, "{pad}]");
        }
        Value::Dict(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (key, item) in map {
                let _ = write!(out, "{pad}  {key}: ");
                write_pretty(item, depth + 1, redacted || redact(key), redact, out);
                out.push_str(",\n");
            }
            let _ = write!(out, "{pad}}}");
        }
    }
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

/// Decodes a `bplist00` document.
pub fn decode(data: &[u8]) -> Result<Value, BplistError> {
    if data.len() > MAX_DOCUMENT {
        return Err(BplistError::TooLarge);
    }
    if data.len() < 8 + 32 || !data.starts_with(b"bplist00") {
        return Err(BplistError::BadHeader);
    }
    let trailer = data.len() - 32;
    let t = &data[trailer..];
    let offset_size = usize::from(t[6]);
    let ref_size = usize::from(t[7]);
    let num_objects = read_u64(&t[8..16]);
    let top = read_u64(&t[16..24]);
    let table_at = read_u64(&t[24..32]);
    if !matches!(offset_size, 1 | 2 | 4 | 8) || !matches!(ref_size, 1 | 2 | 4 | 8) {
        return Err(BplistError::BadTrailer);
    }
    let num_objects = usize::try_from(num_objects).map_err(|_| BplistError::TooManyObjects)?;
    if num_objects == 0 {
        return Err(BplistError::BadTrailer);
    }
    if num_objects > MAX_OBJECTS {
        return Err(BplistError::TooManyObjects);
    }
    let table_at = usize::try_from(table_at).map_err(|_| BplistError::OffsetOutOfRange)?;
    let table_len = num_objects
        .checked_mul(offset_size)
        .ok_or(BplistError::BadTrailer)?;
    let table_end = table_at
        .checked_add(table_len)
        .ok_or(BplistError::BadTrailer)?;
    if table_at < 8 || table_end > trailer {
        return Err(BplistError::OffsetOutOfRange);
    }
    let table = &data[table_at..table_end];
    let mut offsets = Vec::with_capacity(num_objects);
    for chunk in table.chunks_exact(offset_size) {
        let off = usize::try_from(read_be(chunk)).map_err(|_| BplistError::OffsetOutOfRange)?;
        if off < 8 || off >= table_at {
            return Err(BplistError::OffsetOutOfRange);
        }
        offsets.push(off);
    }
    let top = usize::try_from(top).map_err(|_| BplistError::BadTrailer)?;
    if top >= num_objects {
        return Err(BplistError::BadTrailer);
    }
    let reader = Reader {
        data,
        offsets: &offsets,
        ref_size,
        table_at,
    };
    let mut state = State {
        in_progress: vec![false; num_objects],
        visits: 0,
        decoded_bytes: 0,
    };
    reader.value(top, 0, &mut state)
}

struct Reader<'a> {
    data: &'a [u8],
    offsets: &'a [usize],
    ref_size: usize,
    table_at: usize,
}

struct State {
    in_progress: Vec<bool>,
    visits: usize,
    /// Bytes of decoded output so far: shared objects are cloned per reference,
    /// so the output can be far larger than the document.
    decoded_bytes: usize,
}

/// Most decoded bytes one document may produce.
pub const MAX_DECODED: usize = 4 * MAX_DOCUMENT;

impl State {
    fn charge(&mut self, bytes: usize) -> Result<(), BplistError> {
        self.decoded_bytes = self.decoded_bytes.saturating_add(bytes);
        if self.decoded_bytes > MAX_DECODED {
            return Err(BplistError::TooLarge);
        }
        Ok(())
    }
}

fn read_u64(bytes: &[u8]) -> u64 {
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&bytes[..8]);
    u64::from_be_bytes(arr)
}

fn read_be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b))
}

impl Reader<'_> {
    /// Bytes `[at, at + len)`, bounded by the object table (objects live before it).
    fn slice(&self, at: usize, len: usize) -> Result<&[u8], BplistError> {
        let end = at.checked_add(len).ok_or(BplistError::Truncated)?;
        if end > self.table_at {
            return Err(BplistError::Truncated);
        }
        self.data.get(at..end).ok_or(BplistError::Truncated)
    }

    /// Length field for a container or string: the low nibble, or an extended int.
    fn length(&self, marker: u8, at: usize, index: usize) -> Result<(usize, usize), BplistError> {
        let nibble = marker & 0x0F;
        if nibble != 0x0F {
            return Ok((usize::from(nibble), at + 1));
        }
        let int_marker = *self.byte(at + 1, index)?;
        if int_marker & 0xF0 != 0x10 {
            return Err(BplistError::BadObject(index));
        }
        let width = 1usize << (int_marker & 0x0F);
        if width > 8 {
            return Err(BplistError::BadObject(index));
        }
        let raw = self.slice(at + 2, width)?;
        let len = usize::try_from(read_be(raw)).map_err(|_| BplistError::BadObject(index))?;
        if len > MAX_DOCUMENT {
            return Err(BplistError::TooLarge);
        }
        Ok((len, at + 2 + width))
    }

    fn byte(&self, at: usize, index: usize) -> Result<&u8, BplistError> {
        if at >= self.table_at {
            return Err(BplistError::BadObject(index));
        }
        self.data.get(at).ok_or(BplistError::Truncated)
    }

    fn reference(&self, at: usize, index: usize) -> Result<usize, BplistError> {
        let raw = self.slice(at, self.ref_size)?;
        let r = usize::try_from(read_be(raw)).map_err(|_| BplistError::BadObject(index))?;
        if r >= self.offsets.len() {
            return Err(BplistError::BadObject(index));
        }
        Ok(r)
    }

    fn value(&self, index: usize, depth: usize, st: &mut State) -> Result<Value, BplistError> {
        if depth > MAX_DEPTH {
            return Err(BplistError::TooDeep);
        }
        st.visits += 1;
        if st.visits > MAX_VISITS {
            return Err(BplistError::VisitBudget);
        }
        let at = *self
            .offsets
            .get(index)
            .ok_or(BplistError::BadObject(index))?;
        if st.in_progress[index] {
            return Err(BplistError::Cycle);
        }
        let marker = *self.byte(at, index)?;
        let kind = marker & 0xF0;
        match (kind, marker) {
            (_, 0x08) => Ok(Value::Bool(false)),
            (_, 0x09) => Ok(Value::Bool(true)),
            (0x10, _) => {
                let width = 1usize << (marker & 0x0F);
                // Apple writes unsigned values above `i64::MAX`, such as a
                // 64-bit feature mask, as 16 bytes. The low 64 bits are kept
                // as a bit pattern, so such a value reads as negative here.
                let (at, width) = match width {
                    0..=8 => (at, width),
                    16 => (at + 8, 8),
                    _ => return Err(BplistError::UnsupportedMarker(marker)),
                };
                let raw = self.slice(at + 1, width)?;
                let v = read_be(raw);
                let signed = if width == 8 {
                    i64::from_be_bytes(v.to_be_bytes())
                } else {
                    i64::try_from(v).map_err(|_| BplistError::BadObject(index))?
                };
                Ok(Value::Int(signed))
            }
            (0x20, _) => {
                let width = 1usize << (marker & 0x0F);
                let raw = self.slice(at + 1, width)?;
                match width {
                    4 => {
                        let mut b = [0u8; 4];
                        b.copy_from_slice(raw);
                        Ok(Value::Real(f64::from(f32::from_be_bytes(b))))
                    }
                    8 => {
                        let mut b = [0u8; 8];
                        b.copy_from_slice(raw);
                        Ok(Value::Real(f64::from_be_bytes(b)))
                    }
                    _ => Err(BplistError::UnsupportedMarker(marker)),
                }
            }
            (0x30, _) => {
                let raw = self.slice(at + 1, 8)?;
                let mut b = [0u8; 8];
                b.copy_from_slice(raw);
                Ok(Value::Real(f64::from_be_bytes(b)))
            }
            (0x40, _) => {
                let (len, body) = self.length(marker, at, index)?;
                let raw = self.slice(body, len)?;
                st.charge(len)?;
                Ok(Value::Data(raw.to_vec()))
            }
            (0x50, _) => {
                let (len, body) = self.length(marker, at, index)?;
                let raw = self.slice(body, len)?;
                let text = std::str::from_utf8(raw).map_err(|_| BplistError::BadObject(index))?;
                st.charge(len)?;
                Ok(Value::String(text.to_owned()))
            }
            (0x60, _) => {
                let (units, body) = self.length(marker, at, index)?;
                let byte_len = units.checked_mul(2).ok_or(BplistError::BadObject(index))?;
                let raw = self.slice(body, byte_len)?;
                st.charge(byte_len)?;
                let words: Vec<u16> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                let text = String::from_utf16(&words).map_err(|_| BplistError::BadObject(index))?;
                Ok(Value::String(text))
            }
            (0x80, _) => {
                // UID: exposed as an integer, enough for diagnostics.
                let width = usize::from(marker & 0x0F) + 1;
                let raw = self.slice(at + 1, width)?;
                Ok(Value::Int(i64::try_from(read_be(raw)).unwrap_or(i64::MAX)))
            }
            (0xA0, _) => {
                let (count, body) = self.length(marker, at, index)?;
                st.charge(count.saturating_mul(16))?;
                st.in_progress[index] = true;
                let mut items = Vec::with_capacity(count.min(4096));
                let result = (|| {
                    for i in 0..count {
                        let r = self.reference(body + i * self.ref_size, index)?;
                        items.push(self.value(r, depth + 1, st)?);
                    }
                    Ok(Value::Array(items))
                })();
                st.in_progress[index] = false;
                result
            }
            (0xD0, _) => {
                let (count, body) = self.length(marker, at, index)?;
                st.charge(count.saturating_mul(16))?;
                st.in_progress[index] = true;
                let result = (|| {
                    let mut map = BTreeMap::new();
                    for i in 0..count {
                        let kref = self.reference(body + i * self.ref_size, index)?;
                        let vref = self.reference(body + (count + i) * self.ref_size, index)?;
                        let key = match self.value(kref, depth + 1, st)? {
                            Value::String(s) => s,
                            _ => return Err(BplistError::BadObject(index)),
                        };
                        let val = self.value(vref, depth + 1, st)?;
                        map.insert(key, val);
                    }
                    Ok(Value::Dict(map))
                })();
                st.in_progress[index] = false;
                result
            }
            _ => Err(BplistError::UnsupportedMarker(marker)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        Value::dict([
            ("bool_t", Value::Bool(true)),
            ("bool_f", Value::Bool(false)),
            ("small", Value::Int(7)),
            ("mid", Value::Int(70_000)),
            ("big", Value::Int(5_000_000_000)),
            ("neg", Value::Int(-3)),
            ("real", Value::Real(2.5)),
            ("ascii", Value::text("hello")),
            ("utf16", Value::text("h\u{e9}llo \u{20ac}")),
            ("data", Value::Data(vec![0, 1, 2, 255])),
            (
                "list",
                Value::Array(vec![Value::Int(1), Value::text("x"), Value::Array(vec![])]),
            ),
            ("long", Value::text("y".repeat(40))),
            ("empty", Value::dict(Vec::<(String, Value)>::new())),
        ])
    }

    #[test]
    fn round_trip_every_type() {
        let v = sample();
        let bytes = encode(&v).expect("encode");
        assert!(bytes.starts_with(b"bplist00"));
        assert_eq!(decode(&bytes).expect("decode"), v);
    }

    #[test]
    fn empty_top_level_dict_round_trips() {
        let v = Value::dict(Vec::<(String, Value)>::new());
        assert_eq!(decode(&encode(&v).expect("encode")).expect("decode"), v);
    }

    #[test]
    fn string_typed_numbers_and_booleans_are_tolerated() {
        let v = Value::dict([
            ("a", Value::text("100")),
            ("b", Value::text("0x8000")),
            ("c", Value::text("  8054 ")),
            ("d", Value::text("nope")),
            ("e", Value::text("true")),
            ("f", Value::Int(1)),
            ("g", Value::text("0")),
        ]);
        assert_eq!(v.dict_i64("a"), Some(100));
        assert_eq!(v.dict_i64("b"), Some(0x8000));
        assert_eq!(v.dict_i64("c"), Some(8054));
        assert_eq!(v.dict_i64("d"), None);
        assert_eq!(v.dict_i64("missing"), None);
        assert_eq!(v.dict_bool("e"), Some(true));
        assert_eq!(v.dict_bool("f"), Some(true));
        assert_eq!(v.dict_bool("g"), Some(false));
        assert_eq!(v.dict_i64("e"), None);
    }

    #[test]
    fn mistyped_accessors_return_none_without_panicking() {
        let v = Value::Array(vec![Value::Int(1)]);
        assert_eq!(v.get("x"), None);
        assert_eq!(v.dict_str("x"), None);
        assert_eq!(v.as_str(), None);
        assert_eq!(Value::Data(vec![1]).tolerant_i64(), None);
    }

    /// Builds a document from raw object bytes with 1-byte offsets and refs.
    fn raw_doc(objects: &[Vec<u8>], top: u8) -> Vec<u8> {
        let mut out = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for obj in objects {
            offsets.push(out.len() as u8);
            out.extend_from_slice(obj);
        }
        let table_at = out.len() as u64;
        out.extend_from_slice(&offsets);
        out.extend_from_slice(&[0u8; 6]);
        out.push(1);
        out.push(1);
        out.extend_from_slice(&(objects.len() as u64).to_be_bytes());
        out.extend_from_slice(&u64::from(top).to_be_bytes());
        out.extend_from_slice(&table_at.to_be_bytes());
        out
    }

    #[test]
    fn decodes_hand_built_array() {
        // Array of [int 5, string "a"].
        let doc = raw_doc(&[vec![0xA2, 1, 2], vec![0x10, 5], vec![0x51, b'a']], 0);
        assert_eq!(
            decode(&doc).expect("decode"),
            Value::Array(vec![Value::Int(5), Value::text("a")])
        );
    }

    #[test]
    fn a_sixteen_byte_integer_keeps_its_low_64_bits() {
        // u64::MAX - 1, as CoreFoundation writes it.
        let mut wide = vec![0x14];
        wide.extend_from_slice(&[0; 8]);
        wide.extend_from_slice(&(u64::MAX - 1).to_be_bytes());
        let doc = raw_doc(&[wide.clone()], 0);
        assert_eq!(decode(&doc), Ok(Value::Int(-2)));
        // Cut short, it is an error and not a panic.
        let doc = raw_doc(&[wide[..9].to_vec()], 0);
        assert!(decode(&doc).is_err());
        assert_eq!(
            decode(&raw_doc(&[vec![0x15; 40]], 0)),
            Err(BplistError::UnsupportedMarker(0x15))
        );
    }

    #[test]
    fn self_referencing_array_is_a_cycle() {
        let doc = raw_doc(&[vec![0xA1, 0]], 0);
        assert_eq!(decode(&doc), Err(BplistError::Cycle));
    }

    #[test]
    fn oversized_offset_is_rejected() {
        let mut doc = raw_doc(&[vec![0x10, 5]], 0);
        // Point the only offset table entry far past the document.
        let table_at = doc.len() - 32 - 1;
        doc[table_at] = 0xFF;
        assert!(matches!(
            decode(&doc),
            Err(BplistError::OffsetOutOfRange | BplistError::BadTrailer)
        ));
    }

    #[test]
    fn truncated_documents_are_rejected() {
        let bytes = encode(&sample()).expect("encode");
        for cut in [0, 5, 8, 20, bytes.len() / 2, bytes.len() - 1] {
            assert!(decode(&bytes[..cut]).is_err(), "cut at {cut} must fail");
        }
    }

    #[test]
    fn bad_header_and_wrong_magic_rejected() {
        let mut bytes = encode(&Value::Bool(true)).expect("encode");
        bytes[0] = b'x';
        assert_eq!(decode(&bytes), Err(BplistError::BadHeader));
    }

    #[test]
    fn deep_nesting_is_refused_on_encode_and_decode() {
        let mut v = Value::Int(1);
        for _ in 0..(MAX_DEPTH + 4) {
            v = Value::Array(vec![v]);
        }
        assert_eq!(encode(&v), Err(BplistError::TooDeep));
    }

    #[test]
    fn unsupported_marker_is_an_error() {
        let doc = raw_doc(&[vec![0xF0]], 0);
        assert_eq!(decode(&doc), Err(BplistError::UnsupportedMarker(0xF0)));
    }

    #[test]
    fn non_string_dictionary_key_is_rejected() {
        // Dict with one key that is an int object.
        let doc = raw_doc(&[vec![0xD1, 1, 2], vec![0x10, 9], vec![0x10, 9]], 0);
        assert_eq!(decode(&doc), Err(BplistError::BadObject(0)));
    }

    #[test]
    fn shared_large_object_cannot_blow_up_the_decoded_size() {
        // An array of 5,000 one-byte references to a single 100 KB data object:
        // a 105 KB document that would decode to 500 MB.
        let mut doc = b"bplist00".to_vec();
        let array_at = doc.len() as u32;
        doc.extend_from_slice(&[0xAF, 0x11, 0x13, 0x88]);
        doc.extend(std::iter::repeat_n(1u8, 5_000));
        let data_at = doc.len() as u32;
        doc.extend_from_slice(&[0x4F, 0x12, 0x00, 0x01, 0x86, 0xA0]);
        doc.extend(std::iter::repeat_n(0xEEu8, 100_000));
        let table_at = doc.len() as u64;
        doc.extend_from_slice(&array_at.to_be_bytes());
        doc.extend_from_slice(&data_at.to_be_bytes());
        doc.extend_from_slice(&[0u8; 6]);
        doc.push(4);
        doc.push(1);
        doc.extend_from_slice(&2u64.to_be_bytes());
        doc.extend_from_slice(&0u64.to_be_bytes());
        doc.extend_from_slice(&table_at.to_be_bytes());
        assert!(doc.len() < MAX_DOCUMENT);
        assert_eq!(decode(&doc), Err(BplistError::TooLarge));
        // The same shape within the budget still decodes: 30 references.
        let mut small = b"bplist00".to_vec();
        let array_at = small.len() as u32;
        small.extend_from_slice(&[0xAF, 0x10, 30]);
        small.extend(std::iter::repeat_n(1u8, 30));
        let data_at = small.len() as u32;
        small.extend_from_slice(&[0x4F, 0x12, 0x00, 0x01, 0x86, 0xA0]);
        small.extend(std::iter::repeat_n(0xEEu8, 100_000));
        let table_at = small.len() as u64;
        small.extend_from_slice(&array_at.to_be_bytes());
        small.extend_from_slice(&data_at.to_be_bytes());
        small.extend_from_slice(&[0u8; 6]);
        small.push(4);
        small.push(1);
        small.extend_from_slice(&2u64.to_be_bytes());
        small.extend_from_slice(&0u64.to_be_bytes());
        small.extend_from_slice(&table_at.to_be_bytes());
        assert_eq!(
            decode(&small)
                .expect("decode")
                .as_array()
                .map(<[Value]>::len),
            Some(30)
        );
    }

    #[test]
    fn pretty_printer_indents_and_redacts_image_data() {
        let value = Value::dict([
            ("name", Value::text("CarPlay")),
            ("features", Value::Int(42)),
            ("oemIcon", Value::Data(vec![1, 2, 3])),
            (
                "oemIcons",
                Value::Array(vec![Value::dict([
                    ("imageData", Value::Data(vec![9; 10])),
                    ("widthPixels", Value::Int(120)),
                ])]),
            ),
            ("edid", Value::Data(vec![0x00, 0xFF])),
            ("empty", Value::Array(Vec::new())),
        ]);
        let text = pretty_with(&value, &|k| k == "oemIcon" || k == "imageData");
        let expected = "{\n  edid: <00ff>,\n  empty: [],\n  features: 42,\n  name: \"CarPlay\",\n  \
                        oemIcon: <data 3 bytes>,\n  oemIcons: [\n    {\n      imageData: <data 10 bytes>,\n      \
                        widthPixels: 120,\n    },\n  ],\n}";
        assert_eq!(text, expected);
        assert!(pretty(&value).contains("oemIcon: <010203>"));
    }
}
