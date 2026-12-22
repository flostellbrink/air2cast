use air2cast::transcode::{OPUS_FRAME, Transcoder};
use opus_pure::OpusDecoder;

/// The cookie and the packets of an ALAC CAF file.
fn read_caf(data: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let be64 = |b: &[u8]| u64::from_be_bytes(b[..8].try_into().unwrap());
    let (mut cookie, mut sizes, mut audio) = (Vec::new(), Vec::new(), &[][..]);
    let mut pos = 8;
    while pos + 12 <= data.len() {
        let size = be64(&data[pos + 4..]) as usize;
        let body = &data[pos + 12..pos + 12 + size];
        match &data[pos..pos + 4] {
            b"kuki" => cookie = body.to_vec(),
            b"data" => audio = &body[4..],
            b"pakt" => {
                let mut p = 24;
                for _ in 0..be64(body) {
                    let mut size = 0;
                    loop {
                        let b = body[p];
                        p += 1;
                        size = (size << 7) | usize::from(b & 0x7f);
                        if b & 0x80 == 0 {
                            break;
                        }
                    }
                    sizes.push(size);
                }
            }
            _ => {}
        }
        pos += 12 + size;
    }
    let mut offset = 0;
    let packets = sizes
        .iter()
        .map(|&n| {
            offset += n;
            audio[offset - n..offset].to_vec()
        })
        .collect();
    (cookie, packets)
}

#[test]
fn alac_to_opus_keeps_the_level() {
    let (cookie, packets) = read_caf(include_bytes!("data/tone-1k.caf"));
    let mut transcoder = Transcoder::from_cookie(&cookie, 256_000).unwrap();
    let mut opus = Vec::new();
    for packet in &packets {
        transcoder.push(packet, &mut opus).unwrap();
    }
    // 0.25 s of input, less one resampler chunk of 4096 frames.
    assert!(opus.len() >= 15, "{} Opus packets", opus.len());
    assert_level(&opus);
}

/// AirPlay realtime audio: 352 frames per ALAC packet, 16 bits, 44.1 kHz.
#[test]
fn airplay_realtime_alac_to_opus_keeps_the_level() {
    use alac_encoder::{AlacEncoder, FormatDescription};
    let input = FormatDescription::pcm::<i16>(44_100.0, 2);
    let output = FormatDescription::alac(44_100.0, 352, 2);
    let mut encoder = AlacEncoder::new(&output);
    let mut transcoder = Transcoder::airplay(256_000).unwrap();
    let mut packet = vec![0u8; output.max_packet_size()];
    let mut opus = Vec::new();
    let mut n = 0u32;
    for _ in 0..32 {
        let mut pcm = Vec::with_capacity(352 * 4);
        for _ in 0..352 {
            let t = f64::from(n) / 44_100.0;
            let s =
                (0.3 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin() * 32767.0) as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
            n += 1;
        }
        let size = encoder.encode(&input, &pcm, &mut packet);
        transcoder.push(&packet[..size], &mut opus).unwrap();
    }
    // 32 packets of 352 frames are 0.255 s.
    assert!(opus.len() >= 20, "{} Opus packets", opus.len());
    assert_level(&opus);
}

/// Decodes `opus` and checks that it holds a sine of amplitude 0.3.
fn assert_level(opus: &[Vec<u8>]) {
    let mut decoder = OpusDecoder::new(48_000, 2).unwrap();
    let mut pcm = vec![0.0f32; OPUS_FRAME * 2];
    let (mut sum, mut count) = (0.0f64, 0usize);
    // Opus predicts each frame from the one before, so every packet is
    // decoded. The first packets hold the start of the tone after silence.
    for (i, packet) in opus.iter().enumerate() {
        let n = decoder.decode(packet, OPUS_FRAME, &mut pcm).unwrap();
        if i >= 5 {
            for &s in &pcm[..n * 2] {
                sum += f64::from(s) * f64::from(s);
                count += 1;
            }
        }
    }
    let rms_db = 10.0 * (sum / count as f64).log10();
    // A sine of amplitude 0.3 has an RMS level of -13.5 dB.
    assert!((rms_db + 13.47).abs() < 0.5, "RMS level {rms_db:.2} dB");
}
