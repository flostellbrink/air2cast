use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_WEBRTC: &str = "urn:x-cast:com.google.cast.webrtc";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";

const MAX_MESSAGE: usize = 65536;
const SENDER: &str = "sender-0";
const RECEIVER: &str = "receiver-0";
const PING_INTERVAL: Duration = Duration::from_secs(5);
const DEAD_AFTER: Duration = Duration::from_secs(12);

#[derive(Debug, Clone)]
pub struct Message {
    pub source: String,
    pub destination: String,
    pub namespace: String,
    pub payload: String,
}

pub struct Channel {
    stream: StreamOwned<ClientConnection, TcpStream>,
    buf: Vec<u8>,
}

#[allow(deprecated)]
fn provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn handshake(
    addr: SocketAddr,
    timeout: Duration,
) -> io::Result<StreamOwned<ClientConnection, TcpStream>> {
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
        .with_no_client_auth();
    let name = ServerName::IpAddress(addr.ip().into());
    let conn = ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
    let tcp = TcpStream::connect_timeout(&addr, timeout)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(timeout))?;
    let mut stream = StreamOwned::new(conn, tcp);
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock)?;
    }
    stream.sock.set_read_timeout(None)?;
    Ok(stream)
}

/// Splits a byte buffer into Cast messages. Leaves an incomplete frame in
/// the buffer.
fn take_frame(buf: &mut Vec<u8>) -> io::Result<Option<Message>> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes(buf[..4].try_into().unwrap()) as usize;
    if len > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cast frame too large",
        ));
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let msg = decode(&buf[4..4 + len])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad cast message"))?;
    buf.drain(..4 + len);
    Ok(Some(msg))
}

/// A Cast connection that several threads can send on. A reader thread
/// blocks on the socket, answers heartbeat pings, and passes every other
/// message to the receiver returned by [`Connection::connect`]. The receiver
/// disconnects when the connection closes.
#[derive(Clone)]
pub struct Connection {
    shared: Arc<Shared>,
}

struct Shared {
    tls: Mutex<ClientConnection>,
    sock: TcpStream,
}

