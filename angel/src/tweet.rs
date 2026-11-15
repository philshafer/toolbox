//! Posts embedded from X (Twitter), shown as plain cards: no frame,
//! no script.
//!
//! Sites embed a post in one of two ways:
//!
//! - X's own markup, `<blockquote class="twitter-tweet">` holding the
//!   text, author and date, plus X's `widgets.js`, which swaps the
//!   blockquote for an iframe in the browser.  The text is in the
//!   page, so a card needs nothing more.
//! - a frame of the site's own (Breitbart's `data-btlnk`) or of
//!   `platform.twitter.com`, or AMP's `<amp-twitter data-tweetid>`:
//!   only the post's address is in the page.
//!
//! [`mark`] runs in the pre-clean pass and turns each into a card,
//! tagged with [`ATTR`].  After readability, [`enrich`] asks a
//! [`Lookup`] for those posts and rebuilds their cards with what it
//! learns: photos, video posters, the quoted post, a link preview.
//! The server's lookup ([`fetch`]) tries X's syndication endpoint
//! ([`crate::synd`], EXTRA FRAGILE) and then oEmbed (a documented
//! API, text only), without cookies.  `--render` has no network, so
//! fixture output shows only what the page itself carried.

use std::time::Duration;

use dom_query::{Document, NodeRef};
use url::Url;

use crate::clean::MEDIA_ATTR;
use crate::fetch::Fetcher;
use crate::pages::esc;
use crate::sites::Site;
use crate::synd;

/// Marks a card made by [`mark`]; the value is the post ID.  The
/// sanitizer drops it.
pub const ATTR: &str = "data-angel-tweet";

/// The card classes, kept through readability and the sanitizer.
pub const CLASSES: &[&str] =
    &["tweet", "tweet-quote", "tweet-by", "tweet-text", "tweet-media", "tweet-card", "tweet-foot", "tweet-avatar", "tweet-handle"];

/// Most posts looked up for one page.
pub const MAX_PER_PAGE: usize = 20;

#[derive(Clone, Debug, Default)]
pub struct Tweet {
    pub id: String,
    pub name: String,
    pub handle: String,
    /// As X shows it: "November 10, 2026".
    pub date: String,
    /// HTML, not yet sanitized (the page sanitizer runs over cards).
    pub text: String,
    /// The text is cut short; the rest is on X.
    pub more: bool,
    pub avatar: Option<String>,
    pub media: Vec<Media>,
    pub preview: Option<Preview>,
    pub quoted: Option<Box<Tweet>>,
}

#[derive(Clone, Debug)]
pub struct Media {
    pub img: String,
    pub href: Option<String>,
    pub alt: Option<String>,
    /// A video or GIF poster: its label ("Video, 1:08").
    pub video: Option<String>,
}

/// A link preview card.
#[derive(Clone, Debug)]
pub struct Preview {
    pub href: String,
    pub img: Option<String>,
    pub title: String,
    pub domain: String,
}

impl Tweet {
    pub fn status_url(&self) -> String {
        if self.handle.is_empty() {
            format!("https://x.com/i/status/{}", self.id)
        } else {
            format!("https://x.com/{}/status/{}", self.handle, self.id)
        }
    }
}

fn is_x_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    ["twitter.com", "x.com"].iter().any(|t| h == *t || h.ends_with(&format!(".{t}")))
}

/// The post ID in an X status URL (`x.com/NAME/status/ID`, also
/// `i/web/status/ID` and `statuses/ID`).
pub fn status_id(href: &str) -> Option<String> {
    let u = Url::parse(href.trim()).ok()?;
    if !is_x_host(u.host_str()?) {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.collect();
    let i = segs.iter().position(|s| *s == "status" || *s == "statuses")?;
    let id = *segs.get(i + 1)?;
    (!id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
}

/// Turn each embedded post into a card.  Runs before the iframe pass.
pub fn mark(doc: &Document) {
    for n in doc.select("blockquote.twitter-tweet, blockquote.twitter-video").nodes() {
        if let Some(t) = from_blockquote(n) {
            wrapper(n).replace_with_html(card(&t));
        }
    }
    for n in doc.select("iframe, amp-twitter").nodes() {
        if let Some(id) = embed_id(n) {
            wrapper(n).replace_with_html(card(&Tweet { id, ..Tweet::default() }));
        }
    }
}

/// The outermost `<div>` holding nothing but `n` (WordPress's
/// `figure.wp-block-embed > div.wp-block-embed__wrapper`), or `n`
/// itself.  A card is mostly links, so readability's conditional
/// clean drops a div around it for link density; replacing the
/// wrapper keeps the card out of that test.  A `<figure>` is safe and
/// stays.
fn wrapper<'a>(n: &NodeRef<'a>) -> NodeRef<'a> {
    let mut at = *n;
    while let Some(p) = at.parent()
        && p.has_name("div")
        && p.children_it(false).all(|c| c.id == at.id || (c.is_text() && c.text().trim().is_empty()))
    {
        at = p;
    }
    at
}

