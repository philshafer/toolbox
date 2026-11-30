//! HTTP front end: a thread per connection (Angel's own small HTTP
//! layer, `http`), a gate that lets `--threads` requests do work at a
//! time, and routing.  In proxy mode the connection may turn into an
//! intercepted TLS connection or a tunnel (`proxy`).

use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use percent_encoding::percent_decode_str;
use url::Url;

use crate::ca::Ca;
use crate::cache::{self, Cache};
use crate::fetch::{self, FetchError, Fetcher};
use crate::http::{self, Head, Method, Prefixed};
use crate::image::{self, Verdict};
use crate::proxy::{self, Target};
use crate::render::Mode;
use crate::rewrite::DIRECT;
use crate::sitelist::{self, SiteList};
use crate::sites::{self, Sites};
use crate::stats::{self, Row, Stat, Stats};
use crate::statics::{self, Found};
use crate::tls::{self, Certs};
use crate::tweet::{self, Tweet};
use crate::tracker::Trackers;
use crate::{Opts, charset, css, pages, quiet, render, rewrite, target, tracker};

struct App {
    opts: Opts,
    fetcher: Fetcher,
    pages: Cache<Page>,
    images: Cache<Img>,
    /// X posts by ID; None (not found) is cached too, for less long.
    tweets: Cache<Option<Tweet>>,
    list: SiteList,
    sites: Sites,
    trackers: Trackers,
    stats: Stats,
    gate: Gate,
    /// Open connections and tunnels, against `MAX_CONNS` and
    /// `MAX_TUNNELS`.
    conns: AtomicUsize,
    tunnels: AtomicUsize,
    /// The CA (proxy mode, or for Angel's own HTTPS), and the TLS
    /// settings for relaying to sites.
    ca: Option<Ca>,
    tls: Arc<rustls::ClientConfig>,
    https: Option<Https>,
}

/// Angel's own HTTPS address.
struct Https {
    addr: SocketAddr,
    certs: Certs,
    /// Angel's names ([`tls::names`]).
    names: Vec<String>,
    /// `--tls-name`, for a real certificate's name.
    given: Vec<String>,
}

impl Https {
    /// `https://name[:port]` for Angel on this connection: the name the
    /// device used (`host`) when the certificate is good for it, else
    /// (a real certificate) the first `--tls-name`, else the address.
    fn base(&self, host: Option<&str>, local: IpAddr) -> String {
        let name = host.map(host_part).filter(|h| is_hostname(h)).map(str::to_ascii_lowercase);
        let name = match (&self.certs, name) {
            (_, Some(n)) if self.names.contains(&n) => n,
            (Certs::Own(_), Some(n)) if n.parse::<IpAddr>().is_err() => n,
            (Certs::Own(_), _) if !self.given.is_empty() => self.given[0].clone(),
            _ => match local {
                IpAddr::V6(a) => format!("[{a}]"),
                a => a.to_string(),
            },
        };
        match self.addr.port() {
            443 => format!("https://{name}"),
            p => format!("https://{name}:{p}"),
        }
    }

    /// Whether a CONNECT to `host:port` is for this address.
    fn is_self(&self, host: &str, port: u16, local: IpAddr) -> bool {
        port == self.addr.port()
            && (self.names.contains(&host.to_ascii_lowercase())
                || host.parse::<IpAddr>().is_ok_and(|a| a == local || a.is_loopback()))
    }
}

/// The host in a `Host` header, without the port or brackets.
fn host_part(h: &str) -> &str {
    match h.strip_prefix('[') {
        Some(r) => r.split(']').next().unwrap_or(r),
        None => h.rsplit_once(':').map_or(h, |(a, _)| a),
    }
}

/// Safe to put back into a page and a script: letters, digits, `.`,
/// `-`, and `:` (IPv6).
fn is_hostname(h: &str) -> bool {
    !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:".contains(&b))
}

/// The parts of a request the handlers look at.
struct Req {
    method: Method,
    /// Raw request-target: path and query.
    target: String,
    host: Option<String>,
    origin: Option<String>,
    referer: Option<String>,
    fetch_site: Option<String>,
    fetch_dest: Option<String>,
    /// Angel's address on this connection.
    local: SocketAddr,
    /// Asked for under a listed site's address, through the proxy.
    proxied: bool,
    /// On Angel's HTTPS address.
    secure: bool,
    /// POST body (form data), capped at `BODY_LIMIT`.
    body: Vec<u8>,
    content_type: Option<String>,
}

const BODY_LIMIT: u64 = 16 * 1024;

/// Connections open at once; past this a new one gets a 503.
const MAX_CONNS: usize = 1024;
/// Blind or intercepted proxy tunnels open at once.
const MAX_TUNNELS: usize = 512;
/// How long a kept-alive connection may sit between requests.
const KEEP_ALIVE: Duration = Duration::from_secs(60);
/// How long a request waits for a turn before it gets a 503.
const GATE_WAIT: Duration = Duration::from_secs(30);

/// Lets `max` requests at a time do their work (fetch, render), so
/// that open connections, which are cheap, do not become concurrent
/// renders, which are not.
struct Gate {
    busy: Mutex<usize>,
    cv: Condvar,
    max: usize,
}

impl Gate {
    /// Run `f` when there is room, or None after `GATE_WAIT`.
    fn run<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        struct Done<'a>(&'a Gate);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                *self.0.busy.lock().unwrap() -= 1;
                self.0.cv.notify_one();
            }
        }
        let deadline = Instant::now() + GATE_WAIT;
        let mut busy = self.busy.lock().unwrap();
        while *busy >= self.max {
            let left = deadline.checked_duration_since(Instant::now())?;
            busy = self.cv.wait_timeout(busy, left).unwrap().0;
        }
        *busy += 1;
        drop(busy);
        let _done = Done(self);
        Some(f())
    }
}

/// A cached page result.
#[derive(Clone)]
enum Page {
    /// Rendered HTML (bar slot still unfilled), the render info, the
    /// page's final URL (after redirects), and whether it is the page
    /// view (rather than the reader).
    Html { html: String, info: String, orig: Url, page: bool },
    /// Not HTML: send the browser to the original.
    Redirect { to: String, note: String },
}

/// A cached `/img/`, `/css/` or `/font/` result, including drops and
/// upstream failures so they are not fetched again.
struct Img {
    status: u16,
    mime: &'static str,
    body: Vec<u8>,
    drop: Option<&'static str>,
    note: String,
}

const MIB: usize = 1024 * 1024;
const HOUR: Duration = Duration::from_secs(3600);

/// What a handler produces; `note` goes in the log line.
struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    headers: Vec<(&'static str, String)>,
    note: String,
    /// Boxed: most replies carry only the default.
    stat: Box<Stat>,
    /// Through the proxy: not something Angel shows (not HTML), so the
    /// request goes to the site as it is.
    pass: bool,
}

impl Reply {
    fn html(status: u16, body: String) -> Reply {
        Reply {
            status,
            content_type: "text/html; charset=utf-8",
            body: body.into_bytes(),
            headers: Vec::new(),
            note: String::new(),
            stat: Box::default(),
            pass: false,
        }
    }

    fn text(status: u16, content_type: &'static str, body: String) -> Reply {
        let mut r = Reply::html(status, body);
        r.content_type = content_type;
        r
    }

    fn error(status: u16, msg: &str, orig: Option<&Url>) -> Reply {
        let mut r = Reply::html(status, pages::error(status, msg, orig));
        r.note = msg.to_string();
        r
    }

    fn redirect(to: &str) -> Reply {
        let mut r = Reply::html(302, String::new());
        r.headers.push(("Location", to.to_string()));
        r
    }

    /// 303: get `to` (after a POST).
    fn see_other(to: &str) -> Reply {
        Reply { status: 303, ..Reply::redirect(to) }
    }

    fn note(mut self, s: impl Into<String>) -> Reply {
        self.note = s.into();
        self
    }

    fn stat(mut self, st: Stat) -> Reply {
        self.stat = Box::new(st);
        self
    }
}

