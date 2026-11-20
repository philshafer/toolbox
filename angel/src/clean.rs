//! Pre-clean pass, run on the parsed page before readability and
//! headline extraction:
//!
//! - drop scripts (except JSON-LD), styles, forms, hidden elements
//! - drop consent banners, ad slots, newsletter/subscribe promos
//! - resolve lazy-load images and `<picture>`/`srcset` to one `src`
//! - use `<noscript>` image copies when the real image is missing
//! - drop tiny images and images from ad/tracker hosts
//! - turn embedded X posts into cards (see `tweet`)
//! - turn `<video>`, `<audio>`, and `<iframe>` into plain links

use std::sync::OnceLock;

use dom_query::{Document, NodeRef};
use url::Url;

use crate::pages::esc;
use crate::{tracker, tweet};

pub fn preclean(doc: &Document, base: &Url) {
    doc.select("script:not([type=\"application/ld+json\"]), style, link, template, \
                form, button, input, select, textarea, dialog, object, embed, \
                [hidden]")
        .remove();
    tweet::mark(doc);
    remove_display_none(doc);
    remove_junk(doc);
    noscript_images(doc);
    lazy_images(doc, base);
    media_links(doc, base);
    drop_bad_images(doc, base);
    unwrap_images(doc);
}

/// How many rounds of [`suspense`] at most: each can reveal more
/// boundaries inside what it moved in.
const SUSPENSE_ROUNDS: usize = 20;

/// Put React's streamed content where its script would.  A streamed
/// page is sent with each slow part as a fallback (often a "skeleton"
/// of gray boxes) between `<!--$?-->` and `<!--/$-->`, led by
/// `<template id="B:n">`; the real part follows later in
/// `<div hidden id="S:n">`, and a script (`$RC`) swaps it in.  A
/// segment (`$RS`) is the same with `<template id="P:n">` and no
/// fallback.  Without the script, the boxes stay and the content stays
/// hidden.  Run before anything drops `[hidden]` or `<template>`.
pub fn suspense(doc: &Document) {
    for _ in 0..SUSPENSE_ROUNDS {
        let mut moved = false;
        for t in doc.select("template[id^=\"B:\"], template[id^=\"P:\"]").nodes() {
            let id = t.attr_or("id", "").to_string();
            let sid = format!("S:{}", &id[2..]);
            let Some(seg) = doc.select(&format!("div[hidden][id=\"{sid}\"]")).nodes().first().copied() else {
                continue;
            };
            // Not when the template is inside the content to move.
            if t.ancestors(None).iter().any(|a| a.id == seg.id) {
                continue;
            }
            let at = if id.starts_with("P:") {
                *t
            } else {
                let Some(open) = t.prev_sibling().filter(|c| c.is_comment() && c.html().as_ref() == "<!--$?-->") else {
                    continue;
                };
                // The fallback: up to the boundary's own end marker.
                let mut depth = 0;
                let mut next = open.next_sibling();
                while let Some(n) = next {
                    if n.is_comment() {
                        match n.html().as_ref() {
                            "<!--/$-->" if depth == 0 => break,
                            "<!--/$-->" => depth -= 1,
                            "<!--$-->" | "<!--$?-->" | "<!--$!-->" => depth += 1,
                            _ => {}
                        }
                    }
                    next = n.next_sibling();
                    n.remove_from_parent();
                }
                match next {
                    Some(end) => end,
                    None => {
                        // No end marker: put it after the opener.
                        let Some(parent) = open.parent() else { continue };
                        for c in seg.children() {
                            parent.append_child(&c);
                        }
                        seg.remove_from_parent();
                        moved = true;
                        continue;
                    }
                }
            };
            for c in seg.children() {
                at.insert_before(&c);
            }
            if id.starts_with("P:") {
                at.remove_from_parent();
            }
            seg.remove_from_parent();
            moved = true;
        }
        if !moved {
            break;
        }
    }
}

