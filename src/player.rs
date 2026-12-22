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
/// on a Chromecast Audio, after removing the encoder delay of the test file.
/// The device adds a random offset of 0 ms to about 25 ms to each session.
/// This value puts the middle of that band on the sender's time, measured
/// with a PTP-timed test sender over 34 sessions.
const DEVICE_OUTPUT_DELAY: Duration = Duration::from_millis(135);
/// Frames go out this long before the device needs them. With 30 ms, a
/// late frame sometimes made the device add about 100 ms of delay.
const SEND_MARGIN: Duration = Duration::from_millis(150);
const SR_INTERVAL: Duration = Duration::from_millis(500);
/// Fast sender reports at the start of a session, so the device sees an
/// on-time report before the first frame (Wi-Fi power save can delay one).
const SR_BURST: Duration = Duration::from_millis(150);
const SR_BURST_INTERVAL: Duration = Duration::from_millis(10);
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
/// A device mute is heard this long after the request (measured 75 ms).
const MUTE_DELAY: Duration = Duration::from_millis(80);
/// The mute ends this long after the last sent frame has played.
const UNMUTE_MARGIN: Duration = Duration::from_millis(50);
/// A pause this long ends the Cast session. Senders such as Music never end
/// a paused stream, and the session sends silence while it runs.
const IDLE_STOP: Duration = Duration::from_secs(600);
/// At about 6 ppm of drift, 30 minutes give about 11 ms, about half of the
/// random offset that a new session can bring.
const MAX_SESSION_AGE: Duration = Duration::from_secs(1800);
/// The most that the start of a new session may move the sender's timeline.
/// A start after an idle stop needs up to about 1 s.
const MAX_START_SHIFT: Duration = Duration::from_millis(1500);
const RESTART_ATTEMPTS: u32 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub codec: Codec,
    pub sample_rate: u32,
    /// Samples per channel in one frame.
    pub frame_samples: u32,
}

impl Format {
    /// AAC-LC frames that pass through from a buffered AirPlay stream.
    pub fn aac(sample_rate: u32) -> Self {
        Self {
            codec: Codec::Aac,
            sample_rate,
            frame_samples: 1024,
        }
    }

    /// 10 ms Opus frames from [`crate::transcode`].
    pub fn opus() -> Self {
        Self {
            codec: Codec::Opus,
            sample_rate: crate::transcode::OPUS_RATE,
            frame_samples: crate::transcode::OPUS_FRAME as u32,
        }
    }

    fn silent_frame(&self) -> &'static [u8] {
        match self.codec {
            Codec::Aac => &SILENT_AAC_FRAME,
            Codec::Opus => crate::transcode::silent_frame(),
        }
    }
}

/// The local time at which AirPlay RTP time `rtp` plays.
#[derive(Debug, Clone, Copy)]
pub struct Anchor {
    pub rtp: u32,
    pub at: Instant,
}

impl Anchor {
    fn play_at(&self, rtp: u32, sample_rate: u32) -> Instant {
        let offset = rtp.wrapping_sub(self.rtp) as i32;
        let secs = |samples: i32| {
            Duration::from_secs_f64(f64::from(samples) / f64::from(sample_rate))
        };
        if offset >= 0 {
            self.at + secs(offset)
        } else {
            self.at - secs(-offset)
        }
    }
}

/// One AAC-LC frame of stereo silence, at any sample rate.
const SILENT_AAC_FRAME: [u8; 6] = [0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c];

struct Session {
    app: App,
    sock: UdpSocket,
    sender: Sender,
    format: Format,
    epoch: Instant,
    started: Instant,
    next_sr: Instant,
    /// When the last frame sent, audio or silence, ends playing. After a
    /// gap in its timeline, the Chromecast plays every frame with a short
    /// dip, so silence fills each gap after the first audio frame.
    filled_until: Option<Instant>,
    /// True when the last frame sent was silence.
    silent: bool,
}

impl Session {
    fn total_delay() -> Duration {
        Duration::from_millis(u64::from(TARGET_DELAY_MS)) + DEVICE_OUTPUT_DELAY
    }

    fn frame_duration(&self) -> Duration {
        Duration::from_secs_f64(
            f64::from(self.format.frame_samples) / f64::from(self.format.sample_rate),
        )
    }

    fn send_frame(&mut self, play_at: Instant, frame: &[u8], silent: bool) {
        for packet in self.sender.frame(self.rtp_at(play_at), frame) {
            if !test_drop() {
                let _ = self.sock.send(&packet);
            }
        }
        self.filled_until = Some(play_at + self.frame_duration());
        self.silent = silent;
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

/// For loss tests: AIR2CAST_DROP_PERCENT drops that share of the first
/// transmissions of audio packets at random. Retransmissions are not dropped.
fn test_drop() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PERCENT: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    static STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let percent = *PERCENT.get_or_init(|| {
        std::env::var("AIR2CAST_DROP_PERCENT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(0.0)
    });
    if percent <= 0.0 {
        return false;
    }
    let mut x = STATE.load(Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, Ordering::Relaxed);
    ((x % 10_000) as f64) < percent * 100.0
}

fn trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("AIR2CAST_TRACE").is_some())
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn ntp_now() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() + NTP_UNIX_OFFSET;
    let frac = (u64::from(now.subsec_nanos()) << 32) / 1_000_000_000;
    secs << 32 | frac
}

