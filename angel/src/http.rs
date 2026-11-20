//! A small HTTP/1.1 layer on `std::io`: request and response heads
//! (parsed with httparse), `Content-Length` bodies, and response
//! writing.  Angel needs this rather than an HTTP server crate because
//! proxy mode has to take over the connection after `CONNECT`, and
//! (inside an intercepted TLS connection) to speak HTTP over a stream
//! that is not a socket.
//!
//! Every response Angel writes itself carries a `Content-Length`, so a
//! connection can be kept alive; chunked request bodies are refused.

use std::fmt;
use std::io::{self, BufRead, Read, Write};

/// The longest request or response head read.
const HEAD_LIMIT: usize = 64 * 1024;
const MAX_HEADERS: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Connect,
    Other(String),
}

impl Method {
    fn parse(s: &str) -> Method {
        match s {
            "GET" => Method::Get,
            "HEAD" => Method::Head,
            "POST" => Method::Post,
            "CONNECT" => Method::Connect,
            _ => Method::Other(s.to_string()),
        }
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Connect => "CONNECT",
            Method::Other(s) => s,
        })
    }
}

/// A request head.
#[derive(Clone, Debug)]
pub struct Head {
    pub method: Method,
    /// Raw request-target: origin form (`/a?b`), absolute form
    /// (`http://host/a`) or, for CONNECT, `host:port`.
    pub target: String,
    /// HTTP/1.x minor version.
    pub minor: u8,
    pub headers: Vec<(String, String)>,
}

/// A response head (from an upstream server).
pub struct Status {
    pub code: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

/// The first value of header `name`.
pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// Does a comma-separated header (`Connection`, `Transfer-Encoding`)
/// have `token`?
pub fn has_token(headers: &[(String, String)], name: &str, token: &str) -> bool {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .any(|(_, v)| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }

    /// Whether the client wants the connection kept open after this
    /// request.
    pub fn keep_alive(&self) -> bool {
        if has_token(&self.headers, "Connection", "close") {
            return false;
        }
        self.minor >= 1 || has_token(&self.headers, "Connection", "keep-alive")
    }

    /// The body length: `Ok(0)` with no body, `Err` for one that cannot
    /// be framed (chunked, or a bad length).
    pub fn body_len(&self) -> Result<u64, u16> {
        if self.header("Transfer-Encoding").is_some() {
            return Err(411);
        }
        match self.header("Content-Length") {
            None => Ok(0),
            Some(v) => v.trim().parse().map_err(|_| 400),
        }
    }
}

/// Read one head's bytes: lines up to the empty line.  Empty lines
/// before it are skipped, as RFC 9112 allows.  `Ok(None)` is a clean
/// end of the stream before any byte of a head.
fn head_bytes<R: BufRead>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    loop {
        let start = buf.len();
        let n = r.by_ref().take((HEAD_LIMIT - start + 1) as u64).read_until(b'\n', &mut buf)?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed inside a head"));
        }
        if buf.len() > HEAD_LIMIT {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "head too large"));
        }
        let line = &buf[start..];
        if line == b"\r\n" || line == b"\n" {
            if start == 0 {
                buf.clear();
                continue;
            }
            return Ok(Some(buf));
        }
    }
}

fn bad(e: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

fn headers_of(hs: &[httparse::Header]) -> Vec<(String, String)> {
    hs.iter().map(|h| (h.name.to_string(), String::from_utf8_lossy(h.value).trim().to_string())).collect()
}

/// Read a request head.  `Ok(None)`: the client closed the connection.
pub fn read_head<R: BufRead>(r: &mut R) -> io::Result<Option<Head>> {
    let Some(buf) = head_bytes(r)? else { return Ok(None) };
    let mut hs = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut hs);
    match req.parse(&buf).map_err(bad)? {
        httparse::Status::Complete(_) => {}
        httparse::Status::Partial => return Err(bad("incomplete head")),
    }
    Ok(Some(Head {
        method: Method::parse(req.method.unwrap_or("")),
        target: req.path.unwrap_or("").to_string(),
        minor: req.version.unwrap_or(1),
        headers: headers_of(req.headers),
    }))
}

/// Read a response head.
pub fn read_status<R: BufRead>(r: &mut R) -> io::Result<Status> {
    let buf = head_bytes(r)?.ok_or_else(|| bad("no response"))?;
    let mut hs = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut resp = httparse::Response::new(&mut hs);
    match resp.parse(&buf).map_err(bad)? {
        httparse::Status::Complete(_) => {}
        httparse::Status::Partial => return Err(bad("incomplete head")),
    }
    Ok(Status {
        code: resp.code.unwrap_or(502),
        reason: resp.reason.unwrap_or("").to_string(),
        headers: headers_of(resp.headers),
    })
}

