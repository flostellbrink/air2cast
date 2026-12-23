//! The AirPlay 2 RTSP server: pairing, SETUP of buffered audio streams, play
//! and pause anchors, flush, and volume.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::audio::{BufferedFramer, Decryptor, Encoding, Packet};
use super::events::Events;
use super::fairplay;
use super::pairing::{
    Channel, ChannelCipher, Controllers, PairSetup, PairVerify, Rejection,
};
use super::ptp::{self, Clock};
use super::receiver::{Receiver, SOURCE_VERSION};
use crate::player::{Anchor, Flush, Format, Player};
use crate::plist::{self, Value};
use crate::rtsp::{self, Request, Response};
use crate::transcode::Transcoder;

const PLIST: &str = "application/x-apple-binary-plist";
const OCTETS: &str = "application/octet-stream";
const BUFFER_SIZE: u64 = 8 << 20;
const PAIRING_PIN: &str = "3939";
/// `audioFormat` bits for 48 kHz buffered formats: AAC-LC and ALAC.
const AUDIO_FORMAT_48K: u64 = 0x80_0000 | 0x20_0000;

pub struct Server {
    receiver: Arc<Receiver>,
    player: Player,
    events: Events,
    clock: Option<Clock>,
    next_connection: AtomicU64,
    /// The connection of the sender that streams, by connection number.
    active: Mutex<Option<(u64, TcpStream)>>,
}

/// AirPlay volume (-30 dB to 0 dB, -144 for mute) to Cast volume.
pub fn cast_level(db: f64) -> Option<f64> {
    if db <= -144.0 {
        return None;
    }
    Some(((db + 30.0) / 30.0).clamp(0.0, 1.0))
}

/// Cast volume to AirPlay volume, the inverse of [`cast_level`].
pub fn airplay_db(level: f64, muted: bool) -> f64 {
    if muted {
        -144.0
    } else {
        level.clamp(0.0, 1.0) * 30.0 - 30.0
    }
}

impl Server {
    /// `clock` is the PTP follower. Without it, playback starts a fixed time
    /// after the play command.
    pub fn new(receiver: Arc<Receiver>, player: Player, clock: Option<Clock>) -> Self {
        Self {
            receiver,
            player,
            events: Events::new(),
            clock,
            next_connection: AtomicU64::new(0),
            active: Mutex::new(None),
        }
    }

    /// Closes the connection of the sender that streams, for example when
    /// another Cast app takes the device. The sender then shows the speaker
    /// as stopped.
    pub fn release_sender(&self) {
        if let Some((_, sock)) = self.active.lock().unwrap().take() {
            let _ = sock.shutdown(Shutdown::Both);
        }
    }

    /// Makes `conn` the sender that streams. The previous sender's
    /// connection is closed, so that sender shows the speaker as stopped.
    fn take_over(&self, conn: &Connection) {
        let mut active = self.active.lock().unwrap();
        if let Some((id, sock)) = active.take()
            && id != conn.id
        {
            log::info(&format!("{} replaces the previous sender", conn.peer));
            let _ = sock.shutdown(Shutdown::Both);
        }
        *active = conn.sock.try_clone().ok().map(|s| (conn.id, s));
    }

    /// The event channel to the active sender.
    pub fn events(&self) -> &Events {
        &self.events
    }

    /// Accepts RTSP connections until the listener fails.
    pub fn serve(self: Arc<Self>, listener: TcpListener) -> io::Result<()> {
        let server = self;
        loop {
            let (sock, peer) = listener.accept()?;
            let server = server.clone();
            std::thread::Builder::new()
                .name(format!("rtsp {peer}"))
                .spawn(move || {
                    if let Err(e) = server.connection(sock) {
                        log::debug(&format!("rtsp {peer}: {e}"));
                    }
                })?;
        }
    }

