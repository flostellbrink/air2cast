//! Runs the ALAC packets of a CAF file through `transcode::Transcoder` and
//! writes Ogg Opus, for quality checks with ffmpeg and for streamprobe.
//! Prints the speed.
//!
//! usage: alacprobe <in.caf> <out.opus> <bitrate>
//! Make the input with: ffmpeg -i in.wav -c:a alac -frame_size 352 in.caf

use std::time::Instant;

use air2cast::transcode::{OPUS_FRAME, Transcoder};
use opus_pure::{OggOpusWriter, OpusHead};

fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

/// A CAF variable-length integer, as in the packet table.
fn varint(data: &[u8], pos: &mut usize) -> u64 {
    let mut value = 0u64;
    loop {
        let b = data[*pos];
        *pos += 1;
        value = (value << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return value;
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: alacprobe <in.caf> <out.opus> <bitrate>";
    let data = std::fs::read(args.next().expect(usage)).unwrap();
    let output = args.next().expect(usage);
    let bitrate: i32 = args.next().expect(usage).parse().unwrap();
    assert_eq!(&data[..4], b"caff");
    let (mut cookie, mut sizes, mut audio) = (None, Vec::new(), None);
    let mut pos = 8;
    while pos + 12 <= data.len() {
        let kind = &data[pos..pos + 4];
        let size = be64(&data[pos + 4..]) as usize;
        let body = &data[pos + 12..(pos + 12 + size).min(data.len())];
        match kind {
            b"kuki" => cookie = Some(body.to_vec()),
            b"pakt" => {
                let packets = be64(body);
                let mut p = 24;
                for _ in 0..packets {
                    sizes.push(varint(body, &mut p) as usize);
                }
            }
            b"data" => audio = Some(&body[4..]),
            _ => {}
        }
        pos += 12 + size;
    }
    let mut transcoder =
        Transcoder::from_cookie(&cookie.expect("no kuki chunk"), bitrate).unwrap();
    let mut writer =
        OggOpusWriter::new(Vec::new(), OpusHead::new(2, 44_100).unwrap()).unwrap();
    let audio = audio.expect("no data chunk");
    let mut out = Vec::new();
    let mut offset = 0;
    let t = Instant::now();
    for size in &sizes {
        transcoder
            .push(&audio[offset..offset + size], &mut out)
            .unwrap();
        offset += size;
    }
    let elapsed = t.elapsed();
    for packet in &out {
        writer.write_packet(packet).unwrap();
    }
    std::fs::write(output, writer.finish().unwrap()).unwrap();
    let secs = (out.len() * OPUS_FRAME) as f64 / 48_000.0;
    println!(
        "{} ALAC packets, {} Opus packets, {secs:.1} s of audio in {elapsed:?}: {:.1}x real time",
        sizes.len(),
        out.len(),
        secs / elapsed.as_secs_f64()
    );
}
