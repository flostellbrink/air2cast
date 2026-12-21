//! What the receiver tells senders about itself: the mDNS TXT records and
//! the GET /info reply.

use ring::digest::{SHA512, digest};

use super::pairing::Identity;
use crate::mdns::Txt;
use crate::plist::Value;

pub const MODEL: &str = "air2cast";
pub const SOURCE_VERSION: &str = "366.0";
const STATUS_FLAGS: u64 = 0x4;

/// Feature bits, from the shairport-sync set: audio, redundant audio,
/// MFi soft auth (bit 14), PCM/ALAC/AAC, unencrypted audio, unified
/// advertiser info, control channel encryption, buffered audio, PTP,
/// HomeKit pairing and access control, peer management, transient pairing.
pub const DEFAULT_FEATURES: u64 = 0x1_C340_405C_4A00;

/// `bufferStream` formats: AAC-LC 44.1 kHz and 48 kHz stereo. These pass
/// through to the Chromecast without a decode.
const BUFFER_FORMATS: u64 = 0x40_0000 | 0x80_0000;
/// `audioStream` format: ALAC 44.1 kHz 16-bit stereo.
const REALTIME_FORMATS: u64 = 0x4_0000;

pub struct Receiver {
    pub name: String,
    pub device_id: String,
    pub pi: String,
    pub psi: String,
    pub features: u64,
    pub identity: Identity,
}