    fn connection(&self, mut sock: TcpStream) -> io::Result<()> {
        sock.set_nodelay(true)?;
        let peer = sock.peer_addr()?;
        log::info(&format!("connection from {peer}"));
        let id = self.next_connection.fetch_add(1, Ordering::Relaxed);
        let result = self.serve_connection(&mut sock, id);
        if let Err(e) = &result {
            log::info(&format!("{peer} connection ended with an error: {e}"));
        }
        let mut active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|(a, _)| *a == id) {
            *active = None;
        }
        result
    }

    fn serve_connection(&self, sock: &mut TcpStream, id: u64) -> io::Result<()> {
        let peer = sock.peer_addr()?;
        let local_ip = sock.local_addr()?.ip().to_string();
        let mut conn = Connection {
            id,
            sock: sock.try_clone()?,
            setup: PairSetup::new(PAIRING_PIN),
            verify: PairVerify::new(),
            controllers: Controllers::new(),
            cipher: None,
            next_secret: None,
            secret: None,
            peer: peer.to_string(),
            local_ip,
        };
        let mut raw = Vec::new();
        let mut plain = Vec::new();
        let mut chunk = vec![0u8; 16384];
        loop {
            let n = sock.read(&mut chunk)?;
            if n == 0 {
                log::info(&format!("{peer} closed the connection"));
                return Ok(());
            }
            raw.extend_from_slice(&chunk[..n]);
            match &mut conn.cipher {
                Some(cipher) => {
                    while let Some(pt) = cipher.decrypt(&mut raw).map_err(|e| {
                        io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}"))
                    })? {
                        plain.extend_from_slice(&pt);
                    }
                }
                None => plain.append(&mut raw),
            }
            while let Some((req, used)) = rtsp::parse_request(&plain)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            {
                plain.drain(..used);
                let mut resp = self.respond(&mut conn, &req);
                resp.headers
                    .set("Server", format!("AirTunes/{SOURCE_VERSION}"));
                let bytes = resp.to_bytes();
                let bytes = match &mut conn.cipher {
                    Some(cipher) => cipher.encrypt(&bytes),
                    None => bytes,
                };
                sock.write_all(&bytes)?;
                if let Some(secret) = conn.next_secret.take() {
                    conn.cipher =
                        Some(ChannelCipher::receiver(Channel::Control, &secret));
                    conn.secret = Some(secret);
                }
            }
        }
    }

    fn respond(&self, conn: &mut Connection, req: &Request) -> Response {
        log::debug(&format!("{} {} {}", conn.peer, req.method, req.uri));
        let ok = || Response::for_request(req, 200);
        match (req.method.as_str(), req.uri.as_str()) {
            ("GET", "/info") => {
                let db = self
                    .player
                    .device()
                    .volume()
                    .map_or(-15.0, |v| airplay_db(v.level, v.muted));
                ok().with_body(
                    PLIST,
                    plist::to_bytes(&self.receiver.info(&conn.peer, db)),
                )
            }
            ("POST", "/pair-setup") => {
                let result = conn.setup.handle(
                    &req.body,
                    &self.receiver.identity,
                    &mut conn.controllers,
                );
                let secret = conn.setup.session_secret().map(<[u8]>::to_vec);
                conn.pairing_reply(req, result, secret)
            }
            ("POST", "/pair-verify") => {
                let result = conn.verify.handle(&req.body, &self.receiver.identity, None);
                let secret = conn.verify.shared_secret().map(<[u8]>::to_vec);
                conn.pairing_reply(req, result, secret)
            }
            ("SETUP", _) => match self.setup(conn, req) {
                Ok(reply) => {
                    log::debug(&format!("SETUP reply {reply:?}"));
                    ok().with_body(PLIST, plist::to_bytes(&reply))
                }
                Err(e) => {
                    log::info(&format!("SETUP failed: {e}"));
                    Response::for_request(req, 500)
                }
            },
            ("SETRATEANCHORTIME", _) => {
                let body =
                    plist::from_bytes(&req.body).unwrap_or(Value::Dict(Vec::new()));
                let rate = body.get("rate").and_then(Value::as_u64).unwrap_or(0);
                if rate & 1 == 1 {
                    let rtp = body.get("rtpTime").and_then(Value::as_u64).unwrap_or(0);
                    let now = Instant::now();
                    // Without the sender's clock there is no correct play
                    // time, so nothing plays.
                    let Some(at) = self.anchor_time(&body) else {
                        log::info("play without a PTP time from the sender: not played");
                        return ok();
                    };
                    self.player.set_anchor(Some(Anchor {
                        rtp: rtp as u32,
                        at,
                    }));
                    let lead = at
                        .checked_duration_since(now)
                        .map_or_else(|| format!("-{:?}", now - at), |d| format!("{d:?}"));
                    log::info(&format!("play, anchor {lead} from now"));
                } else {
                    self.player.set_anchor(None);
                    log::info("pause");
                }
                ok()
            }
            ("FLUSHBUFFERED", _) => {
                let body =
                    plist::from_bytes(&req.body).unwrap_or(Value::Dict(Vec::new()));
                log::debug(&format!("flush {body:?}"));
                let seq = |key| body.get(key).and_then(Value::as_u64).map(|s| s as u32);
                let flush = seq("flushUntilSeq").map(|until| Flush {
                    from: seq("flushFromSeq"),
                    until,
                });
                self.player.flush(flush);
                ok()
            }
            ("SET_PARAMETER", _) => {
                let text = String::from_utf8_lossy(&req.body);
                if let Some(db) = text
                    .strip_prefix("volume:")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                {
                    self.set_volume(db);
                }
                ok()
            }
            ("GET_PARAMETER", _) => {
                let db = self
                    .player
                    .device()
                    .volume()
                    .map_or(-15.0, |v| airplay_db(v.level, v.muted));
                ok().with_body(
                    "text/parameters",
                    format!("volume: {db:.6}\r\n").into_bytes(),
                )
            }
            ("TEARDOWN", _) => {
                let body =
                    plist::from_bytes(&req.body).unwrap_or(Value::Dict(Vec::new()));
                if body.get("streams").is_some() {
                    self.player.set_anchor(None);
                    self.player.flush(None);
                } else {
                    self.player.stop();
                }
                ok()
            }
            ("POST", "/fp-setup") => match fairplay::setup_reply(&req.body) {
                Some(reply) => ok().with_body(OCTETS, reply),
                None => Response::for_request(req, 400),
            },
            _ => ok(),
        }
    }

    /// The local time of the anchor's network time, if the PTP clock knows
    /// the sender's clock.
    fn anchor_time(&self, body: &Value) -> Option<Instant> {
        let clock = self.clock.as_ref()?;
        let secs = body.get("networkTimeSecs").and_then(Value::as_u64)?;
        let frac = body
            .get("networkTimeFrac")
            .and_then(Value::as_u64_bits)
            .unwrap_or(0);
        let timeline = body
            .get("networkTimeTimelineID")
            .and_then(Value::as_u64_bits);
        let at = clock.to_local(timeline, ptp::network_time_ns(secs, frac));
        log::debug(&format!(
            "anchor rtp {:?} at network time {secs}.{frac:016x} on timeline {timeline:?}; PTP {}",
            body.get("rtpTime").and_then(Value::as_u64),
            clock.describe()
        ));
        if at.is_none() {
            log::info(&format!(
                "no PTP time for timeline {timeline:?}, status {:?}",
                clock.status()
            ));
        }
        at
    }

    fn set_volume(&self, db: f64) {
        let device = self.player.device();
        if let Some(level) = cast_level(db) {
            self.events.sender_volume(level);
        }
        let result = match cast_level(db) {
            None => device.set_muted(true),
            Some(level) => {
                if device.volume().is_some_and(|v| v.muted) {
                    let _ = device.set_muted(false);
                }
                device.set_volume(level)
            }
        };
        if let Err(e) = result {
            log::info(&format!("volume change failed: {e}"));
        }
    }

    fn setup(&self, conn: &mut Connection, req: &Request) -> io::Result<Value> {
        let body = plist::from_bytes(&req.body)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let Some(streams) = body.get("streams").and_then(Value::as_array) else {
            log::info(&format!(
                "session from {:?} ({:?}), timing {:?}",
                body.get("name").and_then(Value::as_str),
                body.get("model").and_then(Value::as_str),
                body.get("timingProtocol").and_then(Value::as_str),
            ));
            let listener = TcpListener::bind(("0.0.0.0", 0))?;
            let event_port = listener.local_addr()?.port();
            let events = self.events.clone();
            let secret = conn.secret.clone();
            std::thread::Builder::new()
                .name("events".into())
                .spawn(move || {
                    let Ok((sock, _)) = listener.accept() else {
                        return;
                    };
                    match secret {
                        Some(secret) => {
                            if let Err(e) = events.attach(sock, &secret) {
                                log::info(&format!("event channel failed: {e}"));
                            }
                        }
                        None => drain(sock),
                    }
                })?;
            return Ok(Value::from([
                ("eventPort", Value::from(u64::from(event_port))),
                ("timingPort", Value::from(0u64)),
                (
                    "timingPeerInfo",
                    Value::from([
                        (
                            "Addresses",
                            Value::from(vec![Value::from(conn.local_ip.as_str())]),
                        ),
                        ("ID", Value::from(conn.local_ip.as_str())),
                    ]),
                ),
            ]));
        };
        self.take_over(conn);
        let mut replies = Vec::new();
        for stream in streams {
            let kind = stream.get("type").and_then(Value::as_u64).unwrap_or(0);
            let field = |key| stream.get(key).and_then(Value::as_u64);
            log::info(&format!(
                "stream type {kind} ct {:?} sr {:?} spf {:?} audioFormat {:?} \
                 latency {:?}..{:?}",
                field("ct"),
                field("sr"),
                field("spf"),
                field("audioFormat").map(|f| format!("{f:#x}")),
                field("latencyMin"),
                field("latencyMax"),
            ));
            let control = UdpSocket::bind(("0.0.0.0", 0))?;
            let control_port = control.local_addr()?.port();
            let key = || -> io::Result<[u8; 32]> {
                stream
                    .get("shk")
                    .and_then(Value::as_bytes)
                    .and_then(|k| k.try_into().ok())
                    .ok_or_else(|| io::Error::other("SETUP has no stream key"))
            };
            let data_port = match kind {
                96 => {
                    let key = key()?;
                    // The new stream first drops the frames of the old one,
                    // so none of them goes into the new Cast session.
                    let stream = self.player.new_stream();
                    self.player.start(Format::opus())?;
                    self.realtime_stream(key, stream, control)?
                }
                103 => {
                    std::thread::spawn(move || drain_udp(control));
                    let key = key()?;
                    // macOS 27 sends no "sr", only the audioFormat bit.
                    let rate = stream
                        .get("sr")
                        .and_then(Value::as_u64)
                        .or_else(|| match field("audioFormat") {
                            Some(f) if f & AUDIO_FORMAT_48K != 0 => Some(48000),
                            _ => None,
                        })
                        .unwrap_or(44100);
                    let stream = self.player.new_stream();
                    self.player.start(Format::aac(rate as u32))?;
                    self.buffered_stream(key, stream)?
                }
                _ => {
                    std::thread::spawn(move || drain_udp(control));
                    log::info(&format!(
                        "stream type {kind} is not supported yet: {stream:?}"
                    ));
                    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
                    let port = sock.local_addr()?.port();
                    std::thread::spawn(move || drain_udp(sock));
                    port
                }
            };
            replies.push(Value::from([
                ("type", Value::from(kind)),
                ("dataPort", Value::from(u64::from(data_port))),
                ("controlPort", Value::from(u64::from(control_port))),
                ("audioBufferSize", Value::from(BUFFER_SIZE)),
            ]));
        }
        Ok(Value::from([("streams", Value::Array(replies))]))
    }

    /// Receives a realtime stream: ALAC over UDP, with timing packets on
    /// `control`. Each packet is transcoded to Opus and queued.
    fn realtime_stream(
        &self,
        key: [u8; 32],
        stream: u64,
        control: UdpSocket,
    ) -> io::Result<u16> {
        let data = UdpSocket::bind(("0.0.0.0", 0))?;
        let port = data.local_addr()?.port();
        let state = Arc::new(Mutex::new(Realtime::new(
            self.player.clone(),
            stream,
            Transcoder::airplay(REALTIME_BITRATE).map_err(io::Error::other)?,
        )));
        let timing = Arc::clone(&state);
        let clock = self.clock.clone();
        std::thread::Builder::new()
            .name("realtime-control".into())
            .spawn(move || {
                let mut buf = [0u8; 2048];
                while let Ok(n) = control.recv(&mut buf) {
                    if let Some(sync) = parse_sync(&buf[..n])
                        && let Some(at) = clock.as_ref().and_then(|c| {
                            c.to_local(Some(sync.clock_id), sync.network_ns)
                        })
                    {
                        timing.lock().unwrap().set_anchor(sync.rtp, at);
                    }
                }
            })?;
        std::thread::Builder::new()
            .name("realtime-audio".into())
            .spawn(move || {
                let decryptor = Decryptor::new(&key);
                let mut buf = [0u8; 2048];
                while let Ok(n) = data.recv(&mut buf) {
                    match decryptor.decrypt_realtime(&buf[..n]) {
                        Ok(packet) => state.lock().unwrap().push(&packet),
                        Err(_) => log::debug("realtime packet failed to decrypt"),
                    }
                }
            })?;
        Ok(port)
    }

    /// Listens for the buffered audio connection and queues its frames.
    fn buffered_stream(&self, key: [u8; 32], stream: u64) -> io::Result<u16> {
        let listener = TcpListener::bind(("0.0.0.0", 0))?;
        let port = listener.local_addr()?.port();
        let player = self.player.clone();
        std::thread::Builder::new()
            .name("buffered-audio".into())
            .spawn(move || {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let decryptor = Decryptor::new(&key);
                let mut framer = BufferedFramer::default();
                let mut chunk = vec![0u8; 65536];
                let mut encoding = None;
                let mut dump = std::env::var_os("AIR2CAST_DUMP_AAC")
                    .and_then(|path| std::fs::File::create(path).ok());
                while let Ok(n) = sock.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    framer.push(&chunk[..n]);
                    while let Some(packet) = framer.next_packet() {
                        let Ok(packet) = decryptor.decrypt_buffered(&packet) else {
                            log::debug("buffered packet failed to decrypt");
                            continue;
                        };
                        let this = Encoding::from_ssrc(packet.ssrc);
                        if encoding != Some(this) {
                            log::info(&format!(
                                "buffered audio encoding {this:?}, first frame rtp {}",
                                packet.timestamp
                            ));
                            encoding = Some(this);
                            if let Some(rate) = this.sample_rate()
                                && let Err(e) = player.start(Format::aac(rate))
                            {
                                log::info(&format!("cannot switch to {rate} Hz: {e}"));
                            }
                        }
                        match this {
                            Encoding::Aac44100Stereo | Encoding::Aac48000Stereo => {
                                if let Some(dump) = dump.as_mut() {
                                    dump_adts(dump, this, &packet.payload);
                                    log::debug(&format!(
                                        "frame seq {} ts {} {} bytes",
                                        packet.seq,
                                        packet.timestamp,
                                        packet.payload.len()
                                    ));
                                }
                                player.push(
                                    stream,
                                    packet.seq,
                                    packet.timestamp,
                                    packet.payload,
                                );
                            }
                            other => {
                                let head: String = packet.payload[..packet.payload.len().min(16)]
                                    .iter()
                                    .map(|b| format!("{b:02x}"))
                                    .collect();
                                log::debug(&format!(
                                    "dropped {other:?} packet seq {} ts {} {} bytes {head}",
                                    packet.seq,
                                    packet.timestamp,
                                    packet.payload.len()
                                ));
                            }
                        }
                    }
                }
            })?;
        Ok(port)
    }
}