fn remove_display_none(doc: &Document) {
    for n in doc.select("[style]").nodes() {
        let style: String = n
            .attr_or("style", "")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        if style.contains("display:none") || style.contains("visibility:hidden") {
            n.remove_from_parent();
        }
    }
}

/// id/class fragments that mark page furniture.  Matched as a
/// substring of each lowercased id or class token.
const JUNK_SUBSTR: &[&str] = &[
    "cookie-banner", "cookie-consent", "cookieconsent", "cookie-notice", "cookie_notice",
    "consent-banner", "consent_banner", "gdpr", "onetrust", "truste", "sp_message",
    "sp-message", "didomi", "qc-cmp", "usercentrics", "newsletter", "subscribe",
    "paywall-promo", "ad-slot", "adslot", "ad-container", "ad_container", "adcontainer",
    "advert", "ad-wrapper", "ad-unit", "adunit", "dfp-", "google-ad", "sponsored",
    "taboola", "outbrain", "social-share", "share-bar", "sharebar", "share-tools",
    "social-icons", "skip-link", "breaking-news-banner",
];

/// Whole-token matches (too short to match as substrings safely).
const JUNK_TOKEN: &[&str] = &["ad", "ads", "advertisement", "cmp", "consent", "share", "sharing"];

/// Called for thousands of elements per page, so: lowercase once, and
/// try at each byte only the fragments that start with it (none holds
/// whitespace, so searching the whole string equals searching each
/// token).
fn is_junk_name(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    if low.split_whitespace().any(|t| JUNK_TOKEN.contains(&t)) {
        return true;
    }
    static BY_FIRST: OnceLock<Vec<Vec<&'static [u8]>>> = OnceLock::new();
    let by_first = BY_FIRST.get_or_init(|| {
        let mut v = vec![Vec::new(); 256];
        for j in JUNK_SUBSTR {
            v[j.as_bytes()[0] as usize].push(j.as_bytes());
        }
        v
    });
    let b = low.as_bytes();
    (0..b.len()).any(|i| by_first[b[i] as usize].iter().any(|j| b[i..].starts_with(j)))
}

pub(crate) fn chars(n: &NodeRef) -> usize {
    n.text().chars().filter(|c| !c.is_whitespace()).count()
}

pub(crate) fn remove_junk(doc: &Document) {
    let total = doc.body().map(|b| chars(&b)).unwrap_or(0).max(1);
    let sel = doc.select("div[id], div[class], section[id], section[class], aside[id], aside[class], \
                          ins, p[class], ul[class], span[class]");
    for n in sel.nodes() {
        // An earlier removal may already have detached this node.
        if n.parent().is_none() {
            continue;
        }
        let name = format!("{} {}", n.attr_or("id", ""), n.attr_or("class", ""));
        if !is_junk_name(&name) {
            continue;
        }
        // Safety: never remove what is most of the page.
        if chars(n) * 10 > total * 4 {
            continue;
        }
        n.remove_from_parent();
    }
}

/// `<noscript>` holds what a non-JS browser would see.  Depending on
/// the parser's scripting flag its content is either elements or raw
/// text; handle both.  Keep it only when it holds an image that is not
/// already next to it.
fn noscript_images(doc: &Document) {
    for n in doc.select("noscript").nodes() {
        let has_el = n.descendants_it().any(|d| d.has_name("img"));
        let text = if has_el { String::new() } else { n.text().to_string() };
        if !has_el && !text.to_ascii_lowercase().contains("<img") {
            n.remove_from_parent();
            continue;
        }
        let sibling_img = n
            .prev_element_sibling()
            .is_some_and(|s| s.has_name("img") || s.has_name("picture"))
            && n.prev_element_sibling().and_then(|s| real_src_of(&s)).is_some();
        if sibling_img {
            n.remove_from_parent();
        } else if has_el {
            unwrap(n);
        } else {
            n.replace_with_html(text);
        }
    }
}

