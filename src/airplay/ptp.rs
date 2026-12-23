//! A PTP (IEEE 1588) follower for AirPlay 2 timing. The sender is the clock
//! master. We only listen: for each two-step Sync, the local receive time
//! and the master time from its Follow_Up give one offset sample.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EVENT_PORT: u16 = 319;
const GENERAL_PORT: u16 = 320;
const SYNC: u8 = 0x0;
const FOLLOW_UP: u8 = 0x8;
const HEADER: usize = 34;
const TWO_STEP: u16 = 0x0200;
/// Offset samples older than this are dropped. A longer window gives a
/// better minimum-delay sample, a shorter one follows clock drift faster.
const WINDOW: Duration = Duration::from_secs(8);
const MAX_PENDING: usize = 64;
/// When this many samples in a row are below the older samples by more than
/// STEP_NS, the master clock stepped back and the older samples are dropped.
/// A sender steps its clock when it joins the time of another master. Wi-Fi
/// delays single samples by up to about 300 ms.
const STEP_SAMPLES: usize = 6;
const STEP_NS: i128 = 500_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message {
    pub kind: u8,
    pub two_step: bool,
    /// Correction in nanoseconds.
    pub correction_ns: i64,
    pub clock_id: u64,
    pub sequence: u16,
    /// The origin timestamp of a Sync or Follow_Up, in nanoseconds.
    pub timestamp_ns: Option<i128>,
}

/// Parses the PTP header and, for Sync and Follow_Up, the timestamp.
pub fn parse(buf: &[u8]) -> Option<Message> {
    if buf.len() < HEADER || buf[1] & 0x0f != 2 {
        return None;
    }
    let kind = buf[0] & 0x0f;
    let flags = u16::from_be_bytes([buf[6], buf[7]]);
    let correction = i64::from_be_bytes(buf[8..16].try_into().ok()?);
    let clock_id = u64::from_be_bytes(buf[20..28].try_into().ok()?);
    let sequence = u16::from_be_bytes([buf[30], buf[31]]);
    let timestamp_ns = match kind {
        SYNC | FOLLOW_UP if buf.len() >= HEADER + 10 => {
            let mut secs = [0u8; 8];
            secs[2..].copy_from_slice(&buf[34..40]);
            let secs = u64::from_be_bytes(secs);
            let nanos = u32::from_be_bytes(buf[40..44].try_into().ok()?);
            Some(i128::from(secs) * 1_000_000_000 + i128::from(nanos))
        }
        _ => None,
    };
    Some(Message {
        kind,
        two_step: flags & TWO_STEP != 0,
        correction_ns: correction >> 16,
        clock_id,
        sequence,
        timestamp_ns,
    })
}

#[derive(Default)]
struct Master {
    /// Local receive time of two-step Syncs, by sequence number.
    pending: HashMap<u16, i128>,
    /// (local time, master time minus local time) in nanoseconds.
    samples: VecDeque<(i128, i128)>,
}

impl Master {
    fn add_sample(&mut self, local: i128, master: i128) {
        self.samples.push_back((local, master - local));
        let oldest = local - WINDOW.as_nanos() as i128;
        while self.samples.front().is_some_and(|&(t, _)| t < oldest) {
            self.samples.pop_front();
        }
        let older = self.samples.len().saturating_sub(STEP_SAMPLES);
        if older == 0 {
            return;
        }
        let max = |it: &mut dyn Iterator<Item = &(i128, i128)>| it.map(|&(_, o)| o).max();
        let older_max = max(&mut self.samples.iter().take(older));
        let recent_max = max(&mut self.samples.iter().skip(older));
        if let (Some(a), Some(b)) = (older_max, recent_max)
            && a - b > STEP_NS
        {
            self.samples.drain(..older);
        }
    }

    fn offset(&self) -> Option<i128> {
        self.samples.iter().map(|&(_, o)| o).max()
    }
}

#[derive(Default)]
struct State {
    masters: HashMap<u64, Master>,
    latest: Option<u64>,
}

/// Master time to local time, for every master that sends to us.
#[derive(Clone)]
pub struct Clock {
    base: Instant,
    state: Arc<Mutex<State>>,
}

impl Clock {
    /// Binds the PTP ports and starts listening.
    pub fn start() -> io::Result<Self> {
        let clock = Self::new();
        for port in [EVENT_PORT, GENERAL_PORT] {
            let sock = UdpSocket::bind(("0.0.0.0", port))?;
            let clock = clock.clone();
            std::thread::Builder::new()
                .name(format!("ptp-{port}"))
                .spawn(move || {
                    let mut buf = [0u8; 512];
                    while let Ok(n) = sock.recv(&mut buf) {
                        let local = clock.now_ns();
                        if let Some(msg) = parse(&buf[..n]) {
                            clock.handle(&msg, local);
                        }
                    }
                })?;
        }
        Ok(clock)
    }

