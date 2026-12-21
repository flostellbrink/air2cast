//! Control of one Cast device: receiver status, app launch, Cast Streaming
//! OFFER, and volume.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::channel::{Connection, NS_CONNECTION, NS_RECEIVER, NS_WEBRTC};
use super::streaming::{self, Answer, StreamConfig};

const SENDER: &str = "sender-air2cast";
const RECEIVER: &str = "receiver-0";
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Volume {
    pub level: f64,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub app_id: String,
    pub session_id: String,
    pub transport_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The device volume changed. `ours` is true when one of our own
    /// requests caused it.
    Volume { volume: Volume, ours: bool },
    /// The running app changed, for example because another sender took
    /// over the device.
    App(Option<App>),
    /// The connection closed.
    Closed,
}

#[derive(Default)]
struct State {
    volume: Option<Volume>,
    app: Option<App>,
    pending: HashMap<u64, mpsc::Sender<Value>>,
    closed: bool,
    /// The device drops a SET_VOLUME that arrives right after another one,
    /// so only one is in flight. The newest wanted level waits here.
    volume_target: Option<f64>,
    volume_in_flight: Option<(u64, Instant)>,
}

/// A request that takes longer than this no longer blocks the next one.
const VOLUME_STALE: Duration = Duration::from_millis(1500);

#[derive(Clone)]
pub struct Device {
    conn: Connection,
    state: Arc<(Mutex<State>, Condvar)>,
    next_id: Arc<Mutex<u64>>,
}

fn first_request_id() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    0x4000_0000 + u64::from(nanos & 0x00ff_ffff) * 16
}

fn parse_app(app: &Value) -> Option<App> {
    Some(App {
        app_id: app["appId"].as_str()?.to_owned(),
        session_id: app["sessionId"].as_str()?.to_owned(),
        transport_id: app["transportId"].as_str()?.to_owned(),
    })
}

