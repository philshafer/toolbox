//! Who hears about a visit.  Angel fetches every image, stylesheet
//! and font itself, so a third party learns of a page only through
//! what Angel asks it for.  Here:
//!
//! - tracker hosts and endpoints (`facebook.com/tr`), dropped before
//!   anything is fetched;
//! - third-party addresses whose query names the page being read (a
//!   pixel's `dl=https://this.site/story`), dropped the same way;
//! - the tracking parameters on links (`fbclid`, `utm_*`), removed.
//!
//! The built-in list is extended by `data/angel-trackers.txt`: one
//! `host` (that host and its subdomains) or `host/path` (URLs whose
//! path is that path or below it) per line, `#` comments.  Like the
//! site list it is re-read when its mtime changes.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::SystemTime;

use url::Url;

use crate::sitelist;

/// Ad, analytics and tracking hosts and endpoints.
const BUILTIN: &[&str] = &[
    // Ads and analytics.
    "doubleclick.net", "googlesyndication.com", "google-analytics.com", "googletagmanager.com",
    "googleadservices.com", "adservice.google.com", "scorecardresearch.com", "quantserve.com",
    "chartbeat.com", "chartbeat.net", "amazon-adsystem.com", "adsrvr.org", "taboola.com",
    "outbrain.com", "criteo.com", "criteo.net", "pubmatic.com", "rubiconproject.com",
    "casalemedia.com", "moatads.com", "bat.bing.com", "pixel.wp.com", "adnxs.com", "openx.net",
    "teads.tv", "zemanta.com", "parsely.com", "newrelic.com", "nr-data.net", "krxd.net",
    "bluekai.com", "clarity.ms", "hotjar.com", "cdn.segment.com", "api.segment.io",
    "api-js.mixpanel.com", "google.com/ads", "google.com/pagead",
    // Social platforms' pixels and conversion tags.
    "facebook.net", "facebook.com/tr", "pixel.facebook.com", "px.ads.linkedin.com", "snap.licdn.com",
    "linkedin.com/px", "analytics.twitter.com", "ads-twitter.com", "ads-api.twitter.com",
    "t.co/i/adsct", "ct.pinterest.com", "trk.pinterest.com", "alb.reddit.com",
    "pixel.redditmedia.com", "events.redditmedia.com", "analytics.tiktok.com", "tr.snapchat.com",
    "sc-static.net", "q.quora.com", "analytics.yahoo.com", "sp.analytics.yahoo.com",
];

#[derive(Clone, Debug, PartialEq)]
struct Rule {
    host: String,
    /// "" for the whole host, else "/a/b" with no trailing slash.
    path: String,
}

fn rule(s: &str) -> Result<Rule, String> {
    let s = s.trim();
    let low = s.to_ascii_lowercase();
    let s = ["https://", "http://", "//"].iter().find_map(|p| low.strip_prefix(p)).unwrap_or(&low);
    let (host, path) = s.split_once('/').map_or((s, ""), |(h, p)| (h, p));
    let host = host.trim_end_matches('.');
    if !host.contains('.') || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
        return Err(format!("{s}: not a host or host/path"));
    }
    let path = path.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
    let path = if path.is_empty() { String::new() } else { format!("/{path}") };
    Ok(Rule { host: host.to_string(), path })
}

fn matches(r: &Rule, host: &str, path: &str) -> bool {
    let host_ok = host == r.host || host.strip_suffix(&r.host).is_some_and(|p| p.ends_with('.'));
    let path_ok = r.path.is_empty()
        || path.get(..r.path.len()).is_some_and(|p| p.eq_ignore_ascii_case(&r.path))
            && matches!(path.as_bytes().get(r.path.len()), None | Some(b'/'));
    host_ok && path_ok
}

static BUILTIN_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| BUILTIN.iter().filter_map(|s| rule(s).ok()).collect());

/// The rules from the file, set by [`Trackers::refresh`].
static EXTRA: RwLock<Vec<Rule>> = RwLock::new(Vec::new());

/// True when fetching `u` would tell a tracker about the visit.
pub fn is_tracker(u: &Url) -> bool {
    let Some(host) = u.host_str() else { return false };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let path = u.path();
    if BUILTIN_RULES.iter().any(|r| matches(r, &host, path)) {
        return true;
    }
    EXTRA.read().unwrap_or_else(|e| e.into_inner()).iter().any(|r| matches(r, &host, path))
}

/// File extensions of images: an image of the page's own site passed
/// to a resizing service is not a report.
const IMAGE_EXT: &[&str] = &[".jpg", ".jpeg", ".png", ".gif", ".webp", ".avif", ".svg"];

