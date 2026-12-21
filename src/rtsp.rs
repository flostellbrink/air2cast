//! RTSP/1.0 and HTTP/1.1 message framing, as used by AirPlay.
//!
//! The parsers work on a byte buffer and return `None` until a complete
//! message is present, so they fit both plain and encrypted connections.

use std::fmt;

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    HeadTooLarge,
    BodyTooLarge,
    Malformed(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::HeadTooLarge => write!(f, "message head too large"),
            Error::BodyTooLarge => write!(f, "message body too large"),
            Error::Malformed(what) => write!(f, "malformed message: {what}"),
        }
    }
}

impl std::error::Error for Error {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Replaces an existing header of the same name, or appends one.
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let value = value.into();
        match self
            .0
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            Some(entry) => entry.1 = value,
            None => self.0.push((name.to_owned(), value)),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub version: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

impl Request {
    pub fn new(method: &str, uri: &str) -> Self {
        Self {
            method: method.to_owned(),
            uri: uri.to_owned(),
            version: "RTSP/1.0".to_owned(),
            headers: Headers::default(),
            body: Vec::new(),
        }
    }

    pub fn cseq(&self) -> Option<&str> {
        self.headers.get("CSeq")
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let start = format!("{} {} {}", self.method, self.uri, self.version);
        serialize(&start, &self.headers, &self.body)
    }
}

impl Response {
    pub fn new(status: u16) -> Self {
        Self {
            version: "RTSP/1.0".to_owned(),
            status,
            reason: reason(status).to_owned(),
            headers: Headers::default(),
            body: Vec::new(),
        }
    }

    /// A response to `request` that repeats its CSeq and protocol version.
    pub fn for_request(request: &Request, status: u16) -> Self {
        let mut response = Self::new(status);
        response.version = request.version.clone();
        if let Some(cseq) = request.cseq() {
            response.headers.set("CSeq", cseq);
        }
        response
    }

    pub fn with_body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers.set("Content-Type", content_type);
        self.body = body;
        self
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let start = format!("{} {} {}", self.version, self.status, self.reason);
        serialize(&start, &self.headers, &self.body)
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        453 => "Not Enough Bandwidth",
        455 => "Method Not Valid In This State",
        470 => "Connection Authorization Required",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Unknown",
    }
}