impl Device {
    /// Connects and asks for the receiver status. Events arrive on the
    /// returned receiver until the connection closes.
    pub fn connect(addr: SocketAddr) -> io::Result<(Self, mpsc::Receiver<Event>)> {
        let (conn, messages) = Connection::connect(addr, Duration::from_secs(3))?;
        let device = Self {
            conn,
            state: Arc::new((Mutex::new(State::default()), Condvar::new())),
            next_id: Arc::new(Mutex::new(first_request_id())),
        };
        let (events_tx, events) = mpsc::channel();
        let dispatcher = device.clone();
        std::thread::Builder::new()
            .name("cast-device".into())
            .spawn(move || {
                for msg in messages {
                    if let Ok(v) = serde_json::from_str::<Value>(&msg.payload) {
                        dispatcher.dispatch(&v, &events_tx);
                    }
                }
                let (lock, cvar) = &*dispatcher.state;
                let mut state = lock.lock().unwrap();
                state.closed = true;
                state.pending.clear();
                cvar.notify_all();
                let _ = events_tx.send(Event::Closed);
            })?;
        device
            .conn
            .send(SENDER, RECEIVER, NS_CONNECTION, r#"{"type":"CONNECT"}"#)?;
        device.request(NS_RECEIVER, json!({"type": "GET_STATUS"}))?;
        Ok((device, events))
    }

    fn dispatch(&self, v: &Value, events: &mpsc::Sender<Event>) {
        let id = v["requestId"].as_u64().or_else(|| v["seqNum"].as_u64());
        let reply_to = id.and_then(|id| {
            let (lock, _) = &*self.state;
            lock.lock().unwrap().pending.remove(&id)
        });
        let ours = reply_to.is_some();
        if v["type"] == "RECEIVER_STATUS" {
            self.apply_status(v, ours, events);
        }
        if let Some(tx) = reply_to {
            let _ = tx.send(v.clone());
        }
        let finished_volume = {
            let (lock, _) = &*self.state;
            let mut state = lock.lock().unwrap();
            let done = id.is_some() && state.volume_in_flight.map(|f| f.0) == id;
            if done {
                state.volume_in_flight = None;
            }
            done
        };
        if finished_volume {
            let _ = self.send_volume_target();
        }
    }

    /// Sends the wanted level if no request is in flight and the device is
    /// not at that level yet.
    fn send_volume_target(&self) -> io::Result<()> {
        let id = self.take_id();
        let level = {
            let (lock, _) = &*self.state;
            let mut state = lock.lock().unwrap();
            let busy = state
                .volume_in_flight
                .is_some_and(|(_, sent)| sent.elapsed() < VOLUME_STALE);
            let Some(level) = state.volume_target else {
                return Ok(());
            };
            let reached = state
                .volume
                .is_some_and(|v| (v.level - level).abs() < 0.0005);
            if busy || reached || state.closed {
                return Ok(());
            }
            state.volume_in_flight = Some((id, Instant::now()));
            let (tx, _) = mpsc::channel();
            state.pending.insert(id, tx);
            level
        };
        let payload =
            json!({"type": "SET_VOLUME", "requestId": id, "volume": {"level": level}});
        self.conn
            .send(SENDER, RECEIVER, NS_RECEIVER, &payload.to_string())
    }

    fn apply_status(&self, v: &Value, ours: bool, events: &mpsc::Sender<Event>) {
        let status = &v["status"];
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        if let Some(level) = status["volume"]["level"].as_f64() {
            let volume = Volume {
                level,
                muted: status["volume"]["muted"].as_bool().unwrap_or(false),
            };
            if state.volume != Some(volume) {
                state.volume = Some(volume);
                if !ours {
                    state.volume_target = None;
                }
                let _ = events.send(Event::Volume { volume, ours });
            }
        }
        let app = status["applications"]
            .as_array()
            .and_then(|apps| apps.first())
            .and_then(parse_app);
        if state.app != app {
            state.app = app.clone();
            let _ = events.send(Event::App(app));
        }
        cvar.notify_all();
    }

    fn take_id(&self) -> u64 {
        let mut id = self.next_id.lock().unwrap();
        *id += 1;
        *id
    }

    fn send_tracked(
        &self,
        destination: &str,
        namespace: &str,
        mut payload: Value,
        id_field: &str,
    ) -> io::Result<mpsc::Receiver<Value>> {
        let id = self.take_id();
        payload[id_field] = json!(id);
        let (tx, rx) = mpsc::channel();
        {
            let (lock, _) = &*self.state;
            let mut state = lock.lock().unwrap();
            if state.closed {
                return Err(io::ErrorKind::NotConnected.into());
            }
            state.pending.insert(id, tx);
        }
        self.conn
            .send(SENDER, destination, namespace, &payload.to_string())?;
        Ok(rx)
    }

    fn wait(rx: mpsc::Receiver<Value>) -> io::Result<Value> {
        rx.recv_timeout(REPLY_TIMEOUT)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no reply from device"))
    }

    fn request(&self, namespace: &str, payload: Value) -> io::Result<Value> {
        Self::wait(self.send_tracked(RECEIVER, namespace, payload, "requestId")?)
    }

    pub fn volume(&self) -> Option<Volume> {
        self.state.0.lock().unwrap().volume
    }

    pub fn app(&self) -> Option<App> {
        self.state.0.lock().unwrap().app.clone()
    }

    /// Sets the device volume without waiting for the confirmation, which
    /// arrives as an [`Event::Volume`]. Calls in quick succession are
    /// coalesced; the device ends at the level of the last call.
    pub fn set_volume(&self, level: f64) -> io::Result<()> {
        self.state.0.lock().unwrap().volume_target = Some(level.clamp(0.0, 1.0));
        self.send_volume_target()
    }

    pub fn set_muted(&self, muted: bool) -> io::Result<()> {
        let payload = json!({"type": "SET_VOLUME", "volume": {"muted": muted}});
        self.send_tracked(RECEIVER, NS_RECEIVER, payload, "requestId")
            .map(drop)
    }

    /// Starts `app_id`, or uses it when it already runs, and connects to it.
    pub fn launch(&self, app_id: &str) -> io::Result<App> {
        if self.app().is_none_or(|a| a.app_id != app_id) {
            let rx = self.send_tracked(
                RECEIVER,
                NS_RECEIVER,
                json!({"type": "LAUNCH", "appId": app_id}),
                "requestId",
            )?;
            let deadline = Instant::now() + REPLY_TIMEOUT;
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            while state.app.as_ref().is_none_or(|a| a.app_id != app_id) {
                if state.closed {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                if let Ok(reply) = rx.try_recv()
                    && reply["type"] == "LAUNCH_ERROR"
                {
                    return Err(io::Error::other(format!("launch failed: {reply}")));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "launch timed out",
                    ));
                }
                state = cvar.wait_timeout(state, deadline - now).unwrap().0;
            }
        }
        let app = self.app().ok_or(io::ErrorKind::NotConnected)?;
        self.conn.send(
            SENDER,
            &app.transport_id,
            NS_CONNECTION,
            r#"{"type":"CONNECT"}"#,
        )?;
        Ok(app)
    }

    /// Sends an OFFER for one audio stream to a running mirroring app.
    pub fn offer(&self, app: &App, config: &StreamConfig) -> io::Result<Answer> {
        let mut msg = streaming::offer(config, 0);
        msg.as_object_mut().unwrap().remove("seqNum");
        let rx = self.send_tracked(&app.transport_id, NS_WEBRTC, msg, "seqNum")?;
        let answer = Self::wait(rx)?;
        streaming::parse_answer(&answer).map_err(io::Error::other)
    }

    pub fn stop(&self, app: &App) -> io::Result<()> {
        let payload = json!({"type": "STOP", "sessionId": app.session_id});
        self.send_tracked(RECEIVER, NS_RECEIVER, payload, "requestId")
            .map(drop)
    }

    pub fn close(&self) {
        self.conn.close();
    }
}
