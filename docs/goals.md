# air2cast goals

air2cast is an AirPlay receiver that plays to Cast devices. It replaces AirCast. The measurements use a Chromecast Audio.

Each goal has a target value and a test. A goal is met only when its test passes on the test rig. Protocol and design choices are not goals: measurements decide them (see [Hypotheses](#hypotheses)).

## Scope

- Senders: iPhone and Mac, current and previous major OS release.
- Receiver protocol: AirPlay 2. AirPlay 1 is out of scope.
- Output: each Cast device that can play audio, as its own AirPlay speaker, or one device selected by name or ID.
- Platforms: Raspberry Pi first. Then macOS, Windows and Linux on all common architectures.
- License: MIT. Do not copy GPL code or unlicensed code. The only third-party data is the FairPlay setup replies from shairport-sync (MIT, notice kept), because Apple senders need an authentication type (see H9).
- Out of scope: Cast groups, video, AirPlay screen mirroring.

## Definitions

- Sender timeline: the time at which the sender wants each audio frame to play.
- Play error: the time at which a frame is heard at the Chromecast Audio output, minus its time on the sender timeline.
- Response time: the time from a sender action (volume, pause, skip) to the first audible effect at the Chromecast Audio output.

## G1 Timing

- Time to first sound: from the moment the user selects air2cast or presses play, to the first sound at the Chromecast Audio output. Measured from a cold start: Chromecast Audio idle, no session open. This is the most important timing goal. Target: no more than the same sender needs for an Apple AirPlay 2 receiver.
- Start delay: air2cast adds 0 ms to the delay that the sender sets. If the Chromecast Audio cannot play by the sender's time, the test fails and the result is recorded.
- Play error: mean within ±2 ms, p99 within ±3 ms.
- Drift: play error stays within the G1 limits for 24 h of continuous playback.
- Multiroom: in a group with other AirPlay 2 receivers, the play error between air2cast and each other receiver is within ±2 ms.

## G2 Response time

- Volume: no more than the device floor plus 5 ms (p95). The measured floor of the Chromecast Audio is 75 ms (see measured facts). The change has no click and no step noise.
- Pause and stop: silence in 50 ms or less (p95) after the command arrives. The device mute floor is 75 ms (see measured facts), so on this device the target is that floor plus 25 ms.
- Skip and seek: old audio stops in 50 ms or less (p95). New audio starts at its sender timeline time, within the G1 limits.
- No click or pop at start, stop, pause, skip or seek.

## G3 Volume sync

- Sender to Chromecast: each volume change on the sender sets the Chromecast Audio volume. This includes the slider, the iPhone hardware buttons and the Mac keyboard keys.
- Chromecast to sender: a volume change from another controller (Google Home app, another Cast sender) moves the sender's slider in 200 ms or less (p95).
- On connect, the sender shows the current Chromecast Audio volume.
- The output level follows the sender's dB value within ±1 dB, from −30 dB to 0 dB. Mute gives silence.
- No feedback loop and no oscillation. A sender volume change never changes the volume of the Mac's own output.

## G4 Integration

- air2cast shows as an AirPlay speaker on iPhone and Mac: Control Center, the Music app and the Mac sound output.
- The user can group it with other AirPlay 2 speakers.
- Play, pause, next and previous on the sender work. The speaker state on the sender is always correct.
- Stop in the Google Home app stops the AirPlay session. The sender shows the speaker as not playing.
- Google Home app shows title, artist and artwork, if this does not break G1 or G2.
- Takeover: when another Cast app starts on the Chromecast Audio, air2cast releases it in 1 s or less and the sender shows the speaker as stopped. When an AirPlay sender starts while another Cast app plays, air2cast takes the Chromecast Audio.
- Two AirPlay senders: the most recent sender plays.

## G5 Audio quality

- 0 dropouts, clicks or glitches in 24 h of continuous playback.
- Lossless from sender to Chromecast Audio when the sender sends lossless audio and the Chromecast path permits it. If not, the codec settings are transparent in a blind ABX test.
- No resampling unless the Chromecast path requires it.
- Clock drift correction is not audible.

## G6 Reliability

- 1% random packet loss gives 0 audible gaps.
- After a Chromecast Audio reboot or a Wi-Fi drop, playback continues in 5 s or less after the device is available again. No user action is necessary.
- After an air2cast restart, the next play from the sender works with no user action.
- Sender sleep, sender network change and host IP change leave no stuck state. The next play works.
- Memory use does not increase over 7 days.

## G7 Footprint

These targets apply to the reference Pi.

- One executable file. On Linux it is fully static. On macOS and Windows it links only to OS system libraries.
- No other runtime dependency: no Avahi, no PTP daemon, no ffmpeg, no config file.
- Zero configuration: with no arguments, it finds the Chromecast Audio and uses its name.
- Runs as a normal user. If it needs a Linux capability, there is only one and it is documented.
- Executable size: 3 MB or less (stripped).
- CPU: 5% or less of one core during playback. No periodic wake-ups when idle.
- Memory: 20 MB RSS or less.
- Ready for AirPlay 1 s or less after start.

## G8 Build and release

- One command builds all targets on a Mac.
- CI builds, tests and publishes binaries for each target.

## Test method

- Rig: the Chromecast Audio output goes to a Mac audio input. The Mac records it. While no line input is available, headphones on the Chromecast Audio play into the MacBook microphone. This is sufficient for timing tests, but not for lossless tests.
- Reference clock: the test sender and the recorder run on the same Mac, so they use the same clock. The Mac input delay is calibrated.
- Test sender: an AirPlay 2 sender, written for this project, sends test signals with known sender timeline times: click trains, tones and volume steps.
- Real senders: the Music app and system audio on the Mac run automatically. iPhone tests are a manual checklist.
- Cast probes: tests that drive the Chromecast Audio directly, without AirPlay, measure the Chromecast path alone.
- Baseline: the same tests run against AirCast on the Pi.
- Each goal has an automated test where possible. Results are stored with the commit that they test.

## Hypotheses

Research gives these hypotheses. Each one is open until its experiment decides it.

- H1: The Default Media Receiver (HTTP) path adds a delay of seconds that the sender cannot control. Experiment: play a click train through it as WAV and FLAC with `LIVE`, and measure delay and stability.
- H2: The Chromecast Audio accepts audio-only Cast Streaming (`85CDB22F`) from a third-party sender, encrypted and unencrypted. Experiment: send OFFER variants.
- H3: Cast Streaming has a low minimum stable `targetDelay`. Experiment: sweep `targetDelay` from 0 ms to 1000 ms, with 0% and 1% packet loss, and measure play error and gaps.
- H4: RTCP sender reports let the sender set the play time within ±2 ms. Experiment: click train with sender reports, measure play error.
- H5: Cast Streaming accepts only Opus and AAC, so no lossless path exists through it. Experiment: OFFER with each codec name, including PCM.
- H6: Cast Streaming accepts sample rates other than 48 kHz. Experiment: OFFER with 44.1 kHz and 96 kHz.
- H7: `SET_VOLUME` on the receiver namespace takes effect in tens of milliseconds, independent of `targetDelay`. Experiment: tone, volume steps, measure response time and the level-to-dB curve.
- H8: A volume change from another controller causes an unsolicited `RECEIVER_STATUS` at once. Experiment: a second Cast connection sets the volume; measure the time to the status message.
- H9: Current iOS and macOS senders accept a receiver that does not advertise FairPlay (feature bit 14). Experiment: advertise feature variants with transient and HomeKit pairing.
- H10: In buffered audio, the sender sends audio far enough ahead to hide the Chromecast path delay, and the receiver can change this lead time (`audioLatencies`, `latencyMin`). Experiment: advertise variants, measure the lead of the anchor time.
- H11: Different apps use different stream types (realtime or buffered). Experiment: log the stream type for Music, Spotify, YouTube and Mac system audio.
- H12: PTP timing works without binding UDP ports 319 and 320. Experiment: try alternatives and measure clock accuracy.
- H13: The `dvlc` event command moves the sender's volume slider with no side effects. Experiment: send it to iOS and macOS senders.
- H14: air2cast can detect a stop from the Google Home app and pause the sender with a remote-control command. Experiment: stop from the app, log the Cast messages, send the command.
- H15: A Cast Streaming session can show metadata in the Google Home app. Experiment: inspect what the app shows, and test status messages.
- H16: A custom Cast web receiver can play low-latency audio with metadata. It needs a registered app ID and a hosted page, which conflicts with G7. Experiment: only if H2 to H4 fail.
- H17: air2cast stays in sync with other AirPlay 2 receivers in a group. Experiment: group air2cast with the Mac's AirPlay Receiver from an iPhone, and record both.
- H18: A Cast connection that stays open and a Cast Streaming app that starts in advance remove most of the Chromecast start time, with no side effects for other Cast senders or the Google Home app. Experiment: measure time to first sound cold and warm, and examine what the Google Home app shows.
- H19: The Chromecast Audio event log (`receiverRtcpEventLog`) tells the sender when each frame played, so the sender can correct the play error without a microphone. Experiment: compare the event log with the recorded play time.

Status:

- H1: true. See measured facts.
- H2: true. Encrypted and unencrypted offers play.
- H3: true at a 100 ms target. Below a target of 50 ms, the delay does not go down and its spread increases. With 1% and 5% random loss of first transmissions, retransmission gives 0 dropouts in 60 s.
- H4: false. The device ignores the NTP time in sender reports. The play delay is stable in a session but changes from session to session.
- H19: false for the play time. The event log reports each frame on time even when the heard delay is 50 ms late. It does show late arrival of the first packet.
- H5: true. The device rejects `pcm`, `pcm16`, `flac` and `alac`. Cast Streaming has no lossless path.
- H6: true for AAC at 44.1 kHz and 48 kHz. Opus at other rates and 96 kHz are not measured.
- H7: true. See measured facts. The level-to-dB curve is not measured yet.
- H9: false. Music on macOS 27 refuses a receiver without an authentication type ("No supported authentication types"). Bit 51 leads to an MFi signature check, and bit 23 to `/auth-setup` (MFi). Bit 14 with FairPlay setup works: the fixed replies complete the handshake.
- H13: true for Music on macOS 27. A Cast volume change made elsewhere moves the Music slider for air2cast within 135 ms of the start of the change, including about 80 ms for the test connection. A Music volume change sets the Cast level (30 gives 0.30). There is no feedback loop, and the Mac system volume does not change.
- H10, H11 (Music on macOS 27): a buffered stream (type 103) with AAC-LC at 48 kHz (`audioFormat` 0x800000). SETUP has no `sr` key. The sender's own log shows `audioLatencyMs 0`. Mac system audio (macOS 27): a realtime stream (type 96), ALAC at 44.1 kHz in packets of 352 frames over UDP, encrypted like buffered audio. A timing packet (0xD7, 28 bytes) about every 2 s holds the RTP time that plays at a PTP time in nanoseconds, the RTP time that macOS sends at that moment (1.75 s later), and the PTP clock ID. Through air2cast (ALAC to Opus) a system-audio tone played with 0 of 1900 windows with a dip. macOS ends the stream when the sound stops and drops the 1.75 s of audio that has not played yet.
- H10 (Music on macOS 27, air2cast on a Pi): the anchor is the sender's time of the play or switch command, and the new audio starts 300 ms after it (`startupDelay 0.300000` in the sender's log). The anchor reaches the receiver 1 ms to 70 ms after its time. The Chromecast path needs about 275 ms, so a late anchor costs the first frames of a track: 0, 3 and 0 frames in three switches.
- H17: partly decided. In a group of the Mac's own speakers and two air2cast speakers, Music gives each receiver the same anchor on one PTP timeline, with no offset per receiver (`frontToRearOffsetMs = 0`). The Mac removes its own output latency (13 ms) itself. air2cast removes the Chromecast output delay in the same way, so it adds no latency. The error that remains between receivers is the session offset and the drift (see Open decisions). Not recorded yet.
- H8: true, 14 ms. Tested with a second Cast connection. The Google Home app is not tested yet.
- H14: partly decided. When another Cast app replaces the mirroring app, or the app stops, `RECEIVER_STATUS` shows it at once. air2cast then closes the sender's connection: 49 ms after the other app's `LAUNCH`. The Google Home app and the sender's display are not tested yet.

## Measured facts

Measured on the Chromecast Audio, firmware CrKey 1.56 (Chrome 90), over Wi-Fi.

- The device reports `85CDB22F` (audio-only Cast Streaming) and `CC1AD845` (Default Media Receiver) as available. `0F5096E8` (audio and video Cast Streaming) is not available.
- Volume control type is `master`, step interval 0.02. The device has a user EQ.
- Cast channel: TLS connection 65 ms (336 ms for the first connection). Status request round trip 10 ms to 15 ms.
- Default Media Receiver with a live WAV stream: the device buffers for 9 s, skips the first 7 s of audio, then plays each frame 2.11 s after it is sent. The delay does not drift.
- Cast Streaming (Opus, 10 ms frames, 48 kHz, unencrypted):
  - Start of the app: 133 ms. OFFER to ANSWER: 20 ms to 100 ms. The first frame plays.
  - The ANSWER has no `constraints`, so the device gives no delay limits.
  - Play delay against target delay: 400 ms gives 535 ms. 100 ms gives 231 ms. 60 ms gives 194 ms. 50 ms gives 189 ms and 216 ms (two sessions). 40 ms gives 258 ms. 20 ms gives 213 ms. 0 ms gives 211 ms. These values include the Mac input delay, which is not calibrated yet.
  - In one session, the spread is ±0.5 ms at targets of 50 ms or more, and up to 10 ms below 50 ms.
  - Drift against the Mac clock: 0.7 ms in 110 s, which is close to the measurement noise.
  - The device sends Cast feedback, extended reports and event logs. It sends a receiver report every 500 ms. The report refers only to the most recent sender report.
  - The device maps the RTP time of a sender report to the arrival time of that report. The NTP time in the report has no effect: a 50 ms shift changes nothing. Late audio packets do not change the play time when the sender report arrived on time.
  - If the first sender report arrives late (Wi-Fi power save), the whole session plays late by the same amount, up to 60 ms. Sender reports every 10 ms for 300 ms before the first frame prevent this.
  - With a single sender report per session, the first receiver report gives the arrival time of that report on the device clock. Over 10 sessions, its forward delay was 5 ms to 86 ms. Sessions with a late first report played late by about the same amount: after a correction by this delay, the play delay was 222 ms to 244 ms, against 227 ms to 325 ms before. With the earlier results, the device takes its reference from the sender reports that arrive before the first audio frame; reports after it do not change the reference. About ±11 ms remains unexplained.
  - With these sender reports, a constant offset remains in each session. Over 20 sessions at a 100 ms target, the play delay was 222 ms to 258 ms. The cause is not known. The event log reports every frame as played on time and does not show this offset.
- Cast Streaming plays raw AAC-LC frames (no ADTS header, 1024 samples each) at 44.1 kHz and 48 kHz with the matching `timeBase`. AAC from an AirPlay sender can therefore pass through with no decode or encode. At a 100 ms target, AAC plays 245 ms to 266 ms after its sender time; this includes the encoder delay of the test file.
- Cold start of Cast Streaming at a 50 ms target, from the start of the TLS connection to the first sound: 413 ms to 460 ms. Parts: TLS 64 ms to 121 ms, app start and OFFER 50 ms to 70 ms, 100 ms of sender reports and lead time before the first frame, play delay 186 ms to 198 ms.
- Volume with `SET_VOLUME` on the receiver namespace, during Cast Streaming at a 100 ms target: the device confirms in `RECEIVER_STATUS` after 9 ms. The level starts to change 75 ms after the command and reaches the new level after about 93 ms. The device applies volume after its jitter buffer, so the target delay does not add to this time.
- A `SET_VOLUME` that arrives in the same millisecond as the previous one is not applied. The device answers it after 1 s with the old level. With a gap of 5 ms or more, the device applies it and confirms it 27 ms to 185 ms after the previous confirmation.
- Volume set from another Cast connection: the other connections get `RECEIVER_STATUS` 14 ms after the command, at the same time as the sender's own reply. The broadcast carries the other sender's `requestId`, not 0. The device also sends `DEVICE_UPDATED` on `urn:x-cast:com.google.cast.multizone`.
- Volume curve, first estimate, output level relative to level 1.0: 0.3 gives -23 dB, 0.4 gives -17 dB, 0.5 gives -13 dB, 0.6 gives -10 dB, 0.7 gives -7 dB, 0.8 gives -4 dB, 0.9 gives -2 dB. Two runs disagree below 0.3 by more than 3 dB, so the curve below 0.3 is not known.
- Pause through air2cast: the tone stops 77 ms to 100 ms after the pause command. air2cast mutes the device, because sent audio would otherwise play for about 265 ms. `SET_VOLUME` on the media session of the mirroring app has no effect.
- air2cast on the Mac (arm64 release build): binary 1.6 MB, memory 2.3 MB to 3.9 MB, 0% CPU and 2.4 wake-ups per second when idle, mostly from mDNS traffic of other devices.
- A dropped Cast connection is back after 577 ms.
- Microphone rig: the MacBook microphone clock runs 17 ppm fast against the Mac system clock. The recorder corrects this. The level path is not exactly linear: 5 dB source steps read 4.9 dB to 6.4 dB. Level goals (G3) need a line input.
- After a gap in the Cast timeline, for example a pause, the device plays every frame with a short dip until the session ends: 105 of 600 windows of 5 ms after a resume. Silent AAC frames that fill the gap prevent this: 0 of 600 in 6 runs.
- Music on macOS 27, pause and resume or track switch: `SETRATEANCHORTIME` rate 0, then `FLUSHBUFFERED` with `flushUntilSeq`, then a new anchor. Frames that the flush covers can arrive after it. On a track switch the RTP timeline changes.
- Music encodes a track again before it sends it and removes everything above about 14 kHz. The Cast path passes 18 kHz, so tests with the test sender use an 18 kHz tone, which most adults do not hear.
- After the 10-minute idle stop, a resume starts a new session: first sound 318 ms after the play command (no PTP), 0 dropouts.
- The local reboot command of the device (`/setup/reboot` on port 8008) returns 403 on this firmware. A reboot test needs a power cycle by hand.
- Power cycle during playback: the device is away for 23 s to 28 s. A power cut sends no TCP close, so only the missing heartbeat shows the loss (detected 12 s after the cut). After the boot, the device first refuses connections, then resets them while TLS starts, then accepts; a launch right after boot can fail with `NOT_FOUND`. In the last test, sound came back about 14 s after the Cast port opened, because attempts were 4 s to 5 s apart and each other one waited for mDNS, which does not answer right after boot. Now a refused or reset connection is retried every 0.5 s at the same address, which is not tested with a reboot.
- Opus from opus-pure (pure Rust): encode speed 179 times real time on an M-series Mac. libopus decodes it, and the device plays it with no dropouts.
- Play error between sessions, PTP-timed 18 kHz beeps through air2cast: over 24 sessions the session mean was in a band of about 25 ms (0.7 ms to -24.9 ms). In each session the beeps were within 0.1 ms to 1.7 ms of the session mean. The phase of the first frame in 1024-sample units does not predict it: 12 sessions started within 3 ms of the same phase. A burst of sender reports up to the first frame does not change it. The event log reports `playout delta=0ms` for every frame. So the device picks the offset at the start of each session and does not report it. The G1 limit of ±2 ms between sessions cannot be met on this device without a measurement of the output.
- Drift: the device plays on its own clock. In a 10-minute PTP-timed session through air2cast, the play error grew from 13.2 ms to 16.6 ms, which is 6.4 ppm against the Mac clock, or 23 ms per hour. Sender reports that claim a clock 300 ppm fast change nothing, so the device does not follow the rate of the reports. Frame timestamps stretched by 300 ppm also change nothing: the device plays frames back to back. A correction must change the audio itself.
- The device's audio drift is visible without a microphone: in the event log, the lowest value of playout time minus frame time fell by 3.4 ms in 9 minutes (-6.3 ppm), the same as the heard drift. The device clock in the extended reports (RRTR) drifts by 18 ppm, so it is not the audio clock.
- The device sometimes does not answer mDNS queries for up to 35 s, both times right after a Cast session ended. Then it answers in under 1 s again.
- Two AirPlay senders (test sender): the second sender's audio replaces the first one at once. air2cast closes the first sender's connection in the same millisecond.
- An AirPlay sender that starts while another Cast app runs takes the device: first sound 306 ms after the play command.
- Repeat OFFERs to the running mirroring app with no audio flowing: each ANSWER in 30 ms to 45 ms. A restart during playback got no ANSWER twice in 5 s; that case is not explained.
- Wi-Fi loss in long sessions comes as bursts of 3 to 4 whole frames, 1 s to 6 s apart. Retransmission repairs them: in the trace, no dropout matches a loss report.
- When the test sender repeats its file, the encoder padding at the end and the priming at the start give a gap of about 30 ms at each repeat. Long-run tests do not count it.
- 1 hour of continuous 18 kHz tone through air2cast: 0 of 719,853 windows of 5 ms with a dip. Memory 3.4 MB to 3.7 MB with no increase, CPU 0.5% on an M-series Mac (26.8 s of CPU time in the hour).
- Release builds: 1.6 MB to 2.3 MB for each of 8 targets. Linux builds are fully static. As a normal user on Linux, only the PTP ports fail; `CAP_NET_BIND_SERVICE` alone fixes this.
- End to end with the test sender (`aptest`), buffered AAC at 44.1 kHz: pairing 9 ms, setup including the Cast session 56 ms, each beep 317.8 ms after its due time, spread 0.1 ms. 270 ms of this is the fixed start delay of the first version. Over 9 sessions the delay was 290.8 ms to 317.6 ms, most within ±5 ms of 313 ms. Idle time before a session does not change it.

## Open decisions

- Reference Pi model.
- Line input for lossless and level tests.
- Volume mapping: the sender slider and the Google Home slider show the same position, or the output level follows the sender's dB value (G3 now). The two are not the same.
- Cast session: stays open (start about 190 ms, the device shows as busy in Google Home) or starts on demand (start about 420 ms).
- Drift (G1): the device drifts about 6 ppm against the sender (23 ms per hour of one Cast session). Pass-through AAC cannot correct it. Now: a play after a pause or a track change starts a new Cast session when the old one is older than 30 minutes, which keeps the drift below about 11 ms. Open: decode, resample by the drift that the event log shows, and encode Opus (CPU cost on the Pi, a second lossy encode), for long tracks without a pause.
- Session offset (G1): the device adds a random 0 ms to 25 ms to each session and does not report it. Only a measurement of the output (a microphone) can correct it.