pub fn run(opts: Opts) -> Result<(), String> {
    let listener = TcpListener::bind(opts.listen).map_err(|e| format!("listen {}: {e}", opts.listen))?;
    let min = Duration::from_secs(opts.cache_min * 60);
    let own = match (&opts.tls_cert, &opts.tls_key) {
        (Some(c), Some(k)) => Some(tls::load(c, k)?),
        _ => None,
    };
    let https_addr = opts.https_addr();
    let ca = if opts.proxy || (https_addr.is_some() && own.is_none()) {
        let ca = Ca::open(&opts.ca_dir).map_err(|e| format!("CA: {e}"))?;
        eprintln!("angel: CA {}{}", ca.path.display(), if opts.proxy { " (proxy mode)" } else { "" });
        Some(ca)
    } else {
        None
    };
    let (https, https_listener) = match https_addr {
        Some(addr) => {
            let l = TcpListener::bind(addr).map_err(|e| format!("tls-listen {addr}: {e}"))?;
            let certs = own.map_or(Certs::Ca, Certs::Own);
            let https = Https { addr, certs, names: tls::names(&opts.tls_names), given: opts.tls_names.clone() };
            (Some(https), Some(l))
        }
        None => (None, None),
    };
    let app = Arc::new(App {
        fetcher: Fetcher::new(&opts.user_agent, opts.allow_private),
        pages: Cache::new(opts.cache_mb * MIB, min, 24 * HOUR),
        images: Cache::new(opts.image_cache_mb * MIB, min, 7 * 24 * HOUR),
        tweets: Cache::new(8 * MIB, min, 7 * 24 * HOUR),
        list: SiteList::open(opts.list.clone()),
        sites: Sites::open(opts.sites.clone()),
        trackers: Trackers::open(opts.trackers.clone()),
        stats: Stats::new(opts.stats_size, opts.log.as_deref())?,
        gate: Gate { busy: Mutex::new(0), cv: Condvar::new(), max: opts.threads },
        conns: AtomicUsize::new(0),
        tunnels: AtomicUsize::new(0),
        ca,
        tls: proxy::client_config(),
        https,
        opts,
    });
    let n = app.list.with(|l| l.entries().count());
    eprintln!("angel: site list {} ({n} entries)", app.list.path().display());
    eprintln!("angel: site settings {} ({} sites)", app.sites.path().display(), app.sites.count());
    eprintln!("angel: trackers {} ({} added)", app.trackers.path().display(), app.trackers.count());
    if let Some(jar) = app.opts.cookie_jar.clone() {
        match fs::read(&jar) {
            Ok(b) => match app.fetcher.load_cookies(&b) {
                Ok(()) => eprintln!("angel: cookies from {}", jar.display()),
                Err(e) => eprintln!("angel: {}: {e} (starting empty)", jar.display()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("--cookie-jar {}: {e}", jar.display())),
        }
        let app = Arc::clone(&app);
        thread::Builder::new()
            .name("cookie-saver".into())
            .spawn(move || save_cookies(&app.fetcher, &jar))
            .map_err(|e| format!("spawn: {e}"))?;
    }

    eprintln!(
        "angel: listening on http://{}/ ({} threads, cache {}+{} MB for {} min+{}{}{})",
        app.opts.listen,
        app.opts.threads,
        app.opts.cache_mb,
        app.opts.image_cache_mb,
        app.opts.cache_min,
        if app.opts.local_only { ", local only" } else { "" },
        if app.opts.allow_private { ", private fetches allowed" } else { "" },
        if app.opts.proxy { ", proxy" } else { "" },
    );

    if let (Some(h), Some(l)) = (&app.https, https_listener) {
        let what = match h.certs {
            Certs::Own(_) => "--tls-cert".to_string(),
            Certs::Ca => format!("Angel's CA, for {}", h.names.join(", ")),
        };
        eprintln!("angel: listening on https://{}/ ({what})", h.addr);
        let app = Arc::clone(&app);
        thread::Builder::new()
            .name("https".into())
            .spawn(move || accept(&app, l, true))
            .map_err(|e| format!("spawn: {e}"))?;
    }
    accept(&app, listener, false);
    Ok(())
}

/// Take connections from a listener (`secure`: Angel's HTTPS one).
fn accept(app: &Arc<App>, listener: TcpListener, secure: bool) {
    for s in listener.incoming() {
        let tcp = match s {
            Ok(t) => t,
            Err(e) => {
                eprintln!("angel: accept: {e}");
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if app.conns.fetch_add(1, Ordering::SeqCst) >= MAX_CONNS {
            app.conns.fetch_sub(1, Ordering::SeqCst);
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(1)));
            proxy::refuse(&mut &tcp, 503, "Angel is too busy.");
            continue;
        }
        let app = Arc::clone(app);
        let spawned = thread::Builder::new().name("conn".into()).spawn(move || {
            if secure { https(&app, tcp) } else { plain(&app, tcp) }
            app.conns.fetch_sub(1, Ordering::SeqCst);
        });
        if let Err(e) = spawned {
            eprintln!("angel: spawn: {e}");
        }
    }
}

/// Every minute, write the jar out if it changed: to a temporary file
/// readable only by its owner, then renamed over the old one.
fn save_cookies(fetcher: &Fetcher, path: &std::path::Path) {
    let mut last = fs::read(path).ok();
    loop {
        thread::sleep(Duration::from_secs(60));
        let json = match fetcher.cookies_json() {
            Ok(j) => j,
            Err(e) => {
                eprintln!("angel: cookie jar: {e}");
                continue;
            }
        };
        if last.as_ref() == Some(&json) {
            continue;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        let r = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(&json).and_then(|()| f.sync_all()))
            .and_then(|()| fs::rename(&tmp, path));
        match r {
            Ok(()) => last = Some(json),
            Err(e) => eprintln!("angel: --cookie-jar {}: {e}", path.display()),
        }
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_loopback(),
        IpAddr::V6(a) => a.is_loopback() || a.to_ipv4_mapped().is_some_and(|v| v.is_loopback()),
    }
}

/// Where a connection is, for the handlers and the log.
struct Ctx {
    client: SocketAddr,
    local: SocketAddr,
    /// Inside a taken-over CONNECT: the site.
    site: Option<proxy::Site>,
    /// On Angel's HTTPS address.
    secure: bool,
}

/// How a connection's request loop ended.
enum Exit {
    Close,
    /// A CONNECT to carry out (only on a plain connection).
    Connect(Head, Instant),
}

/// A connection straight from the listener.
fn plain(app: &App, tcp: TcpStream) {
    let (Ok(client), Ok(local)) = (tcp.peer_addr(), tcp.local_addr()) else { return };
    let _ = tcp.set_read_timeout(Some(KEEP_ALIVE));
    let _ = tcp.set_write_timeout(Some(KEEP_ALIVE));
    let _ = tcp.set_nodelay(true);
    let ctx = Ctx { client, local, site: None, secure: false };
    let mut rd = BufReader::new(tcp);
    if let Exit::Connect(head, start) = requests(app, &mut rd, &ctx) {
        let pre = rd.buffer().to_vec();
        let stream = Prefixed::new(pre, rd.into_inner());
        if app.tunnels.fetch_add(1, Ordering::SeqCst) >= MAX_TUNNELS {
            let mut stream = stream;
            proxy::refuse(&mut stream, 503, "Angel has too many tunnels open.");
        } else {
            connect(app, &head, stream, &ctx, start);
        }
        app.tunnels.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A connection to Angel's HTTPS address.
fn https(app: &App, tcp: TcpStream) {
    let (Ok(client), Ok(local)) = (tcp.peer_addr(), tcp.local_addr()) else { return };
    let _ = tcp.set_read_timeout(Some(KEEP_ALIVE));
    let _ = tcp.set_write_timeout(Some(KEEP_ALIVE));
    let _ = tcp.set_nodelay(true);
    secure(app, tcp, &Ctx { client, local, site: None, secure: true });
}

/// Angel's HTTPS on `stream`: from its listener, or a CONNECT to it.
fn secure<S: Read + Write>(app: &App, stream: S, ctx: &Ctx) {
    let Some(h) = &app.https else { return };
    let tls = match tls::accept(stream, &h.certs, &h.names, app.ca.as_ref(), ctx.local.ip()) {
        Ok(t) => t,
        Err(e) => {
            // Most often a device without Angel's CA, or a scanner.
            eprintln!("angel: {} https: {e}", ctx.client);
            return;
        }
    };
    let mut rd = BufReader::new(tls);
    requests(app, &mut rd, ctx);
    let tls = rd.get_mut();
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

/// Carry out a CONNECT: take over a listed site's TLS, or tunnel.
fn connect(app: &App, head: &Head, mut stream: Prefixed<TcpStream>, ctx: &Ctx, start: Instant) {
    let done = |status: u16, sent: u64, note: String, kind: &'static str| {
        log(app, start, ctx.client, "CONNECT", &head.target, status, sent, &note, kind, Stat::default());
    };
    let Some((host, port)) = proxy::connect_target(&head.target) else {
        proxy::refuse(&mut stream, 400, "CONNECT needs host:port.");
        return done(400, 0, "bad target".into(), "tunnel");
    };
    // A device set to use Angel as its proxy for everything.
    if let Some(h) = &app.https
        && h.is_self(&host, port, ctx.local.ip())
    {
        if stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").is_err() {
            return;
        }
        done(200, 0, "angel".into(), "connect");
        return secure(app, stream, &Ctx { client: ctx.client, local: ctx.local, site: None, secure: true });
    }
    if let Some(ca) = &app.ca
        && proxy::listed(&app.list, &host)
    {
        let cfg = match ca.server_config(&host) {
            Ok(c) => c,
            Err(e) => {
                proxy::refuse(&mut stream, 502, &e);
                return done(502, 0, e, "connect");
            }
        };
        let tls = match proxy::accept_tls(stream, cfg) {
            Ok(t) => t,
            // Most often the device does not have Angel's CA.
            Err(e) => return done(200, 0, format!("tls failed: {e} (is /ca.pem installed?)"), "connect"),
        };
        done(200, 0, "intercept".into(), "connect");
        let inner = Ctx { client: ctx.client, local: ctx.local, site: Some(proxy::Site { host, port }), secure: false };
        let mut rd = BufReader::new(tls);
        requests(app, &mut rd, &inner);
        let tls = rd.get_mut();
        tls.conn.send_close_notify();
        let _ = tls.flush();
        return;
    }
    if !proxy::TUNNEL_PORTS.contains(&port) {
        proxy::refuse(&mut stream, 403, "Angel only tunnels to ports 443 and 8443.");
        return done(403, 0, "port".into(), "tunnel");
    }
    let up = match proxy::dial(&host, port, app.opts.allow_private) {
        Ok(u) => u,
        Err(e) => {
            let code = if e.kind() == io::ErrorKind::PermissionDenied { 403 } else { 502 };
            proxy::refuse(&mut stream, code, &format!("{host}: {e}"));
            return done(code, 0, e.to_string(), "tunnel");
        }
    };
    if stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").is_err() {
        return;
    }
    match proxy::tunnel(stream, up) {
        Ok((up, down)) => done(200, down, format!("tunnel up={}KB", up / 1024), "tunnel"),
        Err(e) => done(200, 0, format!("tunnel: {e}"), "tunnel"),
    }
}

/// Serve requests on a connection until it closes, the client is
/// done, or (on a plain connection) a CONNECT arrives.
fn requests<S: Read + Write>(app: &App, rd: &mut BufReader<S>, ctx: &Ctx) -> Exit {
    loop {
        let head = match http::read_head(rd) {
            Ok(Some(h)) => h,
            Ok(None) => return Exit::Close,
            Err(e) => {
                if e.kind() == io::ErrorKind::InvalidData {
                    let _ = http::write_response(rd.get_mut(), 400, &[], b"Bad request.\n", false, false);
                }
                return Exit::Close;
            }
        };
        let start = Instant::now();
        app.trackers.refresh();
        if app.opts.local_only && !is_loopback(ctx.client.ip()) {
            let r = Reply::error(403, "This angel only serves its own machine.", None);
            finish(app, rd.get_mut(), &head, &head.target, r, false, "", ctx, start, None);
            return Exit::Close;
        }
        let t = proxy::classify(&app.list, app.opts.proxy && !ctx.secure, &head, ctx.site.as_ref(), ctx.local);
        if let Target::Angel { target, proxied: false, .. } = &t
            && let Some(h) = app.https.as_ref().filter(|_| !ctx.secure && !is_loopback(ctx.client.ip()))
            && let Some(r) = upgrade(h, &head.method, target, head.header("Host"), ctx.local.ip())
        {
            if finish(app, rd.get_mut(), &head, target, r, head.keep_alive(), "", ctx, start, None) && head.keep_alive() {
                continue;
            }
            return Exit::Close;
        }
        let keep = match t {
            Target::Connect => return Exit::Connect(head, start),
            Target::Angel { target, root, proxied } => local(app, rd, &head, target, proxied, &secure_root(app, root, ctx), ctx, start),
            Target::Direct { url, root } => direct(app, rd, &head, &url, &secure_root(app, root, ctx), ctx, start),
            Target::Post { url, root } => post_direct(app, rd, &head, &url, &secure_root(app, root, ctx), ctx, start),
            Target::Relay { url, listed } => {
                relay(app, rd, &head, &url, listed, ctx, start);
                false
            }
            Target::Refuse(code, msg) => {
                finish(app, rd.get_mut(), &head, &head.target, Reply::error(code, msg, None), false, "", ctx, start, None);
                false
            }
        };
        if !keep {
            return Exit::Close;
        }
    }
}

/// The links in the bar on a page under a site's address go to
/// Angel's HTTPS address, when it has one.
fn secure_root(app: &App, root: String, ctx: &Ctx) -> String {
    match &app.https {
        Some(h) if !root.is_empty() => h.base(None, ctx.local.ip()),
        _ => root,
    }
}

/// Angel's pages on its plain address when it has an HTTPS one: the
/// certificate and the proxy settings stay, `/` says how to set up a
/// device, and other pages move to the HTTPS address.  None: serve as
/// usual.
fn upgrade(h: &Https, method: &Method, target: &str, host: Option<&str>, local: IpAddr) -> Option<Reply> {
    let path = target.split('?').next().unwrap_or(target);
    if matches!(path, "/ca.pem" | "/proxy.pac" | "/angel.css" | "/favicon.ico") {
        return None;
    }
    if !matches!(method, Method::Get | Method::Head) {
        return Some(Reply::error(403, "Angel takes changes only on its HTTPS address.", None));
    }
    let base = h.base(host, local);
    if path == "/" && matches!(h.certs, Certs::Ca) {
        return Some(Reply::html(200, pages::setup(&base)));
    }
    Some(Reply::redirect(&format!("{base}{target}")))
}

/// One of Angel's own pages.  True if the connection can go on.
#[allow(clippy::too_many_arguments)]
fn local<S: Read + Write>(
    app: &App,
    rd: &mut BufReader<S>,
    head: &Head,
    target: String,
    proxied: bool,
    root: &str,
    ctx: &Ctx,
    start: Instant,
) -> bool {
    let mut keep = head.keep_alive();
    let mut req = Req {
        method: head.method.clone(),
        target,
        host: head.header("Host").map(str::to_string),
        origin: head.header("Origin").map(str::to_string),
        referer: head.header("Referer").map(str::to_string),
        fetch_site: head.header("Sec-Fetch-Site").map(str::to_string),
        fetch_dest: head.header("Sec-Fetch-Dest").map(str::to_string),
        local: ctx.local,
        proxied,
        secure: ctx.secure,
        body: Vec::new(),
        content_type: head.header("Content-Type").map(str::to_string),
    };
    let reply = match read_body(rd, head) {
        Err(r) => {
            keep = false;
            r
        }
        Ok(body) => {
            req.body = body;
            if !matches!(req.method, Method::Get | Method::Head | Method::Post) {
                Reply::error(405, "Only GET and POST are supported.", None)
            } else {
                let ip = ctx.client.ip();
                gated(app, || route(app, &req, Some(ip)))
            }
        }
    };
    let target = if proxied { proxied_target(ctx, head) } else { req.target.clone() };
    finish(app, rd.get_mut(), head, &target, reply, keep, root, ctx, start, None) && keep
}

/// The request's body, up to `BODY_LIMIT`; an error means the
/// connection cannot go on.
fn read_body<S: Read + Write>(rd: &mut BufReader<S>, head: &Head) -> Result<Vec<u8>, Reply> {
    let n = match head.body_len() {
        Err(code) => return Err(Reply::error(code, "Angel only takes request bodies with a Content-Length.", None)),
        Ok(n) if n > BODY_LIMIT => return Err(Reply::error(413, "The request is too large.", None)),
        Ok(n) => n,
    };
    if n > 0 && http::has_token(&head.headers, "Expect", "100-continue") {
        let w = rd.get_mut();
        let _ = w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").and_then(|()| w.flush());
    }
    let mut body = vec![0; n as usize];
    rd.read_exact(&mut body).map_err(|e| Reply::error(400, &format!("Could not read the request: {e}"), None))?;
    Ok(body)
}

/// Run a handler through the gate, catching a panic (say, inside the
/// extractor) so it does not take the connection's thread with it.
fn gated(app: &App, f: impl FnOnce() -> Reply) -> Reply {
    match app.gate.run(|| panic::catch_unwind(AssertUnwindSafe(f))) {
        Some(Ok(r)) => r,
        Some(Err(_)) => Reply::error(500, "Angel hit an internal error on this page.", None),
        None => Reply::error(503, "Angel is too busy; try again in a moment.", None),
    }
}

/// The full address of a request made under a site's address.
fn proxied_target(ctx: &Ctx, head: &Head) -> String {
    match &ctx.site {
        Some(s) if s.port == 443 => format!("https://{}{}", s.host, head.target),
        Some(s) => format!("https://{}:{}{}", s.host, s.port, head.target),
        None => head.target.clone(),
    }
}

/// A listed site's page, rendered.  True if the connection can go on.
fn direct<S: Read + Write>(app: &App, rd: &mut BufReader<S>, head: &Head, url: &Url, root: &str, ctx: &Ctx, start: Instant) -> bool {
    let reply = gated(app, || read(app, url.as_str(), DIRECT));
    if reply.pass {
        relay(app, rd, head, url, true, ctx, start);
        return false;
    }
    let keep = head.keep_alive();
    finish(app, rd.get_mut(), head, url.as_str(), reply, keep, root, ctx, start, Some("direct")) && keep
}

/// A form posted to a listed site through the proxy: sent on with the
/// shared jar (the device never holds the site's cookies) and the
/// answer rendered, or the browser sent on to where it redirects.
fn post_direct<S: Read + Write>(app: &App, rd: &mut BufReader<S>, head: &Head, url: &Url, root: &str, ctx: &Ctx, start: Instant) -> bool {
    let mut keep = head.keep_alive();
    let reply = match read_body(rd, head) {
        Ok(body) => gated(app, || view(app, url.as_str(), DIRECT, Some(&body))),
        Err(r) => {
            keep = false;
            r
        }
    };
    finish(app, rd.get_mut(), head, url.as_str(), reply, keep, root, ctx, start, Some("post")) && keep
}

fn relay<S: Read + Write>(app: &App, rd: &mut BufReader<S>, head: &Head, url: &Url, listed: bool, ctx: &Ctx, start: Instant) {
    let st = Stat { site: url.host_str().map(sitelist::registrable), ..Stat::default() };
    let method = head.method.to_string();
    match proxy::relay(rd, head, url, listed, &app.tls, app.opts.allow_private) {
        Ok(r) => log(app, start, ctx.client, &method, url.as_str(), r.status, r.sent, &r.note, "relay", st),
        // The client went away mid-answer.
        Err((0, e)) => log(app, start, ctx.client, &method, url.as_str(), 0, 0, &e, "relay", st),
        Err((code, e)) => {
            let r = Reply::error(code, &e, Some(url)).stat(st);
            finish(app, rd.get_mut(), head, url.as_str(), r, false, "", ctx, start, Some("relay"));
        }
    }
}

/// Write a reply and log it.  False if the connection broke.
#[allow(clippy::too_many_arguments)]
fn finish<W: Write>(
    app: &App,
    w: &mut W,
    head: &Head,
    target: &str,
    reply: Reply,
    keep: bool,
    root: &str,
    ctx: &Ctx,
    start: Instant,
    kind_of: Option<&'static str>,
) -> bool {
    let status = reply.status;
    let note = reply.note.clone();
    let stat = (*reply.stat).clone();
    let html = reply.content_type.starts_with("text/html");
    let headers = response_headers(&reply);
    let body = match std::str::from_utf8(&reply.body) {
        Ok(s) if html => pages::unroot(s, root).into_bytes(),
        _ => reply.body,
    };
    let len = body.len();
    let ok = http::write_response(w, status, &headers, &body, head.method == Method::Head, keep);
    if let Err(e) = &ok
        && !matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)
    {
        eprintln!("angel: respond: {e}");
    }
    let kind = kind_of.unwrap_or_else(|| kind(target));
    // A form sent on to a site (`post_form`).
    let kind = if head.method == Method::Post && VIEWS.contains(&kind) { "post" } else { kind };
    log(app, start, ctx.client, &head.method.to_string(), target, status, len as u64, &note, kind, stat);
    ok.is_ok()
}

