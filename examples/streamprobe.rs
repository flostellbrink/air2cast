//! Streams an Ogg Opus or ADTS AAC file to the audio-only Cast Streaming app
//! in real time.
//!
//! usage: streamprobe <ip> <file.opus|file.aac> <target-delay-ms> <seconds>
//! Frame k has sender time t0 + k * frame duration. The program prints t0 as
//! Unix time, so a recording shows the play delay of each frame. AAC frames
//! are sent without their ADTS header unless AAC_ADTS is set.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use air2cast::cast::channel::{Channel, NS_CONNECTION, NS_MEDIA, NS_RECEIVER, NS_WEBRTC};
use serde_json::{Value, json};

const APP_ID: &str = "85CDB22F";
const SENDER: &str = "sender-0";
const SSRC: u32 = 1;
const PAYLOAD_TYPE: u8 = 127;
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

fn unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn ntp(unix: f64) -> u64 {
    let secs = unix.trunc() as u64 + NTP_UNIX_OFFSET;
    let frac = (unix.fract() * 4_294_967_296.0) as u64;
    secs << 32 | frac
}

/// Returns the Opus packets and the pre-skip from an Ogg Opus file.
fn read_ogg_opus(data: &[u8]) -> (Vec<Vec<u8>>, u16) {
    let mut packets = Vec::new();
    let mut current = Vec::new();
    let mut i = 0;
    while i + 27 <= data.len() {
        assert_eq!(&data[i..i + 4], b"OggS");
        let segments = data[i + 26] as usize;
        let table = &data[i + 27..i + 27 + segments];
        let mut body = i + 27 + segments;
        for &len in table {
            current.extend_from_slice(&data[body..body + len as usize]);
            body += len as usize;
            if len < 255 {
                packets.push(std::mem::take(&mut current));
            }
        }
        i = body;
    }
    assert!(packets[0].starts_with(b"OpusHead"));
    let pre_skip = u16::from_le_bytes([packets[0][10], packets[0][11]]);
    (packets.split_off(2), pre_skip)
}

/// Returns the AAC frames of an ADTS file, with or without their ADTS headers.
fn read_adts(data: &[u8], keep_header: bool) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut i = 0;
    while i + 7 <= data.len() {
        assert!(
            data[i] == 0xff && data[i + 1] & 0xf0 == 0xf0,
            "lost ADTS sync"
        );
        let protection_absent = data[i + 1] & 1 == 1;
        let len = (usize::from(data[i + 3] & 3) << 11)
            | (usize::from(data[i + 4]) << 3)
            | usize::from(data[i + 5] >> 5);
        let header = if protection_absent { 7 } else { 9 };
        let start = if keep_header { i } else { i + header };
        frames.push(data[start..i + len].to_vec());
        i += len;
    }
    frames
}

fn rtp_packet(seq: u16, frame_id: u32, rtp_ts: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(19 + payload.len());
    p.push(0x80);
    p.push(0x80 | PAYLOAD_TYPE);
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&rtp_ts.to_be_bytes());
    p.extend_from_slice(&SSRC.to_be_bytes());
    p.push(0x80 | 0x40);
    p.push(frame_id as u8);
    p.extend_from_slice(&0u16.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes());
    p.push(frame_id as u8);
    p.extend_from_slice(payload);
    p
}

fn sender_report(ntp: u64, rtp_ts: u32, packets: u32, octets: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(28);
    p.push(0x80);
    p.push(200);
    p.extend_from_slice(&6u16.to_be_bytes());
    p.extend_from_slice(&SSRC.to_be_bytes());
    p.extend_from_slice(&ntp.to_be_bytes());
    p.extend_from_slice(&rtp_ts.to_be_bytes());
    p.extend_from_slice(&packets.to_be_bytes());
    p.extend_from_slice(&octets.to_be_bytes());
    p
}

