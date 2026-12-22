//! Test AirPlay 2 sender: pairs transiently with a receiver, sets up a
//! buffered AAC stream, sends the frames of an ADTS file and starts play.
//!
//! usage: aptest <host:port> <file.aac> <sample-rate> <seconds>
//! Prints the Unix time of each play command. The first frame of the play
//! is due at that moment.
//!
//! Options in the environment:
//! - PTP_LEAD_MS: play this long after the command (default 1000). The
//!   test sender is always the PTP master.
//! - PTP_SKEW_PPM: make the PTP master clock run this much fast.
//! - AHEAD_S: send this far ahead of play (default 2).
//! - PAUSE_AT: pause this many seconds after play.
//! - RESUME_AFTER_S: then resume like Music: flush, send again from the
//!   pause position with new sequence numbers, and play.
//! - RESUME_TS_JUMP: add this to the timestamps after the resume, like a
//!   track switch in Music.
//! - STOP_AFTER_S: tear down this many seconds after the last play.
//! - LOOP: repeat the file for as long as <seconds> needs.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use air2cast::airplay::pairing::{Channel, ChannelCipher, TransientClient};
use air2cast::plist::{self, Value};
use air2cast::rtsp::{self, Request, Response};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};

fn unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

struct Control {
    sock: TcpStream,
    cipher: Option<ChannelCipher>,
    cseq: u32,
    buf: Vec<u8>,
    plain: Vec<u8>,
}

