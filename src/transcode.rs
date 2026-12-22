//! ALAC to Opus for audio that the Chromecast cannot play as it is: decode,
//! resample to 48 kHz (Opus takes no 44.1 kHz input) and encode in 10 ms
//! frames.

use std::fmt;

use opus_pure::{Application, MAX_PACKET_BYTES, OpusEncoder};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable, Async, FixedAsync, Resampler, SincInterpolationParameters};

pub const OPUS_RATE: u32 = 48_000;
/// Samples per channel in one Opus frame (10 ms).
pub const OPUS_FRAME: usize = 480;
const CHANNELS: usize = 2;
/// The resampler can change its ratio by this much, for drift correction.
const MAX_RELATIVE_RATIO: f64 = 1.001;

#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

fn error(e: impl fmt::Display) -> Error {
    Error(e.to_string())
}

/// One 10 ms Opus packet of stereo silence.
pub fn silent_frame() -> &'static [u8] {
    static FRAME: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    FRAME.get_or_init(|| {
        let mut encoder =
            OpusEncoder::new(OPUS_RATE as i32, CHANNELS, Application::Audio)
                .expect("Opus encoder for 48 kHz stereo");
        let mut packet = vec![0; MAX_PACKET_BYTES];
        let n = encoder
            .encode(&[0.0; OPUS_FRAME * CHANNELS], OPUS_FRAME, &mut packet)
            .expect("encode silence");
        packet.truncate(n);
        packet
    })
}

pub struct Transcoder {
    decoder: alac::Decoder,
    resampler: Async<f32>,
    encoder: OpusEncoder,
    decoded: Vec<i32>,
    /// Interleaved input at the ALAC rate, waiting for a full resampler chunk.
    input: Vec<f32>,
    /// Interleaved output at 48 kHz, waiting for a full Opus frame.
    output: Vec<f32>,
    chunk: Vec<f32>,
    packet: Vec<u8>,
    scale: f32,
}

impl Transcoder {
    /// The ALAC stream of AirPlay 2 realtime audio: 352 frames per packet,
    /// 16 bits, stereo, 44.1 kHz. SETUP does not describe it.
    pub fn airplay(bitrate: i32) -> Result<Self, Error> {
        let fmtp = "352 0 16 40 10 14 2 255 0 0 44100";
        Self::new(
            alac::StreamInfo::from_sdp_format_parameters(fmtp).map_err(error)?,
            bitrate,
        )
    }

    /// `cookie` is the ALAC magic cookie (`ALACSpecificConfig`).
    pub fn from_cookie(cookie: &[u8], bitrate: i32) -> Result<Self, Error> {
        Self::new(
            alac::StreamInfo::from_cookie(cookie).map_err(error)?,
            bitrate,
        )
    }

    fn new(info: alac::StreamInfo, bitrate: i32) -> Result<Self, Error> {
        if info.channels() as usize != CHANNELS {
            return Err(Error(format!("{} channels, not 2", info.channels())));
        }
        let rate = f64::from(info.sample_rate());
        let chunk = info.max_frames_per_packet() as usize;
        let params = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: Some(0.95),
            oversampling_factor: 128,
            interpolation: rubato::SincInterpolationType::Linear,
            window: rubato::WindowFunction::BlackmanHarris2,
        };
        let resampler = Async::<f32>::new_sinc(
            f64::from(OPUS_RATE) / rate,
            MAX_RELATIVE_RATIO,
            &params,
            chunk,
            CHANNELS,
            FixedAsync::Input,
        )
        .map_err(error)?;
        let mut encoder =
            OpusEncoder::new(OPUS_RATE as i32, CHANNELS, Application::Audio)
                .map_err(error)?;
        encoder.bitrate_bps = bitrate;
        let chunk_out = resampler.output_frames_max() * CHANNELS;
        Ok(Self {
            decoded: vec![0; info.max_samples_per_packet() as usize],
            // The decoder left-justifies samples of any bit depth in an i32.
            scale: 1.0 / 2_147_483_648.0,
            decoder: alac::Decoder::new(info),
            resampler,
            encoder,
            input: Vec::new(),
            output: Vec::new(),
            chunk: vec![0.0; chunk_out],
            packet: vec![0; MAX_PACKET_BYTES],
        })
    }

    /// The delay of the resampler, in output frames.
    pub fn output_delay(&self) -> usize {
        self.resampler.output_delay()
    }

    /// Plays the audio this much faster (above 1) or slower, within 0.1%.
    pub fn set_speed(&mut self, speed: f64) -> Result<(), Error> {
        self.resampler
            .set_resample_ratio_relative(1.0 / speed, true)
            .map_err(error)
    }

    /// Decodes one ALAC packet and appends each complete 10 ms Opus packet
    /// to `out`.
    pub fn push(&mut self, packet: &[u8], out: &mut Vec<Vec<u8>>) -> Result<(), Error> {
        let samples = self
            .decoder
            .decode_packet(packet, &mut self.decoded)
            .map_err(error)?;
        self.input
            .extend(samples.iter().map(|&s| s as f32 * self.scale));
        self.process(out)
    }

    /// Adds `frames` frames of silence at the input rate, for a lost packet,
    /// so that the output keeps its timeline.
    pub fn push_silence(
        &mut self,
        frames: usize,
        out: &mut Vec<Vec<u8>>,
    ) -> Result<(), Error> {
        self.input.resize(self.input.len() + frames * CHANNELS, 0.0);
        self.process(out)
    }

    fn process(&mut self, out: &mut Vec<Vec<u8>>) -> Result<(), Error> {
        loop {
            let need = self.resampler.input_frames_next();
            if self.input.len() < need * CHANNELS {
                break;
            }
            let input =
                InterleavedSlice::new(&self.input, CHANNELS, need).map_err(error)?;
            let capacity = self.chunk.len() / CHANNELS;
            let mut chunk =
                InterleavedSlice::new_mut(&mut self.chunk, CHANNELS, capacity)
                    .map_err(error)?;
            let (read, written) = self
                .resampler
                .process_into_buffer(&input, &mut chunk, None)
                .map_err(error)?;
            self.input.drain(..read * CHANNELS);
            self.output
                .extend_from_slice(&self.chunk[..written * CHANNELS]);
        }
        while self.output.len() >= OPUS_FRAME * CHANNELS {
            let n = self
                .encoder
                .encode(
                    &self.output[..OPUS_FRAME * CHANNELS],
                    OPUS_FRAME,
                    &mut self.packet,
                )
                .map_err(error)?;
            out.push(self.packet[..n].to_vec());
            self.output.drain(..OPUS_FRAME * CHANNELS);
        }
        Ok(())
    }
}
