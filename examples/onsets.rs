//! Finds tone onsets in raw mono s16le audio on stdin.
//!
//! usage: onsets <sample-rate> <tone-hz> [threshold-db]
//! Prints the onset time in seconds and the level of each burst.

use std::io::Read;

fn main() {
    let mut args = std::env::args().skip(1);
    let rate: f64 = args.next().expect("sample rate").parse().unwrap();
    let freq: f64 = args.next().expect("tone frequency").parse().unwrap();
    let threshold_db: f64 = args.next().map(|s| s.parse().unwrap()).unwrap_or(-20.0);

    let mut raw = Vec::new();
    std::io::stdin().read_to_end(&mut raw).unwrap();
    let samples: Vec<f64> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| f64::from(i16::from_le_bytes(b)) / 32768.0)
        .collect();

    // Goertzel magnitude over 1 ms windows.
    let win = (rate / 1000.0) as usize;
    let coeff = 2.0 * (2.0 * std::f64::consts::PI * freq / rate).cos();
    let levels: Vec<f64> = samples
        .chunks_exact(win)
        .map(|w| {
            let (mut s1, mut s2) = (0.0, 0.0);
            for &x in w {
                let s0 = x + coeff * s1 - s2;
                s2 = s1;
                s1 = s0;
            }
            let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
            10.0 * (power.sqrt() * 2.0 / win as f64 + 1e-12).log10() * 2.0
        })
        .collect();

    let peak = levels.iter().cloned().fold(f64::MIN, f64::max);
    let floor = {
        let mut sorted = levels.clone();
        sorted.sort_by(f64::total_cmp);
        sorted[sorted.len() / 2]
    };
    let threshold = peak + threshold_db;
    println!("peak {peak:.1} dB, median {floor:.1} dB, threshold {threshold:.1} dB");

    let mut i = 0;
    while i < levels.len() {
        if levels[i] >= threshold {
            let start = i;
            let mut max = levels[i];
            while i < levels.len() && levels[i] >= threshold - 6.0 {
                max = max.max(levels[i]);
                i += 1;
            }
            if i - start >= 20 {
                // Refine to the first sample inside the onset window that exceeds
                // half the burst peak amplitude.
                let amp = 10f64.powf(max / 20.0) * 0.5;
                let base = start.saturating_sub(1) * win;
                let off = samples[base..(start + 2) * win]
                    .iter()
                    .position(|x| x.abs() >= amp)
                    .unwrap_or(win);
                println!(
                    "{:.4} {:.1} dB {} ms",
                    (base + off) as f64 / rate,
                    max,
                    i - start
                );
            }
        } else {
            i += 1;
        }
    }
}
