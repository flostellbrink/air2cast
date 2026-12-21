//! AirPlay 2 audio packets: framing of the buffered (TCP) stream and
//! ChaCha20-Poly1305 decryption with the stream key from SETUP.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};

const HEADER: usize = 12;
const TAG: usize = 16;
const NONCE: usize = 8;

/// The audio encoding of a buffered stream packet, from its SSRC field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Alac44100S16Stereo,
    Alac48000S24Stereo,
    Aac44100Stereo,
    Aac48000Stereo,
    Aac48000Surround51,
    Aac48000Surround71,
    Unknown(u32),
}

impl Encoding {
    pub fn from_ssrc(ssrc: u32) -> Self {
        match ssrc {
            0x1200_0000 => Encoding::Alac44100S16Stereo,
            0x1500_0000 => Encoding::Alac48000S24Stereo,
            0x1600_0000 => Encoding::Aac44100Stereo,
            0x1700_0000 => Encoding::Aac48000Stereo,
            0x2700_0000 => Encoding::Aac48000Surround51,
            0x2800_0000 => Encoding::Aac48000Surround71,
            other => Encoding::Unknown(other),
        }
    }

    pub fn sample_rate(self) -> Option<u32> {
        match self {
            Encoding::Alac44100S16Stereo | Encoding::Aac44100Stereo => Some(44100),
            Encoding::Unknown(_) => None,
            _ => Some(48000),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// 23-bit sequence number in buffered streams, 16-bit in realtime ones.
    pub seq: u32,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    TooShort,
    Authentication,
}

/// Decrypts audio packets of one stream.
pub struct Decryptor {
    key: LessSafeKey,
}

impl Decryptor {
    pub fn new(key: &[u8; 32]) -> Self {
        let key = UnboundKey::new(&CHACHA20_POLY1305, key).expect("32-byte key");
        Self {
            key: LessSafeKey::new(key),
        }
    }

    /// Decrypts one packet: 12-byte RTP-style header, ciphertext, 16-byte tag
    /// and an 8-byte nonce. The header bytes 4..12 are the additional data.
    pub fn decrypt(&self, packet: &[u8], seq_mask: u32) -> Result<Packet, Error> {
        if packet.len() < HEADER + TAG + NONCE {
            return Err(Error::TooShort);
        }
        let be32 = |i: usize| u32::from_be_bytes(packet[i..i + 4].try_into().unwrap());
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&packet[packet.len() - NONCE..]);
        let mut payload = packet[HEADER..packet.len() - NONCE].to_vec();
        let plain_len = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&packet[4..HEADER]),
                &mut payload,
            )
            .map_err(|_| Error::Authentication)?
            .len();
        payload.truncate(plain_len);
        Ok(Packet {
            seq: be32(0) & seq_mask,
            timestamp: be32(4),
            ssrc: be32(8),
            payload,
        })
    }

    /// Decrypts a buffered stream packet (23-bit sequence number).
    pub fn decrypt_buffered(&self, packet: &[u8]) -> Result<Packet, Error> {
        self.decrypt(packet, 0x7f_ffff)
    }

    /// Decrypts a realtime stream packet (16-bit sequence number).
    pub fn decrypt_realtime(&self, packet: &[u8]) -> Result<Packet, Error> {
        self.decrypt(packet, 0xffff)
    }
}

/// Splits the buffered audio TCP stream into packets. Each packet is
/// preceded by its length as a big-endian u16 that counts the two length
/// bytes too.
#[derive(Default)]
pub struct BufferedFramer {
    buf: Vec<u8>,
}

impl BufferedFramer {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    pub fn next_packet(&mut self) -> Option<Vec<u8>> {
        loop {
            if self.buf.len() < 2 {
                return None;
            }
            let len = usize::from(u16::from_be_bytes([self.buf[0], self.buf[1]]));
            if len < 2 {
                self.buf.drain(..2);
                continue;
            }
            if self.buf.len() < len {
                return None;
            }
            let packet = self.buf[2..len].to_vec();
            self.buf.drain(..len);
            return Some(packet);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    fn encrypt(seq: u32, ts: u32, ssrc: u32, plain: &[u8], nonce: [u8; 8]) -> Vec<u8> {
        let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &KEY).unwrap());
        let mut header = Vec::new();
        header.extend_from_slice(&(0x8000_0000 | seq).to_be_bytes());
        header.extend_from_slice(&ts.to_be_bytes());
        header.extend_from_slice(&ssrc.to_be_bytes());
        let mut full = [0u8; 12];
        full[4..].copy_from_slice(&nonce);
        let mut body = plain.to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(full),
            Aad::from(&header[4..12]),
            &mut body,
        )
        .unwrap();
        header.extend_from_slice(&body);
        header.extend_from_slice(&nonce);
        header
    }

    #[test]
    fn decrypts_buffered_packet() {
        let packet = encrypt(0x12_3456, 4096, 0x1600_0000, b"aac frame", [1; 8]);
        let out = Decryptor::new(&KEY).decrypt_buffered(&packet).unwrap();
        assert_eq!(out.seq, 0x12_3456);
        assert_eq!(out.timestamp, 4096);
        assert_eq!(Encoding::from_ssrc(out.ssrc), Encoding::Aac44100Stereo);
        assert_eq!(out.payload, b"aac frame");
    }

    #[test]
    fn rejects_tampered_header_and_short_packets() {
        let mut packet = encrypt(1, 2, 3, b"data", [2; 8]);
        packet[5] ^= 1;
        let d = Decryptor::new(&KEY);
        assert_eq!(d.decrypt_buffered(&packet), Err(Error::Authentication));
        assert_eq!(d.decrypt_buffered(&packet[..30]), Err(Error::TooShort));
    }

    #[test]
    fn frames_split_reads() {
        let a = encrypt(1, 0, 0x1600_0000, b"one", [3; 8]);
        let b = encrypt(2, 1024, 0x1600_0000, b"two", [4; 8]);
        let mut stream = Vec::new();
        for p in [&a, &b] {
            stream.extend_from_slice(&((p.len() + 2) as u16).to_be_bytes());
            stream.extend_from_slice(p);
        }
        let mut framer = BufferedFramer::default();
        let mut got = Vec::new();
        for byte in stream {
            framer.push(&[byte]);
            while let Some(p) = framer.next_packet() {
                got.push(p);
            }
        }
        assert_eq!(got, vec![a, b]);
    }
}
