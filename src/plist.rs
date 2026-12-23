//! Binary property lists (`bplist00`), as used by AirPlay.

use std::fmt;

const MAGIC: &[u8; 8] = b"bplist00";
const TRAILER: usize = 32;
const MAX_DEPTH: usize = 64;

/// A shared object is decoded again for every reference to it, so the decoded size is
/// capped at this multiple of the input size.
const MAX_EXPANSION: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    /// An integer above `i64::MAX`. The reader returns `Int` for every value that fits.
    UInt(u64),
    Real(f64),
    /// Seconds since 2001-01-01 00:00:00 UTC.
    Date(f64),
    Data(Vec<u8>),
    String(String),
    Uid(u64),
    Array(Vec<Value>),
    Dict(Vec<(String, Value)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(&'static str);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid binary plist: {}", self.0)
    }
}

impl std::error::Error for Error {}

const TRUNCATED: Error = Error("truncated object");

impl Value {
    /// Returns the first entry for `key` if `self` is a dict.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_dict()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            Value::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Value::Int(i) => Some(i),
            Value::UInt(u) => i64::try_from(u).ok(),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Value::Int(i) => u64::try_from(i).ok(),
            Value::UInt(u) => Some(u),
            _ => None,
        }
    }

    /// The 64 bits of an integer, read as unsigned. Senders write unsigned
    /// 64-bit values, such as time fractions and clock IDs, as eight-byte
    /// integers, which the format defines as signed.
    pub fn as_u64_bits(&self) -> Option<u64> {
        match *self {
            Value::Int(i) => Some(i as u64),
            Value::UInt(u) => Some(u),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Value::Real(r) => Some(r),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Data(d) => Some(d),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(String, Value)]> {
        match self {
            Value::Dict(d) => Some(d),
            _ => None,
        }
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}

impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Value::Int(v.into())
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Int(v)
    }
}

impl From<u32> for Value {
    fn from(v: u32) -> Self {
        Value::Int(v.into())
    }
}

impl From<u64> for Value {
    fn from(v: u64) -> Self {
        i64::try_from(v).map_or(Value::UInt(v), Value::Int)
    }
}

impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Value::Real(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::String(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::String(v)
    }
}

impl From<&[u8]> for Value {
    fn from(v: &[u8]) -> Self {
        Value::Data(v.to_vec())
    }
}

impl From<Vec<u8>> for Value {
    fn from(v: Vec<u8>) -> Self {
        Value::Data(v)
    }
}

impl From<Vec<Value>> for Value {
    fn from(v: Vec<Value>) -> Self {
        Value::Array(v)
    }
}

impl<K: Into<String>, V: Into<Value>, const N: usize> From<[(K, V); N]> for Value {
    fn from(entries: [(K, V); N]) -> Self {
        entries.into_iter().collect()
    }
}

impl<K: Into<String>, V: Into<Value>> FromIterator<(K, V)> for Value {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(entries: I) -> Self {
        Value::Dict(
            entries
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        )
    }
}

pub fn from_bytes(bytes: &[u8]) -> Result<Value, Error> {
    if bytes.len() < MAGIC.len() + TRAILER || !bytes.starts_with(MAGIC) {
        return Err(Error("missing bplist00 header"));
    }
    let bad_trailer = Error("bad trailer");
    let trailer = &bytes[bytes.len() - TRAILER..];
    let offset_size = usize::from(trailer[6]);
    let ref_size = usize::from(trailer[7]);
    let count = usize::try_from(be_uint(&trailer[8..16])).map_err(|_| bad_trailer)?;
    let top = be_uint(&trailer[16..24]);
    let table = usize::try_from(be_uint(&trailer[24..32])).map_err(|_| bad_trailer)?;
    let table_end = count
        .checked_mul(offset_size)
        .and_then(|n| n.checked_add(table))
        .ok_or(bad_trailer)?;
    if !(1..=8).contains(&offset_size)
        || !(1..=8).contains(&ref_size)
        || count == 0
        || table < MAGIC.len()
        || table_end > bytes.len() - TRAILER
    {
        return Err(bad_trailer);
    }
    let mut reader = Reader {
        objects: &bytes[..table],
        offsets: &bytes[table..table_end],
        offset_size,
        ref_size,
        path: Vec::new(),
        budget: bytes.len().saturating_mul(MAX_EXPANSION).max(4096),
    };
    reader.value(top)
}

