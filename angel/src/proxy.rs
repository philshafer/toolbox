//! Proxy mode (`--proxy`): Angel as the browser's HTTP proxy, set by
//! hand or by `/proxy.pac`, so listed sites show through Angel at
//! their own addresses.
//!
//! - `CONNECT` to a listed host: Angel answers the TLS itself, with a
//!   certificate for the host from its own CA ([`crate::ca`]), and
//!   serves the requests inside.  Page loads are rendered as on
//!   `/read/` (links word [`rewrite::DIRECT`]); Angel's own
//!   subresource paths (`/img/https://...` and the rest) are answered
//!   from Angel; anything else is relayed to the site.
//! - `CONNECT` to any other host: a blind tunnel (ports 443 and 8443).
//! - `GET http://...` (absolute form): the same, for plain http.
//!
//! Relayed requests for listed sites go without the device's cookies,
//! and the site's `Set-Cookie` is not passed back (D13): the device
//! never holds a listed site's cookies.  Other sites' requests pass
//! untouched.

use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConnection, StreamOwned};
use url::{Position, Url};

use crate::http::{self, Head, Method, Prefixed};
use crate::{clean, fetch, pages, quiet, sitelist};

/// Ports a blind tunnel may go to.
pub const TUNNEL_PORTS: [u16; 2] = [443, 8443];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a relay waits on the site.
const RELAY_IDLE: Duration = Duration::from_secs(60);
/// A tunnel quiet in both directions this long is closed.
const TUNNEL_IDLE: Duration = Duration::from_secs(600);
/// How often a tunnel's pumps look at the idle time.
const TUNNEL_POLL: Duration = Duration::from_secs(30);

/// The site an intercepted TLS connection is for.
#[derive(Clone, Debug)]
pub struct Site {
    pub host: String,
    pub port: u16,
}