struct Connection {
    id: u64,
    sock: TcpStream,
    setup: PairSetup,
    verify: PairVerify,
    controllers: Controllers,
    cipher: Option<ChannelCipher>,
    next_secret: Option<Vec<u8>>,
    secret: Option<Vec<u8>>,
    peer: String,
    local_ip: String,
}

impl Connection {
    fn pairing_reply(
        &mut self,
        req: &Request,
        result: Result<Vec<u8>, Rejection>,
        secret: Option<Vec<u8>>,
    ) -> Response {
        match result {
            Ok(body) => {
                if secret.is_some() {
                    log::info(&format!("{} paired", self.peer));
                }
                self.next_secret = secret;
                Response::for_request(req, 200).with_body(OCTETS, body)
            }
            Err(r) => {
                log::info(&format!("{} pairing rejected: {:?}", self.peer, r.error));
                let hex: String = req.body.iter().map(|b| format!("{b:02x}")).collect();
                log::debug(&format!(
                    "{} {} body {hex} headers {:?}",
                    req.method,
                    req.uri,
                    req.headers.iter().collect::<Vec<_>>()
                ));
                Response::for_request(req, 200).with_body(OCTETS, r.response)
            }
        }
    }
}

const REALTIME_BITRATE: i32 = 256_000;
const REALTIME_RATE: i64 = 44_100;
/// The longest gap in a realtime stream that silence fills. A longer one
/// starts the timeline again.
const MAX_REALTIME_GAP: i64 = 2 * REALTIME_RATE;
/// A new anchor that moves the play time by less than this is the same
/// timeline seen through a noisy clock, and is ignored: every change moves
/// the frame timestamps, which the device does not tolerate.
const ANCHOR_TOLERANCE: Duration = Duration::from_millis(5);

