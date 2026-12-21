use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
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

impl Channel {
    pub fn connect(addr: SocketAddr, timeout: Duration) -> io::Result<Self> {
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
            .with_no_client_auth();
        let name = ServerName::IpAddress(addr.ip().into());
        let conn =
            ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
        let tcp = TcpStream::connect_timeout(&addr, timeout)?;
        tcp.set_nodelay(true)?;
        let mut stream = StreamOwned::new(conn, tcp);
        while stream.conn.is_handshaking() {
            stream.conn.complete_io(&mut stream.sock)?;
        }
        Ok(Self {
            stream,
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
            if let Some(msg) = self.take_frame()? {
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

    fn take_frame(&mut self) -> io::Result<Option<Message>> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.buf[..4].try_into().unwrap()) as usize;
        if len > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cast frame too large",
            ));
        }
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let msg = decode(&self.buf[4..4 + len]).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "bad cast message")
        })?;
        self.buf.drain(..4 + len);
        Ok(Some(msg))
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
