# air2cast

AirPlay 2 speakers for the Cast devices on your network. With no configuration, air2cast offers each Cast device that can play audio (Chromecast Audio, Google Home and Nest speakers) as an AirPlay speaker with the same name. It adds devices that appear later by itself. One executable, no runtime dependencies: it has its own mDNS responder, AirPlay pairing and PTP follower.

Goals and measurements: [docs/goals.md](docs/goals.md).

## Build

```
cargo build --release
```

The binary is `target/release/air2cast`.

To build all release targets on a Mac (Raspberry Pi ARMv6, ARMv7 and AArch64, Linux x86_64, macOS, Windows x86_64 and ARM64):

```
bash tools/build-all.sh
```

The binaries are in `target/dist`. The Linux binaries are fully static. The ARMv6 binary runs on every Raspberry Pi.

## Run

```
air2cast [--cast <name or id> [--name <AirPlay name>] [--port <port>]]
```

- With no arguments, air2cast offers every Cast device that has the audio-only Cast Streaming app. TVs and Android TV boxes do not have it and are skipped.
- `--cast` offers only one Cast device, by its friendly name or ID.
- `--name` sets the AirPlay speaker name for `--cast`.
- `--port` sets the RTSP port for `--cast`. The default is 7000, or a free port when 7000 is in use.
- air2cast plays each frame at the time that the sender sets, on the sender's PTP clock. It needs UDP ports 319 and 320 for that, and stops if it cannot open them. An AirPlay sender on the same Mac holds these ports, so run air2cast on another device. For tests on a Mac, `tools/container.sh` runs it in an OrbStack Linux container, which has its own ports.
- `AIR2CAST_DEBUG=1` logs every RTSP request. `AIR2CAST_TRACE=1` also logs every frame sent.

## Install on Linux

PTP uses UDP ports 319 and 320. Below port 1024, Linux needs the `CAP_NET_BIND_SERVICE` capability. This is the only capability that air2cast needs.

As a systemd service:

```
sudo install -m 755 air2cast-arm-unknown-linux-musleabihf /usr/local/bin/air2cast
sudo install -m 644 tools/air2cast.service /etc/systemd/system/
sudo systemctl enable --now air2cast
```

To run it by hand as a normal user instead:

```
sudo setcap cap_net_bind_service=+ep /usr/local/bin/air2cast
```

## Network

air2cast must receive:

- TCP on the RTSP port, and on the ports that it opens for each AirPlay session.
- UDP 5353 (mDNS).
- UDP 319 and 320 (PTP).

## How it works

- Music and most apps stream buffered AAC. air2cast decrypts each frame and sends it unchanged to the Chromecast over Cast Streaming (the protocol that Chrome uses to cast a tab). There is no decode and no encode.
- Mac system audio streams realtime ALAC. air2cast decodes it, resamples it to 48 kHz and sends it as Opus, because the Chromecast plays only AAC and Opus.
- Each frame plays at the time that the sender sets.
- Volume changes go both ways: from the sender to the Chromecast, and from the Chromecast (for example the Google Home app) back to the sender.
- On pause, air2cast mutes the audio that the Chromecast has already received. After 10 minutes of pause it ends the Cast session, so other apps can use the Chromecast.
- When the Chromecast is not available, air2cast keeps running and connects when it is available again.

## Limits

- Sync with other AirPlay speakers: the Chromecast Audio adds a random offset of up to about 25 ms to each session, and its clock drifts about 6 ppm (23 ms per hour). air2cast passes AAC through unchanged, so it cannot correct either. See [docs/goals.md](docs/goals.md).
- A frame that arrives too late to play at the sender's time is dropped. The sender starts a new track 300 ms after it sends the new anchor, so an anchor that arrives late costs the first frames of that track.
