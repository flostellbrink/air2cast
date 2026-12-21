//! Cast Streaming (mirroring) audio sender: OFFER and ANSWER messages, RTP
//! packetization, RTCP sender reports, and retransmission on receiver
//! feedback. No I/O happens here; callers send the returned packets.

use std::collections::VecDeque;

use serde_json::{Value, json};

/// The audio-only Cast Streaming receiver app.
pub const AUDIO_MIRRORING_APP_ID: &str = "85CDB22F";

/// Some receivers expect this payload type for audio, whatever the codec.
const PAYLOAD_TYPE: u8 = 127;
const RTP_HEADER: usize = 12;
const CAST_HEADER: usize = 7;
const MAX_PACKET: usize = 1472;
const MAX_PAYLOAD: usize = MAX_PACKET - RTP_HEADER - CAST_HEADER;
const ALL_PACKETS_LOST: u16 = 0xffff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Opus,
    Aac,
}

impl Codec {
    fn name(self) -> &'static str {
        match self {
            Codec::Opus => "opus",
            Codec::Aac => "aac",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamConfig {
    pub codec: Codec,
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_rate: u32,
    pub target_delay_ms: u16,
    pub ssrc: u32,
}

/// Builds an OFFER message for one audio stream.
pub fn offer(config: &StreamConfig, seq: u64) -> Value {
    json!({
        "type": "OFFER",
        "seqNum": seq,
        "offer": {
            "castMode": "mirroring",
            "supportedStreams": [{
                "index": 0,
                "type": "audio_source",
                "codecName": config.codec.name(),
                "rtpProfile": "cast",
                "rtpPayloadType": PAYLOAD_TYPE,
                "ssrc": config.ssrc,
                "targetDelay": config.target_delay_ms,
                "bitRate": config.bit_rate,
                "sampleRate": config.sample_rate,
                "timeBase": format!("1/{}", config.sample_rate),
                "channels": config.channels,
                "receiverRtcpEventLog": false,
            }],
        },
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub udp_port: u16,
    pub receiver_ssrc: u32,
}

/// Reads the receiver's ANSWER. Returns the error description of a rejected
/// offer.
pub fn parse_answer(msg: &Value) -> Result<Answer, String> {
    if msg["result"] != "ok" {
        return Err(msg["error"]["description"]
            .as_str()
            .unwrap_or("offer rejected")
            .to_owned());
    }
    let answer = &msg["answer"];
    let udp_port = answer["udpPort"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .ok_or("ANSWER has no udpPort")?;
    let receiver_ssrc = answer["ssrcs"][0]
        .as_u64()
        .and_then(|s| u32::try_from(s).ok())
        .ok_or("ANSWER has no ssrc")?;
    Ok(Answer {
        udp_port,
        receiver_ssrc,
    })
}

/// Expands an 8-bit frame ID from the receiver to the newest full frame ID
/// that is not after `latest` and has the same low byte.
fn expand_frame_id(latest: u32, low: u8) -> u32 {
    let delta = (latest as u8).wrapping_sub(low);
    latest.wrapping_sub(u32::from(delta))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feedback {
    /// All frames up to and including this one have arrived.
    pub checkpoint: u32,
    pub playout_delay_ms: u16,
    /// Missing packets as (frame ID, packet ID). Packet ID 0xffff means that
    /// the whole frame is missing.
    pub nacks: Vec<(u32, u16)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rtcp {
    Feedback(Feedback),
    ReceiverReport {
        fraction_lost: u8,
        cumulative_lost: u32,
        jitter: u32,
        last_sr: u32,
        delay_since_last_sr: u32,
    },
    /// The receiver's NTP clock when it sent the report.
    ReceiverReference(u64),
}

/// Parses a compound RTCP packet from the receiver. Unknown parts are
/// skipped. Frame IDs are expanded against `latest_frame_id`, the newest
/// frame sent.
pub fn parse_rtcp(buf: &[u8], latest_frame_id: u32) -> Vec<Rtcp> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= buf.len() {
        if buf[i] >> 6 != 2 {
            break;
        }
        let subtype = buf[i] & 0x1f;
        let kind = buf[i + 1];
        let words = usize::from(u16::from_be_bytes([buf[i + 2], buf[i + 3]]));
        let end = i + 4 + words * 4;
        if end > buf.len() {
            break;
        }
        let body = &buf[i + 4..end];
        match kind {
            201 if body.len() >= 28 => out.push(Rtcp::ReceiverReport {
                fraction_lost: body[8],
                cumulative_lost: u32::from_be_bytes([0, body[9], body[10], body[11]]),
                jitter: be32(&body[16..]),
                last_sr: be32(&body[20..]),
                delay_since_last_sr: be32(&body[24..]),
            }),
            207 => parse_extended(body, &mut out),
            206 if subtype == 15 => {
                if let Some(f) = parse_feedback(body, latest_frame_id) {
                    out.push(Rtcp::Feedback(f));
                }
            }
            _ => {}
        }
        i = end;
    }
    out
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn parse_extended(body: &[u8], out: &mut Vec<Rtcp>) {
    let mut j = 4;
    while j + 4 <= body.len() {
        let block_type = body[j];
        let len = usize::from(u16::from_be_bytes([body[j + 2], body[j + 3]])) * 4;
        let data = j + 4;
        if data + len > body.len() {
            return;
        }
        if block_type == 4 && len == 8 {
            let ntp = u64::from_be_bytes(body[data..data + 8].try_into().unwrap());
            out.push(Rtcp::ReceiverReference(ntp));
        }
        j = data + len;
    }
}

fn parse_feedback(body: &[u8], latest_frame_id: u32) -> Option<Feedback> {
    if body.len() < 16 || &body[8..12] != b"CAST" {
        return None;
    }
    let checkpoint = expand_frame_id(latest_frame_id, body[12]);
    let loss_fields = usize::from(body[13]);
    let playout_delay_ms = u16::from_be_bytes([body[14], body[15]]);
    let losses = body.get(16..16 + loss_fields * 4)?;
    let mut nacks = Vec::new();
    for field in losses.as_chunks::<4>().0 {
        let frame = expand_frame_id(latest_frame_id, field[0]);
        let packet = u16::from_be_bytes([field[1], field[2]]);
        nacks.push((frame, packet));
        if packet != ALL_PACKETS_LOST {
            let mut bits = field[3];
            let mut next = packet;
            while bits != 0 {
                next = next.wrapping_add(1);
                if bits & 1 != 0 {
                    nacks.push((frame, next));
                }
                bits >>= 1;
            }
        }
    }
    Some(Feedback {
        checkpoint,
        playout_delay_ms,
        nacks,
    })
}

struct SentFrame {
    id: u32,
    rtp_timestamp: u32,
    payload: Vec<u8>,
}

/// Turns encoded audio frames into RTP packets and answers receiver
/// feedback with retransmissions.
pub struct Sender {
    ssrc: u32,
    seq: u16,
    next_frame_id: u32,
    packets_sent: u32,
    octets_sent: u32,
    history: VecDeque<SentFrame>,
    history_len: usize,
    checkpoint: Option<u32>,
}

impl Sender {
    /// `history_len` is the number of frames kept for retransmission.
    pub fn new(ssrc: u32, history_len: usize) -> Self {
        Self {
            ssrc,
            seq: 0,
            next_frame_id: 0,
            packets_sent: 0,
            octets_sent: 0,
            history: VecDeque::with_capacity(history_len),
            history_len,
            checkpoint: None,
        }
    }

    /// The ID of the newest frame sent, or of frame 0 before the first.
    pub fn latest_frame_id(&self) -> u32 {
        self.next_frame_id.saturating_sub(1)
    }

    /// Packetizes one encoded frame. Each audio frame is a key frame.
    pub fn frame(&mut self, rtp_timestamp: u32, payload: &[u8]) -> Vec<Vec<u8>> {
        let id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        let count = payload.len().div_ceil(MAX_PAYLOAD).max(1);
        let packets = (0..count)
            .map(|p| self.packet(id, rtp_timestamp, payload, p as u16))
            .collect();
        if self.history.len() == self.history_len {
            self.history.pop_front();
        }
        self.history.push_back(SentFrame {
            id,
            rtp_timestamp,
            payload: payload.to_vec(),
        });
        packets
    }

    fn packet(
        &mut self,
        id: u32,
        rtp_timestamp: u32,
        payload: &[u8],
        index: u16,
    ) -> Vec<u8> {
        let count = payload.len().div_ceil(MAX_PAYLOAD).max(1) as u16;
        let start = usize::from(index) * MAX_PAYLOAD;
        let chunk = &payload[start..(start + MAX_PAYLOAD).min(payload.len())];
        let last = index + 1 == count;
        let mut p = Vec::with_capacity(RTP_HEADER + CAST_HEADER + chunk.len());
        p.push(0x80);
        p.push(if last { 0x80 } else { 0 } | PAYLOAD_TYPE);
        p.extend_from_slice(&self.seq.to_be_bytes());
        p.extend_from_slice(&rtp_timestamp.to_be_bytes());
        p.extend_from_slice(&self.ssrc.to_be_bytes());
        p.push(0x80 | 0x40);
        p.push(id as u8);
        p.extend_from_slice(&index.to_be_bytes());
        p.extend_from_slice(&(count - 1).to_be_bytes());
        p.push(id as u8);
        p.extend_from_slice(chunk);
        self.seq = self.seq.wrapping_add(1);
        self.packets_sent = self.packets_sent.wrapping_add(1);
        self.octets_sent = self.octets_sent.wrapping_add(chunk.len() as u32);
        p
    }

    /// Builds a sender report that maps `rtp_timestamp` to `ntp`.
    pub fn sender_report(&self, ntp: u64, rtp_timestamp: u32) -> Vec<u8> {
        let mut p = Vec::with_capacity(28);
        p.extend_from_slice(&[0x80, 200, 0, 6]);
        p.extend_from_slice(&self.ssrc.to_be_bytes());
        p.extend_from_slice(&ntp.to_be_bytes());
        p.extend_from_slice(&rtp_timestamp.to_be_bytes());
        p.extend_from_slice(&self.packets_sent.to_be_bytes());
        p.extend_from_slice(&self.octets_sent.to_be_bytes());
        p
    }

    /// Records the receiver's progress and returns the packets to send again.
    pub fn on_feedback(&mut self, feedback: &Feedback) -> Vec<Vec<u8>> {
        let behind = |a: u32, b: u32| (a.wrapping_sub(b) as i32) < 0;
        if self
            .checkpoint
            .is_some_and(|c| behind(feedback.checkpoint, c))
        {
            return Vec::new();
        }
        self.checkpoint = Some(feedback.checkpoint);
        let mut out = Vec::new();
        for &(frame_id, packet) in &feedback.nacks {
            let Some(frame) = self.history.iter().find(|f| f.id == frame_id) else {
                continue;
            };
            let (id, ts, payload) =
                (frame.id, frame.rtp_timestamp, frame.payload.clone());
            let count = payload.len().div_ceil(MAX_PAYLOAD).max(1) as u16;
            if packet == ALL_PACKETS_LOST {
                out.extend((0..count).map(|p| self.packet(id, ts, &payload, p)));
            } else if packet < count {
                out.push(self.packet(id, ts, &payload, packet));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> StreamConfig {
        StreamConfig {
            codec: Codec::Aac,
            sample_rate: 44100,
            channels: 2,
            bit_rate: 256_000,
            target_delay_ms: 100,
            ssrc: 7,
        }
    }

    #[test]
    fn offer_has_stream_fields() {
        let msg = offer(&config(), 3);
        let stream = &msg["offer"]["supportedStreams"][0];
        assert_eq!(msg["seqNum"], 3);
        assert_eq!(stream["codecName"], "aac");
        assert_eq!(stream["timeBase"], "1/44100");
        assert_eq!(stream["targetDelay"], 100);
        assert_eq!(stream["ssrc"], 7);
    }

    #[test]
    fn answer_ok_and_error() {
        let ok = json!({"result":"ok","answer":{"udpPort":10008,"ssrcs":[2]}});
        assert_eq!(
            parse_answer(&ok),
            Ok(Answer {
                udp_port: 10008,
                receiver_ssrc: 2
            })
        );
        let err = json!({"result":"error","error":{"code":-2,"description":"bad codec"}});
        assert_eq!(parse_answer(&err), Err("bad codec".to_owned()));
        assert!(parse_answer(&json!({"result":"ok","answer":{}})).is_err());
    }

    #[test]
    fn small_frame_is_one_packet() {
        let mut s = Sender::new(7, 8);
        let packets = s.frame(1024, &[1, 2, 3]);
        assert_eq!(packets.len(), 1);
        let p = &packets[0];
        assert_eq!(p[0], 0x80);
        assert_eq!(p[1], 0x80 | PAYLOAD_TYPE);
        assert_eq!(&p[4..8], &1024u32.to_be_bytes());
        assert_eq!(&p[8..12], &7u32.to_be_bytes());
        assert_eq!(&p[12..19], &[0xc0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&p[19..], &[1, 2, 3]);
    }

    #[test]
    fn large_frame_is_split() {
        let mut s = Sender::new(7, 8);
        let payload: Vec<u8> = (0..3000).map(|i| i as u8).collect();
        let packets = s.frame(0, &payload);
        assert_eq!(packets.len(), 3);
        let mut joined = Vec::new();
        for (i, p) in packets.iter().enumerate() {
            assert!(p.len() <= MAX_PACKET);
            assert_eq!(u16::from_be_bytes([p[14], p[15]]), i as u16);
            assert_eq!(u16::from_be_bytes([p[16], p[17]]), 2);
            assert_eq!(p[1] & 0x80 != 0, i == 2);
            assert_eq!(u16::from_be_bytes([p[2], p[3]]), i as u16);
            joined.extend_from_slice(&p[19..]);
        }
        assert_eq!(joined, payload);
    }

    #[test]
    fn frame_id_expansion() {
        assert_eq!(expand_frame_id(300, 44), 300);
        assert_eq!(expand_frame_id(300, 40), 296);
        assert_eq!(expand_frame_id(300, 50), 50);
        assert_eq!(expand_frame_id(5, 250), 5u32.wrapping_sub(11));
    }

    fn feedback_packet(checkpoint: u8, losses: &[[u8; 4]]) -> Vec<u8> {
        let words = (12 + 4 + losses.len() * 4) / 4;
        let mut p = vec![0x8f, 206, 0, words as u8];
        p.extend_from_slice(&2u32.to_be_bytes());
        p.extend_from_slice(&7u32.to_be_bytes());
        p.extend_from_slice(b"CAST");
        p.extend_from_slice(&[checkpoint, losses.len() as u8, 0, 100]);
        for l in losses {
            p.extend_from_slice(l);
        }
        p
    }

    #[test]
    fn parses_feedback_with_nacks() {
        let pkt = feedback_packet(10, &[[12, 0, 1, 0b101], [13, 0xff, 0xff, 0]]);
        let parsed = parse_rtcp(&pkt, 13);
        assert_eq!(
            parsed,
            vec![Rtcp::Feedback(Feedback {
                checkpoint: 10,
                playout_delay_ms: 100,
                nacks: vec![(12, 1), (12, 2), (12, 4), (13, ALL_PACKETS_LOST)],
            })]
        );
    }

    #[test]
    fn parses_receiver_report_and_reference_time() {
        let mut p = vec![0x81, 201, 0, 7];
        p.extend_from_slice(&2u32.to_be_bytes());
        p.extend_from_slice(&7u32.to_be_bytes());
        p.extend_from_slice(&[5, 0, 0, 9]);
        p.extend_from_slice(&100u32.to_be_bytes());
        p.extend_from_slice(&33u32.to_be_bytes());
        p.extend_from_slice(&0xabcdu32.to_be_bytes());
        p.extend_from_slice(&655u32.to_be_bytes());
        p.extend_from_slice(&[0x80, 207, 0, 4]);
        p.extend_from_slice(&2u32.to_be_bytes());
        p.extend_from_slice(&[4, 0, 0, 2]);
        p.extend_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
        let parsed = parse_rtcp(&p, 0);
        assert_eq!(
            parsed,
            vec![
                Rtcp::ReceiverReport {
                    fraction_lost: 5,
                    cumulative_lost: 9,
                    jitter: 33,
                    last_sr: 0xabcd,
                    delay_since_last_sr: 655,
                },
                Rtcp::ReceiverReference(0x1122_3344_5566_7788),
            ]
        );
    }

    #[test]
    fn rejects_truncated_rtcp_without_panic() {
        let pkt = feedback_packet(1, &[[2, 0, 0, 0]]);
        for cut in 0..pkt.len() {
            parse_rtcp(&pkt[..cut], 5);
        }
        parse_rtcp(&[0x80, 206, 0xff, 0xff], 0);
    }

    #[test]
    fn retransmits_requested_packets() {
        let mut s = Sender::new(7, 4);
        let big: Vec<u8> = vec![9; 3000];
        for ts in 0..3 {
            s.frame(ts * 1024, &big);
        }
        let nack = Feedback {
            checkpoint: 0,
            playout_delay_ms: 100,
            nacks: vec![(1, 2), (2, ALL_PACKETS_LOST), (99, 0)],
        };
        let resent = s.on_feedback(&nack);
        assert_eq!(resent.len(), 4);
        assert_eq!(resent[0][13], 1);
        assert_eq!(u16::from_be_bytes([resent[0][14], resent[0][15]]), 2);
        assert!(resent[1..].iter().all(|p| p[13] == 2));
        let seqs: Vec<u16> = resent
            .iter()
            .map(|p| u16::from_be_bytes([p[2], p[3]]))
            .collect();
        assert_eq!(seqs, vec![9, 10, 11, 12]);
    }

    #[test]
    fn ignores_feedback_that_moves_backwards() {
        let mut s = Sender::new(7, 4);
        s.frame(0, &[1]);
        s.frame(1024, &[2]);
        let ahead = Feedback {
            checkpoint: 1,
            playout_delay_ms: 100,
            nacks: vec![],
        };
        assert!(s.on_feedback(&ahead).is_empty());
        let behind = Feedback {
            checkpoint: 0,
            playout_delay_ms: 100,
            nacks: vec![(1, 0)],
        };
        assert!(s.on_feedback(&behind).is_empty());
    }

    #[test]
    fn sender_report_layout() {
        let mut s = Sender::new(7, 4);
        s.frame(0, &[1, 2, 3]);
        let sr = s.sender_report(0x0102_0304_0506_0708, 480);
        assert_eq!(sr.len(), 28);
        assert_eq!(&sr[..4], &[0x80, 200, 0, 6]);
        assert_eq!(&sr[8..16], &0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(&sr[16..20], &480u32.to_be_bytes());
        assert_eq!(&sr[20..24], &1u32.to_be_bytes());
        assert_eq!(&sr[24..28], &3u32.to_be_bytes());
    }
}
