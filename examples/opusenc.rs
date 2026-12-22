//! Encodes raw PCM (f32 LE, stereo, 48 kHz) to Ogg Opus with opus-pure and
//! prints the encode speed.
//!
//! usage: opusenc <in.f32> <out.opus> <bitrate>

use std::time::Instant;

use opus_pure::{Application, MAX_PACKET_BYTES, OggOpusWriter, OpusEncoder, OpusHead};

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: opusenc <in.f32> <out.opus> <bitrate>";
    let input = args.next().expect(usage);
    let output = args.next().expect(usage);
    let bitrate: i32 = args.next().expect(usage).parse().unwrap();
    let bytes = std::fs::read(input).unwrap();
    let pcm: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    let frame = 480;
    let mut encoder = OpusEncoder::new(48_000, 2, Application::Audio).unwrap();
    encoder.bitrate_bps = bitrate;
    let head = OpusHead::for_encoder(&encoder, 48_000);
    let mut writer = OggOpusWriter::new(Vec::new(), head).unwrap();
    let mut packet = vec![0u8; MAX_PACKET_BYTES];
    let t = Instant::now();
    let mut frames = 0;
    for block in pcm.chunks_exact(frame * 2) {
        let n = encoder.encode(block, frame, &mut packet).unwrap();
        writer.write_packet(&packet[..n]).unwrap();
        frames += 1;
    }
    let elapsed = t.elapsed();
    let audio = f64::from(frames) * frame as f64 / 48_000.0;
    std::fs::write(output, writer.finish().unwrap()).unwrap();
    println!(
        "{frames} frames, {audio:.1} s of audio in {elapsed:?}: {:.1}x real time",
        audio / elapsed.as_secs_f64()
    );
}
