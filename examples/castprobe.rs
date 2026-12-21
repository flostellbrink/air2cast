//! Sends messages to `receiver-0` and prints all replies with timestamps.
//!
//! usage: castprobe <ip> <seconds> [<namespace> <payload>]...

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use air2cast::cast::channel::{Channel, NS_CONNECTION, NS_RECEIVER};

fn main() {
    let mut args = std::env::args().skip(1);
    let ip = args
        .next()
        .expect("usage: castprobe <ip> <seconds> [<namespace> <payload>]...");
    let secs: u64 = args.next().map(|s| s.parse().unwrap()).unwrap_or(5);
    let extra: Vec<String> = args.collect();

    let addr: SocketAddr = format!("{ip}:8009").parse().unwrap();
    let start = Instant::now();
    let mut ch = Channel::connect(addr, Duration::from_secs(3)).unwrap();
    let unix_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            * 1e3
    };
    println!("{:.1} connected", unix_ms());

    let mut sends = vec![
        (NS_CONNECTION.to_owned(), r#"{"type":"CONNECT"}"#.to_owned()),
        (
            NS_RECEIVER.to_owned(),
            r#"{"type":"GET_STATUS","requestId":1}"#.to_owned(),
        ),
    ];
    sends.extend(extra.chunks(2).map(|p| (p[0].clone(), p[1].clone())));
    for (ns, payload) in &sends {
        ch.send("sender-0", "receiver-0", ns, payload).unwrap();
        println!("{:.1} > {ns} {payload}", unix_ms());
    }

    let deadline = start + Duration::from_secs(secs);
    while let Some(msg) = ch.recv(deadline).unwrap() {
        println!(
            "{:.1} < {} {} {}",
            unix_ms(),
            msg.source,
            msg.namespace,
            msg.payload
        );
    }
}