pub(crate) fn real_src_of(n: &NodeRef) -> Option<String> {
    let img = if n.has_name("img") {
        *n
    } else {
        n.descendants_it().find(|d| d.has_name("img"))?
    };
    img.attr("src")
        .map(|s| s.to_string())
        .filter(|s| !is_placeholder(s))
        // A lazy image is as good: `lazy_images` fills its src later.
        .or_else(|| LAZY_SRC.iter().chain(LAZY_SRCSET).find_map(|a| img.attr(a)).map(|s| s.to_string()))
}

/// Placeholder `src` values used while a lazy loader is pending.
pub(crate) fn is_placeholder(src: &str) -> bool {
    let s = src.trim().to_ascii_lowercase();
    s.is_empty()
        || s.starts_with("data:")
        || s.starts_with("about:")
        || s.contains("placeholder")
        || s.contains("blank.gif")
        || s.contains("spacer.gif")
        || s.contains("transparent.gif")
        || s.contains("lazy-load")
        || s.contains("1x1")
}

pub(crate) const LAZY_SRC: &[&str] = &[
    "data-src", "data-lazy-src", "data-original", "data-hi-res-src", "data-url",
    "data-lazy", "data-img-src", "data-image",
];
pub(crate) const LAZY_SRCSET: &[&str] = &["data-srcset", "data-lazy-srcset", "srcset"];

/// Pick one URL from a srcset: the widest candidate up to 1200w (or
/// up to 2x), else the narrowest above that.
pub fn pick_srcset(srcset: &str) -> Option<String> {
    let mut best: Option<(f64, String)> = None;
    let mut over: Option<(f64, String)> = None;
    for part in split_srcset(srcset) {
        let mut it = part.split_whitespace();
        let Some(url) = it.next() else { continue };
        if url.starts_with("data:") {
            continue;
        }
        let w = match it.next() {
            Some(d) if d.ends_with('w') => d[..d.len() - 1].parse::<f64>().unwrap_or(0.0),
            Some(d) if d.ends_with('x') => d[..d.len() - 1].parse::<f64>().unwrap_or(1.0) * 600.0,
            _ => 600.0,
        };
        let slot = if w <= 1200.0 { &mut best } else { &mut over };
        let better = match slot {
            None => true,
            Some((bw, _)) => {
                if w <= 1200.0 {
                    w > *bw
                } else {
                    w < *bw
                }
            }
        };
        if better {
            *slot = Some((w, url.to_string()));
        }
    }
    best.or(over).map(|(_, u)| u)
}

