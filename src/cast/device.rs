//! Control of one Cast device: receiver status, app launch, Cast Streaming
//! OFFER, and volume.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// The connection closed. The device reconnects by itself.
    Disconnected,
    /// The connection is up again after [`Event::Disconnected`].
    Connected,
}

const RECONNECT_FIRST: Duration = Duration::from_millis(500);
/// After a reboot the device is back in about 25 s. A longer gap between
/// attempts would delay the restart of playback by up to that gap.
const RECONNECT_MAX: Duration = Duration::from_secs(2);
const SERVICE_RETRY: Duration = Duration::from_millis(500);
/// 30 s of fast retries, longer than the Cast service takes to start.
const MAX_FAST_RETRIES: u32 = 60;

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
    conn: Arc<Mutex<Option<Connection>>>,
    state: Arc<(Mutex<State>, Condvar)>,
    next_id: Arc<Mutex<u64>>,
    /// Set by [`Device::shut_down`]: the supervisor does not reconnect.
    stopped: Arc<AtomicBool>,
}

fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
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
    /// Connects to the address that `resolve` returns and asks for the
    /// receiver status. When the connection drops, the device reconnects
    /// with backoff and calls `resolve` again for each attempt, so an
    /// address change is found. Events arrive on the returned receiver.
    pub fn connect<F>(resolve: F) -> io::Result<(Self, mpsc::Receiver<Event>)>
    where
        F: Fn() -> Option<SocketAddr> + Send + 'static,
    {
        let first = match resolve() {
            Some(addr) => Connection::connect(addr, Duration::from_secs(3)),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "device not found")),
        };
        // Without a first connection the device starts disconnected, and
        // the supervisor connects when the device is available.
        let (conn, messages) = match first {
            Ok((conn, messages)) => (Some(conn), Some(messages)),
            Err(e) => {
                eprintln!("cannot connect to the Cast device yet: {e}");
                (None, None)
            }
        };
        let state = State {
            closed: conn.is_none(),
            ..State::default()
        };
        let connected = conn.is_some();
        let device = Self {
            conn: Arc::new(Mutex::new(conn)),
            state: Arc::new((Mutex::new(state), Condvar::new())),
            next_id: Arc::new(Mutex::new(first_request_id())),
            stopped: Arc::new(AtomicBool::new(false)),
        };
        let (events_tx, events) = mpsc::channel();
        let supervisor = device.clone();
        std::thread::Builder::new()
            .name("cast-device".into())
            .spawn(move || supervisor.supervise(messages, &events_tx, resolve))?;
        if connected {
            device.send_raw(RECEIVER, NS_CONNECTION, r#"{"type":"CONNECT"}"#)?;
            device.request(NS_RECEIVER, json!({"type": "GET_STATUS"}))?;
        }
        Ok((device, events))
    }

    fn supervise<F>(
        &self,
        first: Option<mpsc::Receiver<super::channel::Message>>,
        events: &mpsc::Sender<Event>,
        resolve: F,
    ) where
        F: Fn() -> Option<SocketAddr>,
    {
        let mut messages = first;
        loop {
            if let Some(messages) = messages.take() {
                for msg in messages {
                    if let Ok(v) = serde_json::from_str::<Value>(&msg.payload) {
                        self.dispatch(&v, events);
                    }
                }
            }
            self.mark_disconnected(events);
            if self.stopped.load(Ordering::Relaxed) {
                return;
            }
            let mut delay = RECONNECT_FIRST;
            // A refused or reset connection means that the device is at this
            // address and its Cast service is still starting, as during the
            // last seconds of a reboot. Then the same address is tried again
            // soon, without a search.
            let mut starting: Option<SocketAddr> = None;
            // Another host can refuse at the old address after an address
            // change, so fast retries stop after a while.
            let mut fast_retries = 0;
            while messages.is_none() {
                if self.stopped.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(if starting.is_some() {
                    SERVICE_RETRY
                } else {
                    delay
                });
                delay = (delay * 2).min(RECONNECT_MAX);
                let Some(addr) = starting.take().or_else(&resolve) else {
                    eprintln!("{:.3} Cast device not found", unix_now());
                    continue;
                };
                let (conn, rx) = match Connection::connect(addr, Duration::from_secs(3)) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("{:.3} cannot connect to {addr}: {e}", unix_now());
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::UnexpectedEof
                        ) && fast_retries < MAX_FAST_RETRIES
                        {
                            fast_retries += 1;
                            starting = Some(addr);
                        }
                        continue;
                    }
                };
                *self.conn.lock().unwrap() = Some(conn);
                self.state.0.lock().unwrap().closed = false;
                let status = self
                    .send_raw(RECEIVER, NS_CONNECTION, r#"{"type":"CONNECT"}"#)
                    .and_then(|()| {
                        self.send_tracked(
                            RECEIVER,
                            NS_RECEIVER,
                            json!({"type": "GET_STATUS"}),
                            "requestId",
                        )
                    });
                if status.is_ok() {
                    messages = Some(rx);
                    let _ = events.send(Event::Connected);
                }
            }
        }
    }

    fn mark_disconnected(&self, events: &mpsc::Sender<Event>) {
        if let Some(conn) = self.conn.lock().unwrap().take() {
            conn.close();
        }
        let (lock, cvar) = &*self.state;
        let mut state = lock.lock().unwrap();
        let was_connected = !state.closed;
        state.closed = true;
        state.pending.clear();
        state.volume_in_flight = None;
        if state.app.take().is_some() {
            let _ = events.send(Event::App(None));
        }
        cvar.notify_all();
        if was_connected {
            let _ = events.send(Event::Disconnected);
        }
    }

    fn send_raw(
        &self,
        destination: &str,
        namespace: &str,
        payload: &str,
    ) -> io::Result<()> {
        let conn = self.conn.lock().unwrap();
        let conn = conn.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        conn.send(SENDER, destination, namespace, payload)
    }

    pub fn is_connected(&self) -> bool {
        !self.state.0.lock().unwrap().closed
    }

    /// The address of the current connection.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.conn.lock().unwrap().as_ref()?.peer_addr().ok()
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
        {
            let (lock, _) = &*self.state;
            let mut state = lock.lock().unwrap();
            if id.is_some() && state.volume_in_flight.map(|f| f.0) == id {
                state.volume_in_flight = None;
            }
        }
        if v["type"] == "RECEIVER_STATUS" {
            // Also covers a request that was lost when the connection
            // dropped: the first status after a reconnect sends it again.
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
        self.send_raw(RECEIVER, NS_RECEIVER, &payload.to_string())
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
        self.send_raw(destination, namespace, &payload.to_string())?;
        Ok(rx)
    }

    fn wait(rx: mpsc::Receiver<Value>) -> io::Result<Value> {
        rx.recv_timeout(REPLY_TIMEOUT)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no reply from device"))
    }

    fn request(&self, namespace: &str, payload: Value) -> io::Result<Value> {
        Self::wait(self.send_tracked(RECEIVER, namespace, payload, "requestId")?)
    }

    /// True when the device can run `app_id`. TVs and the SHIELD, for
    /// example, have no audio-only mirroring app.
    pub fn app_available(&self, app_id: &str) -> io::Result<bool> {
        let reply = self.request(
            NS_RECEIVER,
            json!({"type": "GET_APP_AVAILABILITY", "appId": [app_id]}),
        )?;
        Ok(reply["availability"][app_id] == "APP_AVAILABLE")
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

    /// Starts `app_id` fresh: stops it first if it runs. The audio mirroring
    /// app ends itself about 30 s after a second OFFER, so each Cast
    /// Streaming session needs its own start of the app.
    pub fn relaunch(&self, app_id: &str) -> io::Result<App> {
        if let Some(old) = self.app().filter(|a| a.app_id == app_id) {
            self.stop(&old)?;
            let deadline = Instant::now() + REPLY_TIMEOUT;
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            while state
                .app
                .as_ref()
                .is_some_and(|a| a.session_id == old.session_id)
            {
                let now = Instant::now();
                if state.closed || now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "stop timed out",
                    ));
                }
                state = cvar.wait_timeout(state, deadline - now).unwrap().0;
            }
        }
        self.launch(app_id)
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
        self.send_raw(&app.transport_id, NS_CONNECTION, r#"{"type":"CONNECT"}"#)?;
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

    /// Closes the current connection. The device then reconnects.
    pub fn close(&self) {
        if let Some(conn) = self.conn.lock().unwrap().as_ref() {
            conn.close();
        }
    }

    /// Closes the connection for good: the device does not reconnect.
    pub fn shut_down(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.close();
    }
}