/// The log line and the statistics row.
#[allow(clippy::too_many_arguments)]
fn log(
    app: &App,
    start: Instant,
    client: SocketAddr,
    method: &str,
    target: &str,
    status: u16,
    sent: u64,
    note: &str,
    kind: &'static str,
    stat: Stat,
) {
    let total = start.elapsed().as_millis() as u64;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let who = client.ip();
    eprintln!("{now} {who} {method} {target} {status} {sent} {total}ms{}{note}", if note.is_empty() { "" } else { " " });
    app.stats.record(Row {
        time: now,
        client: Some(who),
        method: method.to_string(),
        kind,
        target: target.to_string(),
        status,
        sent,
        total_ms: total,
        stat,
    });
}

/// The request's kind for the statistics: its first path word.
fn kind(target: &str) -> &'static str {
    let path = target.split('?').next().unwrap_or("");
    let word = path.trim_start_matches('/').split('/').next().unwrap_or("");
    match word {
        "" => "front",
        "read" => "read",
        "reader" => "reader",
        "page" => "page",
        "article" => "article",
        "headlines" => "headlines",
        "reload" => "reload",
        "clear" => "clear",
        "img" => "img",
        "page-img" => "page-img",
        "css" => "css",
        "font" => "font",
        "no-post" => "no-post",
        "add" => "add",
        "remove" => "remove",
        "list" => "list",
        "stats" => "stats",
        "angel.css" | "angel-page.css" => "static",
        "proxy.pac" | "ca.pem" => "setup",
        _ => "other",
    }
}