impl Shared {
    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        let mut tls = self.tls.lock().unwrap();
        tls.writer().write_all(bytes)?;
        while tls.wants_write() {
            tls.write_tls(&mut &self.sock)?;
        }
        Ok(())
    }

    fn read_messages(&self, tx: &mpsc::Sender<Message>) -> io::Result<()> {
        let mut chunk = vec![0u8; 16384];
        let mut plain = Vec::new();
        // A device that loses power sends no close, so silence is the only
        // sign. A PING after a quiet interval asks for an answer.
        self.sock.set_read_timeout(Some(PING_INTERVAL))?;
        let mut last_heard = Instant::now();
        loop {
            let n = match (&self.sock).read(&mut chunk) {
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if last_heard.elapsed() > DEAD_AFTER {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "no answer from the device",
                        ));
                    }
                    let ping =
                        encode(SENDER, RECEIVER, NS_HEARTBEAT, r#"{"type":"PING"}"#);
                    self.write(&ping)?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if n == 0 {
                return Ok(());
            }
            last_heard = Instant::now();
            {
                let mut tls = self.tls.lock().unwrap();
                let mut input = &chunk[..n];
                while !input.is_empty() {
                    tls.read_tls(&mut input)?;
                    tls.process_new_packets().map_err(io::Error::other)?;
                }
                let mut out = [0u8; 16384];
                loop {
                    match tls.reader().read(&mut out) {
                        Ok(0) => return Ok(()),
                        Ok(m) => plain.extend_from_slice(&out[..m]),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                while tls.wants_write() {
                    tls.write_tls(&mut &self.sock)?;
                }
            }
            while let Some(msg) = take_frame(&mut plain)? {
                if msg.namespace == NS_HEARTBEAT && msg.payload.contains("\"PING\"") {
                    let pong = encode(
                        &msg.destination,
                        &msg.source,
                        NS_HEARTBEAT,
                        r#"{"type":"PONG"}"#,
                    );
                    self.write(&pong)?;
                } else if tx.send(msg).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

impl Connection {
    pub fn connect(
        addr: SocketAddr,
        timeout: Duration,
    ) -> io::Result<(Self, mpsc::Receiver<Message>)> {
        let stream = handshake(addr, timeout)?;
        let shared = Arc::new(Shared {
            tls: Mutex::new(stream.conn),
            sock: stream.sock,
        });
        let (tx, rx) = mpsc::channel();
        let reader = shared.clone();
        std::thread::Builder::new()
            .name("cast-reader".into())
            .spawn(move || {
                let _ = reader.read_messages(&tx);
                let _ = reader.sock.shutdown(Shutdown::Both);
            })?;
        Ok((Self { shared }, rx))
    }

    pub fn send(
        &self,
        source: &str,
        destination: &str,
        namespace: &str,
        payload: &str,
    ) -> io::Result<()> {
        self.shared
            .write(&encode(source, destination, namespace, payload))
    }

    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.shared.sock.peer_addr()
    }

    /// Closes the socket. The reader thread then ends.
    pub fn close(&self) {
        let _ = self.shared.sock.shutdown(Shutdown::Both);
    }
}

impl Channel {
    pub fn connect(addr: SocketAddr, timeout: Duration) -> io::Result<Self> {
        Ok(Self {
            stream: handshake(addr, timeout)?,
            buf: Vec::new(),
        })
    }

    pub fn send(
        &mut self,
        source: &str,
        destination: &str,
        namespace: &str,
        payload: &str,
    ) -> io::Result<()> {
        self.stream
            .write_all(&encode(source, destination, namespace, payload))?;
        self.stream.flush()
    }

    /// Returns the next message, or `None` when `deadline` passes first.
    /// Answers heartbeat pings without returning them.
    pub fn recv(&mut self, deadline: Instant) -> io::Result<Option<Message>> {
        let mut chunk = [0u8; 16384];
        loop {
            if let Some(msg) = take_frame(&mut self.buf)? {
                if msg.namespace == NS_HEARTBEAT && msg.payload.contains("\"PING\"") {
                    let (src, dst) = (msg.destination.clone(), msg.source.clone());
                    self.send(&src, &dst, NS_HEARTBEAT, r#"{"type":"PONG"}"#)?;
                    continue;
                }
                return Ok(Some(msg));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            self.stream.sock.set_read_timeout(Some(deadline - now))?;
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(e),
            }
        }
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn put_str(out: &mut Vec<u8>, field: u64, s: &str) {
    put_varint(out, field << 3 | 2);
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

/// Encodes a length-prefixed `CastMessage` with a UTF-8 payload.
pub fn encode(
    source: &str,
    destination: &str,
    namespace: &str,
    payload: &str,
) -> Vec<u8> {
    let mut m = vec![0, 0, 0, 0];
    put_varint(&mut m, 1 << 3);
    put_varint(&mut m, 0);
    put_str(&mut m, 2, source);
    put_str(&mut m, 3, destination);
    put_str(&mut m, 4, namespace);
    put_varint(&mut m, 5 << 3);
    put_varint(&mut m, 0);
    put_str(&mut m, 6, payload);
    let len = (m.len() - 4) as u32;
    m[..4].copy_from_slice(&len.to_be_bytes());
    m
}

fn get_varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*i)?;
        *i += 1;
        v |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(v);
        }
    }
    None
}

pub fn decode(b: &[u8]) -> Option<Message> {
    let mut msg = Message {
        source: String::new(),
        destination: String::new(),
        namespace: String::new(),
        payload: String::new(),
    };
    let mut i = 0;
    while i < b.len() {
        let key = get_varint(b, &mut i)?;
        match key & 7 {
            0 => {
                get_varint(b, &mut i)?;
            }
            2 => {
                let len = get_varint(b, &mut i)? as usize;
                let bytes = b.get(i..i.checked_add(len)?)?;
                i += len;
                let s = || String::from_utf8_lossy(bytes).into_owned();
                match key >> 3 {
                    2 => msg.source = s(),
                    3 => msg.destination = s(),
                    4 => msg.namespace = s(),
                    6 => msg.payload = s(),
                    _ => {}
                }
            }
            _ => return None,
        }
    }
    Some(msg)
}

/// Cast devices present short-lived self-signed certificates. Device
/// authentication is optional for senders, so the certificate is not checked.
#[derive(Debug)]
struct AcceptAnyCert;

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let framed = encode(
            "sender-0",
            "receiver-0",
            NS_RECEIVER,
            r#"{"type":"GET_STATUS"}"#,
        );
        let len = u32::from_be_bytes(framed[..4].try_into().unwrap()) as usize;
        assert_eq!(len, framed.len() - 4);
        let msg = decode(&framed[4..]).unwrap();
        assert_eq!(msg.source, "sender-0");
        assert_eq!(msg.destination, "receiver-0");
        assert_eq!(msg.namespace, NS_RECEIVER);
        assert_eq!(msg.payload, r#"{"type":"GET_STATUS"}"#);
    }

    #[test]
    fn truncated_input_is_rejected() {
        let framed = encode("a", "b", "c", "payload");
        assert!(decode(&framed[4..framed.len() - 2]).is_none());
    }
}