impl Control {
    fn call(&mut self, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> Response {
        self.cseq += 1;
        let mut req = Request::new(method, uri);
        req.headers.set("CSeq", self.cseq.to_string());
        req.headers.set("User-Agent", "AirPlay/900.0");
        if !body.is_empty() {
            req.headers.set("Content-Type", ctype);
        }
        req.body = body;
        let bytes = req.to_bytes();
        let bytes = match &mut self.cipher {
            Some(c) => c.encrypt(&bytes),
            None => bytes,
        };
        self.sock.write_all(&bytes).unwrap();
        let mut chunk = [0u8; 16384];
        loop {
            if let Some((resp, used)) = rtsp::parse_response(&self.plain).unwrap() {
                self.plain.drain(..used);
                return resp;
            }
            let n = self.sock.read(&mut chunk).unwrap();
            assert!(n > 0, "receiver closed the connection");
            self.buf.extend_from_slice(&chunk[..n]);
            match &mut self.cipher {
                Some(c) => {
                    while let Some(pt) = c.decrypt(&mut self.buf).unwrap() {
                        self.plain.extend_from_slice(&pt);
                    }
                }
                None => self.plain.append(&mut self.buf),
            }
        }
    }

    fn plist(&mut self, method: &str, uri: &str, body: &Value) -> Value {
        let resp = self.call(
            method,
            uri,
            "application/x-apple-binary-plist",
            plist::to_bytes(body),
        );
        assert_eq!(resp.status, 200, "{method} {uri}");
        plist::from_bytes(&resp.body).unwrap_or(Value::Dict(Vec::new()))
    }
}

/// Prints each command that the receiver sends on the event channel and
/// answers it with 200.
fn print_events(mut sock: TcpStream, secret: &[u8]) {
    let mut cipher = ChannelCipher::controller(Channel::Events, secret);
    let mut buf = Vec::new();
    let mut plain = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = sock.read(&mut chunk) {
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        while let Ok(Some(pt)) = cipher.decrypt(&mut buf) {
            plain.extend_from_slice(&pt);
        }
        while let Ok(Some((req, used))) = rtsp::parse_request(&plain) {
            plain.drain(..used);
            let body = plist::from_bytes(&req.body).ok();
            println!("event {:.4} {} {} {body:?}", unix(), req.method, req.uri);
            let resp = Response::for_request(&req, 200).to_bytes();
            if sock.write_all(&cipher.encrypt(&resp)).is_err() {
                return;
            }
        }
    }
}

const PTP_CLOCK_ID: u64 = 0xa2c0_0000_0000_0001;
/// Our PTP master shows Unix time plus this offset.
const MASTER_OFFSET_S: f64 = 1000.0;

/// PTP_SKEW_PPM makes our PTP master clock run that much fast, like the clock
/// of a real sender. A receiver that follows the sender's clock plays frame k
/// earlier on the local clock by skew times k / rate.
fn skew() -> f64 {
    static SKEW: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *SKEW.get_or_init(|| {
        std::env::var("PTP_SKEW_PPM").map_or(0.0, |s| s.parse::<f64>().unwrap() * 1e-6)
    })
}

/// Unix time at which this program started, the origin of the skew.
fn origin() -> f64 {
    static ORIGIN: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *ORIGIN.get_or_init(unix)
}

fn master_ns(unix: f64) -> i128 {
    let skewed = origin() + (unix - origin()) * (1.0 + skew());
    ((skewed + MASTER_OFFSET_S) * 1e9) as i128
}

fn ptp_message(kind: u8, two_step: bool, seq: u16, ns: i128) -> Vec<u8> {
    let mut m = vec![0u8; 44];
    m[0] = kind;
    m[1] = 2;
    m[2..4].copy_from_slice(&44u16.to_be_bytes());
    if two_step {
        m[6] = 0x02;
    }
    m[20..28].copy_from_slice(&PTP_CLOCK_ID.to_be_bytes());
    m[28..30].copy_from_slice(&1u16.to_be_bytes());
    m[30..32].copy_from_slice(&seq.to_be_bytes());
    let secs = (ns / 1_000_000_000) as u64;
    let nanos = (ns % 1_000_000_000) as u32;
    m[34..40].copy_from_slice(&secs.to_be_bytes()[2..]);
    m[40..44].copy_from_slice(&nanos.to_be_bytes());
    m
}

/// A two-step PTP master that sends Sync and Follow_Up 8 times a second.
fn ptp_master(host: &str) {
    let sock = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap();
    let mut seq: u16 = 0;
    loop {
        let sent = master_ns(unix());
        let _ = sock.send_to(&ptp_message(0x0, true, seq, 0), (host, 319));
        let _ = sock.send_to(&ptp_message(0x8, false, seq, sent), (host, 320));
        seq = seq.wrapping_add(1);
        std::thread::sleep(Duration::from_millis(125));
    }
}

/// Sends a realtime stream like macOS system audio: an ALAC sine of
/// TONE_HZ (default 18000) in packets of 352 frames over UDP, and a timing
/// packet each second on the control port. The timing packet says which
/// frame plays now; the sender runs REALTIME_LATENCY_MS (default 1750)
/// ahead of it, as macOS does. Prints the Unix time at which frame 0 plays.
fn realtime(ctl: &mut Control, host: &str, secs: f64) {
    use alac_encoder::{AlacEncoder, FormatDescription};
    const RATE: f64 = 44_100.0;
    const FRAMES: u32 = 352;
    let key = [0x5au8; 32];
    let stream = ctl.plist(
        "SETUP",
        "rtsp://air2cast/1",
        &Value::from([(
            "streams",
            Value::from(vec![Value::from([
                ("type", Value::from(96u64)),
                ("ct", Value::from(2u64)),
                ("sr", Value::from(44_100u64)),
                ("spf", Value::from(u64::from(FRAMES))),
                ("shk", Value::from(&key[..])),
                ("audioFormat", Value::from(0x4_0000u64)),
                ("latencyMin", Value::from(11_025u64)),
                ("latencyMax", Value::from(88_200u64)),
            ])]),
        )]),
    );
    let reply = stream
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|s| s.first())
        .unwrap();
    let port = |key| reply.get(key).and_then(Value::as_u64).unwrap() as u16;
    let (data_port, control_port) = (port("dataPort"), port("controlPort"));
    ctl.call("RECORD", "rtsp://air2cast/1", "", Vec::new());