fn response_headers(r: &Reply) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |k: &str, v: &str| out.push((k.to_string(), v.to_string()));
    add("Content-Type", r.content_type);
    let has = |name: &str| r.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
    if !has("Content-Security-Policy") {
        add("Content-Security-Policy", pages::CSP);
    }
    add("X-Content-Type-Options", "nosniff");
    let (cache, referrer) = (has("Cache-Control"), has("Referrer-Policy"));
    for (k, v) in &r.headers {
        add(k, v);
    }
    if !referrer {
        add("Referrer-Policy", "no-referrer");
    }
    if !cache {
        add("Cache-Control", "no-store");
    }
    out
}

fn route(app: &App, req: &Req, client: Option<IpAddr>) -> Reply {
    let raw = req.target.as_str();
    let (path, query) = raw.split_once('?').unwrap_or((raw, ""));

    if req.method == Method::Post {
        return match path {
            "/add" | "/remove" if !same_origin(req) => {
                Reply::error(403, "List changes must come from Angel's own confirmation page.", None)
            }
            "/add" => add_post(app, &req.body),
            "/remove" => remove_post(app, &req.body),
            quiet::NO_POST => no_post(),
            _ => match VIEWS.iter().find_map(|w| raw.strip_prefix(&format!("/{w}/")).map(|rest| (*w, rest))) {
                Some((word, rest)) => post_form(app, req, rest, word),
                None => Reply::error(405, "POST is only for /add, /remove and page forms.", None),
            },
        };
    }

    // The bar on a page shown through the proxy.
    if req.proxied {
        if let Some(rest) = raw.strip_prefix("/reload/direct/") {
            return reload(app, rest, DIRECT);
        }
        if let Some(rest) = raw.strip_prefix("/clear/direct/") {
            return clear(app, req, rest, DIRECT);
        }
    }
    for word in VIEWS {
        if let Some(rest) = raw.strip_prefix(&format!("/{word}/")) {
            return read(app, rest, word);
        }
        if let Some(rest) = raw.strip_prefix(&format!("/reload/{word}/")) {
            return reload(app, rest, word);
        }
        if let Some(rest) = raw.strip_prefix(&format!("/clear/{word}/")) {
            return clear(app, req, rest, word);
        }
    }
    if let Some(rest) = raw.strip_prefix("/img/") {
        return proxied(app, rest, Sub::Image);
    }
    if let Some(rest) = raw.strip_prefix("/page-img/") {
        return proxied(app, rest, Sub::PageImage);
    }
    if let Some(rest) = raw.strip_prefix("/css/") {
        return proxied(app, rest, Sub::Sheet);
    }
    if let Some(rest) = raw.strip_prefix("/font/") {
        return proxied(app, rest, Sub::Font);
    }
    if let Some(rest) = raw.strip_prefix("/add/") {
        return add_get(app, rest);
    }
    if let Some(rest) = raw.strip_prefix("/remove/") {
        return remove_get(app, rest);
    }
    match path {
        "/" => {
            // The Host header goes into the bookmarklet's script.
            let ok = |h: &&str| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b));
            let host = req.host.as_deref().filter(ok);
            let host = host.map_or_else(|| req.local.to_string(), str::to_string);
            Reply::html(200, pages::front(&format!("{}://{host}", if req.secure { "https" } else { "http" })))
        }
        "/read" | "/read/" => {
            if query.is_empty() {
                return Reply::redirect("/");
            }
            match target::from_query(query) {
                Ok(u) => Reply::redirect(&rewrite::read_url(&u)),
                Err(e) => Reply::error(400, &e, None),
            }
        }
        "/add" | "/remove" => {
            let v = url::form_urlencoded::parse(query.as_bytes())
                .find(|(k, _)| k == "url")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default();
            if v.trim().is_empty() {
                return Reply::redirect("/list");
            }
            let v = v.trim().to_string();
            if path == "/add" { add_get(app, &v) } else { remove_get(app, &v) }
        }
        "/list" => {
            if url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == "format" && v == "text") {
                let mut r = Reply::html(200, app.list.with(|l| l.text()));
                r.content_type = "text/plain; charset=utf-8";
                return r;
            }
            let entries = app.list.with(|l| l.entries().map(str::to_string).collect::<Vec<_>>());
            Reply::html(200, pages::list(&entries, &app.list.path().display().to_string()))
        }
        "/stats" => {
            let admin = client.is_some_and(is_loopback);
            let all = admin && url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == "all" && v == "1");
            let rows = app.stats.rows(if all { None } else { client });
            Reply::html(200, pages::stats(&stats::body(&rows, all, admin)))
        }
        "/angel.css" | pages::PAGE_CSS_PATH => {
            let css = if path == "/angel.css" { pages::CSS } else { pages::PAGE_CSS };
            let mut r = Reply::html(200, css.to_string());
            r.content_type = "text/css; charset=utf-8";
            r.headers.push(("Cache-Control", "max-age=3600".into()));
            r
        }
        "/proxy.pac" => {
            if !app.opts.proxy {
                return Reply::error(404, "This angel is not a proxy (start it with --proxy).", None);
            }
            let entries = app.list.with(|l| l.entries().map(str::to_string).collect::<Vec<_>>());
            let addr = proxy::pac_addr(req.host.as_deref(), req.local);
            Reply::text(200, "application/x-ns-proxy-autoconfig", proxy::pac(&entries, &addr))
        }
        "/ca.pem" => match &app.ca {
            Some(ca) => Reply::text(200, "application/x-x509-ca-cert", ca.pem.clone()),
            None => Reply::error(404, "This angel has no certificate authority.", None),
        },
        quiet::NO_POST => no_post(),
        _ => static_file(app, path),
    }
}

