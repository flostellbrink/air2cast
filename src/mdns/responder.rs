use std::cmp::Ordering as Cmp;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::dns::{
    Message, Name, Question, RData, Record, TYPE_A, TYPE_ANY, TYPE_SRV, TYPE_TXT, Txt,
};
use super::net::{self, Iface, MAX_PACKET, PORT};

const HOST_TTL: u32 = 120;
const SERVICE_TTL: u32 = 4500;
/// RFC 6762 section 6.7 caps TTLs in replies to one-shot queriers.
const LEGACY_TTL: u32 = 10;
const PROBES: u32 = 3;
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
/// Wait after losing a simultaneous-probe tiebreak (RFC 6762 section 8.2).
const PROBE_DEFER: Duration = Duration::from_secs(1);
/// Unsolicited announcements, relative to the end of probing.
const ANNOUNCE: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
];
const MIN_REPEAT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct Service {
    /// The instance label shown to users, for example `Küche`.
    pub instance: String,
    /// For example `_airplay._tcp`.
    pub service_type: String,
    pub port: u16,
    pub txt: Txt,
}

/// Advertises services on every IPv4 interface until dropped. Dropping it
/// sends goodbye packets.
pub struct Responder {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Responder {
    /// `host` is the bare host label, published as `<host>.local`. Names
    /// that another device already uses are replaced by `<host>-2` and
    /// `<instance> (2)` and so on; see [`Self::host`] and [`Self::instance`].
    pub fn start(host: &str, services: Vec<Service>) -> io::Result<Self> {
        let invalid = |what: &str| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid mDNS {what}"))
        };
        let host_base = host
            .trim_end_matches('.')
            .trim_end_matches(".local")
            .to_owned();
        if host_base.contains('.') || !local(&host_base).is_valid() {
            return Err(invalid("host name"));
        }
        let mut svcs = Vec::with_capacity(services.len());
        for s in services {
            let service = service_name(&s.service_type);
            let instance = service.prepend(&s.instance);
            if !instance.is_valid() || service.label_count() != 3 {
                return Err(invalid("service"));
            }
            svcs.push(Svc {
                base: s.instance,
                renames: 0,
                instance,
                service,
                port: s.port,
                txt: s.txt,
            });
        }
        let sock = net::bind()?;
        let recv = sock.try_clone()?;
        let now = Instant::now();
        let mut state = State {
            sock,
            host: local(&host_base),
            host_base,
            host_renames: 0,
            services: svcs,
            ifaces: Vec::new(),
            phase: Phase::Probing {
                sent: 0,
                next: now + net::PRIME_DELAY + net::jitter(PROBE_INTERVAL),
            },
            announce: Vec::new(),
            sent: HashMap::new(),
            next_poll: now,
        };
        state.poll_ifaces(now);
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            stop: AtomicBool::new(false),
        });
        let worker = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("mdns-responder".into())
            .spawn(move || run(&worker, &recv))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn host(&self) -> String {
        self.shared
            .lock()
            .host
            .first()
            .unwrap_or_default()
            .to_owned()
    }

    pub fn instance(&self, service_type: &str) -> Option<String> {
        let service = service_name(service_type);
        let st = self.shared.lock();
        st.services
            .iter()
            .find(|s| s.service == service)
            .and_then(|s| s.instance.first().map(str::to_owned))
    }

    /// Replaces the TXT record of the service with `service_type` and
    /// announces it at once. Does nothing for an unknown service type.
    pub fn set_txt(&self, service_type: &str, txt: Txt) {
        let service = service_name(service_type);
        let mut st = self.shared.lock();
        let Some(svc) = st.services.iter_mut().find(|s| s.service == service) else {
            return;
        };
        if svc.txt == txt {
            return;
        }
        svc.txt = txt;
        if matches!(st.phase, Phase::Running) {
            let now = Instant::now();
            st.announce_now();
            st.announce.push(now + MIN_REPEAT);
        }
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.shared.lock().goodbye();
    }
}