/// A realtime timing packet: RTP time `rtp` plays at sender clock time
/// `network_ns`.
struct Sync {
    rtp: u32,
    network_ns: i128,
    clock_id: u64,
}

/// Parses a timing packet (type 0x57, 28 bytes). It holds the RTP time that
/// plays at the given PTP time, the PTP time in nanoseconds, the RTP time
/// that the sender sends at that moment, and the PTP clock ID.
fn parse_sync(buf: &[u8]) -> Option<Sync> {
    if buf.len() < 28 || buf[1] & 0x7f != 0x57 {
        return None;
    }
    let be32 = |i: usize| u32::from_be_bytes(buf[i..i + 4].try_into().unwrap());
    let be64 = |i: usize| u64::from_be_bytes(buf[i..i + 8].try_into().unwrap());
    Some(Sync {
        rtp: be32(4),
        network_ns: i128::from(be64(8)),
        clock_id: be64(20),
    })
}

/// Turns a realtime ALAC stream into timed Opus frames. The Opus timeline
/// starts at the first ALAC packet: ALAC time `base` is Opus time 0, after
/// the resampler delay.
struct Realtime {
    player: Player,
    stream: u64,
    transcoder: Transcoder,
    base: Option<u32>,
    next: u32,
    frames_out: u64,
    /// The latest timing packet, in ALAC time.
    sync: Option<(u32, Instant)>,
    applied: Option<Anchor>,
    opus: Vec<Vec<u8>>,
}

