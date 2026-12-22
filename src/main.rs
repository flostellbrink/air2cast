//! air2cast: an AirPlay 2 receiver that plays to a Chromecast Audio.

use std::net::{SocketAddr, TcpListener};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use air2cast::airplay::ptp::Clock;
use air2cast::airplay::receiver::{DEFAULT_FEATURES, Receiver};
use air2cast::airplay::server::{Server, airplay_db};
use air2cast::cast::device::{Device, Event};
use air2cast::mdns::{self, Instance, Responder, Service};
use air2cast::player::Player;
use air2cast::shutdown;

const USAGE: &str = "\
usage: air2cast [--cast <name or id>] [--name <AirPlay name>] [--port <port>] [--no-ptp]

Finds a Chromecast Audio on the network and offers it as an AirPlay speaker.
--cast    picks a Cast device by friendly name or ID (default: the first
          Chromecast Audio found)
--name    the AirPlay speaker name (default: the Cast friendly name)
--port    the RTSP port (default: 7000, or any free port if it is in use)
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
    Ok(options)
}

fn matches(instance: &Instance, wanted: Option<&str>) -> bool {
    let txt = |key| instance.txt.get_str(key).unwrap_or("");
    match wanted {
        Some(w) => txt("fn") == w || txt("id") == w || instance.name == w,
        None => txt("md") == "Chromecast Audio",
    }
}

fn find_cast_device(wanted: Option<&str>) -> Instance {
    let mut timeout = Duration::from_secs(5);
    loop {
        match mdns::find("_googlecast._tcp", timeout, |i| matches(i, wanted)) {
            Ok(Some(instance)) => return instance,
            Ok(None) => eprintln!("no matching Cast device found yet"),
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

fn main() -> ExitCode {
    shutdown::block_signals();
    let options = match parse_args() {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let cast = find_cast_device(options.cast.as_deref());
    let cast_name = cast.txt.get_str("fn").unwrap_or(&cast.name).to_owned();
    let cast_id = cast.txt.get_str("id").unwrap_or(&cast.name).to_owned();
    eprintln!(
        "using Cast device {cast_name} at {}:{}",
        cast.addr, cast.port
    );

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
    let (device, events) = match Device::connect(resolve) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("cannot connect to {cast_name}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let player = Player::new(device);

    let name = options.name.unwrap_or(cast_name);
    let features = std::env::var("AIR2CAST_FEATURES")
        .ok()
        .and_then(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16).ok())
        .unwrap_or(DEFAULT_FEATURES);
    let seed = format!("{cast_id}/{name}");
    let receiver = Arc::new(Receiver::new(&name, seed.as_bytes(), features));
    let listener = match bind(options.port) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen for AirPlay: {e}");
            return ExitCode::FAILURE;
        }
    };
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
    let responder = match Responder::start(&host, services) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot advertise on mDNS: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("AirPlay speaker {name} on port {port}");
    let stopping = player.clone();
    std::thread::spawn(move || {
        shutdown::wait();
        eprintln!("stopping");
        stopping.stop();
        drop(responder);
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
    let server = Arc::new(Server::new(receiver, player.clone(), clock));
    let sender_events = server.events().clone();
    let releaser = server.clone();
    std::thread::spawn(move || {
        for event in events {
            match event {
                Event::Volume {
                    volume,
                    ours: false,
                } => {
                    eprintln!(
                        "device volume changed to {:.1} dB",
                        airplay_db(volume.level, volume.muted)
                    );
                    if !volume.muted {
                        sender_events.set_volume(volume.level);
                    }
                }
                Event::App(app) => {
                    if player.on_app(app.as_ref()) {
                        eprintln!("another Cast app took over: {app:?}");
                        releaser.release_sender();
                    }
                }
                Event::Disconnected => {
                    eprintln!("{:.3} Cast connection lost, reconnecting", unix_now());
                    player.on_disconnected();
                }
                Event::Connected => {
                    eprintln!("{:.3} Cast connection restored", unix_now());
                    player.on_connected();
                }
                Event::Volume { .. } => {}
            }
        }
    });

    if let Err(e) = server.serve(listener) {
        eprintln!("AirPlay server stopped: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