struct Shared {
    state: Mutex<State>,
    stop: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn run(shared: &Shared, sock: &UdpSocket) {
    let mut buf = vec![0u8; 9000];
    while !shared.stop.load(Ordering::Relaxed) {
        let mut st = shared.lock();
        st.tick(Instant::now());
        let wait = st.next_deadline().saturating_duration_since(Instant::now());
        drop(st);
        let _ =
            sock.set_read_timeout(Some(wait.clamp(Duration::from_millis(1), net::TICK)));
        if let Some((n, src)) = net::recv(sock, &mut buf)
            && let Some(msg) = Message::decode(&buf[..n])
        {
            shared.lock().handle(&msg, src, Instant::now());
        }
    }
}

fn local(label: &str) -> Name {
    Name::parse("local").prepend(label)
}

fn service_name(service_type: &str) -> Name {
    Name::parse(
        service_type
            .trim_end_matches('.')
            .trim_end_matches(".local"),
    )
    .append("local")
}

fn services_name() -> Name {
    Name::parse("_services._dns-sd._udp.local")
}

/// `base` with `suffix`, shortened so the result fits in one label.
fn label(base: &str, suffix: &str) -> String {
    let mut end = base.len().min(63 - suffix.len());
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &base[..end])
}

struct Svc {
    base: String,
    renames: u32,
    instance: Name,
    service: Name,
    port: u16,
    txt: Txt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Probing { sent: u32, next: Instant },
    Running,
}

struct State {
    sock: UdpSocket,
    host_base: String,
    host_renames: u32,
    host: Name,
    services: Vec<Svc>,
    ifaces: Vec<Iface>,
    phase: Phase,
    announce: Vec<Instant>,
    /// When each record was last multicast on an interface, keyed by interface address, name and type.
    sent: HashMap<(Ipv4Addr, Name, u16), Instant>,
    next_poll: Instant,
}

impl State {
    fn tick(&mut self, now: Instant) {
        if now >= self.next_poll {
            self.poll_ifaces(now);
        }
        if let Phase::Probing { sent, next } = self.phase
            && now >= next
        {
            if sent < PROBES {
                self.send_probe();
                self.phase = Phase::Probing {
                    sent: sent + 1,
                    next: now + PROBE_INTERVAL,
                };
            } else {
                self.phase = Phase::Running;
                self.announce = ANNOUNCE.iter().map(|d| now + *d).collect();
            }
        }
        if self.phase == Phase::Running && self.announce.iter().any(|t| *t <= now) {
            self.announce.retain(|t| *t > now);
            self.announce_now();
        }
    }

    fn next_deadline(&self) -> Instant {
        let mut next = self.next_poll;
        if let Phase::Probing { next: probe, .. } = self.phase {
            next = next.min(probe);
        }
        self.announce.iter().fold(next, |a, b| a.min(*b))
    }

    fn poll_ifaces(&mut self, now: Instant) {
        self.next_poll = now + net::IFACE_POLL;
        let ifaces = net::interfaces();
        net::join(&self.sock, &ifaces);
        if ifaces == self.ifaces {
            return;
        }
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
        if self.phase == Phase::Running {
            let first = now + net::PRIME_DELAY;
            self.announce = vec![first, first + MIN_REPEAT];
        }
    }

    /// Records for answers and announcements; address records only for `iface` if given.
    fn records(&self, iface: Option<&Iface>) -> Vec<Record> {
        let mut out: Vec<Record> = Vec::new();
        for s in &self.services {
            let srv = RData::Srv {
                priority: 0,
                weight: 0,
                port: s.port,
                target: self.host.clone(),
            };
            for r in [
                Record::new(
                    s.service.clone(),
                    SERVICE_TTL,
                    false,
                    RData::Ptr(s.instance.clone()),
                ),
                Record::new(
                    services_name(),
                    SERVICE_TTL,
                    false,
                    RData::Ptr(s.service.clone()),
                ),
                Record::new(s.instance.clone(), HOST_TTL, true, srv),
                Record::new(
                    s.instance.clone(),
                    SERVICE_TTL,
                    true,
                    RData::Txt(s.txt.clone()),
                ),
            ] {
                if !out.iter().any(|o| o.same(&r)) {
                    out.push(r);
                }
            }
        }
        for i in self.ifaces.iter().filter(|i| iface.is_none_or(|f| f == *i)) {
            out.push(Record::new(
                self.host.clone(),
                HOST_TTL,
                true,
                RData::A(i.ip),
            ));
        }
        out
    }