/// A file from `--static`, or the 404.
fn static_file(app: &App, path: &str) -> Reply {
    match statics::lookup(&app.opts.static_dir, path) {
        Ok(Found::File { body, mime }) => {
            let mut r = Reply::html(200, String::new());
            r.body = body;
            r.content_type = mime;
            r.headers.push(("Cache-Control", "max-age=3600".into()));
            if mime == "image/svg+xml" {
                r.headers.push(("Content-Security-Policy", SVG_CSP.to_string()));
            }
            r
        }
        Ok(Found::Missing) => Reply::error(404, "Nothing here.", None),
        Ok(Found::TooLarge) => Reply::error(413, "The file is too large.", None),
        Err(e) => {
            eprintln!("angel: --static {e}");
            Reply::error(500, "Angel could not read the file.", None)
        }
    }
}

fn fetch_error(e: FetchError, orig: &Url) -> Reply {
    let status = match &e {
        FetchError::Blocked => 403,
        FetchError::TooBig => 413,
        FetchError::Other(s) if s.to_ascii_lowercase().contains("timeout") => 504,
        FetchError::Other(_) => 502,
    };
    Reply::error(status, &e.to_string(), Some(orig))
}

fn is_html(ct: &str) -> bool {
    let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    ct.is_empty() || ct == "text/html" || ct == "application/xhtml+xml"
}

const HTML_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

/// The first words of page addresses.  `/read/` is the default view
/// (the site's `view` setting, else `--view`); `/reader/` and
/// `/page/` pick one; `/article/` and `/headlines/` force a reader
/// rendering.
const VIEWS: [&str; 5] = ["read", "reader", "page", "article", "headlines"];

/// What a page address's first word shows for `url`.
fn resolve(app: &App, word: &str, url: &Url) -> Mode {
    match word {
        "read" | DIRECT => app.sites.for_host(url.host_str().unwrap_or("")).view.unwrap_or(app.opts.view),
        "page" => Mode::Page,
        "article" => Mode::Article,
        "headlines" => Mode::Headlines,
        _ => Mode::Auto,
    }
}

/// The word a page's links keep: following a link stays in the view
/// the user picked (the default, page or reader).
fn links_word(word: &str) -> &'static str {
    match word {
        "read" => "read",
        "page" => "page",
        DIRECT => DIRECT,
        _ => "reader",
    }
}

fn mode_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Auto => "reader",
        Mode::Article => "article",
        Mode::Headlines => "headlines",
        Mode::Page => "page",
    }
}

/// The links in a page differ by address word, so it is in the key,
/// with the rendering (which for `/read/` can change with settings).
fn page_key(word: &str, mode: Mode, url: &Url) -> String {
    format!("{word}:{} {url}", mode_label(mode))
}

/// `/reload/<view>/<url>`: forget the cached copy, then send the
/// browser to the normal address, which fetches a fresh one.
fn reload(app: &App, rest: &str, word: &str) -> Reply {
    let url = match target::from_path(rest) {
        Ok(u) => u,
        Err(e) => return Reply::error(400, &e, None),
    };
    app.pages.remove(&page_key(word, resolve(app, word, &url), &url));
    Reply::redirect(&rewrite::view_url(word, &url)).note("reload")
}

/// Where a page view POST form Angel will not send goes.
fn no_post() -> Reply {
    Reply::error(
        403,
        "Angel does not send sign-in, upload or other special forms on to sites.  \
         Open the original page to use this one.",
        None,
    )
}

/// `/clear/<view>/<url>`: forget the shared jar's cookies for the
/// page's site (its registrable domain and every name under it).  A
/// GET, like the bar's other links; a link from another site is
/// refused, since it would be clearing cookies behind the user's back,
/// and so is anything but a page load (an image or stylesheet address
/// that a page view page managed to point here).
fn clear(app: &App, req: &Req, rest: &str, word: &str) -> Reply {
    if req.fetch_site.as_deref() == Some("cross-site") || req.fetch_dest.as_deref().is_some_and(|d| d != "document") {
        return Reply::error(403, "Clearing cookies has to start from Angel's own pages.", None);
    }
    let url = match target::from_path(rest) {
        Ok(u) => u,
        Err(e) => return Reply::error(400, &e, None),
    };
    // The cached page knows where redirects ended up (bbc.com goes to
    // www.bbc.com); its site is the one whose cookies matter.
    let orig = match app.pages.get(&page_key(word, resolve(app, word, &url), &url)).as_ref().map(|h| &*h.val) {
        Some(Page::Html { orig, .. }) => orig.clone(),
        _ => url.clone(),
    };
    let host = orig.host_str().unwrap_or("");
    let site = sitelist::registrable(host);
    let n = app.fetcher.clear_cookies(host);
    let fixed = !app.sites.for_host(host).cookies.is_empty();
    let back = rewrite::view_url(word, &url);
    let reload = format!("/reload{}", rewrite::mode_url(word, &url));
    Reply::html(200, pages::cleared(&site, n, fixed, &back, &reload)).note(format!("cleared={n} {site}"))
}

fn read(app: &App, rest: &str, word: &str) -> Reply {
    view(app, rest, word, None)
}

/// `POST /<view>/<url>`: a simple form (see `quiet::forms`) sent on to
/// the site.  Its answer is shown once, uncached, or, when the site
/// redirects to a GET, the browser is sent there (`fetch_page`).
fn post_form(app: &App, req: &Req, rest: &str, word: &str) -> Reply {
    let ct = req.content_type.as_deref().unwrap_or("");
    if !ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case(fetch::FORM) {
        return Reply::error(415, "Angel only sends on forms of plain fields.", None);
    }
    view(app, rest, word, Some(&req.body))
}

