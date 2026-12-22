//! Sends several OFFERs through `cast::device` to the running audio
//! mirroring app, as a new session on the same app would, and prints the
//! time of each ANSWER.
//!
//! usage: reoffer <ip> <count>

use std::time::{Duration, Instant};

use air2cast::cast::device::Device;
use air2cast::cast::streaming::{AUDIO_MIRRORING_APP_ID, Codec, StreamConfig};

fn main() {
    let mut args = std::env::args().skip(1);
    let ip = args.next().expect("usage: reoffer <ip> <count>");
    let count: usize = args.next().map_or(3, |c| c.parse().unwrap());
    let addr: std::net::SocketAddr = format!("{ip}:8009").parse().unwrap();
    let (device, _events) = Device::connect(move || Some(addr)).unwrap();
    let t = Instant::now();
    let app = device.launch(AUDIO_MIRRORING_APP_ID).unwrap();
    println!("launched in {:?}: {}", t.elapsed(), app.session_id);
    let config = StreamConfig {
        codec: Codec::Aac,
        sample_rate: 48_000,
        channels: 2,
        bit_rate: 256_000,
        target_delay_ms: 100,
        ssrc: 1,
    };
    for i in 0..count {
        let t = Instant::now();
        match device.offer(&app, &config) {
            Ok(answer) => println!(
                "offer {i}: answer in {:?}, port {}",
                t.elapsed(),
                answer.udp_port
            ),
            Err(e) => println!("offer {i}: {e} after {:?}", t.elapsed()),
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    device.stop(&app).unwrap();
}