    /// NSEC records stating which types exist for the names this responder owns.
    fn nsecs(&self) -> Vec<Record> {
        let nsec = |name: &Name, ttl, types| {
            Record::new(
                name.clone(),
                ttl,
                true,
                RData::Nsec {
                    next: name.clone(),
                    types,
                },
            )
        };
        let mut out = vec![nsec(&self.host, HOST_TTL, vec![TYPE_A])];
        out.extend(
            self.services
                .iter()
                .map(|s| nsec(&s.instance, HOST_TTL, vec![TYPE_TXT, TYPE_SRV])),
        );
        out
    }

    /// Builds the response to `query` with the address records of `iface`,
    /// leaving out known answers (RFC 6762 section 7.1).
    fn answer(&self, query: &Message, iface: Option<&Iface>) -> Message {
        let records = self.records(iface);
        let nsecs = self.nsecs();
        let known = |r: &Record| {
            query
                .answers
                .iter()
                .any(|k| k.same(r) && k.ttl >= r.ttl / 2)
        };
        let mut resp = Message::response();
        for q in &query.questions {
            let mut matched = false;
            for r in records.iter().filter(|r| q.matches(r)) {
                matched = true;
                if !known(r) && !resp.answers.contains(r) {
                    resp.answers.push(r.clone());
                }
            }
            if !matched
                && let Some(n) = nsecs.iter().find(|n| n.name == q.name)
                && !resp.answers.contains(n)
            {
                resp.answers.push(n.clone());
            }
        }
        let related = |name: &Name| -> Vec<&Record> {
            records
                .iter()
                .chain(&nsecs)
                .filter(|r| r.name == *name)
                .collect()
        };
        let mut extra: Vec<&Record> = Vec::new();
        for a in &resp.answers {
            match &a.data {
                RData::Ptr(target) if a.name != services_name() => {
                    for r in related(target) {
                        extra.push(r);
                        if let RData::Srv { target, .. } = &r.data {
                            extra.extend(related(target));
                        }
                    }
                }
                RData::Srv { target, .. } => extra.extend(related(target)),
                _ => {}
            }
        }
        for r in extra {
            if !known(r) && !resp.answers.contains(r) && !resp.additionals.contains(r) {
                resp.additionals.push(r.clone());
            }
        }
        resp
    }

    fn handle(&mut self, msg: &Message, src: SocketAddrV4, now: Instant) {
        if msg.is_response() {
            self.check_conflicts(msg, now);
            return;
        }
        if matches!(self.phase, Phase::Probing { .. }) {
            self.check_probe(msg, now);
            return;
        }
        if msg.questions.is_empty() {
            return;
        }
        let src_ip = *src.ip();
        let iface = self.ifaces.iter().find(|i| i.contains(src_ip)).copied();
        if src.port() != PORT {
            let mut resp = self.answer(msg, iface.as_ref());
            if resp.answers.is_empty() {
                return;
            }
            resp.id = msg.id;
            resp.questions = msg.questions.clone();
            for r in resp.answers.iter_mut().chain(&mut resp.additionals) {
                r.unique = false;
                r.ttl = r.ttl.min(LEGACY_TTL);
            }
            self.unicast(&resp, src);
            return;
        }
        // Unicast replies to this host could reach another socket on port
        // 5353 instead of the querier, so local queriers get multicast.
        let own = self.ifaces.iter().any(|i| i.ip == src_ip);
        if !own && msg.questions.iter().all(|q| q.unicast) {
            let resp = self.answer(msg, iface.as_ref());
            if !resp.answers.is_empty() {
                self.unicast(&resp, src);
            }
            return;
        }
        let probe = !msg.authorities.is_empty();
        let targets = match iface {
            Some(i) => vec![i],
            None => self.ifaces.clone(),
        };
        for i in targets {
            let mut resp = self.answer(msg, Some(&i));
            if !probe {
                resp.answers.retain(|r| {
                    self.sent
                        .get(&(i.ip, r.name.clone(), r.rtype()))
                        .is_none_or(|t| now.duration_since(*t) >= MIN_REPEAT)
                });
            }
            if !resp.answers.is_empty() {
                self.multicast(&i, &resp, now);
            }
        }
    }