/// What to do with one request.
pub enum Target {
    /// One of Angel's own pages.  `target` is the origin-form path;
    /// `root` fills in [`pages::ROOT`]: empty, or Angel's own address
    /// when the reply is served under a site's address.
    Angel { target: String, root: String, proxied: bool },
    /// A CONNECT to take over.
    Connect,
    /// A listed site's page, rendered.
    Direct { url: Url, root: String },
    /// A form (form-encoded) posted to a listed site: Angel sends it
    /// with the shared jar and renders the answer, as for `Direct`.
    Post { url: Url, root: String },
    /// Passed to the site as it is (cookies dropped when `listed`).
    Relay { url: Url, listed: bool },
    Refuse(u16, &'static str),
}

pub fn listed(list: &sitelist::SiteList, host: &str) -> bool {
    list.with(|l| !l.matching(host).is_empty())
}

/// Angel's own paths, answered on any listed site's address: the
/// subresource proxies (which a rendered page uses root-relative),
/// the bar's reload and clear, and the stylesheets.
fn angel_path(pq: &str) -> bool {
    let path = pq.split('?').next().unwrap_or("");
    if matches!(path, "/angel.css" | pages::PAGE_CSS_PATH | quiet::NO_POST) {
        return true;
    }
    ["/img/", "/page-img/", "/css/", "/font/", "/reload/direct/", "/clear/direct/"].iter().any(|p| {
        pq.strip_prefix(p).is_some_and(|r| {
            let r = r.get(..6).unwrap_or(r).to_ascii_lowercase();
            r.starts_with("http:") || r.starts_with("https:")
        })
    })
}

/// A page load (rather than an image, a script's fetch or a frame).
fn is_document(head: &Head) -> bool {
    match head.header("Sec-Fetch-Dest") {
        Some(d) => d.eq_ignore_ascii_case("document"),
        None => head.header("Accept").is_some_and(|a| a.contains("text/html")),
    }
}

/// A form-encoded body, the only kind Angel posts itself.
pub fn is_form(head: &Head) -> bool {
    head.header("Content-Type").is_some_and(|ct| ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case(fetch::FORM))
}

/// Is `url` Angel itself (a manually set proxy sends Angel's own
/// addresses through it too)?
fn is_self(url: &Url, local: SocketAddr) -> bool {
    if url.port_or_known_default() != Some(local.port()) {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(a)) => IpAddr::V4(a) == local.ip() || a.is_loopback(),
        Some(url::Host::Ipv6(a)) => IpAddr::V6(a) == local.ip() || a.is_loopback(),
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Sort a request.  `site` is the intercepted site, if this is inside
/// a taken-over CONNECT; `local` is Angel's address on this
/// connection.
pub fn classify(
    list: &sitelist::SiteList,
    proxy: bool,
    head: &Head,
    site: Option<&Site>,
    local: SocketAddr,
) -> Target {
    if head.method == Method::Connect {
        return if site.is_some() || !proxy {
            Target::Refuse(405, "CONNECT is only for proxy mode.")
        } else {
            Target::Connect
        };
    }
    let url = match site {
        Some(s) => {
            if !head.target.starts_with('/') {
                return Target::Refuse(400, "Bad request target.");
            }
            let port = if s.port == 443 { String::new() } else { format!(":{}", s.port) };
            match Url::parse(&format!("https://{}{port}{}", s.host, head.target)) {
                Ok(u) => u,
                Err(_) => return Target::Refuse(400, "Bad request target."),
            }
        }
        None => {
            let lower = head.target.get(..8).unwrap_or(&head.target).to_ascii_lowercase();
            if !lower.starts_with("http://") && !lower.starts_with("https://") {
                return Target::Angel { target: head.target.clone(), root: String::new(), proxied: false };
            }
            let Ok(u) = Url::parse(&head.target) else {
                return Target::Refuse(400, "Bad request target.");
            };
            if is_self(&u, local) {
                return Target::Angel { target: u[Position::BeforePath..].to_string(), root: String::new(), proxied: false };
            }
            if !proxy {
                return Target::Refuse(403, "This angel is not a proxy (start it with --proxy).");
            }
            u
        }
    };
    let host = url.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_string();
    if !listed(list, &host) {
        return Target::Relay { url, listed: false };
    }
    let root = format!("http://{local}");
    let pq = &url[Position::BeforePath..];
    if angel_path(pq) {
        return Target::Angel { target: pq.to_string(), root, proxied: true };
    }
    if matches!(head.method, Method::Get | Method::Head)
        && is_document(head)
        && head.body_len() == Ok(0)
        && !clean::is_direct(&url)
    {
        return Target::Direct { url, root };
    }
    if head.method == Method::Post && is_document(head) && is_form(head) && !clean::is_direct(&url) {
        return Target::Post { url, root };
    }
    Target::Relay { url, listed: true }
}

/// `host:port` of a CONNECT.
pub fn connect_target(target: &str) -> Option<(String, u16)> {
    let u = Url::parse(&format!("https://{target}/")).ok()?;
    let host = u.host_str()?.trim_start_matches('[').trim_end_matches(']').to_string();
    // A bare host gets 443 from the URL; CONNECT needs the port given.
    target.rsplit_once(':')?.1.parse::<u16>().ok()?;
    Some((host, u.port_or_known_default()?))
}

/// The TLS settings for talking to sites: the usual web roots.
pub fn client_config() -> Arc<ClientConfig> {
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.into() };
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

/// Connect to a site, refusing private addresses (as for fetches)
/// unless `allow_private`.
pub fn dial(host: &str, port: u16, allow_private: bool) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    if !allow_private && addrs.iter().any(|a| !fetch::is_public(a.ip())) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "private address"));
    }
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for a in &addrs {
        match TcpStream::connect_timeout(a, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

enum Up {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for Up {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Up::Plain(s) => s.read(buf),
            Up::Tls(s) => match s.read(buf) {
                // Many sites close without TLS's goodbye.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                r => r,
            },
        }
    }
}

impl Write for Up {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Up::Plain(s) => s.write(buf),
            Up::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Up::Plain(s) => s.flush(),
            Up::Tls(s) => s.flush(),
        }
    }
}

