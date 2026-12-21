//! These tests need a multicast-capable network interface. The `dns_sd`
//! test also needs macOS. Run them with
//! `cargo test --test mdns -- --ignored --nocapture`.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use air2cast::mdns::{Browser, Event, Responder, Service, Txt};

const SERVICE: &str = "_air2cast-test._tcp";

fn service(instance: &str) -> Service {
    let txt = Txt::new()
        .with("md", "air2cast")
        .with("gid", "one")
        .with("pad", "x".repeat(200));
    Service {
        instance: instance.to_owned(),
        service_type: SERVICE.to_owned(),
        port: 4242,
        txt,
    }
}

fn dns_sd(args: &[&str]) -> String {
    let out = Command::new("dns-sd")
        .args(args)
        .output()
        .expect("dns-sd runs");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
#[ignore]
fn dns_sd_sees_service_txt_update_and_goodbye() {
    let instance = format!("air2cast test {}", std::process::id());
    let mut browse = Command::new("dns-sd")
        .args(["-t", "20", "-B", SERVICE, "local."])
        .stdout(Stdio::piped())
        .spawn()
        .expect("dns-sd runs");
    let (tx, lines) = mpsc::channel();
    let stdout = browse.stdout.take().unwrap();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send((Instant::now(), line));
        }
    });
    thread::sleep(Duration::from_millis(500));
    let wait_for = |what: &str| loop {
        let (at, line) = lines
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("no {what} line"));
        if line.contains(what) && line.ends_with(&instance) {
            return at;
        }
    };

    let start = Instant::now();
    let responder = Responder::start(
        &format!("air2cast-test-{}", std::process::id()),
        vec![service(&instance)],
    )
    .unwrap();
    let added = wait_for(" Add ");
    println!("dns-sd -B saw the service after {:?}", added - start);

    let resolved = dns_sd(&["-t", "2", "-L", &instance, SERVICE, "local."]);
    assert!(resolved.contains(":4242"), "{resolved}");
    assert!(
        resolved.contains("md=air2cast") && resolved.contains("gid=one"),
        "{resolved}"
    );

    responder.set_txt(SERVICE, service(&instance).txt.with("gid", "two"));
    let resolved = dns_sd(&["-t", "2", "-L", &instance, SERVICE, "local."]);
    assert!(resolved.contains("gid=two"), "{resolved}");

    let stop = Instant::now();
    drop(responder);
    let removed = wait_for(" Rmv ");
    println!("dns-sd -B saw the goodbye after {:?}", removed - stop);
    let _ = browse.kill();
    let _ = browse.wait();
}

#[test]
#[ignore]
fn browser_finds_responder() {
    let instance = format!("air2cast browse {}", std::process::id());
    let start = Instant::now();
    let responder = Responder::start(
        &format!("air2cast-browse-{}", std::process::id()),
        vec![service(&instance)],
    )
    .unwrap();
    let browser = Browser::start(SERVICE).unwrap();
    let next = || {
        browser
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("event")
    };
    let found = loop {
        if let Event::Added(i) = next()
            && i.name == instance
        {
            break i;
        }
    };
    println!("browser resolved the responder after {:?}", start.elapsed());
    assert_eq!(found.port, 4242);
    assert_eq!(found.txt.get_str("gid"), Some("one"));
    assert_eq!(found.host, format!("{}.local", responder.host()));

    responder.set_txt(SERVICE, service(&instance).txt.with("gid", "two"));
    loop {
        if let Event::Updated(i) = next()
            && i.name == instance
            && i.txt.get_str("gid") == Some("two")
        {
            break;
        }
    }

    // Past the repeated announcements and the one second a record may not be
    // multicast again, so the late browser depends on query answers.
    thread::sleep(Duration::from_millis(4500));
    let start = Instant::now();
    let late = Browser::start(SERVICE).unwrap();
    loop {
        if let Event::Added(i) = late
            .events()
            .recv_timeout(Duration::from_secs(5))
            .expect("late event")
            && i.name == instance
        {
            assert_eq!(i.txt.get_str("gid"), Some("two"));
            break;
        }
    }
    println!(
        "a browser started later resolved the responder after {:?}",
        start.elapsed()
    );

    drop(responder);
    while next() != Event::Removed(instance.clone()) {}
}
