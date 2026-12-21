//! AirPlay experiment server: advertises a receiver with macOS `dns-sd`,
//! answers GET /info, and logs every other request.
//!
//! usage: apserver <name> <port> <seconds>
//! FEATURES sets the feature bits (default as shairport-sync).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use air2cast::airplay::pairing::{
    Channel, ChannelCipher, Controllers, Identity, PairSetup, PairVerify,
};
use air2cast::plist::{self, Value};
use air2cast::rtsp::{self, Request, Response};

const DEVICE_ID: &str = "02:A2:C0:00:00:01";
const PI: &str = "a2c00000-0000-4000-8000-000000000001";
const PSI: &str = "a2c00000-0000-4000-8000-000000000002";
const MODEL: &str = "air2cast";
const SOURCE_VERSION: &str = "366.0";
const STATUS_FLAGS: u64 = 0x4;

fn unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct Config {
    name: String,
    features: u64,
    identity: Identity,
}

impl Config {
    fn features_txt(&self) -> String {
        format!(
            "0x{:X},0x{:X}",
            self.features & 0xffff_ffff,
            self.features >> 32
        )
    }

    fn airplay_txt(&self) -> Vec<String> {
        vec![
            "acl=0".into(),
            format!("deviceid={DEVICE_ID}"),
            format!("fex={}", base64(&self.features.to_le_bytes())),
            format!("features={}", self.features_txt()),
            format!("flags=0x{STATUS_FLAGS:X}"),
            format!("gid={PI}"),
            "igl=0".into(),
            "gcgl=0".into(),
            format!("model={MODEL}"),
            "protovers=1.1".into(),
            format!("pi={PI}"),
            format!("psi={PSI}"),
            format!("pk={}", hex(&self.identity.public_key())),
            format!("srcvers={SOURCE_VERSION}"),
            "vv=2".into(),
        ]
    }

    fn raop_txt(&self) -> Vec<String> {
        vec![
            "cn=0,1".into(),
            "da=true".into(),
            "et=0,1".into(),
            format!("ft={}", self.features_txt()),
            format!("sf=0x{STATUS_FLAGS:X}"),
            "md=0,1,2".into(),
            format!("am={MODEL}"),
            format!("pk={}", hex(&self.identity.public_key())),
            "tp=UDP".into(),
            "vn=65537".into(),
            format!("vs={SOURCE_VERSION}"),
        ]
    }

    fn info(&self, peer: &str) -> Value {
        let mut txt = Vec::new();
        for entry in self.airplay_txt() {
            txt.push(entry.len() as u8);
            txt.extend_from_slice(entry.as_bytes());
        }
        Value::from([
            ("deviceID", Value::from(DEVICE_ID)),
            ("features", Value::from(self.features)),
            (
                "featuresEx",
                Value::from(base64(&self.features.to_le_bytes())),
            ),
            ("statusFlags", Value::from(STATUS_FLAGS)),
            ("pi", Value::from(PI)),
            ("psi", Value::from(PSI)),
            ("name", Value::from(self.name.as_str())),
            ("model", Value::from(MODEL)),
            ("sourceVersion", Value::from(SOURCE_VERSION)),
            ("protocolVersion", Value::from("1.1")),
            ("pk", Value::from(&self.identity.public_key()[..])),
            ("senderAddress", Value::from(peer)),
            ("initialVolume", Value::from(-15.0)),
            ("vv", Value::from(2u64)),
            ("volumeControlType", Value::from(3u64)),
            ("keepAliveSendStatsAsBody", Value::from(false)),
            ("canRecordScreenStream", Value::from(false)),
            ("screenDemoMode", Value::from(false)),
            (
                "playbackCapabilities",
                Value::from([
                    ("supportsInterstitials", false),
                    ("supportsFPSSecureStop", false),
                    ("supportsUIForAudioOnlyContent", false),
                ]),
            ),
            (
                "supportedFormats",
                Value::from([
                    ("audioStream", Value::from(0x40000u64)),
                    ("bufferStream", Value::from(0xE40000u64)),
                ]),
            ),
            ("txtAirPlay", Value::from(txt)),
        ])
    }
}

fn log_request(peer: &str, req: &Request) {
    println!(
        "{:.3} {peer} {} {} {}",
        unix(),
        req.method,
        req.uri,
        req.version
    );
    for (name, value) in req.headers.iter() {
        println!("    {name}: {value}");
    }
    if req.body.is_empty() {
        return;
    }
    match plist::from_bytes(&req.body) {
        Ok(v) => println!("    body plist: {v:?}"),
        Err(_) => {
            let n = req.body.len().min(96);
            println!("    body {} bytes: {}", req.body.len(), hex(&req.body[..n]));
        }
    }
}

