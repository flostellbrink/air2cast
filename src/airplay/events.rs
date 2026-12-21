//! The event channel to the sender: the receiver sends commands, such as
//! a volume change made on the receiver side.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::pairing::{Channel, ChannelCipher};
use crate::plist::{self, Value};
use crate::rtsp::Request;

/// Apple Music on macOS 26 moves the Mac's own volume after a large volume
/// jump from the receiver, so changes go out in small steps.
const MAX_STEP: f64 = 0.09;
const STEP_INTERVAL: Duration = Duration::from_millis(10);

struct Link {
    sock: TcpStream,
    cipher: ChannelCipher,
    cseq: u32,
    id: u64,
}

#[derive(Default)]
struct State {
    link: Option<Link>,
    next_id: u64,
    /// The volume (0 to 1) that the sender should show.
    target: Option<f64>,
    /// The volume that the sender shows now, as far as we know.
    sender: Option<f64>,
}

#[derive(Clone, Default)]
pub struct Events {
    state: Arc<(Mutex<State>, Condvar)>,
}

impl Events {
    pub fn new() -> Self {
        let events = Self::default();
        let worker = events.clone();
        std::thread::Builder::new()
            .name("event-volume".into())
            .spawn(move || worker.run())
            .expect("spawn event thread");
        events
    }

    /// Uses `sock` as the event channel of the active sender, encrypted with
    /// the secret of its pairing.
    pub fn attach(&self, sock: TcpStream, secret: &[u8]) -> io::Result<()> {
        sock.set_nodelay(true)?;
        let reader = sock.try_clone()?;
        let id = {
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            state.next_id += 1;
            let id = state.next_id;
            state.link = Some(Link {
                sock,
                cipher: ChannelCipher::receiver(Channel::Events, secret),
                cseq: 0,
                id,
            });
            state.sender = None;
            cvar.notify_all();
            id
        };
        let events = self.clone();
        std::thread::Builder::new()
            .name("event-reader".into())
            .spawn(move || events.read_responses(reader, id))?;
        Ok(())
    }

    /// Records the volume that the sender set, so later changes start from it.
    pub fn sender_volume(&self, volume: f64) {
        let (lock, _) = &*self.state;
        let mut state = lock.lock().unwrap();
        state.sender = Some(volume);
        state.target = None;
    }

    /// Moves the sender's volume slider to `volume` (0 to 1).
    pub fn set_volume(&self, volume: f64) {
        let (lock, cvar) = &*self.state;
        lock.lock().unwrap().target = Some(volume.clamp(0.0, 1.0));
        cvar.notify_all();
    }

    fn read_responses(&self, mut sock: TcpStream, id: u64) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(n) = sock.read(&mut chunk) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            let (lock, _) = &*self.state;
            let mut state = lock.lock().unwrap();
            let Some(link) = state.link.as_mut().filter(|l| l.id == id) else {
                return;
            };
            while let Ok(Some(_response)) = link.cipher.decrypt(&mut buf) {}
        }
        let (lock, _) = &*self.state;
        let mut state = lock.lock().unwrap();
        if state.link.as_ref().is_some_and(|l| l.id == id) {
            state.link = None;
        }
    }

    fn run(&self) {
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        loop {
            let step = match (&state.link, state.target) {
                (Some(_), Some(target)) => {
                    let from = state.sender.unwrap_or(target);
                    let next = from + (target - from).clamp(-MAX_STEP, MAX_STEP);
                    if state.sender.is_some_and(|s| (s - target).abs() < 0.001) {
                        None
                    } else {
                        Some(next)
                    }
                }
                _ => None,
            };
            let Some(next) = step else {
                state.target = state.target.filter(|_| state.link.is_some());
                state = cvar.wait(state).unwrap();
                continue;
            };
            if let Some(link) = state.link.as_mut()
                && send_volume(link, next).is_err()
            {
                state.link = None;
                continue;
            }
            state.sender = Some(next);
            drop(state);
            std::thread::sleep(STEP_INTERVAL);
            state = lock.lock().unwrap();
        }
    }
}

fn send_volume(link: &mut Link, volume: f64) -> io::Result<()> {
    let body = Value::from([
        ("type", Value::from("sendMediaRemoteCommand")),
        ("value", Value::from("dvlc")),
        ("volume", Value::from(volume)),
        ("params", Value::from([("volume", volume)])),
    ]);
    link.cseq += 1;
    let mut req = Request::new("POST", "/command");
    req.headers.set("CSeq", link.cseq.to_string());
    req.headers
        .set("Content-Type", "application/x-apple-binary-plist");
    req.body = plist::to_bytes(&body);
    let bytes = link.cipher.encrypt(&req.to_bytes());
    link.sock.write_all(&bytes)
}
