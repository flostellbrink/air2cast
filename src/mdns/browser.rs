use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::dns::{
    Message, Name, Question, RData, Record, TYPE_A, TYPE_PTR, TYPE_SRV, TYPE_TXT, Txt,
};
use super::net::{self, Iface, MAX_PACKET};

/// Queries go out after 0, 1/3, 4/3, 13/3 s and so on, as mDNSResponder
/// sends them. RFC 6762 asks for one second between the first two, but
/// Wi-Fi devices miss a multicast query often enough that waiting a full
/// second for the retry is noticeable.
const FIRST_INTERVAL: Duration = Duration::from_millis(333);
const INTERVAL_STEP: u32 = 3;
const MAX_INTERVAL: Duration = Duration::from_secs(60);
const FIND_INTERVAL: Duration = Duration::from_secs(1);
const RESOLVE_INTERVAL: Duration = Duration::from_secs(1);
/// How long a record survives a goodbye or a cache flush (RFC 6762 sections 10.1 and 10.2).
const GRACE: Duration = Duration::from_secs(1);
/// Fractions of the TTL at which a cached record is queried again (RFC 6762 section 5.2).
const REFRESH: [f64; 4] = [0.80, 0.85, 0.90, 0.95];

/// A resolved service instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// The instance label, for example `Chromecast-Audio-bc65…`.
    pub name: String,
    pub host: String,
    pub addr: IpAddr,
    pub port: u16,
    pub txt: Txt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Added(Instance),
    Updated(Instance),
    /// The instance name of a service that sent a goodbye or expired.
    Removed(String),
}