/// Accepts one connection on a new TCP port and logs what arrives on it.
fn tcp_sink(label: &'static str) -> u16 {
    let listener = TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let Ok((mut sock, peer)) = listener.accept() else {
            return;
        };
        println!("{:.3} {label} connection from {peer}", unix());
        let mut chunk = [0u8; 65536];
        let mut total = 0usize;
        let mut next_report = Instant::now();
        loop {
            match sock.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if total == 0 {
                        println!("{:.3} {label} first {n} bytes", unix());
                    }
                    total += n;
                    if Instant::now() >= next_report {
                        println!("{:.3} {label} {total} bytes so far", unix());
                        next_report += Duration::from_secs(2);
                    }
                }
            }
        }
        println!("{:.3} {label} closed after {total} bytes", unix());
    });
    port
}

/// Binds a UDP port and logs the packets that arrive on it.
fn udp_sink(label: &'static str) -> u16 {
    let sock = std::net::UdpSocket::bind(("0.0.0.0", 0)).unwrap();
    let port = sock.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut count = 0usize;
        let mut next_report = Instant::now();
        while let Ok((n, peer)) = sock.recv_from(&mut buf) {
            if count == 0 || label == "control" && count < 20 {
                println!(
                    "{:.3} {label} packet {n} bytes from {peer}: {}",
                    unix(),
                    hex(&buf[..n.min(32)])
                );
            }
            count += 1;
            if Instant::now() >= next_report {
                println!("{:.3} {label} {count} packets so far", unix());
                next_report += Duration::from_secs(2);
            }
        }
    });
    port
}

fn setup(req: &Request, local_ip: &str) -> Value {
    let body = plist::from_bytes(&req.body).unwrap_or(Value::Dict(Vec::new()));
    let Some(streams) = body.get("streams").and_then(Value::as_array) else {
        let event_port = tcp_sink("event");
        return Value::from([
            ("eventPort", Value::from(u64::from(event_port))),
            ("timingPort", Value::from(0u64)),
            (
                "timingPeerInfo",
                Value::from([
                    ("Addresses", Value::from(vec![Value::from(local_ip)])),
                    ("ID", Value::from(local_ip)),
                ]),
            ),
        ]);
    };
    let replies = streams
        .iter()
        .map(|stream| {
            let kind = stream.get("type").and_then(Value::as_u64).unwrap_or(0);
            let data_port = if kind == 103 {
                tcp_sink("buffered-data")
            } else {
                udp_sink("realtime-data")
            };
            Value::from([
                ("type", Value::from(kind)),
                ("dataPort", Value::from(u64::from(data_port))),
                ("controlPort", Value::from(u64::from(udp_sink("control")))),
                ("audioBufferSize", Value::from(8u64 << 20)),
            ])
        })
        .collect();
    Value::from([("streams", Value::Array(replies))])
}

fn respond(
    config: &Config,
    conn: &mut Conn,
    req: &Request,
    peer: &str,
    local_ip: &str,
) -> Response {
    let plist_type = "application/x-apple-binary-plist";
    match (req.method.as_str(), req.uri.as_str()) {
        ("GET", "/info") => Response::for_request(req, 200)
            .with_body(plist_type, plist::to_bytes(&config.info(peer))),
        ("POST", "/pair-setup") => {
            match conn
                .setup
                .handle(&req.body, &config.identity, &mut conn.controllers)
            {
                Ok(body) => {
                    if let Some(secret) = conn.setup.session_secret() {
                        println!("    transient pairing complete");
                        conn.next_cipher = Some(secret.to_vec());
                    }
                    Response::for_request(req, 200)
                        .with_body("application/octet-stream", body)
                }
                Err(r) => {
                    println!("    pair-setup rejected: {:?}", r.error);
                    Response::for_request(req, 200)
                        .with_body("application/octet-stream", r.response)
                }
            }
        }
        ("POST", "/pair-verify") => {
            match conn.verify.handle(&req.body, &config.identity, None) {
                Ok(body) => {
                    if let Some(secret) = conn.verify.shared_secret() {
                        println!("    pair-verify complete");
                        conn.next_cipher = Some(secret.to_vec());
                    }
                    Response::for_request(req, 200)
                        .with_body("application/octet-stream", body)
                }
                Err(r) => {
                    println!("    pair-verify rejected: {:?}", r.error);
                    Response::for_request(req, 200)
                        .with_body("application/octet-stream", r.response)
                }
            }
        }
        ("SETUP", _) => {
            let reply = setup(req, local_ip);
            println!("    setup reply: {reply:?}");
            Response::for_request(req, 200).with_body(plist_type, plist::to_bytes(&reply))
        }
        ("GET_PARAMETER", _) => Response::for_request(req, 200)
            .with_body("text/parameters", b"volume: -15.000000\r\n".to_vec()),
        ("POST", "/fp-setup") => Response::for_request(req, 501),
        _ => Response::for_request(req, 200),
    }
}