fn serialize(start: &str, headers: &Headers, body: &[u8]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(start.len() + 64 * (headers.0.len() + 1) + body.len());
    out.extend_from_slice(start.as_bytes());
    out.extend_from_slice(b"\r\n");
    for (name, value) in headers.iter() {
        if name.eq_ignore_ascii_case("Content-Length") {
            continue;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !body.is_empty() || start.starts_with("RTSP/") || start.starts_with("HTTP/") {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

struct Head<'a> {
    start: [&'a str; 3],
    headers: Headers,
    body_len: usize,
    head_len: usize,
}

fn parse_head(buf: &[u8]) -> Result<Option<Head<'_>>, Error> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buf.len() > MAX_HEAD {
            Err(Error::HeadTooLarge)
        } else {
            Ok(None)
        };
    };
    if end > MAX_HEAD {
        return Err(Error::HeadTooLarge);
    }
    let head = std::str::from_utf8(&buf[..end])
        .map_err(|_| Error::Malformed("head is not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let first = lines.next().ok_or(Error::Malformed("empty head"))?;
    let mut parts = first.splitn(3, ' ');
    let start = [
        parts.next().ok_or(Error::Malformed("start line"))?,
        parts.next().ok_or(Error::Malformed("start line"))?,
        parts.next().unwrap_or(""),
    ];
    let mut headers = Headers::default();
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or(Error::Malformed("header line"))?;
        headers
            .0
            .push((name.trim().to_owned(), value.trim().to_owned()));
    }
    let body_len = match headers.get("Content-Length") {
        Some(v) => v.parse().map_err(|_| Error::Malformed("Content-Length"))?,
        None => 0,
    };
    if body_len > MAX_BODY {
        return Err(Error::BodyTooLarge);
    }
    Ok(Some(Head {
        start,
        headers,
        body_len,
        head_len: end + 4,
    }))
}

/// Parses one request from the front of `buf`. Returns the request and the
/// number of bytes it used, or `None` if the message is not complete yet.
pub fn parse_request(buf: &[u8]) -> Result<Option<(Request, usize)>, Error> {
    let Some(head) = parse_head(buf)? else {
        return Ok(None);
    };
    let total = head.head_len + head.body_len;
    if buf.len() < total {
        return Ok(None);
    }
    let [method, uri, version] = head.start;
    if version.is_empty() {
        return Err(Error::Malformed("request version"));
    }
    let request = Request {
        method: method.to_owned(),
        uri: uri.to_owned(),
        version: version.to_owned(),
        headers: head.headers,
        body: buf[head.head_len..total].to_vec(),
    };
    Ok(Some((request, total)))
}

/// Parses one response from the front of `buf`, like [`parse_request`].
pub fn parse_response(buf: &[u8]) -> Result<Option<(Response, usize)>, Error> {
    let Some(head) = parse_head(buf)? else {
        return Ok(None);
    };
    let total = head.head_len + head.body_len;
    if buf.len() < total {
        return Ok(None);
    }
    let [version, status, reason] = head.start;
    let response = Response {
        version: version.to_owned(),
        status: status
            .parse()
            .map_err(|_| Error::Malformed("status code"))?,
        reason: reason.to_owned(),
        headers: head.headers,
        body: buf[head.head_len..total].to_vec(),
    };
    Ok(Some((response, total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETUP: &[u8] = b"SETUP rtsp://10.0.0.2/1234 RTSP/1.0\r\n\
        Content-Length: 5\r\n\
        Content-Type: application/x-apple-binary-plist\r\n\
        CSeq: 3\r\n\
        DACP-ID: ABCDEF\r\n\
        \r\n\
        hello";

    #[test]
    fn parses_request_with_body() {
        let (req, used) = parse_request(SETUP).unwrap().unwrap();
        assert_eq!(used, SETUP.len());
        assert_eq!(req.method, "SETUP");
        assert_eq!(req.uri, "rtsp://10.0.0.2/1234");
        assert_eq!(req.version, "RTSP/1.0");
        assert_eq!(req.cseq(), Some("3"));
        assert_eq!(
            req.headers.get("content-type"),
            Some("application/x-apple-binary-plist")
        );
        assert_eq!(req.body, b"hello");
    }

    #[test]
    fn waits_for_complete_message() {
        for cut in 0..SETUP.len() {
            assert_eq!(parse_request(&SETUP[..cut]).unwrap(), None, "cut at {cut}");
        }
    }

    #[test]
    fn parses_pipelined_messages() {
        let mut buf = SETUP.to_vec();
        buf.extend_from_slice(b"GET /info RTSP/1.0\r\nCSeq: 4\r\n\r\n");
        let (_, used) = parse_request(&buf).unwrap().unwrap();
        let (second, rest) = parse_request(&buf[used..]).unwrap().unwrap();
        assert_eq!(second.uri, "/info");
        assert_eq!(used + rest, buf.len());
    }

    #[test]
    fn response_round_trip() {
        let (req, _) = parse_request(SETUP).unwrap().unwrap();
        let mut resp = Response::for_request(&req, 200)
            .with_body("application/octet-stream", vec![1, 2, 3]);
        resp.headers.set("Server", "AirTunes/366.0");
        let bytes = resp.to_bytes();
        let (parsed, used) = parse_response(&bytes).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(parsed.status, 200);
        assert_eq!(parsed.body, resp.body);
        assert_eq!(parsed.headers.get("Server"), Some("AirTunes/366.0"));
        assert_eq!(parsed.headers.get("Content-Length"), Some("3"));
        assert!(bytes.starts_with(b"RTSP/1.0 200 OK\r\nCSeq: 3\r\n"));
    }

    #[test]
    fn empty_response_has_zero_length() {
        let bytes = Response::new(200).to_bytes();
        assert_eq!(bytes, b"RTSP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse_request(b"GET\r\n\r\n").is_err());
        assert!(parse_request(b"GET / RTSP/1.0\r\nbroken\r\n\r\n").is_err());
        assert!(parse_request(b"GET / RTSP/1.0\r\nContent-Length: x\r\n\r\n").is_err());
        assert_eq!(
            parse_request(b"GET / RTSP/1.0\r\nContent-Length: 999999999\r\n\r\n"),
            Err(Error::BodyTooLarge)
        );
        assert_eq!(
            parse_request(&vec![b'a'; MAX_HEAD + 1]),
            Err(Error::HeadTooLarge)
        );
        assert!(parse_response(b"RTSP/1.0 abc OK\r\n\r\n").is_err());
    }
}
