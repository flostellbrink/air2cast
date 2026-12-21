use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::net::{Ipv4Addr, Ipv6Addr};

pub const TYPE_A: u16 = 1;
pub const TYPE_PTR: u16 = 12;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_SRV: u16 = 33;
pub const TYPE_NSEC: u16 = 47;
pub const TYPE_ANY: u16 = 255;

const CLASS_IN: u16 = 1;
/// The top bit of the class field: cache-flush in records, unicast-response in questions.
const CLASS_TOP: u16 = 0x8000;

/// QR and AA, the only header flags an mDNS response carries.
pub const FLAGS_RESPONSE: u16 = 0x8400;

const MAX_NAME: usize = 255;
const MAX_LABEL: usize = 63;
const HEADER: usize = 12;

/// A domain name as a list of labels. Labels may contain dots, as DNS-SD
/// instance names do. Comparison ignores ASCII case.
#[derive(Debug, Clone, Default)]
pub struct Name(Vec<String>);

impl Name {
    /// Splits `s` at dots. Use only for names whose labels contain no dots.
    pub fn parse(s: &str) -> Self {
        Self(
            s.split('.')
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
        )
    }

    pub fn prepend(&self, label: &str) -> Self {
        let mut labels = Vec::with_capacity(self.0.len() + 1);
        labels.push(label.to_owned());
        labels.extend_from_slice(&self.0);
        Self(labels)
    }

    pub fn append(&self, label: &str) -> Self {
        let mut labels = self.0.clone();
        labels.push(label.to_owned());
        Self(labels)
    }

    pub fn label_count(&self) -> usize {
        self.0.len()
    }

    pub fn first(&self) -> Option<&str> {
        self.0.first().map(String::as_str)
    }

    pub fn parent(&self) -> Self {
        Self(self.0.get(1..).unwrap_or_default().to_vec())
    }

    pub fn is_valid(&self) -> bool {
        self.0.iter().all(|l| !l.is_empty() && l.len() <= MAX_LABEL)
            && self.0.iter().map(|l| l.len() + 1).sum::<usize>() < MAX_NAME
    }
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(&other.0)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }
}

impl Eq for Name {}

impl Hash for Name {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for label in &self.0 {
            for b in label.bytes() {
                state.write_u8(b.to_ascii_lowercase());
            }
            state.write_u8(0);
        }
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("."))
    }
}

/// DNS-SD key/value pairs (RFC 6763 section 6). Keys compare case-insensitively.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Txt(Vec<Vec<u8>>);

impl Txt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, key: &str, value: impl AsRef<[u8]>) -> Self {
        self.set(key, value);
        self
    }

    /// Sets `key`, replacing an earlier value. Panics if `key=value` exceeds
    /// the 255 bytes a TXT string can hold.
    pub fn set(&mut self, key: &str, value: impl AsRef<[u8]>) {
        let value = value.as_ref();
        let mut entry = Vec::with_capacity(key.len() + 1 + value.len());
        entry.extend_from_slice(key.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(value);
        assert!(
            entry.len() <= 255,
            "TXT entry {key} is longer than 255 bytes"
        );
        match self
            .0
            .iter_mut()
            .find(|e| split(e).0.eq_ignore_ascii_case(key.as_bytes()))
        {
            Some(e) => *e = entry,
            None => self.0.push(entry),
        }
    }

    /// Returns the value of `key`; a key without `=` has an empty value.
    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        std::str::from_utf8(self.get(key)?).ok()
    }

    /// Entries in wire order. Skips entries whose key is not UTF-8.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.0.iter().filter_map(|e| {
            let (k, v) = split(e);
            Some((std::str::from_utf8(k).ok()?, v))
        })
    }

    fn from_strings(strings: Vec<Vec<u8>>) -> Self {
        Self(strings.into_iter().filter(|s| !s.is_empty()).collect())
    }
}

