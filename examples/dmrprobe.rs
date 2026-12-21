//! Plays a live WAV stream through the Default Media Receiver.
//!
//! usage: dmrprobe <ip> <seconds>
//! Serves a real-time paced beep stream (100 ms of 1 kHz each second) over
//! HTTP and prints the Unix time at which each beep's first byte is sent.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use air2cast::cast::channel::{Channel, NS_CONNECTION, NS_MEDIA, NS_RECEIVER};
use serde_json::{Value, json};

const APP_ID: &str = "CC1AD845";
const SENDER: &str = "sender-0";
const RATE: u32 = 48000;
const CHUNK_MS: u32 = 10;

fn unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn wav_header() -> Vec<u8> {
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&u32::MAX.to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&RATE.to_le_bytes());
    h.extend_from_slice(&(RATE * 4).to_le_bytes());
    h.extend_from_slice(&4u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&(u32::MAX - 36).to_le_bytes());
    h
}

fn serve(listener: TcpListener, secs: u64) {
    let (mut sock, peer) = listener.accept().unwrap();
    let mut reader = BufReader::new(sock.try_clone().unwrap());
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 2 {
        print!("http< {line}");
        line.clear();
    }
    println!("http connection from {peer} at unix {:.3}", unix());
    sock.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nConnection: close\r\n\r\n",
    )
    .unwrap();
    sock.write_all(&wav_header()).unwrap();

    let frames_per_chunk = (RATE * CHUNK_MS / 1000) as u64;
    let start = Instant::now();
    let mut frame: u64 = 0;
    while start.elapsed() < Duration::from_secs(secs) {
        let mut buf = Vec::with_capacity(frames_per_chunk as usize * 4);
        for f in frame..frame + frames_per_chunk {
            let t = f as f64 / f64::from(RATE);
            let on = f % u64::from(RATE) < u64::from(RATE) / 10;
            let v = if on {
                (0.5 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin() * 32767.0) as i16
            } else {
                0
            };
            buf.extend_from_slice(&v.to_le_bytes());
            buf.extend_from_slice(&v.to_le_bytes());
        }
        if frame.is_multiple_of(u64::from(RATE)) {
            println!(
                "beep {} sent at unix {:.4}",
                frame / u64::from(RATE),
                unix()
            );
        }
        if sock.write_all(&buf).is_err() {
            println!("http closed at unix {:.3}", unix());
            return;
        }
        frame += frames_per_chunk;
        let due = start + Duration::from_secs_f64(frame as f64 / f64::from(RATE));
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let usage = "usage: dmrprobe <ip> <seconds>";
    let ip = args.next().expect(usage);
    let secs: u64 = args.next().expect(usage).parse().unwrap();
    let addr: SocketAddr = format!("{ip}:8009").parse().unwrap();

    let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
    probe.connect(addr).unwrap();
    let local_ip = probe.local_addr().unwrap().ip();
    let listener = TcpListener::bind((local_ip, 0)).unwrap();
    let url = format!("http://{}/live.wav", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || serve(listener, secs));

    let mut ch = Channel::connect(addr, Duration::from_secs(3)).unwrap();
    ch.send(SENDER, "receiver-0", NS_CONNECTION, r#"{"type":"CONNECT"}"#)
        .unwrap();
    ch.send(
        SENDER,
        "receiver-0",
        NS_RECEIVER,
        &json!({"type":"LAUNCH","requestId":1,"appId":APP_ID}).to_string(),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let (transport, session) = loop {
        let msg = ch.recv(deadline).unwrap().expect("app did not launch");
        let v: Value = serde_json::from_str(&msg.payload).unwrap_or(Value::Null);
        let app = v["status"]["applications"].as_array().and_then(|a| {
            a.iter()
                .find(|app| app["appId"] == APP_ID && app["transportId"].is_string())
        });
        if let Some(app) = app {
            break (
                app["transportId"].as_str().unwrap().to_owned(),
                app["sessionId"].as_str().unwrap().to_owned(),
            );
        }
    };
    ch.send(SENDER, &transport, NS_CONNECTION, r#"{"type":"CONNECT"}"#)
        .unwrap();

    let load = json!({
        "type": "LOAD",
        "requestId": 2,
        "autoplay": true,
        "media": {"contentId": url, "contentType": "audio/wav", "streamType": "LIVE"},
    });
    println!("LOAD sent at unix {:.3}", unix());
    ch.send(SENDER, &transport, NS_MEDIA, &load.to_string())
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(secs + 2);
    while let Some(msg) = ch.recv(deadline).unwrap() {
        let v: Value = serde_json::from_str(&msg.payload).unwrap_or(Value::Null);
        let st = &v["status"][0];
        println!(
            "unix {:.3} {} {} currentTime {}",
            unix(),
            v["type"],
            st["playerState"],
            st["currentTime"]
        );
    }

    ch.send(
        SENDER,
        "receiver-0",
        NS_RECEIVER,
        &json!({"type":"STOP","requestId":3,"sessionId":session}).to_string(),
    )
    .unwrap();
    let _ = ch.recv(Instant::now() + Duration::from_secs(1));
    server.join().unwrap();
}
