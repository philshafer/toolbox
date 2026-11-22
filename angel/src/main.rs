//! angel: a household readability web proxy.
//!
//! `/read/<url>` fetches a page and shows it in one of two views,
//! every link rewritten back through Angel and every image through
//! `/img/`:
//!
//! - page view (`/page/<url>`, `quiet`): the page's own layout and
//!   styles, with script, ads, pop-ups, auto-play and animation taken
//!   out
//! - reader view (`/reader/<url>`): pre-clean, readability (or a
//!   headlines list for index pages), sanitize; `/article/<url>` and
//!   `/headlines/<url>` force one rendering
//!
//! `/read/` uses the site's `view` setting, else `--view`.

mod ca;
mod cache;
mod charset;
mod clean;
mod css;
mod embedded;
mod extract;
mod fetch;
mod http;
mod image;
mod index;
mod pages;
mod proxy;
mod quiet;
mod render;
mod rewrite;
mod sanitize;
mod server;
mod sitelist;
mod sites;
mod stats;
mod statics;
mod synd;
mod target;
mod tls;
mod tracker;
mod tweet;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

/// An honest User-Agent.  Claiming to be a browser does more harm than
/// good: bot screens (Cloudflare and others) see that the connection
/// does not look like that browser and answer with a script challenge
/// (403) or no answer at all, while a self-identified client gets the
/// page.  On 2026-11-14 the Firefox string got 403 from people.com and
/// hollywoodintoto.com and timeouts from washingtonpost.com; this one
/// got the page from all three and the same page everywhere else.
pub const DEFAULT_UA: &str = "Mozilla/5.0 (compatible; angel/0.1)";

#[derive(Debug, Clone)]
pub struct Opts {
    pub listen: SocketAddr,
    pub local_only: bool,
    pub threads: usize,
    pub user_agent: String,
    pub allow_private: bool,
    /// --render FILE: render a saved page to stdout and exit.
    pub render: Option<String>,
    /// --url URL: the page's original URL, for --render.
    pub url: Option<String>,
    /// --mode: rendering for --render.
    pub mode: render::Mode,
    /// --view: what `/read/` shows, `Page` or `Auto` (reader).
    pub view: render::Mode,
    /// --explain: print the rendering decision for --render.
    pub explain: bool,
    /// --bench N: time N renders of the --render file.
    pub bench: usize,
    /// --animated: what /img/ does with animated images.
    pub animated: image::Animated,
    /// --cache-mb, --image-cache-mb: cache sizes.
    pub cache_mb: usize,
    pub image_cache_mb: usize,
    /// --cache-min: shortest time a page or image is kept, in minutes.
    pub cache_min: u64,
    /// --list: the site list file.
    pub list: PathBuf,
    /// --sites: the per-site settings file.
    pub sites: PathBuf,
    /// --trackers: tracker hosts and endpoints added to the built-in list.
    pub trackers: PathBuf,
    /// --cookie-jar: where to keep the shared cookie jar.
    pub cookie_jar: Option<PathBuf>,
    /// --stats-size: requests kept for /stats.
    pub stats_size: usize,
    /// --log: JSON-lines request log.
    pub log: Option<PathBuf>,
    /// --proxy: act as the browser's HTTP proxy (CONNECT, absolute URLs).
    pub proxy: bool,
    /// --ca-dir: where Angel keeps its certificate authority.
    pub ca_dir: PathBuf,
    /// --static: files served at their own paths.
    pub static_dir: PathBuf,
    /// --tls-listen: the HTTPS address; see [`Opts::https_addr`].
    pub tls_listen: Option<SocketAddr>,
    /// --no-tls: no HTTPS listener, even on a LAN address.
    pub no_tls: bool,
    /// --tls-cert, --tls-key: a real certificate (else the Angel CA's).
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    /// --tls-name: more names the Angel CA's certificate is made for.
    pub tls_names: Vec<String>,
}

/// The HTTPS port when TLS is on by default.
pub const DEFAULT_TLS_PORT: u16 = 8443;