/// A page in a view: from the cache, else fetched (with `post`, the
/// form posted to it, never cached) and rendered, with the bar.
fn view(app: &App, rest: &str, word: &str, post: Option<&[u8]>) -> Reply {
    let url = match target::from_path(rest) {
        Ok(u) => u,
        Err(e) => return Reply::error(400, &e, None),
    };
    let mode = resolve(app, word, &url);
    let key = page_key(word, mode, &url);
    let mut st = Stat { site: url.host_str().map(sitelist::registrable), ..Stat::default() };
    let hit = if post.is_some() { None } else { app.pages.get(&key) };
    let (page, age) = match hit {
        Some(hit) => {
            st.cache_hit = true;
            (hit.val, Some(hit.age))
        }
        None if post.is_some() => match fetch_page(app, &url, mode, links_word(word), &mut st, post) {
            Ok((page, _, _)) => (Arc::new(page), None),
            Err(reply) => return reply.stat(st),
        },
        None => match fetch_page(app, &url, mode, links_word(word), &mut st, None) {
            Ok((page, size, ttl)) => {
                // Through the proxy, the browser is sent on to where
                // redirects ended up; the page waits for it there.
                if let Page::Html { orig, .. } = &page
                    && word == DIRECT
                    && *orig != url
                {
                    app.pages.put(&page_key(word, mode, orig), page.clone(), size, ttl);
                }
                (app.pages.put(&key, page, size, ttl), None)
            }
            Err(reply) => return reply.stat(st),
        },
    };
    let cached = age.map(|a| format!(" cache=hit age={}s", a.as_secs())).unwrap_or_default();
    match &*page {
        // The address the browser shows should be the page's own.
        Page::Html { orig, .. } if word == DIRECT && *orig != url && post.is_none() => {
            Reply::redirect(orig.as_str()).note(format!("moved{cached}")).stat(st)
        }
        Page::Html { html, info, orig, page } => {
            let here = rewrite::mode_url(word, &url);
            let (reload, clear) = (format!("/reload{here}"), format!("/clear{here}"));
            let age = age.map(cache::age_text);
            let host = orig.host_str().unwrap_or("");
            let listed = app.list.with(|l| !l.matching(host).is_empty());
            // A page view that fell back to the reader has no page
            // view to switch to.
            // Through the proxy, the other view is on Angel's own
            // address.
            let root = if word == DIRECT { pages::ROOT } else { "" };
            let switch = if *page {
                Some(("reader view", format!("{root}{}", rewrite::mode_url("reader", &url))))
            } else if mode == Mode::Page {
                None
            } else {
                Some(("page view", format!("{root}{}", rewrite::mode_url("page", &url))))
            };
            let slot = pages::bar_slot(
                &reload,
                &clear,
                app.fetcher.cookie_count(host),
                age.as_deref(),
                orig,
                listed,
                switch.as_ref().map(|(l, h)| (*l, h.as_str())),
            );
            // Only the first: a page's own text could hold the marker.
            let html = html.replacen(pages::BAR_SLOT, &slot, 1);
            let mut r = Reply::html(200, html).note(format!("{info}{cached}")).stat(st);
            let csp = if *page { pages::PAGE_CSP } else { pages::CSP };
            if word == DIRECT {
                // Under the site's address 'self' is the site, and its
                // (GET) forms may go to other sites as their links do.
                r.headers.push(("Content-Security-Policy", csp.replace("form-action 'self'", "form-action 'self' https: http:")));
            } else if *page {
                r.headers.push(("Content-Security-Policy", csp.into()));
            }
            r
        }
        // Not a page: the proxy passes the request to the site.
        Page::Redirect { .. } if word == DIRECT => {
            let mut r = Reply::html(200, String::new()).stat(st);
            r.pass = true;
            r
        }
        Page::Redirect { to, note } => Reply::redirect(to).note(format!("{note}{cached}")).stat(st),
    }
}

/// Fetch (or with `post`, post that form) and render: the page, its
/// size, and how long to keep it.  Errors, and a POST's redirect, are
/// returned as the reply to send and are not cached.
fn fetch_page(app: &App, url: &Url, mode: Mode, links: &str, st: &mut Stat, post: Option<&[u8]>) -> Result<(Page, usize, Duration), Reply> {
    let site = app.sites.for_host(url.host_str().unwrap_or(""));
    let f = match post {
        Some(body) => app.fetcher.post(url, body, HTML_ACCEPT, fetch::HTML_LIMIT, is_html, &site),
        None => app.fetcher.get(url, HTML_ACCEPT, fetch::HTML_LIMIT, is_html, &site),
    }
    .map_err(|e| fetch_error(e, url))?;
    st.note_fetch(&f);
    if f.status >= 400 {
        let msg = format!("The site answered with HTTP status {}.", f.status);
        return Err(Reply::error(f.status, &msg, Some(&f.url)));
    }
    // The form's answer is a page to GET: send the browser there, in
    // the same view, so it can be cached, kept and reloaded.
    if let Some(loc) = &f.location {
        return Err(Reply::see_other(&rewrite::view_url(links, loc)).note(format!("post {}", f.status)));
    }
    let ttl = app.pages.ttl(f.max_age);
    if f.skipped && post.is_some() {
        let msg = format!("The site answered the form with {}, not a page.", f.content_type);
        return Err(Reply::error(502, &msg, Some(&f.url)));
    }
    if f.skipped {
        // Not HTML (PDF, video, ...): hand the browser the original.
        let to = f.url.to_string();
        let size = to.len();
        return Ok((Page::Redirect { to, note: format!("non-html {}", f.content_type) }, size, ttl));
    }

    // The AMP and X fetches happen inside render; their time is kept
    // apart so render time is Angel's own.
    let net_time = std::cell::Cell::new(Duration::ZERO);
    let net_bytes = std::cell::Cell::new(0u64);
    let amp = |u: &Url| -> Option<(Vec<u8>, String, Url)> {
        let t = Instant::now();
        let site = app.sites.for_host(u.host_str().unwrap_or(""));
        let a = app.fetcher.get(u, HTML_ACCEPT, fetch::HTML_LIMIT, is_html, &site);
        net_time.set(net_time.get() + t.elapsed());
        let a = a.ok()?;
        net_bytes.set(net_bytes.get() + a.body.len() as u64);
        (a.status < 400 && !a.skipped).then_some((a.body, a.content_type, a.url))
    };
    let tweets = |want: &[(String, bool)]| -> Vec<Option<Tweet>> {
        let t = Instant::now();
        let (got, bytes) = lookup_tweets(app, want);
        net_time.set(net_time.get() + t.elapsed());
        net_bytes.set(net_bytes.get() + bytes);
        got
    };
    let net = render::Net { amp: &amp, tweets: &tweets };
    let t = Instant::now();
    let r = render::render(&f.body, &f.content_type, &f.url, mode, Some(&net), links);
    let render_time = t.elapsed().saturating_sub(net_time.get());
    st.render_ms = Some(render_time.as_millis() as u64);
    st.origin_bytes += net_bytes.get();
    let info = format!("{} fetched={}KB render={}ms", r.info, f.body.len() / 1024, render_time.as_millis());
    let size = r.html.len() + info.len() + f.url.as_str().len();
    let page = r.kind == "page";
    Ok((Page::Html { html: r.html, info, orig: f.url, page }, size, ttl))
}

/// X posts at most this many at a time.
const TWEET_THREADS: usize = 6;

/// The posts asked for, from the cache or from X (a few at a time, in
/// parallel), and the bytes read from X.
fn lookup_tweets(app: &App, want: &[(String, bool)]) -> (Vec<Option<Tweet>>, u64) {
    let quick = app.fetcher.with_timeout(tweet::TIMEOUT);
    let mut got = Vec::with_capacity(want.len());
    let mut bytes = 0;
    for chunk in want.chunks(TWEET_THREADS) {
        thread::scope(|s| {
            let jobs: Vec<_> = chunk
                .iter()
                .map(|(id, has_text)| {
                    let quick = &quick;
                    s.spawn(move || {
                        if let Some(hit) = app.tweets.get(id) {
                            return ((*hit.val).clone(), 0);
                        }
                        let f = tweet::fetch(quick, id, *has_text);
                        let size = f.tweet.as_ref().map_or(0, |t| t.text.len() + 512) + id.len();
                        let ttl = if f.tweet.is_some() { 24 * HOUR } else { app.tweets.ttl(None) };
                        app.tweets.put(id, f.tweet.clone(), size, ttl);
                        (f.tweet, f.bytes)
                    })
                })
                .collect();
            for j in jobs {
                let (t, b) = j.join().unwrap_or((None, 0));
                got.push(t);
                bytes += b;
            }
        });
    }
    (got, bytes)
}

