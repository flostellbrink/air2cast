//! Records channel 0 of an input device as raw mono s16le.
//!
//! usage: record <device-name-part> <seconds> <out.raw>
//! Prints the sample rate, the Unix time of the first sample, and a check
//! that the frame count matches the device clock (no dropped buffers).

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

#[derive(Default)]
struct State {
    samples: Vec<i16>,
    first_capture_unix: Option<f64>,
    first_capture_ns: u128,
    last_capture_ns: u128,
    last_frames: usize,
    last_buffer_start: usize,
    gaps: usize,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: record <device-name-part> <seconds> <out.raw>";
    let want = args.next().expect(usage);
    let secs: u64 = args.next().expect(usage).parse().unwrap();
    let out = args.next().expect(usage);

    let host = cpal::default_host();
    let device = host
        .input_devices()
        .unwrap()
        .find(|d| {
            d.description()
                .is_ok_and(|desc| desc.name().contains(&want))
        })
        .expect("no matching input device");
    let config = device.default_input_config().unwrap();
    let rate = config.sample_rate();
    let channels = config.channels() as usize;
    eprintln!(
        "device {:?}, config {config:?}",
        device.description().unwrap().name()
    );

    let state = Arc::new(Mutex::new(State::default()));
    let st = state.clone();
    let stream = device
        .build_input_stream(
            config.into(),
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs_f64();
                let ts = info.timestamp();
                let capture_ns = ts.capture.as_nanos();
                let mut s = st.lock().unwrap();
                if s.first_capture_unix.is_none() {
                    let lag = ts.callback.duration_since(ts.capture).as_secs_f64();
                    s.first_capture_unix = Some(now - lag);
                    s.first_capture_ns = capture_ns;
                } else {
                    let expected = (s.last_frames as f64 / f64::from(rate) * 1e9) as i128;
                    let actual = (capture_ns - s.first_capture_ns) as i128;
                    if (actual - expected).abs() > 2_000_000 {
                        s.gaps += 1;
                    }
                }
                s.last_capture_ns = capture_ns;
                s.last_buffer_start = s.samples.len();
                for frame in data.chunks_exact(channels) {
                    s.samples.push((frame[0].clamp(-1.0, 1.0) * 32767.0) as i16);
                }
                s.last_frames = s.samples.len();
            },
            |e| eprintln!("stream error: {e}"),
            None,
        )
        .unwrap();
    stream.play().unwrap();
    std::thread::sleep(Duration::from_secs(secs));
    drop(stream);

    let s = state.lock().unwrap();
    let bytes: Vec<u8> = s.samples.iter().flat_map(|x| x.to_le_bytes()).collect();
    std::fs::write(&out, bytes).unwrap();
    let span = (s.last_capture_ns - s.first_capture_ns) as f64 / 1e9;
    println!("rate {rate}");
    println!("effective_rate {:.4}", s.last_buffer_start as f64 / span);
    println!(
        "first_sample_unix {:.6}",
        s.first_capture_unix.unwrap_or(0.0)
    );
    println!(
        "frames {} ({:.3} s)",
        s.samples.len(),
        s.samples.len() as f64 / f64::from(rate)
    );
    println!(
        "device_clock_span {:.3} s, timing gaps {}",
        (s.last_capture_ns - s.first_capture_ns) as f64 / 1e9,
        s.gaps
    );
}
