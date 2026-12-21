//! Sends bursts of SET_VOLUME calls, like a dragged slider, and checks that
//! the device ends at the last level.
//!
//! usage: volumespacing <ip> <steps> <gap-ms>

use std::time::{Duration, Instant};

use air2cast::cast::device::{Device, Event};

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: volumespacing <ip> <steps> <gap-ms>";
    let ip = args.next().expect(usage);
    let steps: u32 = args.next().expect(usage).parse().unwrap();
    let gap: u64 = args.next().expect(usage).parse().unwrap();
    let addr: std::net::SocketAddr = format!("{ip}:8009").parse().unwrap();
    let (device, events) = Device::connect(move || Some(addr)).unwrap();
    let base = device.volume().unwrap().level;
    let t = Instant::now();
    for i in 1..=steps {
        device.set_volume(base + 0.002 * f64::from(i)).unwrap();
        std::thread::sleep(Duration::from_millis(gap));
    }
    let last = base + 0.002 * f64::from(steps);
    let sent = t.elapsed();
    let mut confirmations = 0;
    let reached = loop {
        match events.recv_timeout(Duration::from_secs(3)) {
            Ok(Event::Volume { volume, .. }) => {
                confirmations += 1;
                if (volume.level - last).abs() < 0.0005 {
                    break Some(t.elapsed());
                }
            }
            Ok(_) => {}
            Err(_) => break None,
        }
    };
    println!(
        "{steps} steps {gap} ms apart, sent in {sent:?}, last level reached at {reached:?} \
         after {confirmations} volume events, final {:?}",
        device.volume()
    );
    device.set_volume(base).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    println!("restored {:?}", device.volume());
    device.close();
}