/// Headers that belong to one connection, not the request.
const HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "proxy-authenticate",
    "te",
    "trailer",
    "upgrade",
    "expect",
];

fn hop(name: &str, headers: &[(String, String)]) -> bool {
    let n = name.to_ascii_lowercase();
    HOP.contains(&n.as_str()) || http::has_token(headers, "Connection", &n)
}

/// What a relay did, for the log.
pub struct Relayed {
    pub status: u16,
    pub sent: u64,
    pub note: String,
}

/// Pass one request to the site and its answer back, then the
/// connection is done (both sides get `Connection: close`, so the
/// answer runs to the end of the stream however it is framed).
pub fn relay<S: Read + Write>(
    rd: &mut BufReader<S>,
    head: &Head,
    url: &Url,
    listed: bool,
    tls: &Arc<ClientConfig>,
    allow_private: bool,
) -> Result<Relayed, (u16, String)> {
    let len = head.body_len().map_err(|c| (c, "Angel cannot pass on a chunked request body.".to_string()))?;
    let host = url.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_string();
    let port = url.port_or_known_default().unwrap_or(80);
    let tcp = dial(&host, port, allow_private).map_err(|e| (502, format!("{host}: {e}")))?;
    let _ = tcp.set_read_timeout(Some(RELAY_IDLE));
    let _ = tcp.set_write_timeout(Some(RELAY_IDLE));
    let mut up = if url.scheme() == "https" {
        let name = ServerName::try_from(host.clone()).map_err(|e| (502, format!("{host}: {e}")))?;
        let conn = ClientConnection::new(Arc::clone(tls), name).map_err(|e| (502, format!("{host}: {e}")))?;
        Up::Tls(Box::new(StreamOwned::new(conn, tcp)))
    } else {
        Up::Plain(tcp)
    };

    let mut out = format!("{} {} HTTP/1.1\r\nHost: {}\r\n", head.method, &url[Position::BeforePath..], &url[Position::BeforeHost..Position::AfterPort]);
    for (k, v) in &head.headers {
        if k.eq_ignore_ascii_case("host") || hop(k, &head.headers) || (listed && k.eq_ignore_ascii_case("cookie")) {
            continue;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    if len > 0 && http::has_token(&head.headers, "Expect", "100-continue") {
        let w = rd.get_mut();
        w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").and_then(|()| w.flush()).map_err(|e| (400, e.to_string()))?;
    }
    let sent = up
        .write_all(out.as_bytes())
        .and_then(|()| io::copy(&mut rd.by_ref().take(len), &mut up))
        .and_then(|n| up.flush().map(|()| n));
    match sent {
        Ok(n) if n == len => {}
        Ok(_) => return Err((400, "The request body was cut short.".into())),
        Err(e) => return Err((502, format!("{host}: {e}"))),
    }

    let mut ub = BufReader::new(up);
    let st = loop {
        let st = http::read_status(&mut ub).map_err(|e| (502, format!("{host}: {e}")))?;
        // Angel answered any `Expect` itself.
        if !(100..200).contains(&st.code) || st.code == 101 {
            break st;
        }
    };
    let mut back = format!("HTTP/1.1 {} {}\r\n", st.code, st.reason);
    let mut dropped = 0;
    for (k, v) in &st.headers {
        let te = k.eq_ignore_ascii_case("transfer-encoding");
        if (!te && hop(k, &st.headers)) || (listed && (k.eq_ignore_ascii_case("set-cookie") || k.eq_ignore_ascii_case("alt-svc"))) {
            dropped += usize::from(k.eq_ignore_ascii_case("set-cookie"));
            continue;
        }
        back.push_str(&format!("{k}: {v}\r\n"));
    }
    back.push_str("Connection: close\r\n\r\n");
    let w = rd.get_mut();
    w.write_all(back.as_bytes()).map_err(|e| (0, e.to_string()))?;
    let mut sent = back.len() as u64;
    let bodiless = head.method == Method::Head || st.code == 204 || st.code == 304;
    if !bodiless {
        // An error partway (either side going away) just ends it.
        sent += io::copy(&mut ub, w).unwrap_or(0);
    }
    let _ = w.flush();
    let note = format!("relay{}", if dropped > 0 { format!(" set-cookie-dropped={dropped}") } else { String::new() });
    Ok(Relayed { status: st.code, sent, note })
}

fn idle_secs(epoch: Instant, last: &AtomicU64) -> u64 {
    epoch.elapsed().as_secs().saturating_sub(last.load(Ordering::Relaxed))
}

/// Copy one direction of a tunnel until it ends, or until the tunnel
/// has been quiet both ways for `TUNNEL_IDLE`.
fn pump(mut from: TcpStream, mut to: TcpStream, epoch: Instant, last: &AtomicU64) -> u64 {
    let mut buf = vec![0u8; 16 * 1024];
    let mut total = 0;
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
                total += n as u64;
                last.store(epoch.elapsed().as_secs(), Ordering::Relaxed);
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if idle_secs(epoch, last) >= TUNNEL_IDLE.as_secs() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = to.shutdown(Shutdown::Write);
    total
}

/// A blind tunnel between the device and a site: (bytes up, bytes
/// down).
pub fn tunnel(mut client: Prefixed<TcpStream>, mut up: TcpStream) -> io::Result<(u64, u64)> {
    let pre = client.take_pre();
    up.write_all(&pre)?;
    let c = client.inner;
    for s in [&c, &up] {
        s.set_read_timeout(Some(TUNNEL_POLL))?;
        s.set_write_timeout(Some(TUNNEL_IDLE))?;
    }
    let epoch = Instant::now();
    let last = Arc::new(AtomicU64::new(0));
    let (c2, up2) = (c.try_clone()?, up.try_clone()?);
    let last2 = Arc::clone(&last);
    let down = thread::Builder::new().name("tunnel".into()).spawn(move || pump(up2, c2, epoch, &last2))?;
    let sent = pump(c, up, epoch, &last) + pre.len() as u64;
    Ok((sent, down.join().unwrap_or(0)))
}

/// Take over a CONNECT to a listed site: say yes, then answer the TLS
/// handshake with Angel's certificate for `host`.
pub fn accept_tls(
    mut client: Prefixed<TcpStream>,
    cfg: Arc<rustls::ServerConfig>,
) -> Result<StreamOwned<ServerConnection, Prefixed<TcpStream>>, String> {
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").map_err(|e| e.to_string())?;
    let conn = ServerConnection::new(cfg).map_err(|e| e.to_string())?;
    let mut tls = StreamOwned::new(conn, client);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock).map_err(|e| e.to_string())?;
    }
    Ok(tls)
}

