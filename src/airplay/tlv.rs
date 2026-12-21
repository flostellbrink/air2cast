//! TLV8 encoding as used by HomeKit pairing.

use std::fmt;

pub const METHOD: u8 = 0x00;
pub const IDENTIFIER: u8 = 0x01;
pub const SALT: u8 = 0x02;
pub const PUBLIC_KEY: u8 = 0x03;
pub const PROOF: u8 = 0x04;
pub const ENCRYPTED_DATA: u8 = 0x05;
pub const STATE: u8 = 0x06;
pub const ERROR: u8 = 0x07;
pub const SIGNATURE: u8 = 0x0a;
pub const FLAGS: u8 = 0x13;

const MAX_FRAGMENT: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Truncated;

impl fmt::Display for Truncated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("truncated TLV8 item")
    }
}

impl std::error::Error for Truncated {}

/// Items in wire order. Values longer than 255 bytes are kept whole here and
/// split into fragments only when encoded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tlv {
    items: Vec<(u8, Vec<u8>)>,
}

impl Tlv {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, kind: u8, value: &[u8]) -> Self {
        self.push(kind, value);
        self
    }

    pub fn push(&mut self, kind: u8, value: &[u8]) {
        self.items.push((kind, value.to_vec()));
    }

    /// Returns the value of the first item of `kind`.
    pub fn get(&self, kind: u8) -> Option<&[u8]> {
        self.items
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, v)| v.as_slice())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (kind, value) in &self.items {
            if value.is_empty() {
                out.extend_from_slice(&[*kind, 0]);
            }
            for fragment in value.chunks(MAX_FRAGMENT) {
                out.push(*kind);
                out.push(fragment.len() as u8);
                out.extend_from_slice(fragment);
            }
        }
        out
    }

    /// Joins consecutive items of the same type into one value. Lists of
    /// same-typed values are written with a separator item between them.
    pub fn decode(mut bytes: &[u8]) -> Result<Self, Truncated> {
        let mut tlv = Self::new();
        while let [kind, len, rest @ ..] = bytes {
            let value = rest.get(..usize::from(*len)).ok_or(Truncated)?;
            match tlv.items.last_mut() {
                Some((last, joined)) if last == kind => joined.extend_from_slice(value),
                _ => tlv.push(*kind, value),
            }
            bytes = &rest[value.len()..];
        }
        if bytes.is_empty() {
            Ok(tlv)
        } else {
            Err(Truncated)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let tlv = Tlv::new()
            .with(STATE, &[1])
            .with(METHOD, &[0])
            .with(FLAGS, &[])
            .with(IDENTIFIER, b"controller");
        let bytes = tlv.encode();
        assert_eq!(&bytes[..6], &[STATE, 1, 1, METHOD, 1, 0]);
        assert_eq!(&bytes[6..8], &[FLAGS, 0]);
        let decoded = Tlv::decode(&bytes).unwrap();
        assert_eq!(decoded, tlv);
        assert_eq!(decoded.get(IDENTIFIER), Some(&b"controller"[..]));
        assert_eq!(decoded.get(FLAGS), Some(&[][..]));
        assert_eq!(decoded.get(PROOF), None);
    }

    #[test]
    fn long_values_are_fragmented() {
        let key: Vec<u8> = (0..600u32).map(|i| i as u8).collect();
        let tlv = Tlv::new().with(PUBLIC_KEY, &key).with(STATE, &[4]);
        let bytes = tlv.encode();
        assert_eq!(bytes.len(), 600 + 3 * 2 + 3);
        assert_eq!(&bytes[..2], &[PUBLIC_KEY, 255]);
        assert_eq!(&bytes[257..259], &[PUBLIC_KEY, 255]);
        assert_eq!(&bytes[514..516], &[PUBLIC_KEY, 90]);
        let decoded = Tlv::decode(&bytes).unwrap();
        assert_eq!(decoded.get(PUBLIC_KEY), Some(&key[..]));
        assert_eq!(decoded.get(STATE), Some(&[4][..]));
    }

    #[test]
    fn exact_fragment_boundary() {
        let value = [7u8; 255];
        let bytes = Tlv::new().with(SALT, &value).encode();
        assert_eq!(bytes.len(), 257);
        assert_eq!(Tlv::decode(&bytes).unwrap().get(SALT), Some(&value[..]));
    }

    #[test]
    fn separated_items_stay_apart() {
        let bytes = [IDENTIFIER, 1, b'a', 0xff, 0, IDENTIFIER, 1, b'b'];
        let tlv = Tlv::decode(&bytes).unwrap();
        assert_eq!(tlv.items.len(), 3);
        assert_eq!(tlv.get(IDENTIFIER), Some(&b"a"[..]));
    }

    #[test]
    fn truncated_input_is_rejected() {
        let bytes = Tlv::new().with(STATE, &[3]).with(PROOF, &[9; 64]).encode();
        for len in 1..bytes.len() {
            if len == 3 {
                continue;
            }
            assert_eq!(Tlv::decode(&bytes[..len]), Err(Truncated), "length {len}");
        }
        assert!(Tlv::decode(&[]).unwrap().items.is_empty());
    }
}
