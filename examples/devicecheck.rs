//! Exercises `cast::device` against a real device: status, launch of the
//! audio mirroring app, an AAC OFFER, a volume round trip, and stop.
//!
//! usage: devicecheck <ip>

use std::time::{Duration, Instant};

use air2cast::cast::device::{Device, Event};
use air2cast::cast::streaming::{AUDIO_MIRRORING_APP_ID, Codec, StreamConfig};

fn main() {
    let ip = std::env::args().nth(1).expect("usage: devicecheck <ip>");
    let t = Instant::now();
    let addr: std::net::SocketAddr = format!("{ip}:8009").parse().unwrap();
    let (device, events) = Device::connect(move || Some(addr)).unwrap();
    println!("connected and status in {:?}", t.elapsed());
    let original = device.volume().expect("volume");
    println!("volume {original:?}, app {:?}", device.app());

    let t = Instant::now();
    let app = device.launch(AUDIO_MIRRORING_APP_ID).unwrap();
    println!("launched {} in {:?}", app.app_id, t.elapsed());

    let config = StreamConfig {
        codec: Codec::Aac,
        sample_rate: 44100,
        channels: 2,
        bit_rate: 256_000,
        target_delay_ms: 100,
        ssrc: 1,
    };
    let t = Instant::now();
    let answer = device.offer(&app, &config).unwrap();
    println!("answer {answer:?} in {:?}", t.elapsed());

    let t = Instant::now();
    device.set_volume(original.level + 0.02).unwrap();
    loop {
        match events.recv_timeout(Duration::from_secs(2)) {
            Ok(Event::Volume { volume, ours }) => {
                println!(
                    "volume event {volume:?} ours={ours} after {:?}",
                    t.elapsed()
                );
                break;
            }
            Ok(other) => println!("event {other:?}"),
            Err(e) => panic!("no volume event: {e}"),
        }
    }
    device.set_volume(original.level).unwrap();
    while let Ok(event) = events.recv_timeout(Duration::from_secs(2)) {
        println!("event {event:?}");
        if let Event::Volume { volume, .. } = event
            && (volume.level - original.level).abs() < 0.001
        {
            break;
        }
    }
    device.stop(&app).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while let Ok(event) = events.recv_timeout(deadline - Instant::now()) {
        println!("event {event:?}");
        if event == Event::App(None) {
            break;
        }
    }

    let t = Instant::now();
    device.close();
    let mut reconnected = None;
    while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
        println!("event {event:?} after {:?}", t.elapsed());
        if event == Event::Connected {
            reconnected = Some(t.elapsed());
            break;
        }
    }
    println!(
        "reconnected after {reconnected:?}, volume {:?}",
        device.volume()
    );
}