fn is_image(ct: &str) -> bool {
    let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    // An empty or generic type is let through and sniffed.
    ct.starts_with("image/") || ct.is_empty() || ct == "application/octet-stream"
}

/// SVG is an image that could hold script and links: sent so that
/// nothing in it runs, even opened on its own.
const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox";

/// What a subresource proxy serves.
#[derive(Clone, Copy)]
enum Sub {
    Image,
    /// A page view image: small ones are kept.
    PageImage,
    Sheet,
    Font,
}

/// The subresource proxies: `/img/` (so `img-src 'self'` works) and,
/// for the page view, `/page-img/`, `/css/` and `/font/`.  Images are sniffed from
/// the bytes, and trackers, tiny images and (by default) animations
/// are replaced with a blank pixel; stylesheets have their URLs
/// rewritten (`css`); fonts are sniffed.  Results, drops included,
/// are cached together.
fn proxied(app: &App, rest: &str, sub: Sub) -> Reply {
    let url = match target::from_path(rest) {
        Ok(u) => u,
        Err(e) => return Reply::error(400, &e, None),
    };
    let key = match sub {
        Sub::Image => url.to_string(),
        Sub::PageImage => format!("page {url}"),
        Sub::Sheet => format!("css {url}"),
        Sub::Font => format!("font {url}"),
    };
    let mut st = Stat { site: url.host_str().map(sitelist::registrable), ..Stat::default() };
    let (img, cached) = match app.images.get(&key) {
        Some(hit) => {
            st.cache_hit = true;
            (hit.val, format!(" cache=hit age={}s", hit.age.as_secs()))
        }
        None => match match sub {
            Sub::Image => fetch_image(app, &url, false, &mut st),
            Sub::PageImage => fetch_image(app, &url, true, &mut st),
            Sub::Sheet => fetch_sheet(app, &url, &mut st),
            Sub::Font => fetch_font(app, &url, &mut st),
        } {
            Ok((img, ttl)) => {
                let size = img.body.len() + img.note.len();
                (app.images.put(&key, img, size, ttl), String::new())
            }
            Err(reply) => return reply.stat(st),
        },
    };
    let mut headers = Vec::new();
    if img.status == 200 {
        headers.push(("Cache-Control", "max-age=86400".to_string()));
    }
    if let Some(why) = img.drop {
        headers.push(("X-Angel-Drop", why.to_string()));
    }
    if img.mime == "image/svg+xml" {
        headers.push(("Content-Security-Policy", SVG_CSP.to_string()));
    }
    Reply {
        status: img.status,
        content_type: img.mime,
        body: img.body.clone(),
        headers,
        note: format!("{}{cached}", img.note),
        stat: Box::new(st),
        pass: false,
    }
}

fn blank(why: &'static str, note: String) -> Img {
    Img { status: 200, mime: "image/gif", body: image::BLANK_GIF.to_vec(), drop: Some(why), note }
}

/// The settings for fetching an image, stylesheet or font.  These
/// go without cookies (none sent, none kept): a cookie on an image
/// host would let it tie together every page that shows its images.
/// `subresource_cookies = true` in the site settings, for the
/// subresource's host, sends them as for a page.
fn sub_site(app: &App, url: &Url) -> sites::Site {
    let site = app.sites.for_host(url.host_str().unwrap_or(""));
    if site.subresource_cookies { site } else { sites::Site { fresh: true, cookies: Vec::new(), ..site } }
}

fn fetch_image(app: &App, url: &Url, small: bool, st: &mut Stat) -> Result<(Img, Duration), Reply> {
    let ttl = app.images.ttl(None);
    if tracker::is_tracker(url) {
        return Ok((blank("tracker", "img drop=tracker".into()), ttl));
    }
    let accept = "image/avif,image/webp,image/png,image/jpeg,image/*;q=0.8";
    let site = sub_site(app, url);
    let f = app.fetcher.get(url, accept, fetch::IMAGE_LIMIT, is_image, &site).map_err(|e| fetch_error(e, url))?;
    st.note_fetch(&f);
    if f.status >= 400 || f.skipped {
        let note = format!("img upstream={} type={}", f.status, f.content_type);
        return Ok((Img { status: 404, mime: "text/plain", body: Vec::new(), drop: None, note }, ttl));
    }
    let ttl = app.images.ttl(f.max_age);
    let len = f.body.len();
    let img = match image::filter(f.body, app.opts.animated, small) {
        Verdict::Keep { body, mime } => {
            let note = format!("img {mime} {}KB", body.len() / 1024);
            Img { status: 200, mime, body, drop: None, note }
        }
        Verdict::Drop(why) => blank(why, format!("img drop={why} {}KB", len / 1024)),
    };
    Ok((img, ttl))
}

fn missing(mime: &'static str, note: String) -> Img {
    Img { status: 404, mime, body: Vec::new(), drop: None, note }
}

fn fetch_sheet(app: &App, url: &Url, st: &mut Stat) -> Result<(Img, Duration), Reply> {
    const CSS_MIME: &str = "text/css; charset=utf-8";
    let ttl = app.images.ttl(None);
    if tracker::is_tracker(url) {
        let img = Img { status: 200, mime: CSS_MIME, body: Vec::new(), drop: Some("tracker"), note: "css drop=tracker".into() };
        return Ok((img, ttl));
    }
    let site = sub_site(app, url);
    let is_css = |ct: &str| {
        let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        matches!(ct.as_str(), "" | "text/css" | "text/plain" | "application/octet-stream")
    };
    let f = app.fetcher.get(url, "text/css,*/*;q=0.1", fetch::HTML_LIMIT, is_css, &site).map_err(|e| fetch_error(e, url))?;
    st.note_fetch(&f);
    if f.status >= 400 || f.skipped {
        return Ok((missing(CSS_MIME, format!("css upstream={} type={}", f.status, f.content_type)), ttl));
    }
    let ttl = app.images.ttl(f.max_age);
    let text = css::rewrite(&charset::decode(&f.body, &f.content_type), &f.url);
    let note = format!("css {}KB", text.len() / 1024);
    Ok((Img { status: 200, mime: CSS_MIME, body: text.into_bytes(), drop: None, note }, ttl))
}

/// A font's type from its first bytes.
fn font_mime(b: &[u8]) -> Option<&'static str> {
    match b.get(..4)? {
        b"wOF2" => Some("font/woff2"),
        b"wOFF" => Some("font/woff"),
        b"\0\x01\0\0" | b"true" => Some("font/ttf"),
        b"OTTO" => Some("font/otf"),
        b"ttcf" => Some("font/collection"),
        _ => None,
    }
}

fn fetch_font(app: &App, url: &Url, st: &mut Stat) -> Result<(Img, Duration), Reply> {
    let ttl = app.images.ttl(None);
    if tracker::is_tracker(url) {
        return Ok((missing("text/plain", "font drop=tracker".into()), ttl));
    }
    let site = sub_site(app, url);
    let not_page = |ct: &str| !ct.trim().to_ascii_lowercase().starts_with("text/html");
    let f = app
        .fetcher
        .get(url, "font/woff2,font/woff,*/*;q=0.1", fetch::IMAGE_LIMIT, not_page, &site)
        .map_err(|e| fetch_error(e, url))?;
    st.note_fetch(&f);
    if f.status >= 400 || f.skipped {
        return Ok((missing("text/plain", format!("font upstream={} type={}", f.status, f.content_type)), ttl));
    }
    let ttl = app.images.ttl(f.max_age);
    Ok(match font_mime(&f.body) {
        Some(mime) => {
            let note = format!("font {mime} {}KB", f.body.len() / 1024);
            (Img { status: 200, mime, body: f.body, drop: None, note }, ttl)
        }
        None => (missing("text/plain", format!("font drop=not-a-font type={}", f.content_type)), ttl),
    })
}

/// A POST is accepted only from Angel's own pages: the `Origin` (or,
/// without one, the `Referer`) must name this server, or the browser
/// must say the request is same-origin.  Forms are served with
/// `Referrer-Policy: same-origin`, so browsers send a real `Origin`.
fn same_origin(req: &Req) -> bool {
    let Some(host) = req.host.as_deref() else { return false };
    let ours = |u: &str| {
        Url::parse(u).ok().is_some_and(|u| {
            let h = u.host_str().unwrap_or("");
            let hp = match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_string(),
            };
            hp.eq_ignore_ascii_case(host)
        })
    };
    match (&req.origin, &req.referer) {
        (Some(o), _) => ours(o),
        (None, Some(r)) => ours(r),
        (None, None) => req.fetch_site.as_deref() == Some("same-origin"),
    }
}