    let sock = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap();
    let aead = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).unwrap());
    let input = FormatDescription::pcm::<i16>(RATE, 2);
    let output = FormatDescription::alac(RATE, FRAMES, 2);
    let mut encoder = AlacEncoder::new(&output);
    let mut alac = vec![0u8; output.max_packet_size()];
    let tone: f64 = std::env::var("TONE_HZ").map_or(18_000.0, |s| s.parse().unwrap());
    let latency = std::env::var("REALTIME_LATENCY_MS")
        .map_or(1.75, |s| s.parse::<f64>().unwrap() / 1000.0);

    let ts0: u32 = 0xc18b_f27d;
    let start = Instant::now();
    let start_unix = unix();
    println!("play_unix {:.6}", start_unix + latency);
    let packets = (secs * RATE / f64::from(FRAMES)) as u32;
    let mut next_sync = start;
    for k in 0..packets {
        let due = start + Duration::from_secs_f64(f64::from(k * FRAMES) / RATE);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let now = Instant::now();
        if now >= next_sync {
            let sent = (now - start).as_secs_f64();
            let playing = ts0.wrapping_add(((sent - latency) * RATE) as i64 as u32);
            let sending = ts0.wrapping_add((sent * RATE) as u32);
            let mut sync = vec![0x90, 0xd7, 0x00, 0x06];
            sync.extend_from_slice(&playing.to_be_bytes());
            sync.extend_from_slice(&(master_ns(unix()) as u64).to_be_bytes());
            sync.extend_from_slice(&sending.to_be_bytes());
            sync.extend_from_slice(&PTP_CLOCK_ID.to_be_bytes());
            let _ = sock.send_to(&sync, (host, control_port));
            next_sync = now + Duration::from_secs(1);
        }
        let mut pcm = Vec::with_capacity(FRAMES as usize * 4);
        for i in 0..FRAMES {
            let t = f64::from(k * FRAMES + i) / RATE;
            let s =
                (0.3 * (2.0 * std::f64::consts::PI * tone * t).sin() * 32767.0) as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        let size = encoder.encode(&input, &pcm, &mut alac);
        let seq = (0x3ffc + k) & 0xffff;
        let ts = ts0.wrapping_add(k * FRAMES);
        let mut header = vec![0x80, 0x60];
        header.extend_from_slice(&(seq as u16).to_be_bytes());
        header.extend_from_slice(&ts.to_be_bytes());
        header.extend_from_slice(&0u32.to_be_bytes());
        let nonce8 = u64::from(k).to_le_bytes();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&nonce8);
        let mut body = alac[..size].to_vec();
        aead.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(&header[4..12]),
            &mut body,
        )
        .unwrap();
        let mut out = header;
        out.extend_from_slice(&body);
        out.extend_from_slice(&nonce8);
        let _ = sock.send_to(&out, (host, data_port));
    }
}