/// Split on the commas between candidates, not the commas inside
/// URLs (some CDNs put commas in the path).  A candidate boundary is
/// a comma followed by whitespace, or one following a descriptor.
pub fn split_srcset(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let b = s.as_bytes();
    for (i, c) in s.char_indices() {
        if c == ',' {
            let next_ws = b.get(i + 1).is_some_and(|n| n.is_ascii_whitespace());
            let after_desc = cur.trim_end().rsplit(' ').next().is_some_and(|t| {
                cur.trim().contains(' ') && (t.ends_with('w') || t.ends_with('x'))
            });
            if next_ws || after_desc {
                out.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn lazy_images(doc: &Document, base: &Url) {
    for img in doc.select("img").nodes() {
        let src = img.attr("src").map(|s| s.to_string());
        if src.as_deref().is_none_or(is_placeholder) {
            let mut found = LAZY_SRC.iter().find_map(|a| img.attr(a)).map(|s| s.to_string());
            if found.is_none() {
                found = LAZY_SRCSET.iter().find_map(|a| img.attr(a).and_then(|s| pick_srcset(&s)));
            }
            if found.is_none() {
                // <picture><source srcset=...><img></picture>
                if let Some(pic) = img.parent().filter(|p| p.has_name("picture")) {
                    found = pic
                        .children_it(false)
                        .filter(|c| c.has_name("source"))
                        .find_map(|s| s.attr("srcset").or_else(|| s.attr("data-srcset")))
                        .and_then(|s| pick_srcset(&s));
                }
            }
            match found {
                Some(f) => img.set_attr("src", &abs(base, &f)),
                None => {
                    img.remove_from_parent();
                    continue;
                }
            }
        }
        img.remove_attrs(&["srcset", "sizes", "loading", "decoding"]);
        img.remove_attrs(LAZY_SRC);
        img.remove_attrs(LAZY_SRCSET);
    }
    // Unwrap <picture>, leaving its <img>.
    for pic in doc.select("picture").nodes() {
        for s in pic.children_it(false).filter(|c| c.has_name("source")).collect::<Vec<_>>() {
            s.remove_from_parent();
        }
        unwrap(pic);
    }
}

/// Replace `n` with its children.  (dom_query's `unwrap_node` is
/// jQuery's `unwrap`: it removes the node's parent, so call it on the
/// first child.)
pub(crate) fn unwrap(n: &NodeRef) {
    match n.first_child() {
        Some(c) => c.unwrap_node(),
        None => n.remove_from_parent(),
    }
}

fn abs(base: &Url, u: &str) -> String {
    base.join(u.trim()).map(|u| u.to_string()).unwrap_or_else(|_| u.to_string())
}

pub(crate) fn attr_px(n: &NodeRef, name: &str) -> Option<u32> {
    let v = n.attr(name)?;
    let digits: String = v.trim().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn drop_bad_images(doc: &Document, base: &Url) {
    for img in doc.select("img").nodes() {
        let src = img.attr_or("src", "").to_string();
        let bad_host = base
            .join(&src)
            .ok()
            .map(|mut u| {
                tracker::strip_params(&mut u);
                tracker::is_tracker(&u) || tracker::reports_page(base, &u)
            })
            .unwrap_or(true);
        let (w, h) = (attr_px(img, "width"), attr_px(img, "height"));
        let tiny = match (w, h) {
            (Some(w), Some(h)) => (w < 64 && h < 64) || w <= 4 || h <= 4,
            (Some(x), None) | (None, Some(x)) => x <= 4,
            _ => false,
        };
        if bad_host || tiny || is_svg(&src) {
            img.remove_from_parent();
        }
    }
}

/// SVG images are logos and icons: noise in the reader (the page view
/// keeps them, through the image proxy).
fn is_svg(src: &str) -> bool {
    let s = src.trim().to_ascii_lowercase();
    let path = s.split(['?', '#']).next().unwrap_or("");
    s.starts_with("data:image/svg") || path.ends_with(".svg")
}

/// Lift each image out of `<div>`/`<span>` wrappers that hold nothing
/// else (People's `figure > div.figure-media > div.img-placeholder >
/// img`).  Readability scores such a div by its class alone (names
/// holding "media", "meta", ... weigh negative) and drops it, image
/// and all; with the wrappers gone the image sits in the figure or
/// paragraph around it.
fn unwrap_images(doc: &Document) {
    for img in doc.select("img").nodes() {
        let mut at = *img;
        while let Some(p) = at.parent()
            && (p.has_name("div") || p.has_name("span"))
            && p.children_it(false).all(|c| c.id == at.id || (c.is_text() && c.text().trim().is_empty()))
        {
            at = p;
        }
        if at.id != img.id {
            at.replace_with(img);
        }
    }
}

/// Hosts whose pages are players or apps, not something to read;
/// links to them go direct instead of through /read/.
pub const DIRECT_HOSTS: &[&str] = &[
    "youtube.com", "youtu.be", "youtube-nocookie.com", "vimeo.com", "player.vimeo.com",
    "tiktok.com", "instagram.com", "twitter.com", "x.com", "facebook.com", "spotify.com",
    "soundcloud.com", "podcasts.apple.com", "dailymotion.com", "rumble.com",
];

pub fn is_direct_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    DIRECT_HOSTS.iter().any(|t| h == *t || h.ends_with(&format!(".{t}")))
}

/// Player pages on sites that are otherwise for reading: (host, path
/// prefix).  BBC's video pages are its player and little else.
pub const DIRECT_PAGES: &[(&str, &str)] = &[("bbc.com", "/reel/video/"), ("bbc.co.uk", "/reel/video/")];

/// Should a link to `u` go direct: a player host or a player page.
pub fn is_direct(u: &Url) -> bool {
    let Some(host) = u.host_str() else { return false };
    if is_direct_host(host) {
        return true;
    }
    let h = host.to_ascii_lowercase();
    DIRECT_PAGES
        .iter()
        .any(|(t, p)| (h == *t || h.ends_with(&format!(".{t}"))) && u.path().starts_with(p))
}

/// The page a viewer should open for an embedded player URL.
fn watch_url(u: &Url) -> Url {
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host.contains("youtube")
        && let Some(id) = u.path().strip_prefix("/embed/") {
            let id = id.split('/').next().unwrap_or(id);
            if let Ok(w) = Url::parse(&format!("https://www.youtube.com/watch?v={id}")) {
                return w;
            }
        }
    if host == "player.vimeo.com"
        && let Some(id) = u.path().strip_prefix("/video/")
            && let Ok(w) = Url::parse(&format!("https://vimeo.com/{id}")) {
                return w;
            }
    u.clone()
}

/// Marks the links made here, so the headlines pass can skip them
/// (the sanitizer drops the attribute).
pub const MEDIA_ATTR: &str = "data-angel-media";

fn media_link(href: &Url, label: &str, poster: Option<String>) -> String {
    let img = poster.map(|p| format!("<img src=\"{}\" alt=\"\"><br>", esc(&p))).unwrap_or_default();
    format!("<p><a href=\"{}\" {MEDIA_ATTR}=\"\">{img}{}</a></p>", esc(href.as_str()), esc(label))
}

pub(crate) fn media_links(doc: &Document, base: &Url) {
    for n in doc.select("iframe").nodes() {
        let src = n.attr("src").or_else(|| n.attr("data-src")).map(|s| s.to_string());
        let Some(u) = src.and_then(|s| base.join(s.trim()).ok()) else {
            n.remove_from_parent();
            continue;
        };
        let host = u.host_str().unwrap_or("").to_string();
        if (u.scheme() != "http" && u.scheme() != "https") || tracker::is_tracker(&u) {
            n.remove_from_parent();
            continue;
        }
        let title = n.attr("title").map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        let label = if is_direct_host(&host) {
            format!("Video: {}", title.unwrap_or_else(|| host.clone()))
        } else {
            format!("Embedded content: {}", title.unwrap_or_else(|| host.clone()))
        };
        player_box(n).replace_with_html(media_link(&watch_url(&u), &label, None));
    }

    for (tag, what) in [("video", "Video"), ("audio", "Audio")] {
        for n in doc.select(tag).nodes() {
            let src = n
                .attr("src")
                .map(|s| s.to_string())
                .or_else(|| {
                    n.children_it(false)
                        .filter(|c| c.has_name("source"))
                        .find_map(|c| c.attr("src").map(|s| s.to_string()))
                })
                .and_then(|s| base.join(s.trim()).ok())
                .filter(|u| u.scheme() == "http" || u.scheme() == "https");
            match src {
                Some(u) => {
                    let poster = n.attr("poster").map(|p| abs(base, &p));
                    let title = n.attr("title").or_else(|| n.attr("aria-label")).map(|s| s.to_string());
                    let label = match title {
                        Some(t) if !t.trim().is_empty() => format!("{what}: {}", t.trim()),
                        _ => what.to_string(),
                    };
                    player_box(n).replace_with_html(media_link(&u, &label, poster));
                }
                None => n.remove_from_parent(),
            }
        }
    }

    // Script-driven players (Fox's `div.video-player[data-video-id]`)
    // that hold a link to the video's page and a poster.  Readability
    // drops such a block (all link, little text), so make it the same
    // link a frame gets.  A player with no link is left alone.
    for n in doc.select("[data-video-id]").nodes() {
        if n.parent().is_none() {
            continue;
        }
        // The link must be to the video: naming its id or "video"
        // (CNN's player also links its home page).
        let id = n.attr_or("data-video-id", "").trim().to_string();
        let Some(u) = n
            .descendants_it()
            .filter(|d| d.has_name("a"))
            .filter_map(|a| a.attr("href").and_then(|h| base.join(h.trim()).ok()))
            .find(|u| {
                (u.scheme() == "http" || u.scheme() == "https")
                    && u.host_str().is_some_and(|h| !h.contains(".."))
                    && ((!id.is_empty() && u.as_str().contains(&id)) || u.path().to_ascii_lowercase().contains("video"))
            })
        else {
            continue;
        };
        let img = n.descendants_it().find(|d| d.has_name("img"));
        let poster = img.and_then(|i| i.attr("src")).map(|p| abs(base, &p));
        let title = ["data-video-title", "data-headline", "title"]
            .iter()
            .find_map(|a| n.attr(a))
            .or_else(|| img.and_then(|i| i.attr("alt")))
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let bx = player_box(n);
        // A caption that already shows the title (Fox's h4 link) would
        // repeat it, and the doubled link text can push the block past
        // readability's link-density cut.
        let label = match title {
            Some(t) if !shown_nearby(&bx, &t) => format!("Video: {t}"),
            _ => "Video".to_string(),
        };
        bx.replace_with_html(media_link(&u, &label, poster));
    }
}

/// Other text a player's box may hold and still be replaced by the
/// player's link: control labels ("close", "Video"), not a caption.
const PLAYER_BOX_EXTRA: usize = 20;

/// Ancestors of a player box checked for a caption that shows its
/// title.
const CAPTION_DEPTH: usize = 2;

/// True when `title` appears in the text near `bx` (within
/// CAPTION_DEPTH ancestors) but outside `bx` itself.
fn shown_nearby(bx: &NodeRef, title: &str) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let t = norm(title);
    let own = norm(&bx.text()).matches(t.as_str()).count();
    bx.ancestors_it(Some(CAPTION_DEPTH)).any(|a| norm(&a.text()).matches(t.as_str()).count() > own)
}

/// The outermost `<div>`/`<span>`/`<section>` around player `n` that
/// holds little else (no other image, at most `PLAYER_BOX_EXTRA`
/// characters of other text), or `n` itself.  Its link replaces that
/// box: a box of controls and a link is all links to readability,
/// which drops it.
fn player_box<'a>(n: &NodeRef<'a>) -> NodeRef<'a> {
    let imgs = |x: &NodeRef| x.descendants_it().filter(|d| d.has_name("img")).count();
    let (own_chars, own_imgs) = (chars(n), imgs(n));
    let mut at = *n;
    while let Some(p) = at.parent()
        && (p.has_name("div") || p.has_name("span") || p.has_name("section"))
        && chars(&p) <= own_chars + PLAYER_BOX_EXTRA
        && imgs(&p) == own_imgs
    {
        at = p;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(html: &str) -> String {
        let doc = Document::from(html);
        preclean(&doc, &Url::parse("https://example.com/a/").unwrap());
        doc.select("body").inner_html().to_string().trim().to_string()
    }

    #[test]
    fn video_players() {
        assert_eq!(
            run("<div class=\"m video-player\" data-video-id=\"64\" data-video-title=\"Clip\">\
                 <a href=\"/video/64\"><picture><img src=\"/p.jpg\" alt=\"Alt\"></picture> <span>Video</span></a></div>"),
            format!("<p><a href=\"https://example.com/video/64\" {MEDIA_ATTR}=\"\"><img src=\"https://example.com/p.jpg\" alt=\"\"><br>Video: Clip</a></p>")
        );
        // Its box of controls goes with it; the caption beside it stays.
        assert_eq!(
            run("<div class=f><div class=contain><div class=control><a href=\"#\">close</a></div>\
                 <div data-video-id=\"64\"><a href=\"/video/64\">Video</a></div></div>\
                 <div class=info><p>A caption long enough that it is not a control label.</p></div></div>"),
            format!("<div class=\"f\"><p><a href=\"https://example.com/video/64\" {MEDIA_ATTR}=\"\">Video</a></p>\
                 <div class=\"info\"><p>A caption long enough that it is not a control label.</p></div></div>")
        );
        // A caption that shows the title keeps it out of the label.
        assert_eq!(
            run("<div class=f><div data-video-id=\"64\" data-video-title=\"The Clip\"><a href=\"/video/64\">Video</a></div>\
                 <h4><a href=\"/video/64\">The  Clip</a></h4><p>A caption long enough that it is not a control label.</p></div>"),
            format!("<div class=\"f\"><p><a href=\"https://example.com/video/64\" {MEDIA_ATTR}=\"\">Video</a></p>\
                 <h4><a href=\"/video/64\">The  Clip</a></h4><p>A caption long enough that it is not a control label.</p></div>")
        );
        // A link that is not to the video (a logo's home link) is not used.
        assert_eq!(run("<div data-video-id=\"9\"><a href=\"/\">Home</a></div>"), "<div data-video-id=\"9\"><a href=\"/\">Home</a></div>");
        // No link to the video's page: left as it was.
        assert_eq!(run("<div data-video-id=\"9\"><p>x</p></div>"), "<div data-video-id=\"9\"><p>x</p></div>");
    }

    #[test]
    fn junk_names() {
        assert!(is_junk_name("main-col Ad"));
        assert!(is_junk_name("x Newsletter-Signup"));
        assert!(is_junk_name("wrap dfp-slot"));
        assert!(is_junk_name("onetrust-banner-sdk"));
        assert!(!is_junk_name("header shadow"), "'ad' only as a whole token");
        assert!(!is_junk_name("mw-content-text reflist"));
        assert!(!is_junk_name(""));
    }

    #[test]
    fn srcset() {
        assert_eq!(pick_srcset("a.jpg 320w, b.jpg 800w, c.jpg 1600w").unwrap(), "b.jpg");
        assert_eq!(pick_srcset("c.jpg 1600w, d.jpg 2400w").unwrap(), "c.jpg");
        assert_eq!(pick_srcset("a.jpg 1x, b.jpg 2x").unwrap(), "b.jpg");
        assert_eq!(pick_srcset("https://x/i/w_320,h_200/a.jpg 320w, https://x/i/w_800,h_500/a.jpg 800w").unwrap(),
                   "https://x/i/w_800,h_500/a.jpg");
        assert_eq!(pick_srcset("only.jpg").unwrap(), "only.jpg");
    }

    #[test]
    fn lazy() {
        assert_eq!(
            run("<img src=\"data:image/gif;base64,R0l\" data-src=\"/real.jpg\" alt=x>"),
            "<img src=\"https://example.com/real.jpg\" alt=\"x\">"
        );
        assert_eq!(
            run("<picture><source srcset=\"/p-400.webp 400w, /p-900.webp 900w\"><img alt=p></picture>"),
            "<img alt=\"p\" src=\"https://example.com/p-900.webp\">"
        );
        assert_eq!(run("<img alt=gone>"), "");
    }

    fn streamed(html: &str) -> String {
        let doc = Document::from(html);
        suspense(&doc);
        doc.select("body").inner_html().to_string()
    }

    #[test]
    fn react_streaming() {
        // A boundary's fallback (with a nested boundary in it) gives
        // way to its content, which has a boundary of its own.
        assert_eq!(
            streamed(
                "<main><!--$?--><template id=\"B:0\"></template><div class=sk><!--$--><i></i><!--/$--></div><!--/$--></main>\
                 <p>after</p>\
                 <div hidden id=\"S:0\"><h1>Title</h1><!--$?--><template id=\"B:1\"></template><b>wait</b><!--/$--></div>\
                 <div hidden id=\"S:1\"><p>Body</p></div>\
                 <script>$RC(\"B:0\",\"S:0\")</script>"
            ),
            "<main><!--$?--><h1>Title</h1><!--$?--><p>Body</p><!--/$--><!--/$--></main><p>after</p>\
                 <script>$RC(\"B:0\",\"S:0\")</script>"
        );
        // A segment.
        assert_eq!(
            streamed("<div><template id=\"P:3\"></template></div><div hidden id=\"S:3\"><p>x</p></div>"),
            "<div><p>x</p></div>"
        );
        // No content sent: left alone.
        assert_eq!(
            streamed("<div><!--$?--><template id=\"B:5\"></template><b>wait</b><!--/$--></div>"),
            "<div><!--$?--><template id=\"B:5\"></template><b>wait</b><!--/$--></div>"
        );
    }

    #[test]
    fn noscript() {
        assert_eq!(
            run("<p><noscript><img src=\"/n.jpg\"></noscript></p>"),
            "<p><img src=\"/n.jpg\"></p>"
        );
        assert_eq!(
            run("<p><img src=\"/a.jpg\"><noscript><img src=\"/a.jpg\"></noscript></p>"),
            "<p><img src=\"/a.jpg\"></p>"
        );
        assert_eq!(
            run("<p><img data-src=\"/a.jpg\"><noscript><img src=\"/a.jpg\"></noscript></p>"),
            "<p><img src=\"https://example.com/a.jpg\"></p>"
        );
        assert_eq!(run("<p>x<noscript>Enable JavaScript</noscript></p>"), "<p>x</p>");
    }

    #[test]
    fn junk() {
        assert_eq!(
            run("<p>keep this text, it is the article and it is long enough to matter</p>\
                 <div class=\"newsletter-signup\">Sign up</div><div id=\"onetrust-banner\">ok</div>\
                 <aside class=\"ad\">buy</aside><div style=\"display: none\">hid</div>"),
            "<p>keep this text, it is the article and it is long enough to matter</p>"
        );
    }

    #[test]
    fn bad_images() {
        assert_eq!(run("<img src=\"https://ad.doubleclick.net/p.gif\">"), "");
        assert_eq!(run("<img src=\"/i.png\" width=1 height=1>"), "");
        assert_eq!(run("<img src=\"/i.png\" width=\"32\" height=\"32\">"), "");
        assert_eq!(run("<img src=\"/i.png\" width=\"640\">"), "<img src=\"/i.png\" width=\"640\">");
        assert_eq!(run("<img src=\"/logo.SVG?v=2\" width=\"164\">"), "");
        assert_eq!(run("<img src=\"/w/Map.svg.png\" width=\"640\">"), "<img src=\"/w/Map.svg.png\" width=\"640\">");
    }

    #[test]
    fn image_wrappers() {
        assert_eq!(
            run("<figure><div class=figure-media>\n<div class=x><img src=\"/i.png\"></div></div>\
                 <figcaption>C</figcaption></figure>"),
            "<figure><img src=\"/i.png\"><figcaption>C</figcaption></figure>"
        );
        // A div holding text as well stays.
        assert_eq!(
            run("<div class=x><img src=\"/i.png\"> caption</div>"),
            "<div class=\"x\"><img src=\"/i.png\"> caption</div>"
        );
    }

    #[test]
    fn media() {
        assert_eq!(
            run("<iframe src=\"https://www.youtube.com/embed/abc123?rel=0\" title=\"Clip\"></iframe>"),
            "<p><a href=\"https://www.youtube.com/watch?v=abc123\" data-angel-media=\"\">Video: Clip</a></p>"
        );
        assert_eq!(
            run("<video poster=\"/p.jpg\"><source src=\"/v.mp4\"></video>"),
            "<p><a href=\"https://example.com/v.mp4\" data-angel-media=\"\"><img src=\"https://example.com/p.jpg\" alt=\"\"><br>Video</a></p>"
        );
        assert_eq!(run("<video></video><iframe></iframe>"), "");
    }
}