/// Watches the network for instances of one service type until dropped.
pub struct Browser {
    events: Receiver<Event>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Browser {
    /// `service_type` is for example `_googlecast._tcp`.
    pub fn start(service_type: &str) -> io::Result<Self> {
        Self::start_with(service_type, MAX_INTERVAL)
    }

    /// Like [`Browser::start`], with queries at most `max_interval` apart.
    fn start_with(service_type: &str, max_interval: Duration) -> io::Result<Self> {
        let service = Name::parse(
            service_type
                .trim_end_matches('.')
                .trim_end_matches(".local"),
        )
        .append("local");
        let sock = net::bind()?;
        let (tx, events) = mpsc::channel();
        let now = Instant::now();
        let mut worker = Worker {
            sock,
            service,
            ifaces: Vec::new(),
            cache: Vec::new(),
            known: HashMap::new(),
            events: tx,
            next_query: now,
            interval: FIRST_INTERVAL,
            max_interval,
            next_resolve: now,
            next_poll: now,
        };
        worker.poll_ifaces(now);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("mdns-browser".into())
            .spawn(move || worker.run(&flag))?;
        Ok(Self {
            events,
            stop,
            thread: Some(thread),
        })
    }

    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Returns the first instance of `service_type` that `matches` accepts, as
/// soon as it is resolved, or `None` after `timeout`. It queries at least
/// once a second, because Wi-Fi devices miss multicast queries often.
pub fn find(
    service_type: &str,
    timeout: Duration,
    mut matches: impl FnMut(&Instance) -> bool,
) -> io::Result<Option<Instance>> {
    let browser = Browser::start_with(service_type, FIND_INTERVAL)?;
    let deadline = Instant::now() + timeout;
    while let Ok(event) = browser
        .events
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if let Event::Added(i) | Event::Updated(i) = event
            && matches(&i)
        {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// Returns the instances of `service_type` found within `timeout`.
pub fn browse(service_type: &str, timeout: Duration) -> io::Result<Vec<Instance>> {
    let browser = Browser::start(service_type)?;
    let deadline = Instant::now() + timeout;
    let mut found: Vec<Instance> = Vec::new();
    while let Ok(event) = browser
        .events
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        match event {
            Event::Added(i) | Event::Updated(i) => {
                found.retain(|f| f.name != i.name);
                found.push(i);
            }
            Event::Removed(name) => found.retain(|f| f.name != name),
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

struct Cached {
    record: Record,
    /// The local interface on the sender's network, if any.
    link: Option<Ipv4Addr>,
    received: Instant,
    expires: Instant,
    refreshes: usize,
}

impl Cached {
    fn remaining(&self, now: Instant) -> Duration {
        self.expires.saturating_duration_since(now)
    }

    fn refresh_due(&self, now: Instant) -> bool {
        let ttl = Duration::from_secs(self.record.ttl.into());
        self.record.ttl > 1
            && REFRESH
                .get(self.refreshes)
                .is_some_and(|f| now >= self.received + ttl.mul_f64(*f))
    }
}

struct Worker {
    sock: UdpSocket,
    service: Name,
    ifaces: Vec<Iface>,
    cache: Vec<Cached>,
    known: HashMap<String, Instance>,
    events: Sender<Event>,
    next_query: Instant,
    interval: Duration,
    max_interval: Duration,
    next_resolve: Instant,
    next_poll: Instant,
}

impl Worker {
    fn run(mut self, stop: &AtomicBool) {
        let mut buf = vec![0u8; 9000];
        while !stop.load(Ordering::Relaxed) {
            self.tick(Instant::now());
            let wait = self
                .next_deadline()
                .saturating_duration_since(Instant::now());
            let _ = self
                .sock
                .set_read_timeout(Some(wait.clamp(Duration::from_millis(1), net::TICK)));
            let packet = net::recv(&self.sock, &mut buf);
            let now = Instant::now();
            if let Some((n, src)) = packet
                && let Some(msg) = Message::decode(&buf[..n])
                && msg.is_response()
            {
                self.insert(&msg, *src.ip(), now);
            }
            self.cache.retain(|c| c.expires > now);
            if !self.publish() {
                return;
            }
        }
    }

    fn relevant(&self, r: &Record) -> bool {
        match r.rtype() {
            TYPE_PTR => r.name == self.service,
            TYPE_SRV | TYPE_TXT => r.name.parent() == self.service,
            TYPE_A => true,
            _ => false,
        }
    }

    /// Caches the relevant records of a response from `src`. A cache flush
    /// only affects records from the same network, since a host on several
    /// networks announces a different address on each.
    fn insert(&mut self, msg: &Message, src: Ipv4Addr, now: Instant) {
        let link = self.ifaces.iter().find(|i| i.contains(src)).map(|i| i.ip);
        for r in msg.answers.iter().chain(&msg.additionals) {
            if !self.relevant(r) {
                continue;
            }
            if r.unique {
                self.cache.retain(|c| {
                    c.link != link
                        || c.record.name != r.name
                        || c.record.rtype() != r.rtype()
                        || c.record.data == r.data
                        || now < c.received + GRACE
                });
            }
            let expires = if r.ttl == 0 {
                now + GRACE
            } else {
                now + Duration::from_secs(r.ttl.into())
            };
            let fresh = Cached {
                record: r.clone(),
                link,
                received: now,
                expires,
                refreshes: 0,
            };
            match self
                .cache
                .iter_mut()
                .find(|c| c.link == link && c.record.same(r))
            {
                Some(c) if r.ttl == 0 => c.expires = c.expires.min(expires),
                Some(c) => *c = fresh,
                None if r.ttl == 0 => {}
                None => self.cache.push(fresh),
            }
        }
    }

    /// The newest cached record of type `rtype` for `name`.
    fn latest(&self, name: &Name, rtype: u16) -> Option<&RData> {
        self.cache
            .iter()
            .filter(|c| c.record.rtype() == rtype && c.record.name == *name)
            .max_by_key(|c| c.received)
            .map(|c| &c.record.data)
    }

    /// A host on several networks has one address per network, each sent
    /// with the cache-flush bit. Picking by a fixed order rather than by
    /// arrival keeps the instance from flapping between them.
    fn address(&self, host: &Name) -> Option<Ipv4Addr> {
        self.cache
            .iter()
            .filter_map(|c| match c.record.data {
                RData::A(ip) if c.record.name == *host => Some(ip),
                _ => None,
            })
            .min_by_key(|ip| (!self.ifaces.iter().any(|i| i.contains(*ip)), *ip))
    }

    fn targets(&self) -> impl Iterator<Item = &Name> {
        self.cache.iter().filter_map(|c| match &c.record.data {
            RData::Ptr(target)
                if c.record.name == self.service && target.parent() == self.service =>
            {
                Some(target)
            }
            _ => None,
        })
    }

    fn instances(&self) -> HashMap<String, Instance> {
        let mut out = HashMap::new();
        for target in self.targets() {
            let Some(RData::Srv {
                port, target: host, ..
            }) = self.latest(target, TYPE_SRV)
            else {
                continue;
            };
            let Some(ip) = self.address(host) else {
                continue;
            };
            let txt = match self.latest(target, TYPE_TXT) {
                Some(RData::Txt(txt)) => txt.clone(),
                _ => Txt::new(),
            };
            let name = target.first().unwrap_or_default().to_owned();
            let host = host.to_string();
            out.insert(
                name.clone(),
                Instance {
                    name,
                    host,
                    addr: IpAddr::V4(ip),
                    port: *port,
                    txt,
                },
            );
        }
        out
    }

    /// Sends events for changes since the last call. Returns false once the
    /// receiver is gone.
    fn publish(&mut self) -> bool {
        let current = self.instances();
        let mut events = Vec::new();
        for (name, inst) in &current {
            match self.known.get(name) {
                None => events.push(Event::Added(inst.clone())),
                Some(old) if old != inst => events.push(Event::Updated(inst.clone())),
                Some(_) => {}
            }
        }
        for name in self.known.keys().filter(|n| !current.contains_key(*n)) {
            events.push(Event::Removed(name.clone()));
        }
        self.known = current;
        events.into_iter().all(|e| self.events.send(e).is_ok())
    }

    /// Questions for instances that are not fully resolved yet.
    fn missing(&self) -> Vec<Question> {
        let q = |name: &Name, qtype| Question {
            name: name.clone(),
            qtype,
            unicast: false,
        };
        let mut out = Vec::new();
        for target in self.targets() {
            match self.latest(target, TYPE_SRV) {
                Some(RData::Srv { target: host, .. }) => {
                    if self.address(host).is_none() {
                        out.push(q(host, TYPE_A));
                    }
                }
                _ => out.push(q(target, TYPE_SRV)),
            }
            if self.latest(target, TYPE_TXT).is_none() {
                out.push(q(target, TYPE_TXT));
            }
        }
        out
    }

    fn tick(&mut self, now: Instant) {
        if now >= self.next_poll {
            self.poll_ifaces(now);
        }
        let mut questions = Vec::new();
        for c in self.cache.iter_mut().filter(|c| c.refresh_due(now)) {
            c.refreshes += 1;
            questions.push(Question {
                name: c.record.name.clone(),
                qtype: c.record.rtype(),
                unicast: false,
            });
        }
        if now >= self.next_query {
            questions.push(Question {
                name: self.service.clone(),
                qtype: TYPE_PTR,
                unicast: false,
            });
            self.next_query = now + self.interval;
            self.interval = (self.interval * INTERVAL_STEP).min(self.max_interval);
        }
        if now >= self.next_resolve {
            let missing = self.missing();
            if !missing.is_empty() {
                questions.extend(missing);
                self.next_resolve = now + RESOLVE_INTERVAL;
            }
        }
        questions.dedup();
        if !questions.is_empty() {
            self.query(questions, now);
        }
    }

    fn next_deadline(&self) -> Instant {
        self.next_poll.min(self.next_query).min(self.next_resolve)
    }

    /// Sends `questions` with the cached answers the responders may skip
    /// (RFC 6762 section 7.1).
    fn query(&self, questions: Vec<Question>, now: Instant) {
        let mut msg = Message::default();
        for c in &self.cache {
            let remaining = c.remaining(now);
            if remaining.as_secs() > u64::from(c.record.ttl / 2)
                && questions.iter().any(|q| q.matches(&c.record))
            {
                msg.answers.push(Record {
                    ttl: remaining.as_secs() as u32,
                    ..c.record.clone()
                });
            }
        }
        msg.questions = questions;
        let packets = msg.encode_split(MAX_PACKET);
        for i in &self.ifaces {
            net::multicast(&self.sock, i, &packets);
        }
    }

    fn poll_ifaces(&mut self, now: Instant) {
        self.next_poll = now + net::IFACE_POLL;
        let ifaces = net::interfaces();
        net::join(&self.sock, &ifaces);
        if ifaces != self.ifaces {
            let gone: Vec<Iface> = self
                .ifaces
                .iter()
                .filter(|i| !ifaces.contains(i))
                .copied()
                .collect();
            let new: Vec<Iface> = ifaces
                .iter()
                .filter(|i| !self.ifaces.contains(i))
                .copied()
                .collect();
            net::leave(&self.sock, &gone);
            net::prime(&self.sock, &new);
            self.ifaces = ifaces;
            self.next_query = now + net::PRIME_DELAY;
            self.interval = FIRST_INTERVAL;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker() -> (Worker, Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        let w = Worker {
            sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
            service: Name::parse("_googlecast._tcp.local"),
            ifaces: Vec::new(),
            cache: Vec::new(),
            known: HashMap::new(),
            events: tx,
            next_query: now,
            interval: FIRST_INTERVAL,
            max_interval: MAX_INTERVAL,
            next_resolve: now,
            next_poll: now,
        };
        (w, rx)
    }

    fn announcement(ttl: u32, port: u16) -> Message {
        let service = Name::parse("_googlecast._tcp.local");
        let instance = service.prepend("Chromecast-Audio-1");
        let host = Name::parse("1234.local");
        let mut msg = Message::response();
        msg.answers.push(Record::new(
            service,
            ttl,
            false,
            RData::Ptr(instance.clone()),
        ));
        let srv = RData::Srv {
            priority: 0,
            weight: 0,
            port,
            target: host.clone(),
        };
        msg.additionals
            .push(Record::new(instance.clone(), ttl, true, srv));
        msg.additionals.push(Record::new(
            instance,
            ttl,
            true,
            RData::Txt(Txt::new().with("fn", "Küche")),
        ));
        msg.additionals.push(Record::new(
            host,
            ttl,
            true,
            RData::A(Ipv4Addr::new(10, 20, 1, 33)),
        ));
        msg
    }

    const DEVICE: Ipv4Addr = Ipv4Addr::new(10, 20, 1, 33);

    #[test]
    fn add_update_remove() {
        let (mut w, rx) = worker();
        let now = Instant::now();
        w.insert(&announcement(120, 8009), DEVICE, now);
        assert!(w.missing().is_empty());
        w.publish();
        let Ok(Event::Added(inst)) = rx.try_recv() else {
            panic!()
        };
        assert_eq!(inst.name, "Chromecast-Audio-1");
        assert_eq!(inst.txt.get_str("fn"), Some("Küche"));
        assert_eq!((inst.addr, inst.port), (IpAddr::V4(DEVICE), 8009));

        w.insert(&announcement(120, 8010), DEVICE, now + GRACE * 2);
        w.publish();
        let Ok(Event::Updated(inst)) = rx.try_recv() else {
            panic!()
        };
        assert_eq!(inst.port, 8010);

        let later = now + GRACE * 3;
        w.insert(&announcement(0, 8010), DEVICE, later);
        w.cache.retain(|c| c.expires > later + GRACE);
        w.publish();
        assert_eq!(
            rx.try_recv(),
            Ok(Event::Removed("Chromecast-Audio-1".into()))
        );
    }

    #[test]
    fn multihomed_host_keeps_one_address() {
        let (mut w, rx) = worker();
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        w.ifaces = vec![
            Iface {
                ip: Ipv4Addr::new(10, 20, 1, 242),
                netmask: mask,
            },
            Iface {
                ip: Ipv4Addr::new(192, 168, 5, 2),
                netmask: mask,
            },
        ];
        let other = Ipv4Addr::new(192, 168, 5, 9);
        let mut on_other = announcement(120, 8009);
        on_other.additionals[2].data = RData::A(other);
        let now = Instant::now();
        for k in 0..4 {
            let t = now + GRACE * 2 * k;
            w.insert(&on_other, other, t);
            w.insert(&announcement(120, 8009), DEVICE, t);
            w.publish();
        }
        let events: Vec<Event> = rx.try_iter().collect();
        assert_eq!(events.len(), 1, "{events:?}");
        let Event::Added(inst) = &events[0] else {
            panic!()
        };
        assert_eq!(inst.addr, IpAddr::V4(DEVICE));
    }

    #[test]
    fn partial_answer_is_resolved() {
        let (mut w, _rx) = worker();
        let mut msg = announcement(120, 8009);
        msg.additionals.clear();
        w.insert(&msg, DEVICE, Instant::now());
        let missing: Vec<u16> = w.missing().iter().map(|q| q.qtype).collect();
        assert_eq!(missing, [TYPE_SRV, TYPE_TXT]);
    }
}