fn split(entry: &[u8]) -> (&[u8], &[u8]) {
    match entry.iter().position(|&b| b == b'=') {
        Some(i) => (&entry[..i], &entry[i + 1..]),
        None => (entry, &[]),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RData {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Ptr(Name),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: Name,
    },
    Txt(Txt),
    Nsec {
        next: Name,
        types: Vec<u16>,
    },
    Other {
        rtype: u16,
        data: Vec<u8>,
    },
}

impl RData {
    pub fn rtype(&self) -> u16 {
        match self {
            Self::A(_) => TYPE_A,
            Self::Aaaa(_) => TYPE_AAAA,
            Self::Ptr(_) => TYPE_PTR,
            Self::Srv { .. } => TYPE_SRV,
            Self::Txt(_) => TYPE_TXT,
            Self::Nsec { .. } => TYPE_NSEC,
            Self::Other { rtype, .. } => *rtype,
        }
    }

    /// The uncompressed wire form, as used for probe tiebreaking (RFC 6762 section 8.2).
    pub fn canonical(&self) -> Vec<u8> {
        let mut w = Writer {
            buf: Vec::new(),
            names: None,
        };
        w.rdata(self);
        w.buf
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: Name,
    pub ttl: u32,
    /// The cache-flush bit, set on records this responder owns exclusively.
    pub unique: bool,
    pub data: RData,
}

impl Record {
    pub fn new(name: Name, ttl: u32, unique: bool, data: RData) -> Self {
        Self {
            name,
            ttl,
            unique,
            data,
        }
    }

    pub fn rtype(&self) -> u16 {
        self.data.rtype()
    }

    pub fn same(&self, other: &Record) -> bool {
        self.name == other.name && self.data == other.data
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub name: Name,
    pub qtype: u16,
    pub unicast: bool,
}

impl Question {
    pub fn matches(&self, r: &Record) -> bool {
        (self.qtype == TYPE_ANY || self.qtype == r.rtype()) && self.name == r.name
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    pub authorities: Vec<Record>,
    pub additionals: Vec<Record>,
}

impl Message {
    pub fn response() -> Self {
        Self {
            flags: FLAGS_RESPONSE,
            ..Self::default()
        }
    }

    pub fn is_response(&self) -> bool {
        self.flags & 0x8000 != 0
    }

    #[cfg(test)]
    pub fn encode(&self) -> Vec<u8> {
        self.encode_split(usize::MAX).remove(0)
    }

    /// Encodes the message into packets of at most `max` bytes. Questions go
    /// into the first packet and authorities into the last. Answers that do
    /// not fit start a new packet; additionals that do not fit are left out,
    /// since receivers can query for them. A record larger than `max` is sent
    /// in a packet of its own.
    pub fn encode_split(&self, max: usize) -> Vec<Vec<u8>> {
        let mut packets = Vec::new();
        let mut w = Writer::new();
        w.header(self.id, self.flags);
        let mut counts = [0u16; 4];
        for q in &self.questions {
            w.question(q);
            counts[0] += 1;
        }
        for r in &self.answers {
            let mark = w.buf.len();
            w.record(r);
            if w.buf.len() > max && counts.iter().any(|&c| c > 0) {
                w.rollback(mark);
                w.counts(counts);
                packets.push(std::mem::replace(&mut w, Writer::new()).buf);
                w.header(self.id, self.flags);
                counts = [0; 4];
                w.record(r);
            }
            counts[1] += 1;
        }
        for r in &self.authorities {
            w.record(r);
            counts[2] += 1;
        }
        for r in &self.additionals {
            let mark = w.buf.len();
            w.record(r);
            if w.buf.len() > max {
                w.rollback(mark);
            } else {
                counts[3] += 1;
            }
        }
        w.counts(counts);
        packets.push(w.buf);
        packets
    }

    /// Parses a message. Returns `None` for malformed or truncated input.
    /// Records of classes other than IN are dropped.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let mut r = Reader { b, i: 0 };
        let id = r.u16()?;
        let flags = r.u16()?;
        let counts = [r.u16()?, r.u16()?, r.u16()?, r.u16()?];
        let mut msg = Self {
            id,
            flags,
            ..Self::default()
        };
        for _ in 0..counts[0] {
            let name = r.name()?;
            let qtype = r.u16()?;
            let class = r.u16()?;
            if class & !CLASS_TOP == CLASS_IN || class & !CLASS_TOP == TYPE_ANY {
                msg.questions.push(Question {
                    name,
                    qtype,
                    unicast: class & CLASS_TOP != 0,
                });
            }
        }
        for (count, section) in counts[1..].iter().zip([
            &mut msg.answers,
            &mut msg.authorities,
            &mut msg.additionals,
        ]) {
            for _ in 0..*count {
                if let Some(rec) = r.record()? {
                    section.push(rec);
                }
            }
        }
        Some(msg)
    }
}

struct Writer {
    buf: Vec<u8>,
    /// Offsets of name suffixes already written, or `None` to disable compression.
    names: Option<HashMap<Vec<String>, u16>>,
}

impl Writer {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(512),
            names: Some(HashMap::new()),
        }
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn header(&mut self, id: u16, flags: u16) {
        self.u16(id);
        self.u16(flags);
        self.buf.extend_from_slice(&[0; 8]);
    }

    fn counts(&mut self, counts: [u16; 4]) {
        for (i, c) in counts.iter().enumerate() {
            self.buf[4 + 2 * i..6 + 2 * i].copy_from_slice(&c.to_be_bytes());
        }
    }

    fn rollback(&mut self, len: usize) {
        self.buf.truncate(len);
        if let Some(names) = &mut self.names {
            names.retain(|_, off| usize::from(*off) < len);
        }
    }

    fn name(&mut self, name: &Name) {
        for i in 0..name.0.len() {
            if let Some(names) = &mut self.names {
                let suffix = &name.0[i..];
                if let Some(&off) = names.get(suffix) {
                    self.buf.extend_from_slice(&(0xc000 | off).to_be_bytes());
                    return;
                }
                if self.buf.len() < 0x4000 {
                    names.insert(suffix.to_vec(), self.buf.len() as u16);
                }
            }
            let label = name.0[i].as_bytes();
            let label = &label[..label.len().min(MAX_LABEL)];
            self.buf.push(label.len() as u8);
            self.buf.extend_from_slice(label);
        }
        self.buf.push(0);
    }

    fn question(&mut self, q: &Question) {
        self.name(&q.name);
        self.u16(q.qtype);
        self.u16(CLASS_IN | if q.unicast { CLASS_TOP } else { 0 });
    }

    fn record(&mut self, r: &Record) {
        self.name(&r.name);
        self.u16(r.rtype());
        self.u16(CLASS_IN | if r.unique { CLASS_TOP } else { 0 });
        self.u32(r.ttl);
        let at = self.buf.len();
        self.u16(0);
        self.rdata(&r.data);
        let len = (self.buf.len() - at - 2) as u16;
        self.buf[at..at + 2].copy_from_slice(&len.to_be_bytes());
    }

    fn rdata(&mut self, data: &RData) {
        match data {
            RData::A(ip) => self.buf.extend_from_slice(&ip.octets()),
            RData::Aaaa(ip) => self.buf.extend_from_slice(&ip.octets()),
            RData::Ptr(name) => self.name(name),
            RData::Srv {
                priority,
                weight,
                port,
                target,
            } => {
                self.u16(*priority);
                self.u16(*weight);
                self.u16(*port);
                self.name(target);
            }
            RData::Txt(txt) if txt.0.is_empty() => self.buf.push(0),
            RData::Txt(txt) => {
                for s in &txt.0 {
                    let s = &s[..s.len().min(255)];
                    self.buf.push(s.len() as u8);
                    self.buf.extend_from_slice(s);
                }
            }
            RData::Nsec { next, types } => {
                self.name(next);
                let types: Vec<u16> =
                    types.iter().copied().filter(|&t| t < 256).collect();
                if let Some(&max) = types.iter().max() {
                    let mut bitmap = vec![0u8; usize::from(max) / 8 + 1];
                    for t in types {
                        bitmap[usize::from(t) / 8] |= 0x80 >> (t % 8);
                    }
                    self.buf.push(0);
                    self.buf.push(bitmap.len() as u8);
                    self.buf.extend_from_slice(&bitmap);
                }
            }
            RData::Other { data, .. } => self.buf.extend_from_slice(data),
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl Reader<'_> {
    fn bytes(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.b.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        Some(s)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.bytes(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.bytes(4)?.try_into().ok()?))
    }

    /// Reads a possibly compressed name. Every pointer must point before the
    /// segment that contains it, so decoding always terminates.
    fn name(&mut self) -> Option<Name> {
        let mut labels = Vec::new();
        let mut total = 0;
        let mut pos = self.i;
        let mut segment = pos;
        let mut end = None;
        loop {
            let len = usize::from(*self.b.get(pos)?);
            match len & 0xc0 {
                0x00 if len == 0 => break,
                0x00 => {
                    total += len + 1;
                    if total >= MAX_NAME {
                        return None;
                    }
                    let label = self.b.get(pos + 1..pos + 1 + len)?;
                    labels.push(String::from_utf8_lossy(label).into_owned());
                    pos += 1 + len;
                }
                0xc0 => {
                    let ptr = usize::from(
                        u16::from_be_bytes([len as u8, *self.b.get(pos + 1)?]) & 0x3fff,
                    );
                    if ptr >= segment || ptr < HEADER {
                        return None;
                    }
                    end.get_or_insert(pos + 2);
                    pos = ptr;
                    segment = ptr;
                }
                _ => return None,
            }
        }
        self.i = end.unwrap_or(pos + 1);
        Some(Name(labels))
    }

    fn record(&mut self) -> Option<Option<Record>> {
        let name = self.name()?;
        let rtype = self.u16()?;
        let class = self.u16()?;
        let ttl = self.u32()?;
        let len = usize::from(self.u16()?);
        let end = self.i.checked_add(len).filter(|&e| e <= self.b.len())?;
        let data = match rtype {
            TYPE_A => RData::A(<[u8; 4]>::try_from(self.bytes(len)?).ok()?.into()),
            TYPE_AAAA => RData::Aaaa(<[u8; 16]>::try_from(self.bytes(len)?).ok()?.into()),
            TYPE_PTR => RData::Ptr(self.name()?),
            TYPE_SRV => {
                let (priority, weight, port) = (self.u16()?, self.u16()?, self.u16()?);
                RData::Srv {
                    priority,
                    weight,
                    port,
                    target: self.name()?,
                }
            }
            TYPE_TXT => {
                let mut strings = Vec::new();
                while self.i < end {
                    let n = usize::from(self.u8()?);
                    strings.push(self.bytes(n)?.to_vec());
                }
                RData::Txt(Txt::from_strings(strings))
            }
            TYPE_NSEC => {
                let next = self.name()?;
                let mut types = Vec::new();
                while self.i < end {
                    let window = u16::from(self.u8()?);
                    let n = self.u8()?;
                    for (byte, bits) in self.bytes(usize::from(n))?.iter().enumerate() {
                        for bit in 0..8 {
                            if bits & (0x80 >> bit) != 0 {
                                types.push(window << 8 | (byte as u16) << 3 | bit);
                            }
                        }
                    }
                }
                RData::Nsec { next, types }
            }
            _ => RData::Other {
                rtype,
                data: self.bytes(len)?.to_vec(),
            },
        };
        if self.i != end {
            return None;
        }
        let unique = class & CLASS_TOP != 0;
        Some((class & !CLASS_TOP == CLASS_IN).then_some(Record {
            name,
            ttl,
            unique,
            data,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Message {
        let service = Name::parse("_airplay._tcp.local");
        let instance = service.prepend("Küche.Speaker");
        let host = Name::parse("air2cast.local");
        let mut msg = Message::response();
        msg.answers.push(Record::new(
            service,
            4500,
            false,
            RData::Ptr(instance.clone()),
        ));
        msg.additionals.push(Record::new(
            instance.clone(),
            120,
            true,
            RData::Srv {
                priority: 0,
                weight: 0,
                port: 7000,
                target: host.clone(),
            },
        ));
        let txt = Txt::new()
            .with("deviceid", "AA:BB:CC:DD:EE:FF")
            .with("features", "0x5A7FFEE6");
        msg.additionals
            .push(Record::new(instance.clone(), 4500, true, RData::Txt(txt)));
        msg.additionals.push(Record::new(
            host.clone(),
            120,
            true,
            RData::A(Ipv4Addr::new(10, 20, 1, 242)),
        ));
        msg.additionals.push(Record::new(
            host.clone(),
            120,
            true,
            RData::Nsec {
                next: host,
                types: vec![TYPE_A],
            },
        ));
        msg
    }

    #[test]
    fn round_trip() {
        let msg = sample();
        assert_eq!(Message::decode(&msg.encode()).unwrap(), msg);
    }

    #[test]
    fn names_are_compressed() {
        let msg = sample();
        let wire = msg.encode();
        let once =
            |needle: &[u8]| wire.windows(needle.len()).filter(|w| *w == needle).count();
        assert_eq!(once(b"\x05local"), 1);
        assert_eq!(once(b"\x08_airplay"), 1);
        assert_eq!(once(b"\x08air2cast"), 1);
    }

    #[test]
    fn decodes_compressed_name() {
        let mut b = vec![0u8; HEADER];
        b[5] = 1;
        b.extend_from_slice(b"\x03foo\x05local\x00\x00\x01\x00\x01");
        let msg = Message::decode(&b).unwrap();
        assert_eq!(msg.questions[0].name, Name::parse("foo.local"));

        let mut b = vec![0u8; HEADER];
        b[5] = 2;
        b.extend_from_slice(b"\x03foo\x05local\x00\x00\x01\x00\x01");
        b.extend_from_slice(b"\x03bar\xc0\x10\x00\x01\x80\x01");
        let msg = Message::decode(&b).unwrap();
        assert_eq!(msg.questions[1].name, Name::parse("bar.local"));
        assert!(msg.questions[1].unicast);
    }

    #[test]
    fn pointer_loops_are_rejected() {
        let mut b = vec![0u8; HEADER];
        b[5] = 1;
        b.extend_from_slice(b"\xc0\x0c\x00\x01\x00\x01");
        assert!(Message::decode(&b).is_none());

        let mut b = vec![0u8; HEADER];
        b[5] = 1;
        b.extend_from_slice(b"\x03foo\xc0\x0c\x00\x01\x00\x01");
        assert!(Message::decode(&b).is_none());

        let mut b = vec![0u8; HEADER];
        b[5] = 1;
        b.extend_from_slice(b"\xc0\x20\x00\x01\x00\x01");
        assert!(Message::decode(&b).is_none());
    }

    #[test]
    fn overlong_names_are_rejected() {
        let mut b = vec![0u8; HEADER];
        b[5] = 1;
        for _ in 0..5 {
            b.push(63);
            b.extend_from_slice(&[b'a'; 63]);
        }
        b.extend_from_slice(b"\x00\x00\x01\x00\x01");
        assert!(Message::decode(&b).is_none());
    }

    #[test]
    fn truncated_packets_are_rejected() {
        let wire = sample().encode();
        for len in 0..wire.len() {
            assert!(
                Message::decode(&wire[..len]).is_none(),
                "accepted {len} of {} bytes",
                wire.len()
            );
        }
    }

    #[test]
    fn rdata_length_must_match() {
        let mut msg = Message::response();
        msg.answers.push(Record::new(
            Name::parse("a.local"),
            120,
            true,
            RData::A(Ipv4Addr::LOCALHOST),
        ));
        let mut wire = msg.encode();
        let at = wire.len() - 6;
        wire[at + 1] = 3;
        wire.pop();
        assert!(Message::decode(&wire).is_none());
    }

    #[test]
    fn txt_encoding() {
        let txt = Txt::new()
            .with("fn", "Küche")
            .with("flag", "")
            .with("FN", "Bad");
        let mut msg = Message::response();
        msg.answers.push(Record::new(
            Name::parse("x.local"),
            4500,
            true,
            RData::Txt(txt),
        ));
        let wire = msg.encode();
        let rdata = b"\x06FN=Bad\x05flag=";
        assert!(
            wire.ends_with(&[&(rdata.len() as u16).to_be_bytes()[..], rdata].concat())
        );
        let RData::Txt(txt) = &Message::decode(&wire).unwrap().answers[0].data else {
            panic!()
        };
        assert_eq!(txt.get_str("fn"), Some("Bad"));
        assert_eq!(txt.get("flag"), Some(&b""[..]));
        assert_eq!(txt.get("missing"), None);

        let mut empty = Message::response();
        empty.answers.push(Record::new(
            Name::parse("x.local"),
            4500,
            true,
            RData::Txt(Txt::new()),
        ));
        assert!(empty.encode().ends_with(b"\x00\x01\x00"));
        let RData::Txt(txt) = &Message::decode(&empty.encode()).unwrap().answers[0].data
        else {
            panic!()
        };
        assert_eq!(txt, &Txt::new());
    }

    #[test]
    fn split_keeps_packets_small() {
        let mut msg = Message::response();
        for i in 0..20 {
            let txt = Txt::new().with("pad", [b'x'; 200]);
            let name = Name::parse("_test._tcp.local").prepend(&format!("instance {i}"));
            msg.answers
                .push(Record::new(name, 4500, true, RData::Txt(txt)));
        }
        let packets = msg.encode_split(1440);
        assert!(packets.len() > 1);
        let mut answers = Vec::new();
        for p in &packets {
            assert!(p.len() <= 1440);
            answers.extend(Message::decode(p).unwrap().answers);
        }
        assert_eq!(answers, msg.answers);
    }

    #[test]
    fn name_comparison_ignores_case() {
        assert_eq!(Name::parse("Foo._Tcp.LOCAL"), Name::parse("foo._tcp.local"));
        assert_ne!(
            Name::parse("foo.local"),
            Name::parse("local").prepend("foo.local")
        );
    }
}