/// Write a refusal straight to a connection that is not yet HTTP
/// inside (a CONNECT).
pub fn refuse<W: Write>(w: &mut W, code: u16, msg: &str) {
    let hs = vec![("Content-Type".to_string(), "text/plain; charset=utf-8".to_string())];
    let _ = http::write_response(w, code, &hs, format!("{msg}\n").as_bytes(), false, false);
}

/// One list entry as a JavaScript regular expression matching what
/// [`sitelist::fnmatch`] does: `*` and `?` match dots too, brackets
/// are classes (`!` or `^` negates), an unclosed `[` is itself.
fn entry_regex(entry: &str) -> String {
    fn lit(c: u8, out: &mut String) {
        if !c.is_ascii_alphanumeric() {
            out.push('\\');
        }
        out.push(c as char);
    }
    fn class(pat: &[u8]) -> Option<(String, usize)> {
        let mut j = 1;
        let neg = matches!(pat.get(j), Some(b'!' | b'^'));
        if neg {
            j += 1;
        }
        let mut s = String::from(if neg { "[^" } else { "[" });
        let mut first = true;
        loop {
            let &lo = pat.get(j)?;
            if lo == b']' && !first {
                s.push(']');
                return Some((s, j + 1));
            }
            first = false;
            match (pat.get(j + 1), pat.get(j + 2)) {
                (Some(b'-'), Some(&hi)) if hi != b']' => {
                    // A backward range matches nothing, as in fnmatch;
                    // in a regex it would be an error.
                    if lo <= hi {
                        lit(lo, &mut s);
                        s.push('-');
                        lit(hi, &mut s);
                    }
                    j += 3;
                }
                _ => {
                    lit(lo, &mut s);
                    j += 1;
                }
            }
        }
    }
    let b = entry.as_bytes();
    let mut out = String::from("^");
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'*' => out.push_str(".*"),
            b'?' => out.push('.'),
            b'[' => {
                if let Some((c, n)) = class(&b[i..]) {
                    out.push_str(&c);
                    i += n;
                    continue;
                }
                out.push_str("\\[");
            }
            c => lit(c, &mut out),
        }
        i += 1;
    }
    out.push('$');
    out
}

