//! air2cast: AirPlay 2 speakers that play to Cast devices.

use std::collections::HashSet;
use std::net::{SocketAddr, TcpListener};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use air2cast::airplay::ptp::Clock;
use air2cast::airplay::receiver::{DEFAULT_FEATURES, Receiver};
use air2cast::airplay::server::{Server, airplay_db};
use air2cast::cast::device::{Device, Event};
use air2cast::cast::streaming::AUDIO_MIRRORING_APP_ID;
use air2cast::mdns::{self, Browser, Instance, Responder, Service};
use air2cast::player::Player;
use air2cast::shutdown;

const USAGE: &str = "\
usage: air2cast [--cast <name or id> [--name <AirPlay name>] [--port <port>]] [--no-ptp]

Offers each Cast device on the network that can play audio (Chromecast
Audio, Google Home, Nest speakers) as an AirPlay speaker with its name.
--cast    offers only this Cast device, by friendly name or ID
--name    the AirPlay speaker name for --cast (default: the Cast name)
--port    the RTSP port for --cast (default: 7000, or any free port)
--no-ptp  leaves UDP 319 and 320 free, for a sender on the same machine";

struct Options {
    cast: Option<String>,
    name: Option<String>,
    port: Option<u16>,
    no_ptp: bool,
}

fn parse_args() -> Result<Options, String> {
    let mut options = Options {
        cast: None,
        name: None,
        port: None,
        no_ptp: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--cast" => options.cast = Some(value()?),
            "--name" => options.name = Some(value()?),
            "--port" => {
                options.port =
                    Some(value()?.parse().map_err(|_| "bad --port".to_owned())?)
            }
            "--no-ptp" => options.no_ptp = true,
            "-h" | "--help" => return Err(USAGE.to_owned()),
            other => return Err(format!("unknown argument {other}\n\n{USAGE}")),
        }
    }
    if options.cast.is_none() && (options.name.is_some() || options.port.is_some()) {
        return Err(format!("--name and --port need --cast\n\n{USAGE}"));
    }
    Ok(options)
}