/// Sites run by one owner, which are not third parties to each
/// other (Wikipedia's maps and images come from wikimedia.org).
const SAME_OWNER: &[&[&str]] = &[
    &["wikipedia.org", "wikimedia.org", "wikidata.org", "wiktionary.org"],
    &["nytimes.com", "nyt.com"],
    &["bbc.com", "bbc.co.uk", "bbci.co.uk"],
];

/// The owner of a registrable domain: the first of its group.
fn owner(site: &str) -> &str {
    SAME_OWNER.iter().find(|g| g.contains(&site)).map_or(site, |g| g[0])
}

/// True when `u`, on a site with another owner than `page`'s,
/// carries the page's site in its query: the page's address handed
/// to a third party.  The page's own images given to an image service
/// are allowed.
pub fn reports_page(page: &Url, u: &Url) -> bool {
    let (Some(ph), Some(uh)) = (page.host_str(), u.host_str()) else { return false };
    let site = sitelist::registrable(ph);
    if u.query().is_none() || owner(&sitelist::registrable(uh)) == owner(&site) {
        return false;
    }
    u.query_pairs().any(|(_, v)| names_site(&v.to_ascii_lowercase(), &site) && !is_site_image(&v, &site))
}

/// `site` appears in `v` as a host name (not as the tail of a longer
/// name, or the start of one).
fn names_site(v: &str, site: &str) -> bool {
    v.match_indices(site).any(|(i, _)| {
        let before = v[..i].chars().next_back();
        let after = v[i + site.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-')
            && !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    })
}

fn is_site_image(v: &str, site: &str) -> bool {
    let v = v.trim();
    let u = Url::parse(v).or_else(|_| Url::parse(&format!("https://{}", v.trim_start_matches('/'))));
    u.is_ok_and(|u| {
        u.host_str().is_some_and(|h| sitelist::registrable(h) == site) && {
            let p = u.path().to_ascii_lowercase();
            IMAGE_EXT.iter().any(|e| p.ends_with(e))
        }
    })
}

/// Link parameters that only say where a click came from.
const PARAMS: &[&str] = &[
    "fbclid", "gclid", "gclsrc", "dclid", "gbraid", "wbraid", "msclkid", "twclid", "ttclid",
    "igshid", "yclid", "mc_cid", "mc_eid", "_hsenc", "_hsmi", "mkt_tok", "oly_anon_id",
    "oly_enc_id", "gad_source", "gad_campaignid", "vero_id", "vero_conv", "li_fat_id", "rb_clickid", "_gl", "wickedid",
    "__twitter_impression",
];

/// The same, on one site only (elsewhere the name means something).
const SITE_PARAMS: &[(&str, &[&str])] = &[
    ("youtube.com", &["si", "pp"]),
    ("youtu.be", &["si"]),
    ("spotify.com", &["si"]),
    ("instagram.com", &["igsh"]),
    ("twitter.com", &["s", "t", "ref_src", "ref_url"]),
    ("x.com", &["s", "t", "ref_src", "ref_url"]),
    ("tiktok.com", &["_r", "_t", "is_from_webapp", "sender_device"]),
    ("linkedin.com", &["trk", "trackingid", "lipi"]),
];

/// Remove tracking parameters from `u`'s query, keeping the others
/// exactly as written.
pub fn strip_params(u: &mut Url) {
    let Some(q) = u.query() else { return };
    let site = u.host_str().map(sitelist::registrable).unwrap_or_default();
    let local = SITE_PARAMS.iter().find(|(s, _)| *s == site).map_or(&[][..], |(_, p)| p);
    let kept: Vec<&str> = q
        .split('&')
        .filter(|kv| {
            let k = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
            !(k.starts_with("utm_") || PARAMS.contains(&k.as_str()) || local.contains(&k.as_str()))
        })
        .collect();
    if kept.len() == q.split('&').count() {
        return;
    }
    let kept = kept.join("&");
    u.set_query((!kept.is_empty()).then_some(kept.as_str()));
}

/// The tracker file, re-read when it changes.
pub struct Trackers {
    path: PathBuf,
    stamp: Mutex<Option<(SystemTime, u64)>>,
}

impl Trackers {
    /// A missing file just means the built-in list.
    pub fn open(path: PathBuf) -> Trackers {
        let t = Trackers { path, stamp: Mutex::new(None) };
        t.refresh();
        t
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn count(&self) -> usize {
        EXTRA.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Load the file if it changed since the last look.
    pub fn refresh(&self) {
        let mut st = self.stamp.lock().unwrap_or_else(|e| e.into_inner());
        let now = sitelist::stamp(&self.path);
        if now == *st {
            return;
        }
        *st = now;
        let rules = match fs::read_to_string(&self.path) {
            Ok(text) => {
                let (rules, bad) = parse(&text);
                for b in bad {
                    eprintln!("angel: {}: {b} (ignored)", self.path.display());
                }
                rules
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                eprintln!("angel: {}: {e}", self.path.display());
                return;
            }
        };
        *EXTRA.write().unwrap_or_else(|e| e.into_inner()) = rules;
    }
}

fn parse(text: &str) -> (Vec<Rule>, Vec<String>) {
    let mut rules = Vec::new();
    let mut bad = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        match rule(line) {
            Ok(r) => rules.push(r),
            Err(e) => bad.push(format!("line {}: {e}", n + 1)),
        }
    }
    (rules, bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn trackers() {
        assert_eq!(BUILTIN_RULES.len(), BUILTIN.len());
        assert!(is_tracker(&u("https://www.facebook.com/tr?id=1&ev=PageView&noscript=1")));
        assert!(is_tracker(&u("https://www.facebook.com/tr/")));
        assert!(!is_tracker(&u("https://www.facebook.com/tracy")));
        assert!(!is_tracker(&u("https://www.facebook.com/somepage")));
        assert!(is_tracker(&u("https://connect.facebook.net/en_US/fbevents.js")));
        assert!(is_tracker(&u("https://t.co/i/adsct?txn_id=x")));
        assert!(!is_tracker(&u("https://t.co/abc")));
        assert!(is_tracker(&u("https://stats.g.doubleclick.net/x")));
        assert!(!is_tracker(&u("https://notdoubleclick.net/x")));
        assert!(!is_tracker(&u("https://pbs.twimg.com/media/a.jpg")));
    }

    #[test]
    fn file() {
        let (r, bad) = parse("# mine\ntracker.example.com\nhttps://www.example.org/beacon/ # pixel\nnot a host\n");
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert_eq!(r, [rule("tracker.example.com").unwrap(), Rule { host: "www.example.org".into(), path: "/beacon".into() }]);
        assert!(matches(&r[1], "www.example.org", "/beacon/1.gif"));
        assert!(!matches(&r[1], "www.example.org", "/beacons"));
        assert!(matches(&r[0], "a.tracker.example.com", "/"));
    }

    #[test]
    fn reports() {
        let page = u("https://www.nytimes.com/2026/11/15/us/story.html");
        let r = |s: &str| reports_page(&page, &u(s));
        assert!(r("https://px.example.net/p.gif?dl=https%3A%2F%2Fwww.nytimes.com%2F2026%2Fstory&ev=view"));
        assert!(r("https://px.example.net/p.gif?site=nytimes.com"));
        // The page's own image, resized elsewhere.
        assert!(!r("https://img.example.net/resize?url=https%3A%2F%2Fstatic01.nytimes.com%2Fa%2Fb.JPG&w=600"));
        // Other sites' images; the page's own CDN.
        assert!(!r("https://ca-times.brightspotcdn.com/x/?url=https%3A%2F%2Fca-times.s3.amazonaws.com%2Fa.jpg"));
        assert!(!r("https://static01.nytimes.com/a.jpg?ref=nytimes.com"));
        assert!(!r("https://px.example.net/p.gif?site=notnytimes.com&x=nytimes.community"));
        assert!(!r("https://px.example.net/p.gif"));
        let wiki = u("https://en.wikipedia.org/wiki/Salt_Lake_City");
        assert!(!reports_page(&wiki, &u("https://maps.wikimedia.org/img/osm.png?domain=en.wikipedia.org&title=X")));
    }

    #[test]
    fn params() {
        let s = |x: &str| {
            let mut v = u(x);
            strip_params(&mut v);
            v.to_string()
        };
        assert_eq!(s("https://a.com/x?id=7&utm_source=fb&fbclid=IwAR&q=a+b%20c"), "https://a.com/x?id=7&q=a+b%20c");
        assert_eq!(s("https://a.com/x?utm_medium=social&UTM_campaign=z"), "https://a.com/x");
        assert_eq!(s("https://a.com/x?s=1&t=2"), "https://a.com/x?s=1&t=2");
        assert_eq!(s("https://x.com/u/status/1?s=20&t=abc"), "https://x.com/u/status/1");
        assert_eq!(s("https://www.youtube.com/watch?v=abc&si=XYZ&t=30"), "https://www.youtube.com/watch?v=abc&t=30");
        assert_eq!(s("https://a.com/x#frag"), "https://a.com/x#frag");
    }
}