fn adts_frames(data: &[u8]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut i = 0;
    while i + 7 <= data.len() {
        let header = if data[i + 1] & 1 == 1 { 7 } else { 9 };
        let len = (usize::from(data[i + 3] & 3) << 11)
            | (usize::from(data[i + 4]) << 3)
            | usize::from(data[i + 5] >> 5);
        frames.push(data[i + header..i + len].to_vec());
        i += len;
    }
    frames
}

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: aptest <host:port> <file.aac> <sample-rate> <seconds>";
    let addr = args.next().expect(usage);
    let file = args.next().expect(usage);
    let rate: u32 = args.next().expect(usage).parse().unwrap();
    let secs: f64 = args.next().expect(usage).parse().unwrap();
    let frames = adts_frames(&std::fs::read(file).unwrap());
    let looped = std::env::var_os("LOOP").is_some();
    let wanted = (secs * f64::from(rate) / 1024.0) as usize;
    let frame_count = if looped {
        wanted
    } else {
        wanted.min(frames.len())
    };
    // air2cast plays only at a PTP time, so the PTP master always runs.
    let ptp_lead: Option<f64> = Some(
        std::env::var("PTP_LEAD_MS")
            .map_or(1.0, |ms| ms.parse::<f64>().unwrap() / 1000.0),
    );
    let host = addr.rsplit_once(':').unwrap().0.to_owned();
    std::thread::spawn(move || ptp_master(&host));

    let t = Instant::now();
    let sock = TcpStream::connect(&addr).unwrap();
    sock.set_nodelay(true).unwrap();
    let mut ctl = Control {
        sock,
        cipher: None,
        cseq: 0,
        buf: Vec::new(),
        plain: Vec::new(),
    };
    let info = ctl.call("GET", "/info", "", Vec::new());
    let info = plist::from_bytes(&info.body).unwrap();
    println!(
        "info: {:?} in {:?}",
        info.get("name").and_then(Value::as_str),
        t.elapsed()
    );

    let mut pairing = TransientClient::new();
    let m2 = ctl.call(
        "POST",
        "/pair-setup",
        "application/octet-stream",
        pairing.m1(),
    );
    let m3 = pairing.m3(&m2.body).unwrap();
    let m4 = ctl.call("POST", "/pair-setup", "application/octet-stream", m3);
    let secret = pairing.finish(&m4.body).unwrap().to_vec();
    ctl.cipher = Some(ChannelCipher::controller(Channel::Control, &secret));
    println!("paired in {:?}", t.elapsed());

    let session = ctl.plist(
        "SETUP",
        "rtsp://air2cast/1",
        &Value::from([
            ("timingProtocol", Value::from("PTP")),
            ("name", Value::from("aptest")),
            ("deviceID", Value::from("AA:BB:CC:00:00:01")),
            (
                "groupUUID",
                Value::from("00000000-0000-4000-8000-00000000aaaa"),
            ),
        ]),
    );
    let event_port = session.get("eventPort").and_then(Value::as_u64).unwrap();
    let host = addr.rsplit_once(':').unwrap().0.to_owned();
    let events = TcpStream::connect((host.as_str(), event_port as u16)).unwrap();
    let event_secret = secret.clone();
    std::thread::spawn(move || print_events(events, &event_secret));

    if std::env::var_os("REALTIME").is_some() {
        realtime(&mut ctl, &host, secs);
        ctl.plist("TEARDOWN", "rtsp://air2cast/1", &Value::Dict(Vec::new()));
        println!("done");
        return;
    }

    let key = [0x3cu8; 32];
    let stream = ctl.plist(
        "SETUP",
        "rtsp://air2cast/1",
        &Value::from([(
            "streams",
            Value::from(vec![Value::from([
                ("type", Value::from(103u64)),
                ("ct", Value::from(4u64)),
                ("sr", Value::from(u64::from(rate))),
                ("spf", Value::from(1024u64)),
                ("shk", Value::from(&key[..])),
                ("audioFormat", Value::from(0x40_0000u64)),
            ])]),
        )]),
    );
    let data_port = stream
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|s| s.first())
        .and_then(|s| s.get("dataPort"))
        .and_then(Value::as_u64)
        .unwrap();
    println!("set up in {:?}", t.elapsed());
    ctl.call("RECORD", "rtsp://air2cast/1", "", Vec::new());

    let mut data = TcpStream::connect((host.as_str(), data_port as u16)).unwrap();
    data.set_nodelay(true).unwrap();
    let aead = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).unwrap());
    let packet = |seq: u32, ts: u32, frame: &[u8]| {
        let mut header = Vec::with_capacity(12);
        header.extend_from_slice(&(0x8000_0000 | seq).to_be_bytes());
        header.extend_from_slice(&ts.to_be_bytes());
        let ssrc: u32 = if rate == 48000 {
            0x1700_0000
        } else {
            0x1600_0000
        };
        header.extend_from_slice(&ssrc.to_be_bytes());
        let nonce8 = u64::from(seq).to_le_bytes();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&nonce8);
        let mut body = frame.to_vec();
        aead.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(&header[4..12]),
            &mut body,
        )
        .unwrap();
        let len = (2 + 12 + body.len() + 8) as u16;
        let mut out = len.to_be_bytes().to_vec();
        out.extend_from_slice(&header);
        out.extend_from_slice(&body);
        out.extend_from_slice(&nonce8);
        out
    };

    let frame_duration = 1024.0 / f64::from(rate);
    // How far ahead of real time to send. Music on macOS sends minutes ahead.
    let ahead: f64 = std::env::var("AHEAD_S")
        .map(|s| s.parse().unwrap())
        .unwrap_or(2.0);
    let env = |name: &str| std::env::var(name).ok().map(|s| s.parse::<f64>().unwrap());
    let mut pause_after = env("PAUSE_AT");
    let resume_after = env("RESUME_AFTER_S");
    // Music starts a new RTP timeline when it switches tracks.
    let ts_jump = env("RESUME_TS_JUMP").map_or(0, |j| j as u32);
    let stop_after = env("STOP_AFTER_S").unwrap_or(secs + 1.0);

    // Frame `pos` of the file goes out with sequence number `seq` and
    // timestamp `ts_base + pos * 1024`.
    let mut seq = 0u32;
    let mut ts_base = 0u32;
    let mut pos = 0usize;
    let mut buffered = 0usize;
    let mut stream_start = 0usize;
    loop {
        while buffered < frame_count
            && ((buffered - stream_start) as f64) * frame_duration < ahead
        {
            let ts = ts_base.wrapping_add(buffered as u32 * 1024);
            let frame = &frames[buffered % frames.len()];
            data.write_all(&packet(seq, ts, frame)).unwrap();
            seq += 1;
            buffered += 1;
        }

        // With PTP_LEAD_MS, frame `pos` is due that long after the play
        // command, on the clock of our own PTP master.
        let rtp_time = u64::from(ts_base.wrapping_add(pos as u32 * 1024));
        let (play_unix, play, anchor) = match ptp_lead {
            Some(lead) => {
                let due = unix() + lead;
                let ns = master_ns(due);
                let secs = (ns / 1_000_000_000) as u64;
                let frac = (((ns % 1_000_000_000) as u128) << 64) / 1_000_000_000;
                let anchor = Value::from([
                    ("rate", Value::from(1u64)),
                    ("rtpTime", Value::from(rtp_time)),
                    ("networkTimeSecs", Value::from(secs)),
                    ("networkTimeFrac", Value::from(frac as u64)),
                    ("networkTimeTimelineID", Value::from(PTP_CLOCK_ID)),
                ]);
                (due, Instant::now() + Duration::from_secs_f64(lead), anchor)
            }
            None => (
                unix(),
                Instant::now(),
                Value::from([
                    ("rate", Value::from(1u64)),
                    ("rtpTime", Value::from(rtp_time)),
                ]),
            ),
        };
        ctl.plist("SETRATEANCHORTIME", "rtsp://air2cast/1", &anchor);
        println!("play_unix {play_unix:.6}");

        let at =
            |i: usize| play + Duration::from_secs_f64((i - pos) as f64 * frame_duration);
        let pause_at = pause_after.map(|p| play + Duration::from_secs_f64(p));
        let end = play + Duration::from_secs_f64(stop_after);
        let mut paused = false;
        while Instant::now() < end {
            let next = if buffered < frame_count {
                (at(buffered) - Duration::from_secs_f64(ahead)).min(end)
            } else {
                end
            };
            let next = pause_at.map_or(next, |p| next.min(p));
            if let Some(wait) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            if pause_at.is_some_and(|p| Instant::now() >= p) {
                println!("pause_unix {:.6}", unix());
                ctl.plist(
                    "SETRATEANCHORTIME",
                    "rtsp://air2cast/1",
                    &Value::from([("rate", Value::from(0u64))]),
                );
                let played = play.elapsed().as_secs_f64() / frame_duration;
                pos += played as usize;
                paused = true;
                break;
            }
            if buffered < frame_count && Instant::now() < end {
                let ts = ts_base.wrapping_add(buffered as u32 * 1024);
                let frame = &frames[buffered % frames.len()];
                data.write_all(&packet(seq, ts, frame)).unwrap();
                seq += 1;
                buffered += 1;
            }
        }
        let Some(resume_after) = resume_after.filter(|_| paused) else {
            break;
        };
        std::thread::sleep(Duration::from_secs_f64(resume_after));
        // Like Music: flush all that was sent, then send again from the
        // pause position with new sequence numbers.
        ctl.plist(
            "FLUSHBUFFERED",
            "rtsp://air2cast/1",
            &Value::from([
                ("flushUntilSeq", Value::from(u64::from(seq))),
                (
                    "flushUntilTS",
                    Value::from(u64::from(ts_base.wrapping_add(buffered as u32 * 1024))),
                ),
            ]),
        );
        ts_base = ts_base.wrapping_add(ts_jump);
        buffered = pos;
        stream_start = pos;
        pause_after = None;
    }
    ctl.plist("TEARDOWN", "rtsp://air2cast/1", &Value::Dict(Vec::new()));
    println!("done");
}
