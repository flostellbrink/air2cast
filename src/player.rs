//! Plays timed AAC frames from AirPlay on a Cast device through Cast
//! Streaming.
//!
//! Timing: each frame has a local play time. Its Cast RTP timestamp encodes
//! that time. The device maps the RTP timestamp of a sender report to the
//! arrival time of the report and plays a frame its target delay later, so
//! the sender reports carry the RTP time of "now plus the device latency".
//! Then a frame plays at its play time, if it arrives early enough.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, UdpSocket};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cast::device::{App, Device};
use crate::cast::streaming::{
    self, AUDIO_MIRRORING_APP_ID, Codec, Rtcp, Sender, StreamConfig,
};

const TARGET_DELAY_MS: u16 = 100;
/// Time from the device's scheduled playout to sound at the output, for AAC
/// on a Chromecast Audio. Measured with a PTP-timed test sender over 8
/// sessions, after removing the encoder delay of the test file.
const DEVICE_OUTPUT_DELAY: Duration = Duration::from_millis(148);
/// Frames go out this long before the device needs them. With 30 ms, a
/// late frame sometimes made the device add about 100 ms of delay.
const SEND_MARGIN: Duration = Duration::from_millis(150);
const SR_INTERVAL: Duration = Duration::from_millis(500);
/// Fast sender reports at the start of a session, so the device sees an
/// on-time report before the first frame (Wi-Fi power save can delay one).
const SR_BURST: Duration = Duration::from_millis(150);
const SR_BURST_INTERVAL: Duration = Duration::from_millis(10);
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
const FRAME_SAMPLES: u32 = 1024;
/// A device mute is heard this long after the request (measured 75 ms).
const MUTE_DELAY: Duration = Duration::from_millis(80);
/// The mute ends this long after the last sent frame has played.
const UNMUTE_MARGIN: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub sample_rate: u32,
}

/// The local time at which AirPlay RTP time `rtp` plays.
#[derive(Debug, Clone, Copy)]
pub struct Anchor {
    pub rtp: u32,
    pub at: Instant,
}

struct Session {
    app: App,
    sock: UdpSocket,
    sender: Sender,
    format: Format,
    epoch: Instant,
    started: Instant,
    next_sr: Instant,
}

impl Session {
    fn total_delay() -> Duration {
        Duration::from_millis(u64::from(TARGET_DELAY_MS)) + DEVICE_OUTPUT_DELAY
    }

    fn rtp_at(&self, at: Instant) -> u32 {
        let secs = at.saturating_duration_since(self.epoch).as_secs_f64();
        (secs * f64::from(self.format.sample_rate)).round() as u64 as u32
    }

    fn send_sender_report(&mut self, now: Instant) {
        let rtp = self.rtp_at(now + Self::total_delay());
        let sr = self.sender.sender_report(ntp_now(), rtp);
        let _ = self.sock.send(&sr);
        let interval = if now - self.started < SR_BURST {
            SR_BURST_INTERVAL
        } else {
            SR_INTERVAL
        };
        self.next_sr = now + interval;
    }
}

fn ntp_now() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() + NTP_UNIX_OFFSET;
    let frac = (u64::from(now.subsec_nanos()) << 32) / 1_000_000_000;
    secs << 32 | frac
}

#[derive(Default)]
struct State {
    session: Option<Session>,
    /// The format that the AirPlay sender streams, while one is active.
    wanted: Option<Format>,
    /// When the last frame sent finishes playing.
    heard_until: Option<Instant>,
    /// When to undo our own mute.
    unmute_at: Option<Instant>,
    queue: VecDeque<(u32, Vec<u8>)>,
    anchor: Option<Anchor>,
    shutdown: bool,
}

#[derive(Clone)]
pub struct Player {
    device: Device,
    state: Arc<(Mutex<State>, Condvar)>,
}

impl Player {
    pub fn new(device: Device) -> Self {
        let player = Self {
            device,
            state: Arc::new((Mutex::new(State::default()), Condvar::new())),
        };
        let worker = player.clone();
        std::thread::Builder::new()
            .name("player".into())
            .spawn(move || worker.run())
            .expect("spawn player thread");
        player
    }