/// What `/add/...` or `/remove/...` names: a bare domain or pattern,
/// or a page address (whose host is used).
enum Subject {
    Entry(String),
    Page(Url),
}

fn subject(rest: &str) -> Result<Subject, String> {
    let dec = percent_decode_str(rest).decode_utf8_lossy();
    let s = dec.trim();
    if !s.contains('/') && !s.contains(':') {
        return sitelist::normalize(s).map(Subject::Entry);
    }
    target::from_path(rest).map(Subject::Page)
}

/// Where "back to the page" goes: only Angel's own pages.
fn safe_back(b: &str) -> Option<&str> {
    VIEWS.iter().any(|w| b.strip_prefix('/').and_then(|r| r.strip_prefix(w)).is_some_and(|r| r.starts_with('/'))).then_some(b)
}

fn list_reply(html: String) -> Reply {
    let mut r = Reply::html(200, html);
    r.headers.push(("Referrer-Policy", "same-origin".into()));
    r
}

fn add_get(app: &App, rest: &str) -> Reply {
    let (entry, alt, covered, back) = match subject(rest) {
        Err(e) => return Reply::error(400, &e, None),
        Ok(Subject::Entry(e)) => {
            let covered = app.list.with(|l| {
                if sitelist::is_pattern(&e) {
                    l.entries().filter(|x| *x == e).map(str::to_string).collect()
                } else {
                    l.matching(&e)
                }
            });
            (e, None, covered, None)
        }
        Ok(Subject::Page(u)) => {
            let host = u.host_str().unwrap_or("").to_string();
            let domain = sitelist::registrable(&host);
            let alt = (domain != host).then_some(host.clone());
            let covered = app.list.with(|l| l.matching(&host));
            (domain, alt, covered, Some(rewrite::read_url(&u)))
        }
    };
    list_reply(pages::add_confirm(&entry, alt.as_deref(), &covered, back.as_deref()))
}

fn remove_get(app: &App, rest: &str) -> Reply {
    let (name, entries, back) = match subject(rest) {
        Err(e) => return Reply::error(400, &e, None),
        Ok(Subject::Entry(e)) => {
            let entries = app.list.with(|l| {
                let mut v: Vec<String> = l.entries().filter(|x| *x == e).map(str::to_string).collect();
                if !sitelist::is_pattern(&e) {
                    v.extend(l.matching(&e).into_iter().filter(|x| *x != e));
                }
                v
            });
            (e, entries, None)
        }
        Ok(Subject::Page(u)) => {
            let host = u.host_str().unwrap_or("").to_string();
            let entries = app.list.with(|l| l.matching(&host));
            (host, entries, Some(rewrite::read_url(&u)))
        }
    };
    list_reply(pages::remove_confirm(&name, &entries, back.as_deref()))
}

fn form(body: &[u8]) -> (Vec<String>, Option<String>) {
    let mut entries = Vec::new();
    let mut back = None;
    for (k, v) in url::form_urlencoded::parse(body) {
        match &*k {
            "entry" => entries.push(v.into_owned()),
            "back" => back = safe_back(&v).map(str::to_string),
            _ => {}
        }
    }
    (entries, back)
}

fn add_post(app: &App, body: &[u8]) -> Reply {
    let (entries, back) = form(body);
    let Some(raw) = entries.first() else {
        return Reply::error(400, "No entry given.", None);
    };
    let entry = match sitelist::normalize(raw) {
        Ok(e) => e,
        Err(e) => return Reply::error(400, &e, None),
    };
    let date = sitelist::today();
    let msg = match app.list.edit(|l| l.add(&entry, &date)) {
        Ok(true) => format!("Added {entry} to the site list."),
        Ok(false) => format!("{entry} is already on the site list."),
        Err(e) => return Reply::error(500, &e, None),
    };
    Reply::html(200, pages::list_done(&msg, back.as_deref())).note(format!("list add {entry}"))
}

fn remove_post(app: &App, body: &[u8]) -> Reply {
    let (raw, back) = form(body);
    if raw.is_empty() {
        return Reply::error(400, "Nothing was selected to remove.", None);
    }
    let mut entries = Vec::new();
    for r in &raw {
        match sitelist::normalize(r) {
            Ok(e) => entries.push(e),
            Err(e) => return Reply::error(400, &e, None),
        }
    }
    let mut gone = Vec::new();
    let r = app.list.edit(|l| {
        for e in &entries {
            if l.remove(e) {
                gone.push(e.clone());
            }
        }
        !gone.is_empty()
    });
    if let Err(e) = r {
        return Reply::error(500, &e, None);
    }
    let msg = if gone.is_empty() {
        "Those entries were no longer on the site list.".to_string()
    } else {
        format!("Removed {} from the site list.", gone.join(", "))
    };
    Reply::html(200, pages::list_done(&msg, back.as_deref())).note(format!("list remove {}", gone.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn https(certs: Certs, given: &[&str]) -> Https {
        let given: Vec<String> = given.iter().map(|s| s.to_string()).collect();
        Https { addr: "0.0.0.0:8443".parse().unwrap(), certs, names: tls::names(&given), given }
    }

    /// A stand-in for a real certificate, made in (and `dir` then
    /// removed) a directory of its own per test.
    fn own(tag: &str) -> Certs {
        let dir = std::env::temp_dir().join(format!("angel-srv-{tag}-{}", std::process::id()));
        let cfg = Ca::open(&dir).unwrap().server_config("angel.example.net").unwrap();
        let _ = fs::remove_dir_all(&dir);
        Certs::Own(cfg)
    }

    #[test]
    fn https_base() {
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        let h = https(Certs::Ca, &["angel.lan"]);
        assert_eq!(h.base(Some("angel.lan:8080"), ip), "https://angel.lan:8443");
        assert_eq!(h.base(Some("LOCALHOST"), ip), "https://localhost:8443");
        assert_eq!(h.base(Some("other.lan:8080"), ip), "https://192.168.1.5:8443");
        assert_eq!(h.base(Some("bad'name"), ip), "https://192.168.1.5:8443");
        assert_eq!(h.base(None, "fd00::5".parse().unwrap()), "https://[fd00::5]:8443");
        assert!(h.is_self("192.168.1.5", 8443, ip));
        assert!(h.is_self("Angel.LAN", 8443, ip));
        assert!(!h.is_self("192.168.1.5", 443, ip));
        assert!(!h.is_self("www.bank.com", 8443, ip));

        let h = https(own("base"), &["angel.example.net"]);
        assert_eq!(h.base(Some("192.168.1.5:8080"), ip), "https://angel.example.net:8443");
        assert_eq!(h.base(Some("house.example.net"), ip), "https://house.example.net:8443");
        assert_eq!(h.base(None, ip), "https://angel.example.net:8443");
    }

    #[test]
    fn plain_listener_upgrade() {
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        let h = https(Certs::Ca, &[]);
        let host = Some("192.168.1.5:8080");
        for t in ["/ca.pem", "/proxy.pac", "/angel.css", "/favicon.ico"] {
            assert!(upgrade(&h, &Method::Get, t, host, ip).is_none(), "{t}");
        }
        let r = upgrade(&h, &Method::Get, "/", host, ip).unwrap();
        assert_eq!(r.status, 200);
        assert!(String::from_utf8_lossy(&r.body).contains("https://192.168.1.5:8443/"));
        let r = upgrade(&h, &Method::Get, "/read/https://example.com/a?b=1", host, ip).unwrap();
        assert_eq!(r.status, 302);
        assert_eq!(r.headers[0].1, "https://192.168.1.5:8443/read/https://example.com/a?b=1");
        assert_eq!(upgrade(&h, &Method::Post, "/add", host, ip).unwrap().status, 403);
        // With a real certificate there is nothing to set up.
        let h = https(own("upgrade"), &["angel.example.net"]);
        let r = upgrade(&h, &Method::Head, "/", host, ip).unwrap();
        assert_eq!((r.status, r.headers[0].1.as_str()), (302, "https://angel.example.net:8443/"));
    }

    #[test]
    fn bookmarklet() {
        let js = pages::bookmarklet("https://angel.lan:8443");
        assert_eq!(
            js,
            "javascript:void(location.href='https://angel.lan:8443/read?url='+encodeURIComponent(location.href))"
        );
        assert!(pages::front("https://angel.lan:8443").contains(&pages::esc(&js)));
    }
}