fn be_uint(b: &[u8]) -> u64 {
    b.iter().fold(0, |acc, &x| acc << 8 | u64::from(x))
}

struct Reader<'a> {
    objects: &'a [u8],
    offsets: &'a [u8],
    offset_size: usize,
    ref_size: usize,
    path: Vec<usize>,
    budget: usize,
}

impl<'a> Reader<'a> {
    fn take(&self, start: usize, len: usize) -> Result<&'a [u8], Error> {
        let end = start.checked_add(len).ok_or(TRUNCATED)?;
        self.objects.get(start..end).ok_or(TRUNCATED)
    }

    fn charge(&mut self, cost: usize) -> Result<(), Error> {
        self.budget = self
            .budget
            .checked_sub(cost)
            .ok_or(Error("decoded size exceeds limit"))?;
        Ok(())
    }

    /// Returns the length of the object at `offset` and where its contents start.
    fn len(&self, offset: usize) -> Result<(usize, usize), Error> {
        let low = self.objects[offset] & 0x0f;
        if low != 0x0f {
            return Ok((usize::from(low), offset + 1));
        }
        let marker = *self.objects.get(offset + 1).ok_or(TRUNCATED)?;
        if marker >> 4 != 1 || marker & 0x0f > 3 {
            return Err(Error("bad length"));
        }
        let width = 1 << (marker & 0x0f);
        let len = usize::try_from(be_uint(self.take(offset + 2, width)?))
            .map_err(|_| Error("bad length"))?;
        Ok((len, offset + 2 + width))
    }

    fn refs(&self, start: usize, count: usize) -> Result<&'a [u8], Error> {
        self.take(start, count.checked_mul(self.ref_size).ok_or(TRUNCATED)?)
    }

    fn enter(&mut self, index: usize) -> Result<(), Error> {
        if self.path.len() >= MAX_DEPTH {
            return Err(Error("nested too deeply"));
        }
        if self.path.contains(&index) {
            return Err(Error("reference cycle"));
        }
        self.path.push(index);
        Ok(())
    }

    fn value(&mut self, index: u64) -> Result<Value, Error> {
        let index = usize::try_from(index)
            .ok()
            .filter(|&i| i < self.offsets.len() / self.offset_size)
            .ok_or(Error("object reference out of range"))?;
        let entry = &self.offsets[index * self.offset_size..][..self.offset_size];
        let offset = usize::try_from(be_uint(entry))
            .ok()
            .filter(|o| (MAGIC.len()..self.objects.len()).contains(o))
            .ok_or(Error("object offset out of range"))?;
        self.charge(1)?;
        let marker = self.objects[offset];
        let low = marker & 0x0f;
        match marker >> 4 {
            0x0 if low == 8 => Ok(Value::Bool(false)),
            0x0 if low == 9 => Ok(Value::Bool(true)),
            0x1 if low <= 4 => int(self.take(offset + 1, 1 << low)?),
            0x2 if low == 2 => Ok(Value::Real(
                f32::from_be_bytes(self.array(offset + 1)?).into(),
            )),
            0x2 if low == 3 => {
                Ok(Value::Real(f64::from_be_bytes(self.array(offset + 1)?)))
            }
            0x3 if low == 3 => {
                Ok(Value::Date(f64::from_be_bytes(self.array(offset + 1)?)))
            }
            0x4 => {
                let (len, start) = self.len(offset)?;
                let data = self.take(start, len)?;
                self.charge(len)?;
                Ok(Value::Data(data.to_vec()))
            }
            0x5 => {
                let (len, start) = self.len(offset)?;
                let ascii = self.take(start, len)?;
                self.charge(len)?;
                match std::str::from_utf8(ascii) {
                    Ok(s) if s.is_ascii() => Ok(Value::String(s.to_owned())),
                    _ => Err(Error("invalid ASCII string")),
                }
            }
            0x6 => {
                let (len, start) = self.len(offset)?;
                let utf16 = self.take(start, len.checked_mul(2).ok_or(TRUNCATED)?)?;
                self.charge(utf16.len())?;
                let units = utf16.as_chunks().0.iter().map(|&u| u16::from_be_bytes(u));
                char::decode_utf16(units)
                    .collect::<Result<String, _>>()
                    .map(Value::String)
                    .map_err(|_| Error("invalid UTF-16 string"))
            }
            0x8 if low < 8 => Ok(Value::Uid(be_uint(
                self.take(offset + 1, usize::from(low) + 1)?,
            ))),
            0xa => {
                let (len, start) = self.len(offset)?;
                let refs = self.refs(start, len)?;
                self.enter(index)?;
                let items = refs
                    .chunks_exact(self.ref_size)
                    .map(|r| self.value(be_uint(r)))
                    .collect::<Result<_, _>>()?;
                self.path.pop();
                Ok(Value::Array(items))
            }
            0xd => {
                let (len, start) = self.len(offset)?;
                let refs = self.refs(start, len.checked_mul(2).ok_or(TRUNCATED)?)?;
                let (keys, values) = refs.split_at(refs.len() / 2);
                self.enter(index)?;
                let entries = keys
                    .chunks_exact(self.ref_size)
                    .zip(values.chunks_exact(self.ref_size))
                    .map(|(k, v)| match self.value(be_uint(k))? {
                        Value::String(key) => Ok((key, self.value(be_uint(v))?)),
                        _ => Err(Error("dict key is not a string")),
                    })
                    .collect::<Result<_, _>>()?;
                self.path.pop();
                Ok(Value::Dict(entries))
            }
            _ => Err(Error("unsupported object type")),
        }
    }

    fn array<const N: usize>(&self, start: usize) -> Result<[u8; N], Error> {
        let bytes = self.objects.get(start..).and_then(<[u8]>::first_chunk);
        bytes.copied().ok_or(TRUNCATED)
    }
}