fn find_cast_device(wanted: &str) -> Instance {
    let matches = |i: &Instance| {
        let txt = |key| i.txt.get_str(key).unwrap_or("");
        txt("fn") == wanted || txt("id") == wanted || i.name == wanted
    };
    let mut timeout = Duration::from_secs(5);
    loop {
        match mdns::find("_googlecast._tcp", timeout, matches) {
            Ok(Some(instance)) => return instance,
            Ok(None) => eprintln!("no Cast device {wanted} found yet"),
            Err(e) => eprintln!("Cast discovery failed: {e}"),
        }
        timeout = (timeout * 2).min(Duration::from_secs(60));
    }
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn bind(port: Option<u16>) -> std::io::Result<TcpListener> {
    match port {
        Some(port) => TcpListener::bind(("0.0.0.0", port)),
        None => TcpListener::bind(("0.0.0.0", 7000))
            .or_else(|_| TcpListener::bind(("0.0.0.0", 0))),
    }
}

/// What the shutdown must stop: each bridge's player, and its mDNS
/// responder, which sends goodbyes when it is dropped.
type Bridges = Arc<Mutex<Vec<(Player, Responder)>>>;

/// How a bridge starts.
struct Plan {
    name: Option<String>,
    port: Option<u16>,
    /// Skip a device without the audio-only mirroring app.
    check_app: bool,
}

/// Makes `cast` an AirPlay speaker. Returns once the speaker is advertised;
/// it then runs on its own threads.
fn start_bridge(
    cast: &Instance,
    plan: Plan,
    clock: Option<Clock>,
    bridges: &Bridges,
) -> Result<(), String> {
    let cast_name = cast.txt.get_str("fn").unwrap_or(&cast.name).to_owned();
    let cast_id = cast.txt.get_str("id").unwrap_or(&cast.name).to_owned();

    // Attempts alternate between the last known address, which is fast and
    // almost always right, and mDNS, which finds a new address.
    let known = Mutex::new((SocketAddr::new(cast.addr, cast.port), false));
    let id = cast_id.clone();
    let resolve = move || {
        let mut known = known.lock().unwrap();
        known.1 = !known.1;
        if known.1 {
            return Some(known.0);
        }
        let found = mdns::find("_googlecast._tcp", Duration::from_secs(3), |i| {
            i.txt.get_str("id") == Some(id.as_str())
        })
        .ok()?
        .map(|i| SocketAddr::new(i.addr, i.port))?;
        known.0 = found;
        Some(found)
    };
    let (device, events) = Device::connect(resolve)
        .map_err(|e| format!("cannot connect to {cast_name}: {e}"))?;
    if plan.check_app {
        let mut available = None;
        for _ in 0..10 {
            match device.app_available(AUDIO_MIRRORING_APP_ID) {
                Ok(a) => {
                    available = Some(a);
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        }
        if available != Some(true) {
            device.shut_down();
            return Err(match available {
                Some(_) => format!("{cast_name} cannot play Cast audio, skipped"),
                None => format!("{cast_name} does not answer, skipped"),
            });
        }
    }
    let player = Player::new(device);

    let name = plan.name.unwrap_or(cast_name);
    let features = std::env::var("AIR2CAST_FEATURES")
        .ok()
        .and_then(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16).ok())
        .unwrap_or(DEFAULT_FEATURES);
    let seed = format!("{cast_id}/{name}");
    let receiver = Arc::new(Receiver::new(&name, seed.as_bytes(), features));
    let listener =
        bind(plan.port).map_err(|e| format!("{name}: cannot listen for AirPlay: {e}"))?;
    let port = listener.local_addr().map_or(0, |a| a.port());
    let host = format!("air2cast-{}", &receiver.device_id.replace(':', "")[6..]);
    let services = vec![
        Service {
            instance: name.clone(),
            service_type: "_airplay._tcp".into(),
            port,
            txt: receiver.airplay_txt(None),
        },
        Service {
            instance: receiver.raop_instance(),
            service_type: "_raop._tcp".into(),
            port,
            txt: receiver.raop_txt(),
        },
    ];
    let responder = Responder::start(&host, services)
        .map_err(|e| format!("{name}: cannot advertise on mDNS: {e}"))?;
    bridges.lock().unwrap().push((player.clone(), responder));
    eprintln!(
        "AirPlay speaker {name} on port {port}, for Cast device at {}:{}",
        cast.addr, cast.port
    );

    let server = Arc::new(Server::new(receiver, player.clone(), clock));
    let sender_events = server.events().clone();
    let releaser = server.clone();
    let label = name.clone();
    std::thread::spawn(move || {
        for event in events {
            match event {
                Event::Volume {
                    volume,
                    ours: false,
                } => {
                    eprintln!(
                        "{label}: device volume changed to {:.1} dB",
                        airplay_db(volume.level, volume.muted)
                    );
                    if !volume.muted {
                        sender_events.set_volume(volume.level);
                    }
                }
                Event::App(app) => {
                    if player.on_app(app.as_ref()) {
                        eprintln!("{label}: another Cast app took over: {app:?}");
                        releaser.release_sender();
                    }
                }
                Event::Disconnected => {
                    eprintln!("{:.3} {label}: Cast connection lost", unix_now());
                    player.on_disconnected();
                }
                Event::Connected => {
                    eprintln!("{:.3} {label}: Cast connection restored", unix_now());
                    player.on_connected();
                }
                Event::Volume { .. } => {}
            }
        }
    });
    std::thread::spawn(move || {
        if let Err(e) = server.serve(listener) {
            eprintln!("{name}: AirPlay server stopped: {e}");
        }
    });
    Ok(())
}

fn main() -> ExitCode {
    shutdown::block_signals();
    let options = match parse_args() {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let bridges: Bridges = Arc::new(Mutex::new(Vec::new()));
    let stopping = Arc::clone(&bridges);
    std::thread::spawn(move || {
        shutdown::wait();
        eprintln!("stopping");
        let bridges = std::mem::take(&mut *stopping.lock().unwrap());
        for (player, _) in &bridges {
            player.stop();
        }
        drop(bridges);
        std::process::exit(0);
    });

    // A sender on the same machine needs the PTP ports itself.
    let clock = if options.no_ptp {
        None
    } else {
        match Clock::start() {
            Ok(c) => Some(c),
            Err(e) => {
                eprintln!(
                    "PTP ports 319 and 320 are not available ({e}); timing will be approximate"
                );
                None
            }
        }
    };

    if let Some(wanted) = options.cast {
        let cast = find_cast_device(&wanted);
        let plan = Plan {
            name: options.name,
            port: options.port,
            check_app: false,
        };
        if let Err(e) = start_bridge(&cast, plan, clock, &bridges) {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
        loop {
            std::thread::park();
        }
    }

    let browser = match Browser::start("_googlecast._tcp") {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Cast discovery failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut seen = HashSet::new();
    for event in browser.events() {
        let (mdns::Event::Added(cast) | mdns::Event::Updated(cast)) = event else {
            continue;
        };
        let id = cast.txt.get_str("id").unwrap_or(&cast.name).to_owned();
        if !seen.insert(id) {
            continue;
        }
        let (clock, bridges) = (clock.clone(), Arc::clone(&bridges));
        std::thread::spawn(move || {
            let plan = Plan {
                name: None,
                port: None,
                check_app: true,
            };
            if let Err(e) = start_bridge(&cast, plan, clock, &bridges) {
                eprintln!("{e}");
            }
        });
    }
    ExitCode::SUCCESS
}