impl Realtime {
    fn new(player: Player, stream: u64, transcoder: Transcoder) -> Self {
        Self {
            player,
            stream,
            transcoder,
            base: None,
            next: 0,
            frames_out: 0,
            sync: None,
            applied: None,
            opus: Vec::new(),
        }
    }

    /// The Opus time of ALAC time `rtp`.
    fn opus_time(&self, base: u32, rtp: u32) -> u32 {
        let alac = i64::from(rtp.wrapping_sub(base) as i32);
        let delay = self.transcoder.output_delay() as i64;
        (alac * i64::from(crate::transcode::OPUS_RATE) / REALTIME_RATE + delay) as u32
    }

    fn set_anchor(&mut self, rtp: u32, at: Instant) {
        self.sync = Some((rtp, at));
        self.apply_anchor();
    }

    fn apply_anchor(&mut self) {
        let (Some(base), Some((rtp, at))) = (self.base, self.sync) else {
            return;
        };
        let anchor = Anchor {
            rtp: self.opus_time(base, rtp),
            at,
        };
        let same = self.applied.is_some_and(|old| {
            let offset = anchor.rtp.wrapping_sub(old.rtp) as i32;
            let expected = old.at
                + Duration::from_secs_f64(
                    f64::from(offset.max(0)) / f64::from(crate::transcode::OPUS_RATE),
                );
            let diff = if expected > at {
                expected - at
            } else {
                at - expected
            };
            offset >= 0 && diff < ANCHOR_TOLERANCE
        });
        if !same {
            self.applied = Some(anchor);
            self.player.set_anchor(Some(anchor));
        }
    }