    /// A response carrying a different SRV for one of our instances or an
    /// address of our host that is not ours means another device holds the
    /// name (RFC 6762 section 9).
    fn check_conflicts(&mut self, msg: &Message, now: Instant) {
        let mut taken = Vec::new();
        for r in msg
            .answers
            .iter()
            .chain(&msg.authorities)
            .chain(&msg.additionals)
        {
            if r.ttl == 0 {
                continue;
            }
            let conflict = match &r.data {
                RData::A(ip) => {
                    r.name == self.host && !self.ifaces.iter().any(|i| i.ip == *ip)
                }
                RData::Srv { port, target, .. } => self.services.iter().any(|s| {
                    s.instance == r.name && (s.port != *port || *target != self.host)
                }),
                _ => false,
            };
            if conflict && !taken.contains(&r.name) {
                taken.push(r.name.clone());
            }
        }
        for name in taken {
            self.rename(&name, now);
        }
    }

    /// Simultaneous probe tiebreaking (RFC 6762 section 8.2): the side with
    /// the lexicographically later records keeps the name.
    fn check_probe(&mut self, msg: &Message, now: Instant) {
        let sorted = |mut v: Vec<(u16, Vec<u8>)>| {
            v.sort();
            v
        };
        let ours = self.probe_records();
        for name in self.probe_names() {
            let theirs: Vec<_> = msg
                .authorities
                .iter()
                .filter(|r| r.name == name)
                .map(|r| (r.rtype(), r.data.canonical()))
                .collect();
            if theirs.is_empty() {
                continue;
            }
            let mine = ours
                .iter()
                .filter(|r| r.name == name)
                .map(|r| (r.rtype(), r.data.canonical()))
                .collect();
            if sorted(mine).cmp(&sorted(theirs)) == Cmp::Less {
                self.phase = Phase::Probing {
                    sent: 0,
                    next: now + PROBE_DEFER,
                };
                return;
            }
        }
    }

    fn rename(&mut self, name: &Name, now: Instant) {
        if *name == self.host {
            self.host_renames += 1;
            self.host = local(&label(
                &self.host_base,
                &format!("-{}", self.host_renames + 1),
            ));
        }
        for s in self.services.iter_mut().filter(|s| s.instance == *name) {
            s.renames += 1;
            s.instance = s
                .service
                .prepend(&label(&s.base, &format!(" ({})", s.renames + 1)));
        }
        self.announce.clear();
        self.phase = Phase::Probing {
            sent: 0,
            next: now + PROBE_INTERVAL,
        };
    }

    fn probe_names(&self) -> Vec<Name> {
        let mut names = vec![self.host.clone()];
        names.extend(self.services.iter().map(|s| s.instance.clone()));
        names
    }

    /// Every unique record, with the addresses of all interfaces so that the
    /// probes sent on each interface are identical.
    fn probe_records(&self) -> Vec<Record> {
        self.records(None)
            .into_iter()
            .filter(|r| r.unique)
            .collect()
    }