/// `/proxy.pac`: the listed sites (and every name under them) through
/// Angel at `addr`, everything else direct.  There is no `DIRECT`
/// fallback for listed sites: if Angel is down they fail, rather than
/// quietly loading unfiltered.
pub fn pac(entries: &[String], addr: &str) -> String {
    let mut s = String::from(
        "// Angel's proxy settings: the sites on Angel's list go through\n\
         // Angel, everything else goes direct.\n",
    );
    s.push_str(&format!("var angel = \"PROXY {addr}\";\nvar sites = [\n"));
    for e in entries {
        s.push_str(&format!("  /{}/,\n", entry_regex(e)));
    }
    s.push_str(
        "];\n\
         function FindProxyForURL(url, host) {\n\
         \x20 var h = host.toLowerCase().replace(/\\.$/, \"\");\n\
         \x20 for (;;) {\n\
         \x20   for (var i = 0; i < sites.length; i++)\n\
         \x20     if (sites[i].test(h)) return angel;\n\
         \x20   var dot = h.indexOf(\".\");\n\
         \x20   if (dot < 0) return \"DIRECT\";\n\
         \x20   h = h.substring(dot + 1);\n\
         \x20 }\n\
         }\n",
    );
    s
}

/// The address a PAC file names: the one the device used to fetch
/// it (its `Host`), if it looks like a host and port, else Angel's
/// address on the connection.
pub fn pac_addr(host: Option<&str>, local: SocketAddr) -> String {
    match host {
        Some(h) if !h.is_empty() && h.bytes().all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c)) => {
            if h.rsplit_once(':').is_some_and(|(a, p)| !a.ends_with(':') && p.parse::<u16>().is_ok()) {
                h.to_string()
            } else {
                // No port given: port 80.
                format!("{h}:80")
            }
        }
        _ => local.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(raw: &str) -> Head {
        http::read_head(&mut BufReader::new(raw.as_bytes())).unwrap().unwrap()
    }

    fn list(entries: &[&str]) -> sitelist::SiteList {
        let p = std::env::temp_dir().join(format!("angel-proxy-test-{}-{}.list", std::process::id(), entries.len()));
        std::fs::write(&p, entries.join("\n") + "\n").unwrap();
        // Left in place: the list rereads its file when it changes.
        sitelist::SiteList::open(p)
    }

    fn kind(t: &Target) -> String {
        match t {
            Target::Angel { target, root, proxied } => format!("angel {target} root={root} proxied={proxied}"),
            Target::Connect => "connect".into(),
            Target::Direct { url, .. } => format!("direct {url}"),
            Target::Post { url, .. } => format!("post {url}"),
            Target::Relay { url, listed } => format!("relay {url} listed={listed}"),
            Target::Refuse(c, _) => format!("refuse {c}"),
        }
    }

    #[test]
    fn classifying() {
        let l = list(&["bbc.com", "*.cnn.com"]);
        let local: SocketAddr = "192.168.1.5:8080".parse().unwrap();
        let site = Site { host: "www.bbc.com".into(), port: 443 };
        let c = |raw: &str, s: Option<&Site>| kind(&classify(&l, true, &head(raw), s, local));
        let doc = "Sec-Fetch-Dest: document\r\n";
        assert_eq!(c("GET /list HTTP/1.1\r\n\r\n", None), "angel /list root= proxied=false");
        assert_eq!(c("CONNECT www.bbc.com:443 HTTP/1.1\r\n\r\n", None), "connect");
        assert_eq!(c("CONNECT www.bbc.com:443 HTTP/1.1\r\n\r\n", Some(&site)), "refuse 405");
        assert_eq!(c(&format!("GET /news HTTP/1.1\r\n{doc}\r\n"), Some(&site)), "direct https://www.bbc.com/news");
        assert_eq!(c("GET /news HTTP/1.1\r\nAccept: text/html\r\n\r\n", Some(&site)), "direct https://www.bbc.com/news");
        assert_eq!(c("GET /x.js HTTP/1.1\r\nSec-Fetch-Dest: script\r\n\r\n", Some(&site)), "relay https://www.bbc.com/x.js listed=true");
        assert_eq!(c(&format!("POST /f HTTP/1.1\r\n{doc}\r\n"), Some(&site)), "relay https://www.bbc.com/f listed=true");
        let form = "Content-Type: application/x-www-form-urlencoded; charset=UTF-8\r\nContent-Length: 3\r\n";
        assert_eq!(c(&format!("POST /f HTTP/1.1\r\n{doc}{form}\r\nq=1"), Some(&site)), "post https://www.bbc.com/f");
        // Script's own POSTs (not a page load), and multipart, are relayed.
        assert_eq!(c(&format!("POST /f HTTP/1.1\r\nSec-Fetch-Dest: empty\r\n{form}\r\nq=1"), Some(&site)), "relay https://www.bbc.com/f listed=true");
        let multi = "Content-Type: multipart/form-data; boundary=x\r\nContent-Length: 3\r\n";
        assert_eq!(c(&format!("POST /f HTTP/1.1\r\n{doc}{multi}\r\nq=1"), Some(&site)), "relay https://www.bbc.com/f listed=true");
        assert_eq!(c(&format!("POST http://cnn.com/f HTTP/1.1\r\n{doc}{form}\r\nq=1"), None), "relay http://cnn.com/f listed=false");
        assert_eq!(
            c(&format!("GET /reel/video/p0/watch HTTP/1.1\r\n{doc}\r\n"), Some(&site)),
            "relay https://www.bbc.com/reel/video/p0/watch listed=true"
        );
        assert_eq!(
            c("GET /img/https://ichef.bbci.co.uk/a.jpg HTTP/1.1\r\n\r\n", Some(&site)),
            "angel /img/https://ichef.bbci.co.uk/a.jpg root=http://192.168.1.5:8080 proxied=true"
        );
        assert_eq!(
            c("GET /angel-page.css HTTP/1.1\r\n\r\n", Some(&site)),
            "angel /angel-page.css root=http://192.168.1.5:8080 proxied=true"
        );
        assert_eq!(c("GET /img/logo.png HTTP/1.1\r\n\r\n", Some(&site)), "relay https://www.bbc.com/img/logo.png listed=true");
        assert_eq!(c(&format!("GET http://edition.cnn.com/ HTTP/1.1\r\n{doc}\r\n"), None), "direct http://edition.cnn.com/");
        assert_eq!(c(&format!("GET http://cnn.com/ HTTP/1.1\r\n{doc}\r\n"), None), "relay http://cnn.com/ listed=false");
        assert_eq!(c("GET http://192.168.1.5:8080/list HTTP/1.1\r\n\r\n", None), "angel /list root= proxied=false");
        assert_eq!(c("GET http://localhost:8080/ HTTP/1.1\r\n\r\n", None), "angel / root= proxied=false");
        let off = kind(&classify(&l, false, &head("GET http://bbc.com/ HTTP/1.1\r\n\r\n"), None, local));
        assert_eq!(off, "refuse 403");
    }

    #[test]
    fn connect_targets() {
        assert_eq!(connect_target("www.bbc.com:443"), Some(("www.bbc.com".into(), 443)));
        assert_eq!(connect_target("[2001:db8::1]:8443"), Some(("2001:db8::1".into(), 8443)));
        assert_eq!(connect_target("www.bbc.com"), None);
        assert_eq!(connect_target("a b:443"), None);
    }

    #[test]
    fn pac_regexes() {
        assert_eq!(entry_regex("bbc.co.uk"), "^bbc\\.co\\.uk$");
        assert_eq!(entry_regex("ad*.cnn.com"), "^ad.*\\.cnn\\.com$");
        assert_eq!(entry_regex("[!a-c]x?.org"), "^[^a-c]x.\\.org$");
        assert_eq!(entry_regex("[]x]y"), "^[\\]x]y$");
        assert_eq!(entry_regex("[c-a]"), "^[]$");
        assert_eq!(entry_regex("a[b"), "^a\\[b$");
        let p = pac(&["bbc.com".into()], "192.168.1.5:8080");
        assert!(p.contains("var angel = \"PROXY 192.168.1.5:8080\";\nvar sites = [\n  /^bbc\\.com$/,\n];"));
        let local: SocketAddr = "10.0.0.2:8080".parse().unwrap();
        assert_eq!(pac_addr(Some("angel.lan:8080"), local), "angel.lan:8080");
        assert_eq!(pac_addr(Some("angel.lan"), local), "angel.lan:80");
        assert_eq!(pac_addr(Some("[::1]:8080"), local), "[::1]:8080");
        assert_eq!(pac_addr(Some("evil\";x"), local), "10.0.0.2:8080");
        assert_eq!(pac_addr(None, local), "10.0.0.2:8080");
    }

    /// A site certificate from the CA verifies against the CA, as a
    /// device with it installed would check it.
    #[test]
    fn intercepted_handshake() {
        let dir = std::env::temp_dir().join(format!("angel-proxy-ca-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ca = crate::ca::Ca::open(&dir).unwrap();
        let cfg = ca.server_config("www.example.com").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut rd = BufReader::new(s);
            let h = http::read_head(&mut rd).unwrap().unwrap();
            assert_eq!(h.method, Method::Connect);
            let pre = rd.buffer().to_vec();
            let mut tls = accept_tls(Prefixed::new(pre, rd.into_inner()), cfg).unwrap();
            let mut rd = BufReader::new(&mut tls);
            let h = http::read_head(&mut rd).unwrap().unwrap();
            http::write_response(rd.get_mut(), 200, &[], h.target.as_bytes(), false, false).unwrap();
            tls.conn.send_close_notify();
            let _ = tls.flush();
        });
        let mut roots = RootCertStore::empty();
        use rustls::pki_types::pem::PemObject;
        roots.add(rustls::pki_types::CertificateDer::from_pem_slice(ca.pem.as_bytes()).unwrap()).unwrap();
        let ccfg = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut tcp = TcpStream::connect(addr).unwrap();
        tcp.write_all(b"CONNECT www.example.com:443 HTTP/1.1\r\n\r\n").unwrap();
        let mut rd = BufReader::new(tcp);
        let st = http::read_status(&mut rd).unwrap();
        assert_eq!(st.code, 200);
        let conn = ClientConnection::new(Arc::new(ccfg), ServerName::try_from("www.example.com").unwrap()).unwrap();
        let mut tls = StreamOwned::new(conn, rd.into_inner());
        tls.write_all(b"GET /hello HTTP/1.1\r\nHost: www.example.com\r\n\r\n").unwrap();
        let mut got = String::new();
        let _ = tls.read_to_string(&mut got);
        assert!(got.ends_with("\r\n\r\n/hello"), "{got}");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