    fn push(&mut self, packet: &Packet) {
        if self.base.is_some() {
            let gap = i64::from(packet.timestamp.wrapping_sub(self.next) as i32);
            if gap < 0 {
                return;
            }
            if gap > MAX_REALTIME_GAP {
                log::info(&format!("realtime gap of {gap} samples, starting again"));
                self.base = None;
                self.applied = None;
                return self.push(packet);
            }
            if gap > 0 {
                let _ = self.transcoder.push_silence(gap as usize, &mut self.opus);
            }
        } else {
            self.base = Some(packet.timestamp);
            self.frames_out = 0;
            self.apply_anchor();
        }
        if let Err(e) = self.transcoder.push(&packet.payload, &mut self.opus) {
            log::debug(&format!("realtime packet failed to decode: {e}"));
        }
        self.next = packet.timestamp.wrapping_add(REALTIME_FRAMES);
        for frame in self.opus.drain(..) {
            let rtp = (self.frames_out * crate::transcode::OPUS_FRAME as u64) as u32;
            let seq = (self.frames_out & 0x7f_ffff) as u32;
            self.player.push(self.stream, seq, rtp, frame);
            self.frames_out += 1;
        }
    }
}

/// Frames in one realtime ALAC packet.
const REALTIME_FRAMES: u32 = 352;