    /// Probes ask for multicast replies: a unicast reply could be delivered
    /// to the system responder's socket instead of this one.
    fn send_probe(&self) {
        let mut msg = Message::default();
        for name in self.probe_names() {
            msg.questions.push(Question {
                name,
                qtype: TYPE_ANY,
                unicast: false,
            });
        }
        msg.authorities = self.probe_records();
        let packets = msg.encode_split(MAX_PACKET);
        for i in &self.ifaces {
            net::multicast(&self.sock, i, &packets);
        }
    }

    fn announce_now(&mut self) {
        let now = Instant::now();
        for i in self.ifaces.clone() {
            let mut msg = Message::response();
            msg.answers = self.records(Some(&i));
            msg.additionals = self.nsecs();
            self.multicast(&i, &msg, now);
        }
    }

    fn goodbye(&self) {
        if self.phase != Phase::Running {
            return;
        }
        for i in &self.ifaces {
            let mut msg = Message::response();
            msg.answers = self.records(Some(i));
            for r in &mut msg.answers {
                r.ttl = 0;
            }
            net::multicast(&self.sock, i, &msg.encode_split(MAX_PACKET));
        }
    }

    fn multicast(&mut self, iface: &Iface, msg: &Message, now: Instant) {
        net::multicast(&self.sock, iface, &msg.encode_split(MAX_PACKET));
        for r in msg.answers.iter().chain(&msg.additionals) {
            self.sent.insert((iface.ip, r.name.clone(), r.rtype()), now);
        }
    }