/// Prints a short summary of each RTCP packet in a compound packet.
fn describe_rtcp(buf: &[u8]) -> String {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= buf.len() {
        let subtype = buf[i] & 0x1f;
        let pt = buf[i + 1];
        let words = u16::from_be_bytes([buf[i + 2], buf[i + 3]]) as usize;
        let end = (i + 4 + words * 4).min(buf.len());
        let body = &buf[i + 4..end];
        match pt {
            201 if body.len() >= 28 => {
                let lost = u32::from_be_bytes([0, body[9], body[10], body[11]]);
                let jitter = u32::from_be_bytes(body[16..20].try_into().unwrap());
                let lsr = u32::from_be_bytes(body[20..24].try_into().unwrap());
                let dlsr = u32::from_be_bytes(body[24..28].try_into().unwrap());
                out.push(format!(
                    "RR lost={lost} jitter={jitter} lsr={lsr} dlsr={:.3}ms",
                    f64::from(dlsr) / 65.536
                ));
            }
            201 => out.push("RR".to_owned()),
            207 if body.len() >= 16 => {
                let t = u64::from_be_bytes(body[8..16].try_into().unwrap());
                let secs = (t >> 32) as f64 - NTP_UNIX_OFFSET as f64;
                let frac = (t & 0xffff_ffff) as f64 / 4_294_967_296.0;
                out.push(format!("XR rrtr={:.4} (now {:.4})", secs + frac, unix()));
            }
            206 if subtype == 15 && body.len() >= 12 && &body[8..12] == b"CAST" => {
                let ckpt = body[12];
                let losses = body[13];
                let delay = u16::from_be_bytes([body[14], body[15]]);
                out.push(format!(
                    "CAST ckpt={ckpt} losses={losses} playout_delay={delay}ms"
                ));
            }
            204 if subtype == 2 && body.len() >= 8 => {
                let mut j = 8;
                while j + 8 <= body.len() {
                    let rtp = u32::from_be_bytes(body[j..j + 4].try_into().unwrap());
                    let data = u32::from_be_bytes(body[j + 4..j + 8].try_into().unwrap());
                    let base = data & 0xff_ffff;
                    let count = 1 + (data >> 24) as usize;
                    j += 8;
                    let mut events = Vec::new();
                    for _ in 0..count {
                        if j + 4 > body.len() {
                            break;
                        }
                        let value = u16::from_be_bytes([body[j], body[j + 1]]);
                        let tt = u16::from_be_bytes([body[j + 2], body[j + 3]]);
                        let (kind, at) = (tt >> 12, u32::from(tt & 0xfff) + base);
                        events.push(match kind {
                            2 | 12 => format!("playout delta={}ms at={at}", value as i16),
                            3 | 13 => format!("decoded at={at}"),
                            1 | 11 => format!("ack at={at}"),
                            4 | 14 => format!("pkt{value} at={at}"),
                            k => format!("type{k} value={value} at={at}"),
                        });
                        j += 4;
                    }
                    out.push(format!("LOG rtp={rtp} [{}]", events.join(" ")));
                }
            }
            _ => out.push(format!("pt={pt} subtype={subtype} len={}", body.len())),
        }
        i = end;
    }
    out.join(", ")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: streamprobe <ip> <file.opus> <target-delay-ms> <seconds>";
    let ip = args.next().expect(usage);
    let file = args.next().expect(usage);
    let delay: u32 = args.next().expect(usage).parse().unwrap();
    let secs: f64 = args.next().expect(usage).parse().unwrap();
    let sr_interval_ms: u64 = std::env::var("SR_INTERVAL_MS")
        .map(|s| s.parse().unwrap())
        .unwrap_or(500);
    let sr_shift: f64 = std::env::var("SR_SHIFT_MS")
        .map(|s| s.parse::<f64>().unwrap() / 1e3)
        .unwrap_or(0.0);

    let rate: u32 = std::env::var("RATE")
        .map(|s| s.parse().unwrap())
        .unwrap_or(48000);
    let data = std::fs::read(&file).unwrap();
    let (codec, packets, pre_skip, frame_samples) = if file.ends_with(".aac") {
        let keep_header = std::env::var("AAC_ADTS").is_ok();
        ("aac", read_adts(&data, keep_header), 0, 1024u32)
    } else {
        let (packets, pre_skip) = read_ogg_opus(&data);
        ("opus", packets, pre_skip, 480u32)
    };
    println!("{} {codec} packets, pre-skip {pre_skip}", packets.len());

    let addr: SocketAddr = format!("{ip}:8009").parse().unwrap();
    println!("begin_unix {:.6}", unix());
    let mut ch = Channel::connect(addr, Duration::from_secs(3)).unwrap();
    println!("connected_unix {:.6}", unix());
    ch.send(SENDER, "receiver-0", NS_CONNECTION, r#"{"type":"CONNECT"}"#)
        .unwrap();
    ch.send(
        SENDER,
        "receiver-0",
        NS_RECEIVER,
        &json!({"type":"LAUNCH","requestId":1,"appId":APP_ID}).to_string(),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let (transport, session) = loop {
        let msg = ch.recv(deadline).unwrap().expect("app did not launch");
        let v: Value = serde_json::from_str(&msg.payload).unwrap_or(Value::Null);
        let app = v["status"]["applications"].as_array().and_then(|a| {
            a.iter()
                .find(|app| app["appId"] == APP_ID && app["transportId"].is_string())
        });
        if let Some(app) = app {
            break (
                app["transportId"].as_str().unwrap().to_owned(),
                app["sessionId"].as_str().unwrap().to_owned(),
            );
        }
    };
    ch.send(SENDER, &transport, NS_CONNECTION, r#"{"type":"CONNECT"}"#)
        .unwrap();

    let offer = json!({
        "type": "OFFER",
        "seqNum": 1,
        "offer": {"castMode": "mirroring", "supportedStreams": [{
            "index": 0,
            "type": "audio_source",
            "codecName": codec,
            "rtpProfile": "cast",
            "rtpPayloadType": PAYLOAD_TYPE,
            "ssrc": SSRC,
            "targetDelay": delay,
            "bitRate": 128000,
            "sampleRate": rate,
            "timeBase": format!("1/{rate}"),
            "channels": 2,
            "receiverRtcpEventLog": true,
        }]},
    });
    ch.send(SENDER, &transport, NS_WEBRTC, &offer.to_string())
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let answer = loop {
        let msg = ch.recv(deadline).unwrap().expect("no ANSWER");
        let v: Value = serde_json::from_str(&msg.payload).unwrap_or(Value::Null);
        if v["type"] == "ANSWER" {
            break v;
        }
    };
    println!("answer {answer}");
    let port = answer["answer"]["udpPort"].as_u64().expect("no udpPort") as u16;

    let udp = UdpSocket::bind("0.0.0.0:0").unwrap();
    udp.connect((ip.as_str(), port)).unwrap();
    udp.set_nonblocking(true).unwrap();

    // Optional wake-up traffic to the discard port before the first frame.
    let preroll_ms: u64 = std::env::var("PREROLL_MS")
        .map(|s| s.parse().unwrap())
        .unwrap_or(0);
    let wake = UdpSocket::bind("0.0.0.0:0").unwrap();
    let wake_until = Instant::now() + Duration::from_millis(preroll_ms);
    while Instant::now() < wake_until {
        let _ = wake.send_to(&[0u8; 32], (ip.as_str(), 9));
        std::thread::sleep(Duration::from_millis(10));
    }

    // Optional sender reports before the first frame.
    let sr_preroll_ms: u64 = std::env::var("SR_PREROLL_MS")
        .map(|s| s.parse().unwrap())
        .unwrap_or(0);
    let lead = Duration::from_millis(50 + sr_preroll_ms);
    let frame_duration =
        Duration::from_secs_f64(f64::from(frame_samples) / f64::from(rate));
    let t0_instant = Instant::now() + lead;
    let t0_unix = unix() + lead.as_secs_f64();
    println!(
        "t0_unix {t0_unix:.6} target_delay {delay} pre_skip_s {:.6}",
        f64::from(pre_skip) / f64::from(rate)
    );

    let mut seq: u16 = 0;
    let mut octets: u32 = 0;
    let mut next_sr = if sr_preroll_ms > 0 {
        Instant::now()
    } else {
        t0_instant
    };
    let preroll_sr_interval = Duration::from_millis(10);
    let mut next_status = t0_instant;
    let mut rtcp_buf = [0u8; 1500];
    let total = ((secs / frame_duration.as_secs_f64()) as usize).min(packets.len());
    let mut last_rtcp = String::new();
    // Optional test of a late start: the first frames are held back and then
    // sent as a burst.
    let first_late_ms: u64 = std::env::var("FIRST_LATE_MS")
        .map(|s| s.parse().unwrap())
        .unwrap_or(0);
    // Optional volume changes as "seconds:level,seconds:level" after t0.
    let mut volume_steps: Vec<(Duration, f64)> = std::env::var("VOLUME_STEPS")
        .map(|s| {
            s.split(',')
                .map(|step| {
                    let (at, level) = step.split_once(':').unwrap();
                    (
                        Duration::from_secs_f64(at.parse().unwrap()),
                        level.parse().unwrap(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    volume_steps.reverse();
    let mut volume_request = 100;
    for (k, payload) in packets.iter().take(total).enumerate() {
        if let Some(&(at, level)) = volume_steps.last()
            && Instant::now() >= t0_instant + at
        {
            volume_steps.pop();
            volume_request += 1;
            if std::env::var_os("MEDIA_VOLUME").is_some() {
                let msg = json!({
                    "type": "SET_VOLUME",
                    "requestId": volume_request,
                    "mediaSessionId": 0,
                    "volume": {"level": level},
                });
                ch.send(SENDER, &transport, NS_MEDIA, &msg.to_string())
                    .unwrap();
            } else {
                let msg = json!({"type":"SET_VOLUME","requestId":volume_request,"volume":{"level":level}});
                ch.send(SENDER, "receiver-0", NS_RECEIVER, &msg.to_string())
                    .unwrap();
            }
            println!("volume {level} sent at unix {:.4}", unix());
        }
        let due = (t0_instant + frame_duration * k as u32)
            .max(t0_instant + Duration::from_millis(first_late_ms));
        loop {
            while let Ok(n) = udp.recv(&mut rtcp_buf) {
                last_rtcp = describe_rtcp(&rtcp_buf[..n]);
                println!("rtcp unix {:.4} {last_rtcp}", unix());
            }
            let now = Instant::now();
            if now >= next_sr {
                let elapsed = if now >= t0_instant {
                    (now - t0_instant).as_secs_f64()
                } else {
                    -(t0_instant - now).as_secs_f64()
                };
                let rtp_ts = (elapsed * f64::from(rate)).round() as i64 as u32;
                let sr_ntp = ntp(t0_unix + elapsed + sr_shift);
                let sr = sender_report(sr_ntp, rtp_ts, u32::from(seq), octets);
                let _ = udp.send(&sr);
                println!(
                    "sr unix {:.6} mid {} elapsed {:.6}",
                    unix(),
                    (sr_ntp >> 16) as u32,
                    elapsed
                );
                next_sr += if now < t0_instant {
                    preroll_sr_interval
                } else {
                    Duration::from_millis(sr_interval_ms)
                };
            }
            if now >= next_status {
                println!("unix {:.3} frame {k} rtcp: {last_rtcp}", unix());
                next_status += Duration::from_secs(5);
            }
            if now >= due {
                break;
            }
            std::thread::sleep((due - now).min(Duration::from_millis(2)));
        }
        let pkt = rtp_packet(seq, k as u32, k as u32 * frame_samples, payload);
        let _ = udp.send(&pkt);
        seq = seq.wrapping_add(1);
        octets = octets.wrapping_add(payload.len() as u32);
        while let Ok(Some(msg)) = ch.recv(Instant::now() + Duration::from_millis(1)) {
            println!("unix {:.3} cast {} {}", unix(), msg.namespace, msg.payload);
        }
    }

    ch.send(
        SENDER,
        "receiver-0",
        NS_RECEIVER,
        &json!({"type":"STOP","requestId":3,"sessionId":session}).to_string(),
    )
    .unwrap();
    let _ = ch.recv(Instant::now() + Duration::from_secs(1));
}