impl Opts {
    /// Where to listen for HTTPS: `--tls-listen`, else (TLS by default
    /// on a household server) `--listen`'s address with port 8443, but
    /// not for a loopback or `--local-only` angel.
    pub fn https_addr(&self) -> Option<SocketAddr> {
        if self.no_tls {
            return None;
        }
        self.tls_listen.or_else(|| {
            (!self.listen.ip().is_loopback() && !self.local_only)
                .then(|| SocketAddr::new(self.listen.ip(), DEFAULT_TLS_PORT))
        })
    }
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            listen: "127.0.0.1:8080".parse().unwrap(),
            local_only: false,
            threads: 8,
            user_agent: DEFAULT_UA.to_string(),
            allow_private: false,
            render: None,
            url: None,
            mode: render::Mode::Auto,
            view: render::Mode::Page,
            explain: false,
            bench: 0,
            animated: image::Animated::Drop,
            cache_mb: 64,
            image_cache_mb: 128,
            cache_min: 60,
            list: PathBuf::from("data/angel.list"),
            sites: PathBuf::from("data/angel-sites.toml"),
            trackers: PathBuf::from("data/angel-trackers.txt"),
            cookie_jar: None,
            stats_size: 1000,
            log: None,
            proxy: false,
            ca_dir: PathBuf::from("data/ca"),
            static_dir: PathBuf::from("static"),
            tls_listen: None,
            no_tls: false,
            tls_cert: None,
            tls_key: None,
            tls_names: Vec::new(),
        }
    }
}

const USAGE: &str = "\
usage: angel [options]
  --listen ADDR:PORT    address to listen on (default 127.0.0.1:8080)
  --local-only          refuse clients that are not on loopback
  --threads N           worker threads (default 8)
  --view VIEW           what /read/ shows: page (default: the site's
                        layout, quieted) or reader (text only)
  --list PATH           site list file (default data/angel.list)
  --sites PATH          per-site settings (default data/angel-sites.toml)
  --trackers PATH       more tracker hosts and endpoints to block
                        (default data/angel-trackers.txt)
  --cookie-jar PATH     keep the shared cookie jar in PATH (default: memory)
  --stats-size N        requests kept for /stats (default 1000)
  --log PATH            append a JSON line per request to PATH
  --proxy               also be the devices' HTTP proxy: listed sites
                        (HTTPS too) shown through Angel at their own
                        addresses, everything else passed through;
                        see /proxy.pac and /ca.pem
  --ca-dir PATH         where Angel keeps its CA (default data/ca)
  --static PATH         files served at their own paths, as
                        /favicon.ico (default static)
  --tls-listen ADDR:PORT  HTTPS address (default: on a non-loopback
                        --listen, the same address, port 8443)
  --no-tls              no HTTPS
  --tls-cert PATH       HTTPS certificate chain (PEM) and its key
  --tls-key PATH        (default: one made by Angel's CA, /ca.pem)
  --tls-name NAME       a name devices use for Angel, for the CA's
                        certificate (the machine's name and localhost
                        are always included)
  --user-agent STR      User-Agent sent upstream
  --allow-private       allow fetching private/loopback addresses
  --animated MODE       animated images: drop (default) or first-frame
  --cache-mb N          rendered-page cache size (default 64, 0 = off)
  --image-cache-mb N    image cache size (default 128, 0 = off)
  --cache-min N         keep pages and images at least N minutes
                        (default 60); the bar's reload link refetches
  --render FILE         render a saved HTML file to stdout and exit
  --url URL             original URL of the --render file
  --mode MODE           --render as auto (default), article, headlines
                        or page
  --explain             --render prints its decision to stderr
  --bench N             --render N times and print timings instead
  --help                show this message
";

fn parse_opts() -> Result<Opts, lexopt::Error> {
    use lexopt::prelude::*;

    let mut o = Opts::default();
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Long("listen") => o.listen = p.value()?.parse()?,
            Long("local-only") => o.local_only = true,
            Long("threads") => o.threads = p.value()?.parse::<usize>()?.max(1),
            Long("user-agent") => o.user_agent = p.value()?.string()?,
            Long("allow-private") => o.allow_private = true,
            Long("render") => o.render = Some(p.value()?.string()?),
            Long("url") => o.url = Some(p.value()?.string()?),
            Long("explain") => o.explain = true,
            Long("bench") => o.bench = p.value()?.parse()?,
            Long("cache-mb") => o.cache_mb = p.value()?.parse()?,
            Long("image-cache-mb") => o.image_cache_mb = p.value()?.parse()?,
            Long("cache-min") => o.cache_min = p.value()?.parse()?,
            Long("list") => o.list = PathBuf::from(p.value()?),
            Long("sites") => o.sites = PathBuf::from(p.value()?),
            Long("trackers") => o.trackers = PathBuf::from(p.value()?),
            Long("cookie-jar") => o.cookie_jar = Some(PathBuf::from(p.value()?)),
            Long("stats-size") => o.stats_size = p.value()?.parse()?,
            Long("log") => o.log = Some(PathBuf::from(p.value()?)),
            Long("proxy") => o.proxy = true,
            Long("ca-dir") => o.ca_dir = PathBuf::from(p.value()?),
            Long("static") => o.static_dir = PathBuf::from(p.value()?),
            Long("tls-listen") => o.tls_listen = Some(p.value()?.parse()?),
            Long("no-tls") => o.no_tls = true,
            Long("tls-cert") => o.tls_cert = Some(PathBuf::from(p.value()?)),
            Long("tls-key") => o.tls_key = Some(PathBuf::from(p.value()?)),
            Long("tls-name") => o.tls_names.push(p.value()?.string()?.to_ascii_lowercase()),
            Long("mode") => {
                o.mode = match p.value()?.string()?.as_str() {
                    "auto" => render::Mode::Auto,
                    "article" => render::Mode::Article,
                    "headlines" => render::Mode::Headlines,
                    "page" => render::Mode::Page,
                    m => return Err(format!("--mode: unknown mode '{m}'").into()),
                }
            }
            Long("view") => {
                o.view = match p.value()?.string()?.as_str() {
                    "page" => render::Mode::Page,
                    "reader" => render::Mode::Auto,
                    v => return Err(format!("--view: unknown view '{v}' (page or reader)").into()),
                }
            }
            Long("animated") => {
                o.animated = match p.value()?.string()?.as_str() {
                    "drop" => image::Animated::Drop,
                    "first-frame" => image::Animated::FirstFrame,
                    m => return Err(format!("--animated: unknown mode '{m}'").into()),
                }
            }
            Long("help") | Short('h') => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            _ => return Err(arg.unexpected()),
        }
    }
    Ok(o)
}