/// The post a frame (or `<amp-twitter>`) shows, if it shows one.
fn embed_id(n: &NodeRef) -> Option<String> {
    for a in ["data-tweetid", "data-tweet-id"] {
        if let Some(v) = n.attr(a) {
            let v = v.trim();
            if !v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit()) {
                return Some(v.to_string());
            }
        }
    }
    for a in ["data-btlnk", "src", "data-src"] {
        let Some(v) = n.attr(a) else { continue };
        if let Some(id) = status_id(&v) {
            return Some(id);
        }
        // platform.twitter.com/embed/Tweet.html?id=ID
        if let Ok(u) = Url::parse(v.trim())
            && u.host_str() == Some("platform.twitter.com")
            && let Some((_, id)) = u.query_pairs().find(|(k, _)| k == "id")
            && !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(id.into_owned());
        }
    }
    None
}

/// X's markup: `<p>text</p> &mdash; Name (@handle) <a href=STATUS>date</a>`.
pub fn from_blockquote(n: &NodeRef) -> Option<Tweet> {
    let link = n
        .descendants_it()
        .filter(|d| d.has_name("a"))
        .filter_map(|a| a.attr("href").and_then(|h| status_id(&h)).map(|id| (id, a)))
        .last();
    let (id, link) = link?;
    let p = n.children_it(false).find(|c| c.has_name("p"));
    let mut t = Tweet { id, date: one_line(&link.text()), ..Tweet::default() };
    if let Some(p) = &p {
        t.text = p.inner_html().trim().to_string();
    }
    // The byline: what lies between the text and the date link.
    let mut by = String::new();
    let mut after_p = p.is_none();
    for c in n.children_it(false) {
        if !after_p {
            after_p = p.as_ref().is_some_and(|p| p.id == c.id);
            continue;
        }
        if c.id == link.id || c.descendants_it().any(|d| d.id == link.id) {
            break;
        }
        by.push_str(&c.text());
    }
    let by = one_line(&by);
    let by = by.trim_start_matches(['-', '\u{2014}', '\u{2013}', ' ']);
    if let Some(at) = by.rfind("(@")
        && by.ends_with(')')
    {
        t.name = by[..at].trim().to_string();
        t.handle = by[at + 2..by.len() - 1].trim().to_string();
    } else {
        t.name = by.to_string();
    }
    if t.handle.is_empty()
        && let Some(h) = link.attr("href").and_then(|h| Url::parse(&h).ok())
        && let Some(first) = h.path_segments().and_then(|mut s| s.next())
        && first != "i"
        && first != "statuses"
    {
        t.handle = first.to_string();
    }
    Some(t)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "2026-11-10T16:36:23.000Z" as "November 10, 2026" (UTC).
pub fn date_text(iso: &str) -> String {
    const MONTHS: [&str; 12] = [
        "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
        "November", "December",
    ];
    let mut parts = iso.get(..10).unwrap_or("").split('-').map(|p| p.parse::<usize>().ok());
    match (parts.next().flatten(), parts.next().flatten(), parts.next().flatten()) {
        (Some(y), Some(m @ 1..=12), Some(d @ 1..=31)) => format!("{} {d}, {y}", MONTHS[m - 1]),
        _ => String::new(),
    }
}

/// The card for a post; a card with only an ID is a link to the post.
pub fn card(t: &Tweet) -> String {
    format!("<blockquote class=\"tweet\" {ATTR}=\"{}\">{}</blockquote>", esc(&t.id), inner(t))
}

fn inner(t: &Tweet) -> String {
    let status = t.status_url();
    let link = |href: &str, body: &str| format!("<a href=\"{}\" {MEDIA_ATTR}=\"\">{body}</a>", esc(href));
    let mut h = String::new();
    if !t.name.is_empty() || !t.handle.is_empty() {
        h.push_str("<p class=\"tweet-by\">");
        if let Some(a) = &t.avatar {
            h.push_str(&format!("<img class=\"tweet-avatar\" src=\"{}\" alt=\"\">", esc(a)));
        }
        let mut who = format!("<strong>{}</strong>", esc(&t.name));
        if !t.handle.is_empty() {
            who.push_str(&format!(" <span class=\"tweet-handle\">@{}</span>", esc(&t.handle)));
            h.push_str(&link(&format!("https://x.com/{}", t.handle), &who));
        } else {
            h.push_str(&who);
        }
        h.push_str("</p>");
    }
    if t.text.is_empty() && t.media.is_empty() {
        h.push_str(&format!("<p class=\"tweet-text\">{}</p>", link(&status, "View this post on X")));
        return h;
    }
    if !t.text.is_empty() || t.more {
        let more = if t.more { format!(" ... {}", link(&status, "more on X")) } else { String::new() };
        h.push_str(&format!("<p class=\"tweet-text\">{}{more}</p>", t.text));
    }
    for m in &t.media {
        let alt = esc(m.alt.as_deref().unwrap_or(""));
        let img = format!("<img src=\"{}\" alt=\"{alt}\">", esc(&m.img));
        // A video plays only on X, so its poster links to the post.
        let href = if m.video.is_some() { status.as_str() } else { m.href.as_deref().unwrap_or(&status) };
        let label = m.video.as_ref().map(|v| format!("<br>{} on X", esc(v))).unwrap_or_default();
        h.push_str(&format!("<p class=\"tweet-media\">{}</p>", link(href, &format!("{img}{label}"))));
    }
    if let Some(c) = &t.preview {
        let img = c.img.as_ref().map(|i| format!("<img src=\"{}\" alt=\"\">", esc(i))).unwrap_or_default();
        let domain = if c.domain.is_empty() {
            String::new()
        } else {
            format!("<br><span class=\"tweet-handle\">{}</span>", esc(&c.domain))
        };
        h.push_str(&format!(
            "<p class=\"tweet-card\"><a href=\"{}\">{img}{}</a>{domain}</p>",
            esc(&c.href),
            esc(&c.title)
        ));
    }
    if let Some(q) = &t.quoted {
        h.push_str(&format!("<blockquote class=\"tweet tweet-quote\">{}</blockquote>", inner(q)));
    }
    if !t.date.is_empty() {
        h.push_str(&format!(
            "<p class=\"tweet-foot\">{} <span class=\"tweet-handle\">on X</span></p>",
            link(&status, &esc(&t.date))
        ));
    }
    h
}

/// Look up posts: for each (ID, card already has text), the post or
/// None.  Same order as asked.
pub type Lookup<'a> = &'a dyn Fn(&[(String, bool)]) -> Vec<Option<Tweet>>;

/// Rebuild the cards in article HTML with what `lookup` finds.
/// Returns the HTML and (cards, cards filled in).
pub fn enrich(html: &str, lookup: Option<Lookup>) -> (String, usize, usize) {
    if !html.contains(ATTR) {
        return (html.to_string(), 0, 0);
    }
    let doc = Document::from(html);
    let sel = format!("blockquote[{ATTR}]");
    let nodes = doc.select(&sel).nodes().to_vec();
    let Some(lookup) = lookup else { return (html.to_string(), nodes.len(), 0) };
    let want: Vec<(String, bool)> = nodes
        .iter()
        .take(MAX_PER_PAGE)
        .map(|n| {
            let has_text = n.descendants_it().any(|d| d.has_name("p") && d.attr("class").as_deref() == Some("tweet-by"));
            (n.attr_or(ATTR, "").to_string(), has_text)
        })
        .collect();
    let got = lookup(&want);
    let mut filled = 0;
    for (n, t) in nodes.iter().zip(got) {
        if let Some(t) = t {
            n.replace_with_html(card(&t));
            filled += 1;
        }
    }
    (doc.select("body").inner_html().to_string(), nodes.len(), filled)
}

/// What [`fetch`] got: the post, and bytes read from X.
pub struct Fetched {
    pub tweet: Option<Tweet>,
    pub bytes: u64,
}

/// No cookies for X: it sees a fresh visitor every time.
fn no_cookies() -> Site {
    Site { fresh: true, ..Site::default() }
}

const LIMIT: u64 = 1024 * 1024;

/// A per-request time limit for each X request, so a slow X slows
/// pages only so much.
pub const TIMEOUT: Duration = Duration::from_secs(8);

fn get_json(f: &Fetcher, u: &Url, bytes: &mut u64) -> Option<Vec<u8>> {
    let r = f.get(u, "application/json", LIMIT, |ct| ct.contains("json"), &no_cookies()).ok()?;
    *bytes += r.body.len() as u64;
    (r.status == 200 && !r.skipped).then_some(r.body)
}

/// Syndication first (photos and all), then oEmbed when the card has
/// no text of its own.
pub fn fetch(f: &Fetcher, id: &str, has_text: bool) -> Fetched {
    let mut bytes = 0;
    if let Some(u) = synd::url(id)
        && let Some(body) = get_json(f, &u, &mut bytes)
        && let Some(t) = synd::parse(&body)
    {
        return Fetched { tweet: Some(t), bytes };
    }
    if has_text {
        return Fetched { tweet: None, bytes };
    }
    let tweet = oembed_url(id).and_then(|u| get_json(f, &u, &mut bytes)).and_then(|b| from_oembed(&b));
    Fetched { tweet, bytes }
}

fn oembed_url(id: &str) -> Option<Url> {
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Url::parse(&format!("https://publish.twitter.com/oembed?url=https://twitter.com/i/status/{id}&omit_script=1&dnt=true")).ok()
}

/// oEmbed's `html` is X's blockquote markup.
fn from_oembed(body: &[u8]) -> Option<Tweet> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let doc = Document::from(v["html"].as_str()?);
    let n = doc.select("blockquote").nodes().first().copied()?;
    from_blockquote(&n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const X_MARKUP: &str = "<blockquote class=\"twitter-tweet\"><p lang=\"en\" dir=\"ltr\">ICE had re-arrested \
        at least 18 people. <a href=\"https://t.co/WwaUY7CVrk\">https://t.co/WwaUY7CVrk</a></p>&mdash; 9NEWS Denver \
        (@9NEWS) <a href=\"https://x.com/9NEWS/status/2120065715805823067?ref_src=twsrc%5Etfw\">November 10, 2026</a>\
        </blockquote>";

    #[test]
    fn ids() {
        assert_eq!(status_id("https://x.com/JDVance/status/2120193867374907421").as_deref(), Some("2120193867374907421"));
        assert_eq!(status_id("https://mobile.twitter.com/i/web/status/12?s=20").as_deref(), Some("12"));
        assert_eq!(status_id("https://example.com/a/status/12"), None);
        assert_eq!(status_id("https://x.com/JDVance"), None);
    }

    #[test]
    fn blockquote() {
        let doc = Document::from(X_MARKUP);
        let t = from_blockquote(&doc.select("blockquote").nodes()[0]).unwrap();
        assert_eq!(t.id, "2120065715805823067");
        assert_eq!((t.name.as_str(), t.handle.as_str(), t.date.as_str()), ("9NEWS Denver", "9NEWS", "November 10, 2026"));
        assert!(t.text.starts_with("ICE had re-arrested at least 18 people. <a href=\"https://t.co/"));
        assert!(from_oembed(br#"{"html":"<blockquote class=\"twitter-tweet\"><p>Hi</p>&mdash; A (@a) <a href=\"https://x.com/a/status/9\">May 1, 2026</a></blockquote>"}"#)
            .is_some_and(|t| t.text == "Hi" && t.handle == "a"));
    }

    #[test]
    fn marking() {
        let doc = Document::from(format!(
            "<div>{X_MARKUP}<iframe src=\"https://www.breitbart.com/t/tweet-7.html#1\" \
             data-btlnk=\"https://x.com/JDVance/status/2120193867374907421\"></iframe>\
             <amp-twitter data-tweetid=\"77\"></amp-twitter><iframe src=\"https://www.youtube.com/embed/x\"></iframe></div>"
        ));
        mark(&doc);
        let cards = doc.select(&format!("blockquote[{ATTR}]"));
        assert_eq!(cards.length(), 3);
        assert_eq!(doc.select("div").length(), 1, "the outer div holds more than one embed");
        assert_eq!(doc.select("iframe").length(), 1, "other frames are left for the media pass");
        let html = doc.select("body").inner_html().to_string();
        assert!(html.contains("<strong>9NEWS Denver</strong> <span class=\"tweet-handle\">@9NEWS</span>"));
        assert!(html.contains("href=\"https://x.com/i/status/2120193867374907421\""));
        // enrich: only the looked-up post changes.
        let lookup = |w: &[(String, bool)]| -> Vec<Option<Tweet>> {
            assert_eq!(w[0], ("2120065715805823067".to_string(), true));
            assert!(!w[1].1);
            w.iter()
                .map(|(id, _)| (id == "77").then(|| Tweet { id: id.clone(), name: "N".into(), text: "T".into(), ..Tweet::default() }))
                .collect()
        };
        let (out, n, filled) = enrich(&html, Some(&lookup));
        assert_eq!((n, filled), (3, 1));
        assert!(out.contains("<p class=\"tweet-text\">T</p>"));
        assert!(out.contains("@9NEWS"));
    }

    #[test]
    fn unwraps() {
        let doc = Document::from(format!(
            "<div id=a><p>x</p><figure class=wp-block-embed><div class=w>\n{X_MARKUP}\n</div></figure></div>"
        ));
        mark(&doc);
        assert_eq!(doc.select("div").length(), 1);
        assert_eq!(doc.select(&format!("figure > blockquote[{ATTR}]")).length(), 1);
    }

    #[test]
    fn dates() {
        assert_eq!(date_text("2026-11-10T16:36:23.000Z"), "November 10, 2026");
        assert_eq!(date_text("nope"), "");
    }
}