    /// Makes sure a Cast Streaming session for `format` runs.
    pub fn start(&self, format: Format) -> io::Result<()> {
        {
            let mut state = self.state.0.lock().unwrap();
            state.wanted = Some(format);
            if state.session.as_ref().is_some_and(|s| s.format == format) {
                return Ok(());
            }
        }
        let device_ip: IpAddr = self
            .device
            .peer_addr()
            .ok_or(io::ErrorKind::NotConnected)?
            .ip();
        let app = self.device.launch(AUDIO_MIRRORING_APP_ID)?;
        let ssrc = 1;
        let config = StreamConfig {
            codec: Codec::Aac,
            sample_rate: format.sample_rate,
            channels: 2,
            bit_rate: 256_000,
            target_delay_ms: TARGET_DELAY_MS,
            ssrc,
        };
        let answer = self.device.offer(&app, &config)?;
        let sock = UdpSocket::bind(("0.0.0.0", 0))?;
        sock.connect((device_ip, answer.udp_port))?;
        let rtcp = sock.try_clone()?;
        rtcp.set_read_timeout(Some(Duration::from_secs(1)))?;
        let now = Instant::now();
        let mut session = Session {
            app,
            sock,
            sender: Sender::new(ssrc, 64),
            format,
            epoch: now,
            started: now,
            next_sr: now,
        };
        session.send_sender_report(now);
        {
            let (lock, cvar) = &*self.state;
            lock.lock().unwrap().session = Some(session);
            cvar.notify_all();
        }
        let player = self.clone();
        std::thread::Builder::new()
            .name("rtcp".into())
            .spawn(move || player.receive_rtcp(rtcp))?;
        Ok(())
    }

    /// Queues one AAC frame with its AirPlay RTP timestamp.
    pub fn push(&self, rtp: u32, frame: Vec<u8>) {
        let (lock, cvar) = &*self.state;
        lock.lock().unwrap().queue.push_back((rtp, frame));
        cvar.notify_all();
    }