    fn new() -> Self {
        Self {
            base: Instant::now(),
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    fn now_ns(&self) -> i128 {
        self.base.elapsed().as_nanos() as i128
    }

    fn handle(&self, msg: &Message, local: i128) {
        let mut state = self.state.lock().unwrap();
        let master = state.masters.entry(msg.clock_id).or_default();
        match (msg.kind, msg.timestamp_ns) {
            (SYNC, Some(origin)) if !msg.two_step => {
                master.add_sample(local, origin + i128::from(msg.correction_ns));
            }
            (SYNC, _) => {
                if master.pending.len() >= MAX_PENDING {
                    master.pending.clear();
                }
                master.pending.insert(msg.sequence, local);
            }
            (FOLLOW_UP, Some(precise)) => {
                if let Some(received) = master.pending.remove(&msg.sequence) {
                    master.add_sample(received, precise + i128::from(msg.correction_ns));
                }
            }
            _ => return,
        }
        state.latest = Some(msg.clock_id);
    }

    /// The local time at which master clock `clock_id` (or the latest master
    /// heard, when `None`) shows `master_ns`.
    pub fn to_local(&self, clock_id: Option<u64>, master_ns: i128) -> Option<Instant> {
        let state = self.state.lock().unwrap();
        let id = clock_id.or(state.latest)?;
        let offset = state.masters.get(&id)?.offset()?;
        let local = master_ns - offset;
        if local >= 0 {
            Some(self.base + Duration::from_nanos(u64::try_from(local).ok()?))
        } else {
            self.base
                .checked_sub(Duration::from_nanos(u64::try_from(-local).ok()?))
        }
    }

    /// Each master heard, with its number of current samples, its offset
    /// and the spread of its samples, for the debug log.
    pub fn describe(&self) -> String {
        let state = self.state.lock().unwrap();
        state
            .masters
            .iter()
            .map(|(id, m)| {
                let offsets = m.samples.iter().map(|&(_, o)| o);
                let spread =
                    offsets.clone().max().unwrap_or(0) - offsets.min().unwrap_or(0);
                format!(
                    "{id:#018x}: {} samples, offset {:?} ns, spread {} us",
                    m.samples.len(),
                    m.offset(),
                    spread / 1000
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// The master clock heard last and its number of current samples.
    pub fn status(&self) -> Option<(u64, usize)> {
        let state = self.state.lock().unwrap();
        let id = state.latest?;
        Some((id, state.masters.get(&id)?.samples.len()))
    }
}

/// AirPlay network time (seconds and a 64-bit binary fraction) in
/// nanoseconds.
pub fn network_time_ns(secs: u64, frac: u64) -> i128 {
    i128::from(secs) * 1_000_000_000 + ((u128::from(frac) * 1_000_000_000) >> 64) as i128
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: u8, two_step: bool, seq: u16, secs: u64, nanos: u32) -> Vec<u8> {
        let mut m = vec![0u8; 44];
        m[0] = kind;
        m[1] = 2;
        m[2..4].copy_from_slice(&44u16.to_be_bytes());
        if two_step {
            m[6] = 0x02;
        }
        m[8..16].copy_from_slice(&((1000i64) << 16).to_be_bytes());
        m[20..28].copy_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
        m[30..32].copy_from_slice(&seq.to_be_bytes());
        m[34..40].copy_from_slice(&secs.to_be_bytes()[2..]);
        m[40..44].copy_from_slice(&nanos.to_be_bytes());
        m
    }

    #[test]
    fn parses_follow_up() {
        let msg = parse(&message(FOLLOW_UP, false, 7, 12, 500)).unwrap();
        assert_eq!(msg.kind, FOLLOW_UP);
        assert_eq!(msg.sequence, 7);
        assert_eq!(msg.clock_id, 0x1122_3344_5566_7788);
        assert_eq!(msg.correction_ns, 1000);
        assert_eq!(msg.timestamp_ns, Some(12_000_000_500));
        assert!(parse(&message(SYNC, true, 7, 0, 0)).unwrap().two_step);
    }

    #[test]
    fn rejects_short_or_wrong_version() {
        let m = message(SYNC, true, 1, 0, 0);
        assert!(parse(&m[..20]).is_none());
        let mut v1 = m.clone();
        v1[1] = 1;
        assert!(parse(&v1).is_none());
    }

    #[test]
    fn offset_uses_the_least_delayed_sample() {
        let clock = Clock::new();
        let master_start = 1_000_000_000_000i128;
        for (seq, delay) in [(1u16, 900_000i128), (2, 100_000), (3, 400_000)] {
            let local = i128::from(seq) * 125_000_000;
            let sync = parse(&message(SYNC, true, seq, 0, 0)).unwrap();
            clock.handle(&sync, local + delay);
            let precise = master_start + local - 1000;
            let secs = (precise / 1_000_000_000) as u64;
            let nanos = (precise % 1_000_000_000) as u32;
            let follow = parse(&message(FOLLOW_UP, false, seq, secs, nanos)).unwrap();
            clock.handle(&follow, local + delay + 50_000);
        }
        let offset = clock.state.lock().unwrap().masters[&0x1122_3344_5566_7788]
            .offset()
            .unwrap();
        assert_eq!(offset, master_start - 100_000);
        let at = clock.to_local(None, master_start + 2_000_000_000).unwrap();
        assert_eq!(at - clock.base, Duration::from_nanos(2_000_100_000));
    }

    #[test]
    fn follows_a_master_clock_that_steps_back() {
        let mut master = Master::default();
        let before = 30_515_172_442_589i128;
        let after = before - 15_780_000_000;
        for i in 0..20 {
            let local = i * 125_000_000;
            master.add_sample(local, local + before);
        }
        for i in 20..25 {
            let local = i * 125_000_000;
            master.add_sample(local, local + after - 30_000_000);
        }
        assert_eq!(master.offset(), Some(before));
        master.add_sample(25 * 125_000_000, 25 * 125_000_000 + after);
        assert_eq!(master.offset(), Some(after));
    }

    #[test]
    fn keeps_the_offset_through_delayed_samples() {
        let mut master = Master::default();
        let offset = 1_000_000_000_000i128;
        for i in 0..20 {
            let local = i * 125_000_000;
            let delay = if i >= 10 { 300_000_000 } else { 0 };
            master.add_sample(local, local + offset - delay);
        }
        assert_eq!(master.offset(), Some(offset));
    }

    #[test]
    fn network_time_conversion() {
        assert_eq!(network_time_ns(3, 1 << 63), 3_500_000_000);
        assert_eq!(network_time_ns(0, 0), 0);
    }
}