/// Writes one AAC-LC frame with an ADTS header, for offline checks.
fn dump_adts(out: &mut std::fs::File, encoding: Encoding, frame: &[u8]) {
    let rate_index: u8 = if encoding.sample_rate() == Some(48000) {
        3
    } else {
        4
    };
    let len = frame.len() + 7;
    let header = [
        0xff,
        0xf1,
        (1 << 6) | (rate_index << 2),
        (2 << 6) | ((len >> 11) as u8 & 3),
        (len >> 3) as u8,
        ((len as u8 & 7) << 5) | 0x1f,
        0xfc,
    ];
    let _ = out.write_all(&header);
    let _ = out.write_all(frame);
}

fn drain(mut sock: TcpStream) {
    let mut buf = [0u8; 4096];
    while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
}

fn drain_udp(sock: UdpSocket) {
    let mut buf = [0u8; 2048];
    let port = sock.local_addr().map_or(0, |a| a.port());
    let mut count = 0u64;
    while let Ok(n) = sock.recv(&mut buf) {
        count += 1;
        if count <= 20 || count.is_power_of_two() {
            let head: String = buf[..n.min(40)]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            log::debug(&format!("udp {port} packet {count}: {n} bytes {head}"));
        }
    }
}

mod log {
    use std::time::{SystemTime, UNIX_EPOCH};

    fn stamp() -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format!("{}.{:03}", now.as_secs(), now.subsec_millis())
    }

    pub fn info(msg: &str) {
        eprintln!("{} {msg}", stamp());
    }

    pub fn debug(msg: &str) {
        if std::env::var_os("AIR2CAST_DEBUG").is_some() {
            eprintln!("{} {msg}", stamp());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_mapping_round_trips() {
        assert_eq!(cast_level(-144.0), None);
        assert_eq!(cast_level(0.0), Some(1.0));
        assert_eq!(cast_level(-30.0), Some(0.0));
        assert_eq!(cast_level(-50.0), Some(0.0));
        for db in [-30.0, -22.5, -15.0, -3.0, 0.0] {
            let level = cast_level(db).unwrap();
            assert!((airplay_db(level, false) - db).abs() < 1e-9);
        }
        assert_eq!(airplay_db(0.5, true), -144.0);
    }
}
