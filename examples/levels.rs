//! Prints the level of one tone in raw mono s16le audio on stdin.
//!
//! usage: levels <sample-rate> <tone-hz> <window-ms>
//! Each output line is the window start in seconds and the level in dBFS.

use std::io::Read;

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: levels <sample-rate> <tone-hz> <window-ms>";
    let rate: f64 = args.next().expect(usage).parse().unwrap();
    let freq: f64 = args.next().expect(usage).parse().unwrap();
    let window_ms: f64 = args.next().expect(usage).parse().unwrap();

    let mut raw = Vec::new();
    std::io::stdin().read_to_end(&mut raw).unwrap();
    let samples: Vec<f64> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| f64::from(i16::from_le_bytes(b)) / 32768.0)
        .collect();

    let win = (rate * window_ms / 1000.0) as usize;
    let coeff = 2.0 * (2.0 * std::f64::consts::PI * freq / rate).cos();
    for (i, w) in samples.chunks_exact(win).enumerate() {
        let (mut s1, mut s2) = (0.0, 0.0);
        for &x in w {
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0);
        let amplitude = power.sqrt() * 2.0 / win as f64;
        println!(
            "{:.4} {:.2}",
            (i * win) as f64 / rate,
            20.0 * (amplitude + 1e-12).log10()
        );
    }
}