struct Frame {
    seq: u32,
    rtp: u32,
    data: Vec<u8>,
}

const SEQ_MASK: u32 = 0x7f_ffff;

/// A flush of buffered audio by 23-bit sequence number: all frames before
/// `until`, or with `from`, the frames from `from` up to `until`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flush {
    pub from: Option<u32>,
    pub until: u32,
}

impl Flush {
    /// True when `a` comes before `b` in 23-bit sequence space.
    fn before(a: u32, b: u32) -> bool {
        let distance = b.wrapping_sub(a) & SEQ_MASK;
        distance != 0 && distance <= SEQ_MASK / 2
    }

    fn covers(&self, seq: u32) -> bool {
        Self::before(seq, self.until)
            && self.from.is_none_or(|from| !Self::before(seq, from))
    }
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
    /// The number of the newest stream; see [`Player::new_stream`].
    stream: u64,
    queue: VecDeque<Frame>,
    /// The last flush. Frames that it covers can still arrive after it.
    rejected: Option<Flush>,
    anchor: Option<Anchor>,
    paused_since: Option<Instant>,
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
            // The old session goes first, so that the stop of its app does
            // not count as another app taking the device.
            state.session = None;
        }
        let device_ip: IpAddr = self
            .device
            .peer_addr()
            .ok_or(io::ErrorKind::NotConnected)?
            .ip();
        let app = self.device.relaunch(AUDIO_MIRRORING_APP_ID)?;
        let ssrc = 1;
        let config = StreamConfig {
            codec: format.codec,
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
            filled_until: None,
            silent: false,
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

    /// Starts a new stream and returns its number for [`Player::push`]. Drops
    /// the frames and the anchor of the previous stream: a paused sender can
    /// leave minutes of frames queued, and its data connection can still
    /// deliver frames after the new stream has started.
    pub fn new_stream(&self) -> u64 {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        state.stream += 1;
        state.queue.clear();
        state.rejected = None;
        state.anchor = None;
        cvar.notify_all();
        state.stream
    }

    /// Queues one AAC frame with its 23-bit sequence number and AirPlay RTP
    /// timestamp. Frames of an older stream, and frames that the last flush
    /// covers, are dropped.
    pub fn push(&self, stream: u64, seq: u32, rtp: u32, data: Vec<u8>) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        if state.stream != stream || state.rejected.is_some_and(|f| f.covers(seq)) {
            return;
        }
        let wake = state.queue.is_empty();
        state.queue.push_back(Frame { seq, rtp, data });
        if wake {
            cvar.notify_all();
        }
    }

    /// Sets the play anchor. `None` pauses: queued frames stay but nothing
    /// is sent, and audio already sent is muted.
    pub fn set_anchor(&self, anchor: Option<Anchor>) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        let mute = anchor.is_none() && self.silence_in_flight(&mut state);
        // The device plays on its own clock, so its drift against the sender
        // grows for as long as one session runs. A play after a pause or a
        // track change starts a new session once the old one is too old.
        let resumed = anchor.is_some() && state.anchor.is_none();
        if resumed
            && state
                .session
                .as_ref()
                .is_some_and(|s| s.started.elapsed() > MAX_SESSION_AGE)
        {
            eprintln!(
                "Cast session is older than {MAX_SESSION_AGE:?}, starting a new one"
            );
            state.session = None;
        }
        state.anchor = anchor;
        state.paused_since = anchor.is_none().then(Instant::now);
        let restart = match (anchor, &state.session, state.wanted) {
            (Some(_), None, Some(format)) => Some(format),
            _ => None,
        };
        cvar.notify_all();
        drop(state);
        if mute {
            let _ = self.device.set_muted(true);
        }
        if restart.is_some() {
            let player = self.clone();
            std::thread::spawn(move || player.restart());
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

    /// Drops the frames that `flush` covers, also those that arrive later,
    /// and mutes audio already sent. `None` drops all queued frames.
    pub fn flush(&self, flush: Option<Flush>) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        match flush {
            Some(flush) => {
                state.queue.retain(|f| !flush.covers(f.seq));
                state.rejected = Some(flush);
            }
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
        let player = self.clone();
        std::thread::spawn(move || player.restart());
    }

    /// Starts the session again while a sender still streams. Right after
    /// a reboot the device answers a launch with NOT_FOUND for some seconds,
    /// so this tries again each second for up to a minute.
    fn restart(&self) {
        for attempt in 0..RESTART_ATTEMPTS {
            let Some(format) = self.state.0.lock().unwrap().wanted else {
                return;
            };
            match self.start(format) {
                Ok(()) => {
                    eprintln!("{:.3} Cast session started again", unix_now());
                    return;
                }
                Err(e) if attempt + 1 == RESTART_ATTEMPTS => {
                    eprintln!("cannot restart the Cast session: {e}");
                }
                Err(e) => {
                    eprintln!("{:.3} Cast session start failed: {e}", unix_now());
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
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
                    if trace() && !feedback.nacks.is_empty() {
                        eprintln!(
                            "{:.3} receiver reports lost {:?}",
                            unix_now(),
                            feedback.nacks
                        );
                    }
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
            if let Some(paused) = state.paused_since.filter(|_| state.session.is_some()) {
                if now >= paused + IDLE_STOP {
                    state.paused_since = None;
                    let app = state.session.take().unwrap().app;
                    drop(state);
                    eprintln!("paused for {IDLE_STOP:?}, ending the Cast session");
                    let _ = self.device.stop(&app);
                    state = lock.lock().unwrap();
                    continue;
                }
                wake = wake.min(paused + IDLE_STOP);
            }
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
            let lead = Session::total_delay() + SEND_MARGIN;
            let mut next_audio = None;
            if let (Some(mut anchor), Some(_)) = (anchor, state.session.as_ref()) {
                while let Some(rtp) = state.queue.front().map(|f| f.rtp) {
                    let session = state.session.as_ref().unwrap();
                    let duration = session.frame_duration();
                    let filled_until = session.filled_until;
                    let silent = session.silent;
                    let mut play_at = anchor.play_at(rtp, session.format.sample_rate);
                    // A resume with less lead than `lead` overlaps silence
                    // already sent. Audio then starts where that silence ends.
                    if let Some(filled) = filled_until
                        && silent
                        && play_at + duration / 2 < filled
                    {
                        let shift = filled - play_at;
                        if trace() {
                            eprintln!("start delayed by {shift:?} after silence");
                        }
                        anchor.at += shift;
                        state.anchor = Some(anchor);
                        play_at = filled;
                    }
                    // The first frame of a new session, for example after
                    // an idle stop, is often late. Audio then starts as soon
                    // as the device can play it, so its start is not lost.
                    // Frames that are later than that, for example queued
                    // while the device was away, are dropped to stay in sync.
                    let earliest = now + Session::total_delay();
                    if filled_until.is_none()
                        && play_at < earliest
                        && earliest - play_at <= MAX_START_SHIFT
                    {
                        eprintln!(
                            "{:.3} start delayed by {:?}",
                            unix_now(),
                            earliest - play_at
                        );
                        anchor.at += earliest - play_at;
                        state.anchor = Some(anchor);
                        play_at = earliest;
                    }
                    let send_at = play_at.checked_sub(lead).unwrap_or(now);
                    if send_at > now {
                        wake = wake.min(send_at);
                        next_audio = Some(play_at);
                        break;
                    }
                    let frame = state.queue.pop_front().unwrap().data;
                    // A frame whose play time has passed by more than one
                    // frame is dropped, not sent late.
                    if play_at + duration < now + DEVICE_OUTPUT_DELAY {
                        if trace() {
                            eprintln!("{:.3} drop late frame rtp {rtp}", unix_now());
                        }
                        continue;
                    }
                    let session = state.session.as_mut().unwrap();
                    let cast_rtp = session.rtp_at(play_at);
                    if trace() {
                        eprintln!(
                            "{:.3} send rtp {rtp} cast {cast_rtp} late {:?} bytes {}",
                            unix_now(),
                            now.checked_duration_since(send_at),
                            frame.len()
                        );
                    }
                    session.send_frame(play_at, &frame, false);
                    state.heard_until = session.filled_until;
                }
            }
            if let Some(session) = state.session.as_mut() {
                while let Some(filled) = session.filled_until {
                    if next_audio.is_some_and(|at| at < filled + session.frame_duration())
                    {
                        break;
                    }
                    let send_at = filled.checked_sub(lead).unwrap_or(now);
                    if send_at > now {
                        wake = wake.min(send_at);
                        break;
                    }
                    let silence = session.format.silent_frame();
                    session.send_frame(filled, silence, true);
                }
            }
            let timeout = wake.saturating_duration_since(Instant::now());
            state = cvar.wait_timeout(state, timeout).unwrap().0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flush_until_covers_earlier_sequence_numbers() {
        let flush = Flush {
            from: None,
            until: 1000,
        };
        assert!(flush.covers(999));
        assert!(flush.covers(1));
        assert!(!flush.covers(1000));
        assert!(!flush.covers(1001));
    }

    #[test]
    fn flush_handles_the_23_bit_wrap() {
        let flush = Flush {
            from: None,
            until: 5,
        };
        assert!(flush.covers(SEQ_MASK));
        assert!(flush.covers(SEQ_MASK - 100));
        assert!(!flush.covers(6));
    }

    #[test]
    fn flush_range_keeps_frames_before_from() {
        let flush = Flush {
            from: Some(100),
            until: 200,
        };
        assert!(!flush.covers(99));
        assert!(flush.covers(100));
        assert!(flush.covers(199));
        assert!(!flush.covers(200));
    }
}