fn main() -> ExitCode {
    let opts = match parse_opts() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("angel: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    if opts.tls_cert.is_some() != opts.tls_key.is_some() {
        eprintln!("angel: --tls-cert and --tls-key go together\n{USAGE}");
        return ExitCode::from(2);
    }

    if let Some(file) = &opts.render {
        tracker::Trackers::open(opts.trackers.clone());
        return render::render_file(file, opts.url.as_deref(), opts.mode, opts.explain, opts.bench);
    }

    match server::run(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("angel: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_defaults() {
        let at = |listen: &str| Opts { listen: listen.parse().unwrap(), ..Opts::default() };
        assert_eq!(at("127.0.0.1:8080").https_addr(), None);
        assert_eq!(at("192.168.1.5:8080").https_addr(), Some("192.168.1.5:8443".parse().unwrap()));
        assert_eq!(at("0.0.0.0:80").https_addr(), Some("0.0.0.0:8443".parse().unwrap()));
        let o = Opts { local_only: true, ..at("0.0.0.0:8080") };
        assert_eq!(o.https_addr(), None);
        let o = Opts { no_tls: true, ..at("0.0.0.0:8080") };
        assert_eq!(o.https_addr(), None);
        let o = Opts { tls_listen: Some("127.0.0.1:9443".parse().unwrap()), ..at("127.0.0.1:8080") };
        assert_eq!(o.https_addr(), Some("127.0.0.1:9443".parse().unwrap()));
    }
}
