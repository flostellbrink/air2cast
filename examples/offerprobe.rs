//! Launches the audio-only Cast Streaming app and sends OFFER variants.
//! Prints the ANSWER for each variant.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use air2cast::cast::channel::{Channel, NS_CONNECTION, NS_RECEIVER, NS_WEBRTC};
use serde_json::{Value, json};

const APP_ID: &str = "85CDB22F";
const SENDER: &str = "sender-0";

fn wait_for(
    ch: &mut Channel,
    secs: u64,
    mut pred: impl FnMut(&Value) -> bool,
) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while let Some(msg) = ch.recv(deadline).unwrap() {
        let v: Value = serde_json::from_str(&msg.payload).unwrap_or(Value::Null);
        if pred(&v) {
            return Some(v);
        }
        println!("  (other) {} {}", msg.namespace, msg.payload);
    }
    None
}

fn stream(codec: &str, rate: u32, channels: u32, delay: u32, encrypted: bool) -> Value {
    let mut s = json!({
        "index": 0,
        "type": "audio_source",
        "codecName": codec,
        "rtpProfile": "cast",
        "rtpPayloadType": 127,
        "ssrc": 1,
        "targetDelay": delay,
        "bitRate": 128000,
        "sampleRate": rate,
        "timeBase": format!("1/{rate}"),
        "channels": channels,
        "receiverRtcpEventLog": true,
    });
    if encrypted {
        s["aesKey"] = json!("000102030405060708090a0b0c0d0e0f");
        s["aesIvMask"] = json!("f0e0d0c0b0a090807060504030201000");
    }
    s
}

fn main() {
    let ip = std::env::args().nth(1).expect("usage: offerprobe <ip>");
    let addr: SocketAddr = format!("{ip}:8009").parse().unwrap();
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
    let t0 = Instant::now();
    let status = wait_for(&mut ch, 10, |v| {
        v["type"] == "RECEIVER_STATUS"
            && v["status"]["applications"].as_array().is_some_and(|a| {
                a.iter()
                    .any(|app| app["appId"] == APP_ID && app["transportId"].is_string())
            })
    })
    .expect("app did not launch");
    println!("launched in {:?}", t0.elapsed());
    let app = status["status"]["applications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["appId"] == APP_ID)
        .unwrap()
        .clone();
    println!("app: {app}");
    let transport = app["transportId"].as_str().unwrap().to_owned();
    let session = app["sessionId"].as_str().unwrap().to_owned();
    ch.send(SENDER, &transport, NS_CONNECTION, r#"{"type":"CONNECT"}"#)
        .unwrap();

    let variants: Vec<(&str, Value)> = vec![
        (
            "opus 48k 2ch 400ms aes",
            stream("opus", 48000, 2, 400, true),
        ),
        (
            "opus 48k 2ch 400ms plain",
            stream("opus", 48000, 2, 400, false),
        ),
        ("opus 48k 2ch 0ms aes", stream("opus", 48000, 2, 0, true)),
        ("opus 48k 2ch 20ms aes", stream("opus", 48000, 2, 20, true)),
        ("opus 44.1k 2ch aes", stream("opus", 44100, 2, 400, true)),
        ("opus 96k 2ch aes", stream("opus", 96000, 2, 400, true)),
        ("opus 48k 1ch aes", stream("opus", 48000, 1, 400, true)),
        ("aac 48k 2ch aes", stream("aac", 48000, 2, 400, true)),
        ("aac 44.1k 2ch aes", stream("aac", 44100, 2, 400, true)),
        ("pcm 48k 2ch aes", stream("pcm", 48000, 2, 400, true)),
        ("pcm16 48k 2ch aes", stream("pcm16", 48000, 2, 400, true)),
        ("flac 48k 2ch aes", stream("flac", 48000, 2, 400, true)),
        ("alac 44.1k 2ch aes", stream("alac", 44100, 2, 400, true)),
    ];
    for (seq, (label, s)) in variants.into_iter().enumerate() {
        let seq = seq as u64 + 10;
        let offer = json!({
            "type": "OFFER",
            "seqNum": seq,
            "offer": {"castMode": "mirroring", "supportedStreams": [s]},
        });
        let t = Instant::now();
        ch.send(SENDER, &transport, NS_WEBRTC, &offer.to_string())
            .unwrap();
        let answer = wait_for(&mut ch, 5, |v| v["seqNum"] == seq);
        match answer {
            Some(a) => println!("{label}: {:?} {a}", t.elapsed()),
            None => println!("{label}: no answer"),
        }
    }

    ch.send(
        SENDER,
        "receiver-0",
        NS_RECEIVER,
        &json!({"type":"STOP","requestId":2,"sessionId":session}).to_string(),
    )
    .unwrap();
    wait_for(&mut ch, 2, |v| v["requestId"] == 2);
}