fn int(b: &[u8]) -> Result<Value, Error> {
    if let Ok(b) = <[u8; 16]>::try_from(b) {
        let v = i128::from_be_bytes(b);
        return i64::try_from(v)
            .map(Value::Int)
            .or_else(|_| u64::try_from(v).map(Value::UInt))
            .map_err(|_| Error("integer out of range"));
    }
    // Integers of one, two and four bytes are unsigned; eight-byte integers are signed.
    Ok(Value::Int(be_uint(b) as i64))
}

pub fn to_bytes(value: &Value) -> Vec<u8> {
    let mut objects = Vec::new();
    flatten(value, &mut objects);
    let ref_size = width(objects.len() as u64);
    let mut out = MAGIC.to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for object in &objects {
        offsets.push(out.len() as u64);
        object.write(&mut out, ref_size);
    }
    let table = out.len() as u64;
    let offset_size = width(table);
    for offset in offsets {
        put_uint(&mut out, offset, offset_size);
    }
    out.extend_from_slice(&[0; 6]);
    out.push(offset_size as u8);
    out.push(ref_size as u8);
    out.extend_from_slice(&(objects.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&table.to_be_bytes());
    out
}

enum Object<'a> {
    /// A value and, for an array or dict, the indices of its keys followed by its values.
    Value(&'a Value, Vec<u64>),
    Key(&'a str),
}

fn flatten<'a>(value: &'a Value, objects: &mut Vec<Object<'a>>) -> u64 {
    let index = objects.len();
    objects.push(Object::Value(value, Vec::new()));
    let refs = match value {
        Value::Array(items) => items.iter().map(|item| flatten(item, objects)).collect(),
        Value::Dict(entries) => {
            let mut refs: Vec<u64> = entries
                .iter()
                .map(|(key, _)| {
                    objects.push(Object::Key(key));
                    objects.len() as u64 - 1
                })
                .collect();
            refs.extend(entries.iter().map(|(_, v)| flatten(v, objects)));
            refs
        }
        _ => return index as u64,
    };
    objects[index] = Object::Value(value, refs);
    index as u64
}

impl Object<'_> {
    fn write(&self, out: &mut Vec<u8>, ref_size: usize) {
        let (value, refs) = match self {
            Object::Key(key) => return put_string(out, key),
            Object::Value(value, refs) => (value, refs),
        };
        match value {
            Value::Bool(b) => out.push(0x08 | u8::from(*b)),
            Value::Int(i) => put_int(out, (*i).into()),
            Value::UInt(u) => put_int(out, (*u).into()),
            Value::Real(r) => {
                out.push(0x23);
                out.extend_from_slice(&r.to_be_bytes());
            }
            Value::Date(d) => {
                out.push(0x33);
                out.extend_from_slice(&d.to_be_bytes());
            }
            Value::Data(d) => {
                put_header(out, 0x4, d.len());
                out.extend_from_slice(d);
            }
            Value::String(s) => put_string(out, s),
            Value::Uid(u) => {
                let size = width(*u);
                out.push(0x80 | (size - 1) as u8);
                put_uint(out, *u, size);
            }
            Value::Array(_) => put_header(out, 0xa, refs.len()),
            Value::Dict(_) => put_header(out, 0xd, refs.len() / 2),
        }
        for &r in refs {
            put_uint(out, r, ref_size);
        }
    }
}

