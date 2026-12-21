//! Prints mDNS service instances as they appear, change and go away.
//!
//! cargo run --example mdnsbrowse [service type] [seconds]

use std::time::{Duration, Instant};

use air2cast::mdns::{Browser, Event, Instance};

fn show(i: &Instance) -> String {
    let txt: Vec<String> = i
        .txt
        .iter()
        .map(|(k, v)| format!("{k}={}", String::from_utf8_lossy(v)))
        .collect();
    format!(
        "{} at {}:{} ({}) {}",
        i.name,
        i.addr,
        i.port,
        i.host,
        txt.join(" ")
    )
}

fn main() {
    let mut args = std::env::args().skip(1);
    let service = args.next().unwrap_or_else(|| "_googlecast._tcp".into());
    let secs: u64 = args.next().map(|s| s.parse().unwrap()).unwrap_or(5);
    let start = Instant::now();
    let browser = Browser::start(&service).unwrap();
    let deadline = start + Duration::from_secs(secs);
    while let Ok(event) = browser
        .events()
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        match event {
            Event::Added(i) => println!("{ms:>8.1}ms added {}", show(&i)),
            Event::Updated(i) => println!("{ms:>8.1}ms updated {}", show(&i)),
            Event::Removed(name) => println!("{ms:>8.1}ms removed {name}"),
        }
    }
}