fn uuid(bytes: &[u8]) -> String {
    let h: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Standard base64 without padding, as AirPlay uses for `fex`.
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

impl Receiver {
    /// Derives all identifiers and the pairing key from `seed`, so a receiver
    /// keeps its identity across restarts without a stored file.
    pub fn new(name: &str, seed: &[u8], features: u64) -> Self {
        let h = digest(&SHA512, seed);
        let h = h.as_ref();
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&h[..6]);
        mac[0] = (mac[0] & 0xfc) | 0x02;
        let device_id = mac
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        let mut key = [0u8; 32];
        key.copy_from_slice(&h[32..64]);
        Self {
            name: name.to_owned(),
            pi: uuid(&h[6..22]),
            psi: uuid(&h[16..32]),
            identity: Identity::from_seed(device_id.clone(), key),
            device_id,
            features,
        }
    }

    fn features_txt(&self) -> String {
        format!(
            "0x{:X},0x{:X}",
            self.features & 0xffff_ffff,
            self.features >> 32
        )
    }

    /// The `_raop._tcp` instance name: MAC address without colons, `@`, name.
    pub fn raop_instance(&self) -> String {
        format!("{}@{}", self.device_id.replace(':', ""), self.name)
    }

    pub fn airplay_txt(&self, group: Option<&str>) -> Txt {
        Txt::new()
            .with("acl", "0")
            .with("deviceid", &self.device_id)
            .with("fex", base64(&self.features.to_le_bytes()))
            .with("features", self.features_txt())
            .with("flags", format!("0x{STATUS_FLAGS:X}"))
            .with("gid", group.unwrap_or(&self.pi))
            .with("igl", "0")
            .with("gcgl", "0")
            .with("model", MODEL)
            .with("protovers", "1.1")
            .with("pi", &self.pi)
            .with("psi", &self.psi)
            .with("pk", hex(&self.identity.public_key()))
            .with("srcvers", SOURCE_VERSION)
            .with("vv", "2")
    }

    pub fn raop_txt(&self) -> Txt {
        Txt::new()
            .with("cn", "0,1")
            .with("da", "true")
            .with("et", "0,1")
            .with("ft", self.features_txt())
            .with("sf", format!("0x{STATUS_FLAGS:X}"))
            .with("md", "0,1,2")
            .with("am", MODEL)
            .with("pk", hex(&self.identity.public_key()))
            .with("tp", "UDP")
            .with("vn", "65537")
            .with("vs", SOURCE_VERSION)
    }

    /// The GET /info reply. `volume_db` is the current volume in AirPlay
    /// units (-30 to 0, or -144 for mute).
    pub fn info(&self, sender_address: &str, volume_db: f64) -> Value {
        let mut txt = Vec::new();
        for (key, value) in self.airplay_txt(None).iter() {
            let entry = [key.as_bytes(), b"=", value].concat();
            txt.push(entry.len() as u8);
            txt.extend_from_slice(&entry);
        }
        Value::from([
            ("deviceID", Value::from(self.device_id.as_str())),
            ("features", Value::from(self.features)),
            (
                "featuresEx",
                Value::from(base64(&self.features.to_le_bytes())),
            ),
            ("statusFlags", Value::from(STATUS_FLAGS)),
            ("pi", Value::from(self.pi.as_str())),
            ("psi", Value::from(self.psi.as_str())),
            ("name", Value::from(self.name.as_str())),
            ("model", Value::from(MODEL)),
            ("sourceVersion", Value::from(SOURCE_VERSION)),
            ("protocolVersion", Value::from("1.1")),
            ("pk", Value::from(&self.identity.public_key()[..])),
            ("senderAddress", Value::from(sender_address)),
            ("initialVolume", Value::from(volume_db)),
            ("vv", Value::from(2u64)),
            ("volumeControlType", Value::from(3u64)),
            ("keepAliveSendStatsAsBody", Value::from(false)),
            ("canRecordScreenStream", Value::from(false)),
            ("screenDemoMode", Value::from(false)),
            (
                "playbackCapabilities",
                Value::from([
                    ("supportsInterstitials", false),
                    ("supportsFPSSecureStop", false),
                    ("supportsUIForAudioOnlyContent", false),
                ]),
            ),
            (
                "supportedFormats",
                Value::from([
                    ("audioStream", Value::from(REALTIME_FORMATS)),
                    ("bufferStream", Value::from(BUFFER_FORMATS)),
                ]),
            ),
            ("txtAirPlay", Value::from(txt)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_stable_and_well_formed() {
        let a = Receiver::new(
            "Küche",
            b"bc65923add14eaa7bdb59f06db8afa6d",
            DEFAULT_FEATURES,
        );
        let b = Receiver::new(
            "Küche",
            b"bc65923add14eaa7bdb59f06db8afa6d",
            DEFAULT_FEATURES,
        );
        assert_eq!(a.device_id, b.device_id);
        assert_eq!(a.identity.public_key(), b.identity.public_key());
        assert_eq!(a.device_id.len(), 17);
        assert_eq!(a.pi.len(), 36);
        let first = u8::from_str_radix(&a.device_id[..2], 16).unwrap();
        assert_eq!(first & 0x03, 0x02, "locally administered unicast");
        assert!(a.raop_instance().ends_with("@Küche"));
    }

    #[test]
    fn features_text_and_fex() {
        let r = Receiver::new("x", b"seed", DEFAULT_FEATURES);
        let txt = r.airplay_txt(None);
        assert_eq!(txt.get_str("features"), Some("0x405C4A00,0x1C340"));
        assert_eq!(txt.get_str("fex"), Some("AEpcQEDDAQA"));
        assert_eq!(txt.get_str("gid"), Some(r.pi.as_str()));
        assert_eq!(r.airplay_txt(Some("g")).get_str("gid"), Some("g"));
    }

    #[test]
    fn info_contains_txt_record() {
        let r = Receiver::new("x", b"seed", DEFAULT_FEATURES);
        let info = r.info("10.0.0.5:5000", -12.5);
        assert_eq!(info.get("name").and_then(Value::as_str), Some("x"));
        assert_eq!(
            info.get("features").and_then(Value::as_u64),
            Some(DEFAULT_FEATURES)
        );
        assert_eq!(
            info.get("initialVolume").and_then(Value::as_f64),
            Some(-12.5)
        );
        let txt = info.get("txtAirPlay").and_then(Value::as_bytes).unwrap();
        let first_len = usize::from(txt[0]);
        assert_eq!(&txt[1..1 + first_len], b"acl=0");
    }
}