struct Conn {
    setup: PairSetup,
    verify: PairVerify,
    controllers: Controllers,
    cipher: Option<ChannelCipher>,
    next_cipher: Option<Vec<u8>>,
}

fn handle(config: &Config, mut sock: TcpStream) {
    let peer = sock.peer_addr().unwrap().to_string();
    let local_ip = sock.local_addr().unwrap().ip().to_string();
    println!("{:.3} connection from {peer}", unix());
    let mut conn = Conn {
        setup: PairSetup::new("3939"),
        verify: PairVerify::new(),
        controllers: Controllers::new(),
        cipher: None,
        next_cipher: None,
    };
    let mut raw = Vec::new();
    let mut plain = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        match sock.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
        match &mut conn.cipher {
            Some(cipher) => loop {
                match cipher.decrypt(&mut raw) {
                    Ok(Some(pt)) => plain.extend_from_slice(&pt),
                    Ok(None) => break,
                    Err(e) => {
                        println!("    decrypt error {e:?}");
                        return;
                    }
                }
            },
            None => plain.append(&mut raw),
        }
        loop {
            let (req, used) = match rtsp::parse_request(&plain) {
                Ok(Some(parsed)) => parsed,
                Ok(None) => break,
                Err(e) => {
                    println!(
                        "    parse error {e}: {}",
                        hex(&plain[..plain.len().min(64)])
                    );
                    return;
                }
            };
            plain.drain(..used);
            log_request(&peer, &req);
            let mut resp = respond(config, &mut conn, &req, &peer, &local_ip);
            resp.headers
                .set("Server", format!("AirTunes/{SOURCE_VERSION}"));
            println!("    -> {}", resp.status);
            let bytes = match &mut conn.cipher {
                Some(cipher) => cipher.encrypt(&resp.to_bytes()),
                None => resp.to_bytes(),
            };
            if sock.write_all(&bytes).is_err() {
                return;
            }
            if let Some(secret) = conn.next_cipher.take() {
                conn.cipher = Some(ChannelCipher::receiver(Channel::Control, &secret));
            }
        }
    }
    println!("{:.3} {peer} closed", unix());
}

fn advertise(config: &Config, port: u16) -> Vec<Child> {
    let raop_name = format!("{}@{}", DEVICE_ID.replace(':', ""), config.name);
    let mut airplay = Command::new("dns-sd");
    airplay.args([
        "-R",
        &config.name,
        "_airplay._tcp",
        "local",
        &port.to_string(),
    ]);
    airplay.args(config.airplay_txt());
    let mut raop = Command::new("dns-sd");
    raop.args(["-R", &raop_name, "_raop._tcp", "local", &port.to_string()]);
    raop.args(config.raop_txt());
    vec![airplay.spawn().unwrap(), raop.spawn().unwrap()]
}

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: apserver <name> <port> <seconds>";
    let name = args.next().expect(usage);
    let port: u16 = args.next().expect(usage).parse().unwrap();
    let secs: u64 = args.next().expect(usage).parse().unwrap();
    let features = std::env::var("FEATURES")
        .map(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap())
        .unwrap_or(0x1_C340_405C_4A00);
    let identity = Identity::from_seed(DEVICE_ID, [0x5a; 32]);
    let config = Box::leak(Box::new(Config {
        name,
        features,
        identity,
    }));

    let listener = TcpListener::bind(("0.0.0.0", port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut children = advertise(config, port);
    println!(
        "{:.3} advertising features {}",
        unix(),
        config.features_txt()
    );

    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        match listener.accept() {
            Ok((sock, _)) => {
                sock.set_nonblocking(false).unwrap();
                let config: &'static Config = config;
                std::thread::spawn(move || handle(config, sock));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    for child in &mut children {
        let _ = child.kill();
        let _ = child.wait();
    }
}