    /// Sets the play anchor. `None` pauses: queued frames stay but nothing
    /// is sent, and audio already sent is muted.
    pub fn set_anchor(&self, anchor: Option<Anchor>) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        let mute = anchor.is_none() && self.silence_in_flight(&mut state);
        state.anchor = anchor;
        cvar.notify_all();
        drop(state);
        if mute {
            let _ = self.device.set_muted(true);
        }
    }

    /// Audio already sent plays for up to the Cast delay. The device mute is
    /// faster, so it hides that audio until it has played. Returns true when
    /// the caller must mute.
    fn silence_in_flight(&self, state: &mut State) -> bool {
        let now = Instant::now();
        let Some(end) = state.heard_until.take() else {
            return false;
        };
        if end <= now + MUTE_DELAY {
            return false;
        }
        let user_muted =
            state.unmute_at.is_none() && self.device.volume().is_some_and(|v| v.muted);
        if user_muted {
            return false;
        }
        state.unmute_at = Some(end + UNMUTE_MARGIN);
        true
    }

    pub fn anchor(&self) -> Option<Anchor> {
        self.state.0.lock().unwrap().anchor
    }

    /// Drops queued frames with RTP time before `until`, or all of them, and
    /// mutes audio already sent.
    pub fn flush(&self, until: Option<u32>) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        match until {
            Some(until) => state
                .queue
                .retain(|(rtp, _)| (rtp.wrapping_sub(until) as i32) >= 0),
            None => state.queue.clear(),
        }
        let mute = self.silence_in_flight(&mut state);
        cvar.notify_all();
        drop(state);
        if mute {
            let _ = self.device.set_muted(true);
        }
    }

    /// Ends the Cast session.
    pub fn stop(&self) {
        let session = {
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            state.queue.clear();
            state.anchor = None;
            state.wanted = None;
            cvar.notify_all();
            state.session.take()
        };
        if let Some(session) = session {
            let _ = self.device.stop(&session.app);
        }
    }

    /// The Cast connection dropped, so the session is gone.
    pub fn on_disconnected(&self) {
        let (lock, cvar) = &*self.state;
        lock.lock().unwrap().session = None;
        cvar.notify_all();
    }

    /// The Cast connection is back. Starts a new session if a sender
    /// still streams.
    pub fn on_connected(&self) {
        let wanted = self.state.0.lock().unwrap().wanted;
        if let Some(format) = wanted {
            let player = self.clone();
            std::thread::spawn(move || {
                if let Err(e) = player.start(format) {
                    eprintln!("cannot restart the Cast session: {e}");
                }
            });
        }
    }

    /// Handles a change of the app on the device. Returns true when another
    /// app replaced our session, so the sender should stop.
    pub fn on_app(&self, app: Option<&App>) -> bool {
        if !self.device.is_connected() {
            return false;
        }
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        let ours = state.session.as_ref().map(|s| s.app.session_id.as_str());
        if ours.is_none() || app.map(|a| a.session_id.as_str()) == ours {
            return false;
        }
        state.session = None;
        state.wanted = None;
        state.anchor = None;
        state.queue.clear();
        cvar.notify_all();
        true
    }

    pub fn device(&self) -> &Device {
        &self.device
    }

    /// Answers receiver feedback until the session of `sock` ends. The
    /// socket has a read timeout, so the thread notices a session end.
    fn receive_rtcp(&self, sock: UdpSocket) {
        let mut buf = [0u8; 1500];
        loop {
            let received = sock.recv(&mut buf);
            let (lock, _) = &*self.state;
            let mut state = lock.lock().unwrap();
            let Some(session) = state.session.as_mut() else {
                return;
            };
            if session.sock.local_addr().ok() != sock.local_addr().ok() {
                return;
            }
            let n = match received {
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            };
            for rtcp in streaming::parse_rtcp(&buf[..n], session.sender.latest_frame_id())
            {
                if let Rtcp::Feedback(feedback) = rtcp {
                    for packet in session.sender.on_feedback(&feedback) {
                        let _ = session.sock.send(&packet);
                    }
                }
            }
        }
    }

    fn run(&self) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        while !state.shutdown {
            let now = Instant::now();
            let mut wake = now + Duration::from_secs(3600);
            let anchor = state.anchor;
            if let Some(session) = state.session.as_mut() {
                if now >= session.next_sr {
                    session.send_sender_report(now);
                }
                wake = wake.min(session.next_sr);
            }
            if let Some(unmute_at) = state.unmute_at {
                if now >= unmute_at {
                    state.unmute_at = None;
                    let _ = self.device.set_muted(false);
                } else {
                    wake = wake.min(unmute_at);
                }
            }
            if let (Some(anchor), Some(_)) = (anchor, state.session.as_ref()) {
                while let Some(&(rtp, _)) = state.queue.front() {
                    let session = state.session.as_ref().unwrap();
                    let rate = f64::from(session.format.sample_rate);
                    let offset = rtp.wrapping_sub(anchor.rtp) as i32;
                    let play_at = if offset >= 0 {
                        anchor.at + Duration::from_secs_f64(f64::from(offset) / rate)
                    } else {
                        anchor.at - Duration::from_secs_f64(f64::from(-offset) / rate)
                    };
                    let send_at = play_at
                        .checked_sub(Session::total_delay() + SEND_MARGIN)
                        .unwrap_or(now);
                    if send_at > now {
                        wake = wake.min(send_at);
                        break;
                    }
                    let (_, frame) = state.queue.pop_front().unwrap();
                    if play_at + FRAME_DURATION_SLACK < now + DEVICE_OUTPUT_DELAY {
                        continue;
                    }
                    let session = state.session.as_mut().unwrap();
                    let cast_rtp = session.rtp_at(play_at);
                    let frame_end = play_at
                        + Duration::from_secs_f64(f64::from(FRAME_SAMPLES) / rate);
                    for packet in session.sender.frame(cast_rtp, &frame) {
                        let _ = session.sock.send(&packet);
                    }
                    state.heard_until = Some(frame_end);
                }
            }
            let timeout = wake.saturating_duration_since(Instant::now());
            state = cvar.wait_timeout(state, timeout).unwrap().0;
        }
    }
}

/// A frame whose play time has passed by more than this is dropped, not
/// sent late.
const FRAME_DURATION_SLACK: Duration =
    Duration::from_micros(1_000_000 * FRAME_SAMPLES as u64 / 44_100);