    fn unicast(&self, msg: &Message, dst: SocketAddrV4) {
        for p in msg.encode_split(MAX_PACKET) {
            let _ = self.sock.send_to(&p, dst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::dns::{TYPE_AAAA, TYPE_NSEC, TYPE_PTR};
    use super::*;

    fn state() -> State {
        let host = local("air2cast");
        let service = service_name("_airplay._tcp");
        State {
            sock: UdpSocket::bind("127.0.0.1:0").unwrap(),
            host_base: "air2cast".into(),
            host_renames: 0,
            host,
            services: vec![Svc {
                base: "Küche".into(),
                renames: 0,
                instance: service.prepend("Küche"),
                service,
                port: 7000,
                txt: Txt::new().with("deviceid", "AA:BB:CC:DD:EE:FF"),
            }],
            ifaces: vec![
                Iface {
                    ip: Ipv4Addr::new(10, 20, 1, 242),
                    netmask: Ipv4Addr::new(255, 255, 255, 0),
                },
                Iface {
                    ip: Ipv4Addr::new(192, 168, 1, 2),
                    netmask: Ipv4Addr::new(255, 255, 255, 0),
                },
            ],
            phase: Phase::Running,
            announce: Vec::new(),
            sent: HashMap::new(),
            next_poll: Instant::now() + Duration::from_secs(60),
        }
    }

    fn query(name: &str, qtype: u16) -> Message {
        let mut msg = Message::default();
        msg.questions.push(Question {
            name: Name::parse(name),
            qtype,
            unicast: false,
        });
        msg
    }

    fn types(records: &[Record]) -> Vec<u16> {
        records.iter().map(Record::rtype).collect()
    }

    #[test]
    fn browse_answer_includes_resolution() {
        let st = state();
        let iface = st.ifaces[0];
        let resp = st.answer(&query("_airplay._tcp.local", TYPE_PTR), Some(&iface));
        assert!(resp.is_response());
        assert_eq!(types(&resp.answers), [TYPE_PTR]);
        let mut extra = types(&resp.additionals);
        extra.sort();
        assert_eq!(extra, [TYPE_A, TYPE_TXT, TYPE_SRV, TYPE_NSEC, TYPE_NSEC]);
        assert!(resp.additionals.contains(&Record::new(
            st.host.clone(),
            HOST_TTL,
            true,
            RData::A(iface.ip)
        )));
        assert!(
            !resp
                .additionals
                .iter()
                .any(|r| r.data == RData::A(st.ifaces[1].ip))
        );
        let wire = resp.encode();
        assert_eq!(Message::decode(&wire).unwrap(), resp);
    }

    #[test]
    fn known_answers_are_suppressed() {
        let st = state();
        let mut q = query("_airplay._tcp.local", TYPE_PTR);
        let ptr = st.records(None).remove(0);
        q.answers.push(Record {
            ttl: SERVICE_TTL / 2 + 1,
            ..ptr.clone()
        });
        assert!(st.answer(&q, None).answers.is_empty());
        q.answers[0].ttl = SERVICE_TTL / 2 - 1;
        assert_eq!(st.answer(&q, None).answers, [ptr]);
    }

    #[test]
    fn missing_type_gets_nsec() {
        let st = state();
        let resp = st.answer(&query("air2cast.local", TYPE_AAAA), None);
        assert_eq!(
            resp.answers,
            [Record::new(
                st.host.clone(),
                HOST_TTL,
                true,
                RData::Nsec {
                    next: st.host.clone(),
                    types: vec![TYPE_A]
                }
            )]
        );
        assert!(
            st.answer(&query("other.local", TYPE_A), None)
                .answers
                .is_empty()
        );
    }

    #[test]
    fn service_enumeration() {
        let st = state();
        let resp = st.answer(&query("_services._dns-sd._udp.local", TYPE_PTR), None);
        assert_eq!(resp.answers.len(), 1);
        assert_eq!(
            resp.answers[0].data,
            RData::Ptr(service_name("_airplay._tcp"))
        );
        assert!(resp.additionals.is_empty());
    }

    #[test]
    fn conflicting_srv_renames_instance() {
        let mut st = state();
        let mut msg = Message::response();
        let srv = RData::Srv {
            priority: 0,
            weight: 0,
            port: 7000,
            target: local("other"),
        };
        msg.answers.push(Record::new(
            st.services[0].instance.clone(),
            HOST_TTL,
            true,
            srv,
        ));
        st.check_conflicts(&msg, Instant::now());
        assert_eq!(st.services[0].instance.first(), Some("Küche (2)"));
        assert!(matches!(st.phase, Phase::Probing { sent: 0, .. }));

        let mut st = state();
        let mut own = Message::response();
        own.answers = st.records(None);
        st.check_conflicts(&own, Instant::now());
        assert_eq!(st.phase, Phase::Running);
    }

    #[test]
    fn foreign_address_renames_host() {
        let mut st = state();
        let mut msg = Message::response();
        msg.answers.push(Record::new(
            st.host.clone(),
            HOST_TTL,
            true,
            RData::A(Ipv4Addr::new(10, 20, 1, 9)),
        ));
        st.check_conflicts(&msg, Instant::now());
        assert_eq!(st.host, local("air2cast-2"));
    }

    #[test]
    fn probe_tiebreak() {
        let mut st = state();
        let now = Instant::now();
        st.phase = Phase::Probing { sent: 1, next: now };
        let mut probe = Message {
            authorities: st.probe_records(),
            ..Message::default()
        };
        st.check_probe(&probe, now);
        assert_eq!(st.phase, Phase::Probing { sent: 1, next: now });

        let name = st.services[0].instance.clone();
        let mut instance = st.probe_records();
        instance.retain(|r| r.name == name);
        let with_port = |port| {
            let mut records = instance.clone();
            for r in &mut records {
                if let RData::Srv { port: p, .. } = &mut r.data {
                    *p = port;
                }
            }
            records
        };
        probe.authorities = with_port(1);
        st.check_probe(&probe, now);
        assert_eq!(st.phase, Phase::Probing { sent: 1, next: now });
        probe.authorities = with_port(9000);
        st.check_probe(&probe, now);
        assert_eq!(
            st.phase,
            Phase::Probing {
                sent: 0,
                next: now + PROBE_DEFER
            }
        );
    }

    #[test]
    fn labels_are_shortened() {
        let long = "ü".repeat(40);
        let l = label(&long, " (2)");
        assert!(l.len() <= 63);
        assert!(l.ends_with(" (2)"));
    }
}