/// Returns the smallest of 1, 2, 4 and 8 bytes that holds `v`.
fn width(v: u64) -> usize {
    match v {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xffff_ffff => 4,
        _ => 8,
    }
}

fn put_uint(out: &mut Vec<u8>, v: u64, size: usize) {
    out.extend_from_slice(&v.to_be_bytes()[8 - size..]);
}

fn put_int(out: &mut Vec<u8>, v: i128) {
    if let Ok(u) = u32::try_from(v) {
        let size = width(u.into());
        out.push(0x10 | size.trailing_zeros() as u8);
        put_uint(out, u.into(), size);
    } else if let Ok(i) = i64::try_from(v) {
        out.push(0x13);
        out.extend_from_slice(&i.to_be_bytes());
    } else {
        out.push(0x14);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn put_header(out: &mut Vec<u8>, kind: u8, len: usize) {
    if len < 0x0f {
        out.push(kind << 4 | len as u8);
    } else {
        out.push(kind << 4 | 0x0f);
        put_int(out, len as i128);
    }
}

fn put_string(out: &mut Vec<u8>, s: &str) {
    if s.is_ascii() {
        put_header(out, 0x5, s.len());
        out.extend_from_slice(s.as_bytes());
    } else {
        let units: Vec<u16> = s.encode_utf16().collect();
        put_header(out, 0x6, units.len());
        for unit in units {
            out.extend_from_slice(&unit.to_be_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `plutil -convert binary1` output for a dict with every supported type.
    const APPLE: [u8; 301] = [
        0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0xda, 0x01, 0x02, 0x03, 0x04,
        0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11,
        0x19, 0x1a, 0x1b, 0x54, 0x6e, 0x61, 0x6d, 0x65, 0x52, 0x70, 0x6b, 0x54, 0x72,
        0x61, 0x74, 0x65, 0x57, 0x65, 0x6e, 0x61, 0x62, 0x6c, 0x65, 0x64, 0x55, 0x73,
        0x69, 0x6e, 0x63, 0x65, 0x55, 0x6d, 0x75, 0x74, 0x65, 0x64, 0x58, 0x64, 0x69,
        0x73, 0x70, 0x6c, 0x61, 0x79, 0x73, 0x58, 0x66, 0x65, 0x61, 0x74, 0x75, 0x72,
        0x65, 0x73, 0x53, 0x62, 0x69, 0x67, 0x58, 0x6e, 0x65, 0x67, 0x61, 0x74, 0x69,
        0x76, 0x65, 0x68, 0x00, 0x4b, 0x00, 0xfc, 0x00, 0x63, 0x00, 0x68, 0x00, 0x65,
        0x00, 0x20, 0xd8, 0x3d, 0xdd, 0x0a, 0x46, 0x00, 0x01, 0x02, 0x03, 0xfe, 0xff,
        0x23, 0x40, 0xe5, 0x88, 0x90, 0x00, 0x00, 0x00, 0x00, 0x09, 0x33, 0x41, 0xc5,
        0xc8, 0xfd, 0x60, 0x00, 0x00, 0x00, 0x08, 0xa4, 0x12, 0x17, 0x08, 0x18, 0xd2,
        0x13, 0x14, 0x15, 0x16, 0x55, 0x77, 0x69, 0x64, 0x74, 0x68, 0x54, 0x75, 0x75,
        0x69, 0x64, 0x11, 0x07, 0x80, 0x5f, 0x10, 0x24, 0x65, 0x30, 0x66, 0x66, 0x38,
        0x61, 0x32, 0x37, 0x2d, 0x36, 0x37, 0x33, 0x38, 0x2d, 0x33, 0x64, 0x35, 0x36,
        0x2d, 0x38, 0x61, 0x31, 0x36, 0x2d, 0x63, 0x63, 0x35, 0x33, 0x61, 0x61, 0x63,
        0x65, 0x65, 0x39, 0x32, 0x35, 0x12, 0x00, 0x01, 0x11, 0x70, 0xa0, 0x13, 0x00,
        0x01, 0xc3, 0x40, 0x40, 0x5c, 0x4a, 0x00, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x13, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0x08, 0x1d, 0x22, 0x25, 0x2a, 0x32,
        0x38, 0x3e, 0x47, 0x50, 0x54, 0x5d, 0x6e, 0x75, 0x7e, 0x7f, 0x88, 0x89, 0x8e,
        0x93, 0x99, 0x9e, 0xa1, 0xc8, 0xcd, 0xce, 0xd7, 0xe8, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1c, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xf1,
    ];

    fn sample() -> Value {
        Value::from([
            ("features", Value::from(0x1C340405C4A00u64)),
            ("big", Value::from(u64::MAX)),
            ("negative", Value::from(i64::MIN)),
            ("name", Value::from("Küche 🔊")),
            ("long ascii string key", Value::from("x".repeat(300))),
            ("rate", Value::from(44100.5)),
            ("since", Value::Date(730_987_200.0)),
            ("enabled", Value::from(true)),
            ("pk", Value::from(vec![0u8; 40])),
            ("uid", Value::Uid(70000)),
            (
                "ints",
                (0..400).map(|i| (i.to_string(), i * 1000)).collect(),
            ),
            ("empty", Value::Array(Vec::new())),
            (
                "nested",
                Value::from(vec![
                    Value::from([("width", 1920)]),
                    Value::Dict(Vec::new()),
                ]),
            ),
        ])
    }

    /// Builds a plist from raw objects with one-byte refs and offsets.
    fn raw(objects: &[&[u8]]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        let mut offsets = Vec::new();
        for object in objects {
            offsets.push(out.len() as u8);
            out.extend_from_slice(object);
        }
        let table = out.len() as u64;
        out.extend_from_slice(&offsets);
        out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]);
        out.extend_from_slice(&(objects.len() as u64).to_be_bytes());
        out.extend_from_slice(&0u64.to_be_bytes());
        out.extend_from_slice(&table.to_be_bytes());
        out
    }

    #[test]
    fn eight_byte_integers_keep_their_bits() {
        let frac = 9_595_239_950_631_043_072u64;
        let value = int(&frac.to_be_bytes()).unwrap();
        assert_eq!(value.as_u64(), None);
        assert_eq!(value.as_u64_bits(), Some(frac));
        assert_eq!(Value::UInt(frac).as_u64_bits(), Some(frac));
    }

    fn nested(depth: usize) -> Value {
        (0..depth).fold(Value::from(true), |v, _| Value::from(vec![v]))
    }

    #[test]
    fn decodes_apple_output() {
        let v = from_bytes(&APPLE).unwrap();
        assert_eq!(v.get("features").unwrap().as_u64(), Some(0x1C340405C4A00));
        assert_eq!(v.get("big"), Some(&Value::UInt(u64::MAX)));
        assert_eq!(v.get("negative").unwrap().as_i64(), Some(-2));
        assert_eq!(v.get("name").unwrap().as_str(), Some("Küche 🔊"));
        assert_eq!(v.get("rate").unwrap().as_f64(), Some(44100.5));
        assert_eq!(v.get("enabled").unwrap().as_bool(), Some(true));
        assert_eq!(v.get("muted").unwrap().as_bool(), Some(false));
        assert_eq!(v.get("since"), Some(&Value::Date(730_987_200.0)));
        assert_eq!(
            v.get("pk").unwrap().as_bytes(),
            Some(&[0, 1, 2, 3, 0xfe, 0xff][..])
        );
        let displays = v.get("displays").unwrap().as_array().unwrap();
        assert_eq!(displays.len(), 4);
        assert_eq!(displays[0].get("width").unwrap().as_i64(), Some(1920));
        assert_eq!(
            displays[0].get("uuid").unwrap().as_str(),
            Some("e0ff8a27-6738-3d56-8a16-cc53aacee925")
        );
        assert_eq!(displays[1].as_i64(), Some(70000));
        assert_eq!(displays[2].as_str(), Some("features"));
        assert_eq!(displays[3].as_array(), Some(&[][..]));
    }

    #[test]
    fn round_trips() {
        let v = sample();
        assert_eq!(from_bytes(&to_bytes(&v)).unwrap(), v);
        let apple = from_bytes(&APPLE).unwrap();
        assert_eq!(from_bytes(&to_bytes(&apple)).unwrap(), apple);
    }

    #[test]
    fn writes_minimal_layout() {
        let mut expected = b"bplist00\x09\x08".to_vec();
        expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]);
        expected.extend_from_slice(&1u64.to_be_bytes());
        expected.extend_from_slice(&0u64.to_be_bytes());
        expected.extend_from_slice(&9u64.to_be_bytes());
        assert_eq!(to_bytes(&Value::from(true)), expected);

        let int = |v: Value| {
            let bytes = to_bytes(&v);
            bytes[MAGIC.len()..bytes.len() - TRAILER - 1].to_vec()
        };
        assert_eq!(int(Value::from(255)), [0x10, 0xff]);
        assert_eq!(int(Value::from(256)), [0x11, 0x01, 0x00]);
        assert_eq!(int(Value::from(70000)), [0x12, 0x00, 0x01, 0x11, 0x70]);
        assert_eq!(
            int(Value::from(-2)),
            [0x13, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe]
        );
        assert_eq!(int(Value::from(u64::MAX))[0], 0x14);
    }

    #[test]
    fn widens_refs_and_offsets() {
        let bytes = to_bytes(&sample());
        let trailer = &bytes[bytes.len() - TRAILER..];
        assert_eq!((trailer[6], trailer[7]), (2, 2));
    }

    #[test]
    fn rejects_cycles() {
        assert_eq!(
            from_bytes(&raw(&[&[0xa1, 0x00]])),
            Err(Error("reference cycle"))
        );
    }

    #[test]
    fn limits_depth() {
        assert!(from_bytes(&to_bytes(&nested(MAX_DEPTH))).is_ok());
        assert_eq!(
            from_bytes(&to_bytes(&nested(MAX_DEPTH + 1))),
            Err(Error("nested too deeply"))
        );
    }

    #[test]
    fn limits_shared_expansion() {
        let levels: Vec<[u8; 3]> = (1..=50).map(|i| [0xa2, i, i]).collect();
        let mut objects: Vec<&[u8]> = levels.iter().map(|o| &o[..]).collect();
        objects.push(&[0x09]);
        assert_eq!(
            from_bytes(&raw(&objects)),
            Err(Error("decoded size exceeds limit"))
        );
    }

    #[test]
    fn rejects_bogus_lengths() {
        let huge = [0x4f, 0x13, 0x3f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(from_bytes(&raw(&[&huge])), Err(TRUNCATED));
        let huge = [0xaf, 0x13, 0x3f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(from_bytes(&raw(&[&huge])), Err(TRUNCATED));
    }

    #[test]
    fn survives_corruption() {
        for input in [APPLE.to_vec(), to_bytes(&from_bytes(&APPLE).unwrap())] {
            for len in 0..input.len() {
                let _ = from_bytes(&input[..len]);
            }
            for bit in 0..input.len() * 8 {
                let mut flipped = input.clone();
                flipped[bit / 8] ^= 1 << (bit % 8);
                let _ = from_bytes(&flipped);
            }
        }
    }
}