pub fn reason(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        200 => "OK",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// Write a whole response.  `head_only` (a HEAD request) leaves out
/// the body but keeps its length.
pub fn write_response<W: Write>(
    w: &mut W,
    code: u16,
    headers: &[(String, String)],
    body: &[u8],
    head_only: bool,
    keep_alive: bool,
) -> io::Result<()> {
    let mut out = Vec::with_capacity(512 + if head_only { 0 } else { body.len() });
    write!(out, "HTTP/1.1 {code} {}\r\n", reason(code))?;
    for (k, v) in headers {
        // A value with a line break would start a header of its own.
        if !v.contains(['\r', '\n']) {
            write!(out, "{k}: {v}\r\n")?;
        }
    }
    write!(out, "Content-Length: {}\r\n", body.len())?;
    if !keep_alive {
        out.extend_from_slice(b"Connection: close\r\n");
    }
    out.extend_from_slice(b"\r\n");
    if !head_only {
        out.extend_from_slice(body);
    }
    w.write_all(&out)?;
    w.flush()
}

/// A stream with some bytes already read from it (by a `BufReader`
/// that is being given up) put back in front.
pub struct Prefixed<S> {
    pre: Vec<u8>,
    at: usize,
    pub inner: S,
}

impl<S> Prefixed<S> {
    pub fn new(pre: Vec<u8>, inner: S) -> Self {
        Prefixed { pre, at: 0, inner }
    }

    /// The bytes not yet read back.
    pub fn take_pre(&mut self) -> Vec<u8> {
        let rest = self.pre.split_off(self.at);
        self.pre.clear();
        self.at = 0;
        rest
    }
}

impl<S: Read> Read for Prefixed<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at < self.pre.len() {
            let n = (self.pre.len() - self.at).min(buf.len());
            buf[..n].copy_from_slice(&self.pre[self.at..self.at + n]);
            self.at += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl<S: Write> Write for Prefixed<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    #[test]
    fn heads() {
        let raw = b"\r\nGET http://a.example/x?y HTTP/1.1\r\nHost: a.example\r\nConnection: Keep-Alive, Upgrade\r\n\r\n\
                    CONNECT b.example:443 HTTP/1.0\r\n\r\n";
        let mut r = BufReader::new(Cursor::new(&raw[..]));
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.method, Method::Get);
        assert_eq!(h.target, "http://a.example/x?y");
        assert_eq!(h.header("host"), Some("a.example"));
        assert!(has_token(&h.headers, "connection", "upgrade"));
        assert!(h.keep_alive());
        assert_eq!(h.body_len(), Ok(0));
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.method, Method::Connect);
        assert_eq!(h.target, "b.example:443");
        assert!(!h.keep_alive());
        assert!(read_head(&mut r).unwrap().is_none());
    }

    #[test]
    fn bodies() {
        let raw = b"POST /add HTTP/1.1\r\nContent-Length: 7\r\n\r\nentry=x";
        let mut r = BufReader::new(Cursor::new(&raw[..]));
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.body_len(), Ok(7));
        let raw = b"POST /add HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        let h = read_head(&mut BufReader::new(Cursor::new(&raw[..]))).unwrap().unwrap();
        assert_eq!(h.body_len(), Err(411));
        assert!(read_head(&mut BufReader::new(Cursor::new(&b"GET / HTTP/1.1\r\nHost"[..]))).is_err());
    }

    #[test]
    fn responses() {
        let mut out = Vec::new();
        let hs = vec![("X-A".to_string(), "1".to_string()), ("X-B".to_string(), "a\r\nEvil: 1".to_string())];
        write_response(&mut out, 404, &hs, b"gone", true, false).unwrap();
        assert_eq!(out, b"HTTP/1.1 404 Not Found\r\nX-A: 1\r\nContent-Length: 4\r\nConnection: close\r\n\r\n");
        let raw = b"HTTP/1.1 200 OK\r\nSet-Cookie: a=b\r\n\r\nbody";
        let mut r = BufReader::new(Cursor::new(&raw[..]));
        let s = read_status(&mut r).unwrap();
        assert_eq!((s.code, s.headers.len()), (200, 1));
        let mut rest = String::new();
        r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "body");
    }

    #[test]
    fn prefixed() {
        let mut p = Prefixed::new(b"ab".to_vec(), Cursor::new(b"cd".to_vec()));
        let mut s = String::new();
        p.read_to_string(&mut s).unwrap();
        assert_eq!(s, "abcd");
    }
}
