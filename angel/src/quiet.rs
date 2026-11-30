//! The page view: the page as its site laid it out (columns, fonts,
//! colors, its own CSS), with the noise taken out:
//!
//! - no script at all, so no pop-ups, carousels, live updates,
//!   anti-ad-block logic or auto-play; `<noscript>` image and
//!   stylesheet copies stand in for what the scripts would have done
//! - ad slots, consent banners and subscribe promos removed (the
//!   reader's `remove_junk`), tracker images and pixels removed
//! - `<iframe>`, `<video>`, `<audio>` and script players become links
//!   (the reader's `media_links`); video cards a script would have made
//!   play (found in Next.js page data) link to the site's player page
//! - `<meta http-equiv>` (refresh, CSP) and `<base>` dropped,
//!   `<marquee>` and `<blink>` unwrapped
//! - every URL rewritten through Angel: links to `/<view>/`, images
//!   to `/page-img/` (where animations are filtered), stylesheets to
//!   `/css/`, and inside CSS fonts to `/font/` (see `css`)
//! - `/angel-page.css` added last: it stops CSS animation and
//!   transitions and styles the Angel bar
//!
//! The server sends the result with a CSP that allows inline style
//! but no script and nothing from other origins, so whatever this
//! misses still cannot run or reach the site directly.

use dom_query::{Document, NodeRef, Selection};
use url::Url;

use crate::{clean, css, pages, rewrite, tracker};

pub struct Quiet {
    pub html: String,
    /// Visible text left on the page (not counting CSS), to tell a
    /// page built by script.
    pub text_chars: usize,
    /// Measurements for the log.
    pub info: String,
}

/// Where a quieted page's POST forms go when Angel will not send
/// them on (see [`simple_post`]).
pub const NO_POST: &str = "/no-post";

pub fn quiet(html: &str, url: &Url, view: &str) -> Quiet {
    let doc = Document::from(html);
    clean::suspense(&doc);
    // <base href> moves every relative URL; resolve against it, then
    // drop it (it would move Angel's URLs too).
    let base = doc
        .select("base[href]")
        .attr("href")
        .and_then(|h| url.join(h.trim()).ok())
        .filter(is_http)
        .unwrap_or_else(|| url.clone());

    noscript(&doc);
    play_links(&doc, &base);
    doc.select("script, base, object, embed, applet, frame, frameset, portal, fencedframe, \
                param, dialog, template, meta[http-equiv], meta[charset], meta[name=\"referrer\"]")
        .remove();
    let sheets = stylesheets(&doc, &base);
    clean::remove_junk(&doc);
    lazy(&doc);
    clean::media_links(&doc, &base);
    pixels(&doc, &base);
    for n in doc.select("marquee, blink").nodes() {
        clean::unwrap(n);
    }
    forms(&doc, &base, view);
    attributes(&doc, &base, view);
    for st in doc.select("style").nodes() {
        let text = st.text().to_string();
        st.set_text(css::rewrite(&text, &base));
    }

    let body = doc.select("body");
    let all = body.nodes().first().map(clean::chars).unwrap_or(0);
    let in_style: usize = doc.select("body style").nodes().iter().map(clean::chars).sum();
    let text_chars = all.saturating_sub(in_style);
    let info = format!(
        "text={text_chars} sheets={sheets} imgs={} links={}",
        doc.select("img").length(),
        doc.select("a[href]").length()
    );

    let head = doc.select("head");
    head.prepend_html("<meta charset=\"utf-8\">\n<meta name=\"referrer\" content=\"no-referrer\">\n");
    head.append_html(format!("\n<link rel=\"stylesheet\" href=\"{}\">\n", pages::PAGE_CSS_PATH));
    body.prepend_html(pages::page_bar(url));

    Quiet { html: doc.html().to_string(), text_chars, info }
}

/// Headings, as video cards title themselves.
const HEADINGS: &str = "h1, h2, h3, h4, h5, h6, [data-testid*=\"eadline\"]";

/// How far up from a heading to look for its card's image.
const CARD_DEPTH: usize = 8;

/// Video cards whose script plays them in place (BBC's video pages):
/// Next.js page data lists the videos (`contentType` "video", a title
/// and the player page's `href`); a heading with that title, not
/// already linked, gets a link to the player page, and its card's
/// image an `angel-play` overlay with a play badge.  Only player
/// pages that links go direct to ([`clean::is_direct`]) count, since
/// through Angel there would be no player.
fn play_links(doc: &Document, base: &Url) {
    let Some(data) = doc.select("script#__NEXT_DATA__").nodes().first().map(|n| n.text().to_string()) else {
        return;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&data) else {
        return;
    };
    let mut videos = Vec::new();
    find_videos(&json, &mut videos, 0);
    let videos: Vec<(String, Url)> = videos
        .into_iter()
        .filter_map(|(t, h)| Some((t, base.join(&h).ok().filter(clean::is_direct)?)))
        .collect();
    if videos.is_empty() {
        return;
    }
    for h in doc.select(HEADINGS).nodes() {
        // The innermost heading element only, not yet linked.
        if Selection::from(*h).select(HEADINGS).exists()
            || h.ancestors_it(None).any(|a| a.has_name("a"))
            || Selection::from(*h).select("a").exists()
        {
            continue;
        }
        let text = norm(&h.text());
        let Some((title, href)) = videos.iter().find(|(t, _)| *t == text) else {
            continue;
        };
        let href = pages::esc(href.as_str());
        h.set_html(format!("<a href=\"{href}\">{}</a>", h.inner_html()));
        if let Some(img) = card_image(h)
            && let Some(p) = img.parent()
        {
            p.add_class("angel-play-host");
            p.append_html(format!(
                "<a class=\"angel-play\" href=\"{href}\" aria-label=\"Play: {}\"></a>",
                pages::esc(title)
            ));
        }
    }
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// (title, href) of every video item in Next.js page data.
fn find_videos(v: &serde_json::Value, out: &mut Vec<(String, String)>, depth: usize) {
    if depth > 64 {
        return;
    }
    match v {
        serde_json::Value::Object(m) => {
            let video = m.get("metadata").and_then(|d| d.get("contentType")).and_then(|c| c.as_str()) == Some("video");
            if video
                && let (Some(t), Some(h)) = (m.get("title").and_then(|t| t.as_str()), m.get("href").and_then(|h| h.as_str()))
            {
                let t = norm(t);
                if !t.is_empty() && !out.iter().any(|(o, _)| *o == t) {
                    out.push((t, h.to_string()));
                }
            }
            for c in m.values() {
                find_videos(c, out, depth + 1);
            }
        }
        serde_json::Value::Array(a) => {
            for c in a {
                find_videos(c, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// The image of the card `h` heads: in the nearest ancestor with an
/// `<img>`, if that ancestor holds no other heading (else it is a
/// list of cards and this card has no image).  The image with a
/// srcset or alt text, as placeholders have neither; not one already
/// in a link.
fn card_image<'a>(h: &NodeRef<'a>) -> Option<NodeRef<'a>> {
    let card = h.ancestors_it(Some(CARD_DEPTH)).find(|a| Selection::from(*a).select("img").exists())?;
    let heads = Selection::from(card).select(HEADINGS);
    let inner = heads.nodes().iter().filter(|n| !Selection::from(**n).select(HEADINGS).exists()).count();
    if inner != 1 {
        return None;
    }
    let imgs = Selection::from(card).select("img");
    let imgs = imgs.nodes();
    let img = imgs
        .iter()
        .find(|i| i.has_attr("srcset") || i.attr("alt").is_some_and(|a| !a.trim().is_empty()))
        .or(imgs.first())?;
    (!img.ancestors_it(None).any(|a| a.has_name("a"))).then_some(*img)
}

fn is_http(u: &Url) -> bool {
    u.scheme() == "http" || u.scheme() == "https"
}

/// A browser with script on (any browser showing Angel's page) skips
/// `<noscript>`, but without the page's scripts its content is what
/// should show: image copies and stylesheets.  Other noscript content
/// ("please turn on JavaScript", tracking pixels in frames) goes.
fn noscript(doc: &Document) {
    const WANT: &[&str] = &["img", "picture", "link", "style"];
    for n in doc.select("noscript").nodes() {
        if n.parent().is_none() {
            continue;
        }
        // Next to a lazy image it is a second copy of that image.
        let beside_img = n
            .prev_element_sibling()
            .is_some_and(|s| (s.has_name("img") || s.has_name("picture")) && clean::real_src_of(&s).is_some());
        let has_el = n.descendants_it().any(|d| d.is_element());
        let text = if has_el { String::new() } else { n.text().to_string() };
        let wanted = if has_el {
            n.descendants_it().any(|d| WANT.iter().any(|t| d.has_name(t)))
        } else {
            let low = text.to_ascii_lowercase();
            WANT.iter().any(|t| low.contains(&format!("<{t}")))
        };
        if beside_img || !wanted {
            n.remove_from_parent();
        } else if has_el {
            clean::unwrap(n);
        } else {
            n.replace_with_html(text);
        }
    }
}

/// Keep `<link rel=stylesheet>`, through `/css/`; drop every other
/// `<link>` (preloads, icons, manifests).  Two script-finished
/// patterns are finished here: `rel=preload as=style` whose onload
/// makes it a stylesheet, and `media=print` whose onload makes it
/// `all`.  The returned count is for the log.
fn stylesheets(doc: &Document, base: &Url) -> usize {
    let mut kept = 0;
    for n in doc.select("link").nodes() {
        let rel = n.attr_or("rel", "").to_ascii_lowercase();
        let rels: Vec<&str> = rel.split_whitespace().collect();
        let onload = n.attr_or("onload", "").to_ascii_lowercase();
        let preload_css = rels.contains(&"preload")
            && n.attr_or("as", "").eq_ignore_ascii_case("style")
            && onload.contains("stylesheet");
        if !rels.contains(&"stylesheet") && !preload_css {
            n.remove_from_parent();
            continue;
        }
        if preload_css {
            n.set_attr("rel", "stylesheet");
            n.remove_attr("as");
        }
        if onload.contains("media") {
            n.remove_attr("media");
        }
        match n.attr("href").and_then(|h| base.join(h.trim()).ok()).filter(is_http) {
            Some(u) if !tracker::is_tracker(&u) => {
                n.set_attr("href", &rewrite::css_url(&u));
                // The sheet is rewritten, so its hash no longer holds.
                n.remove_attrs(&["integrity", "crossorigin"]);
                kept += 1;
            }
            _ => n.remove_from_parent(),
        }
    }
    kept
}

/// Finish what lazy loaders would: a real `src`/`srcset` from the
/// `data-` copies, and the "loaded" classes their CSS waits for
/// (lazysizes shows `.lazyload` at opacity 0 until it becomes
/// `.lazyloaded`).  Lazy backgrounds (`data-bg`) become inline style.
fn lazy(doc: &Document) {
    for img in doc.select("img").nodes() {
        if img.attr("src").as_deref().is_none_or(clean::is_placeholder)
            && let Some(f) = clean::LAZY_SRC.iter().find_map(|a| img.attr(a))
        {
            img.set_attr("src", &f);
        }
        if !img.has_attr("srcset")
            && let Some(s) = ["data-srcset", "data-lazy-srcset"].iter().find_map(|a| img.attr(a))
        {
            img.set_attr("srcset", &s);
        }
    }
    for s in doc.select("source[data-srcset]").nodes() {
        if !s.has_attr("srcset") {
            s.set_attr("srcset", &s.attr_or("data-srcset", ""));
        }
    }
    for n in doc.select(".lazyload, .lazyloading").nodes() {
        n.remove_class("lazyload");
        n.remove_class("lazyloading");
        n.add_class("lazyloaded");
    }
    for n in doc.select("[data-bg], [data-background-image]").nodes() {
        let Some(bg) = n.attr("data-bg").or_else(|| n.attr("data-background-image")) else { continue };
        let style = n.attr_or("style", "").to_string();
        if !style.to_ascii_lowercase().contains("background") {
            let sep = if style.trim().is_empty() || style.trim_end().ends_with(';') { "" } else { ";" };
            n.set_attr("style", &format!("{style}{sep}background-image:url(\"{}\")", bg.replace('"', "%22")));
        }
    }
}

/// Images from trackers or reporting the page to a third party, and
/// declared 1-2 px pixels.
fn pixels(doc: &Document, base: &Url) {
    for img in doc.select("img").nodes() {
        let src = img.attr_or("src", "");
        let bad = base.join(src.trim()).is_ok_and(|mut u| {
            tracker::strip_params(&mut u);
            tracker::is_tracker(&u) || tracker::reports_page(base, &u)
        });
        let (w, h) = (clean::attr_px(img, "width"), clean::attr_px(img, "height"));
        let pixel = matches!((w, h), (Some(w), Some(h)) if w <= 2 && h <= 2);
        if bad || pixel {
            img.remove_from_parent();
        }
    }
}

/// GET forms (search boxes) submit through Angel like a link, and so
/// do simple POST forms ([`simple_post`]); other POST forms go to
/// `NO_POST`, which says Angel does not send them.
fn forms(doc: &Document, base: &Url, view: &str) {
    for f in doc.select("form").nodes() {
        if f.attr_or("method", "get").trim().eq_ignore_ascii_case("post") && !simple_post(doc, f) {
            f.set_attr("action", NO_POST);
            continue;
        }
        let action = f.attr_or("action", "").trim().to_string();
        let to = if action.is_empty() {
            Some(rewrite::view_url(view, base))
        } else {
            // Through the proxy, a form goes to its own address.
            rewrite::link(base, &action, view).filter(|t| t.starts_with('/') || view == rewrite::DIRECT)
        };
        f.set_attr("action", to.as_deref().unwrap_or(NO_POST));
    }
}

/// A POST form Angel sends on: form-encoded, and with no password or
/// file field (its own, or one outside it that names it with `form=`).
/// Logins and uploads would run as the whole household, with one jar.
fn simple_post(doc: &Document, f: &NodeRef) -> bool {
    let enctype = f.attr_or("enctype", "").trim().to_ascii_lowercase();
    if !enctype.is_empty() && enctype != crate::fetch::FORM {
        return false;
    }
    let id = f.attr_or("id", "").to_string();
    let field = |n: &NodeRef| {
        let t = n.attr_or("type", "").trim().to_ascii_lowercase();
        t == "password" || t == "file"
    };
    let inside = Selection::from(*f).select("input").nodes().iter().any(field);
    let outside = !id.is_empty() && doc.select("input[form]").nodes().iter().any(|n| &*n.attr_or("form", "") == id.as_str() && field(n));
    !inside && !outside
}

/// Attributes that only matter to script, or that fetch or send
/// something past Angel (`ping` is click tracking).
const DROP_ATTRS: &[&str] = &[
    "ping", "formaction", "formmethod", "nonce", "integrity", "srcdoc", "manifest", "lowsrc",
    "dynsrc", "longdesc", "codebase", "archive", "classid",
];

/// Rewrite or drop every attribute that names a URL, and drop event
/// handlers.  `<link>` and `<form>` were done already.
fn attributes(doc: &Document, base: &Url, view: &str) {
    for n in doc.select("*").nodes() {
        let tag = n.node_name().map(|t| t.to_ascii_lowercase()).unwrap_or_default();
        for a in n.attrs() {
            let name = a.name.local.to_string();
            let value = a.value.to_string();
            let lname = name.to_ascii_lowercase();
            if lname.starts_with("on") || DROP_ATTRS.contains(&lname.as_str()) {
                n.remove_attr(&name);
                continue;
            }
            let new = match (lname.as_str(), tag.as_str()) {
                ("href", "link") => continue,
                ("href", "a" | "area") => rewrite::link(base, &value, view),
                ("href", "image" | "feimage") => image(base, &value),
                // Other `href`s (SVG `<use>`) may point into the page.
                ("href", _) => value.trim_start().starts_with('#').then(|| value.clone()),
                ("src", "img" | "input" | "source") => image(base, &value),
                ("src", _) => None,
                ("srcset", _) => Some(rewrite::srcset(base, &value)),
                ("poster" | "background", _) => image(base, &value),
                ("style", _) => Some(css::rewrite(&value, base)),
                _ => continue,
            };
            match new {
                Some(v) if v != value => n.set_attr(&name, &v),
                Some(_) => {}
                None => n.remove_attr(&name),
            }
        }
    }
}

fn image(base: &Url, v: &str) -> Option<String> {
    rewrite::page_image(base, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(html: &str) -> Quiet {
        quiet(html, &Url::parse("https://www.example.com/news/story").unwrap(), "page")
    }

    fn body(q: &Quiet) -> String {
        let doc = Document::from(q.html.as_str());
        doc.select("#angel-bar").remove();
        doc.select("body").inner_html().to_string().trim().to_string()
    }

    #[test]
    fn keeps_the_look() {
        let q = run("<!DOCTYPE html><html class=\"no-js\"><head><title>T</title>\
                     <link rel=\"stylesheet\" href=\"/s.css\" integrity=\"sha384-x\" crossorigin>\
                     <style>.hero{background:url(hero.jpg)}</style></head>\
                     <body class=\"story\"><div class=\"col\" style=\"background:url('/b.png')\">\
                     <p>Text</p></div></body></html>");
        assert!(q.html.starts_with("<!DOCTYPE html>"), "{}", q.html);
        assert!(q.html.contains("<html class=\"no-js\">"));
        assert!(q.html.contains("<link rel=\"stylesheet\" href=\"/css/https://www.example.com/s.css\">"), "{}", q.html);
        assert!(q.html.contains(".hero{background:url(\"/page-img/https://www.example.com/news/hero.jpg\")}"));
        assert!(q.html.contains(&format!("<link rel=\"stylesheet\" href=\"{}\">", pages::PAGE_CSS_PATH)));
        assert!(q.html.contains("<body class=\"story\"><div id=\"angel-bar\">"), "{}", q.html);
        assert!(q.html.contains(pages::BAR_SLOT));
        assert_eq!(
            body(&q),
            "<div class=\"col\" style=\"background:url(&quot;/page-img/https://www.example.com/b.png&quot;)\"><p>Text</p></div>"
        );
    }

    #[test]
    fn no_script() {
        let q = run("<head><script src=\"/a.js\"></script><meta http-equiv=\"refresh\" content=\"30\">\
                     <link rel=\"preload\" href=\"/f.woff2\" as=\"font\"><link rel=\"icon\" href=\"/i.ico\">\
                     <base href=\"https://cdn.example.net/\"></head>\
                     <body onload=\"x()\"><a href=\"a\" onclick=\"y()\" ping=\"/p\">a</a>\
                     <a href=\"javascript:z()\">j</a><svg><script>s()</script><use href=\"#i\"></use>\
                     <use href=\"/sprite.svg#i\"></use></svg><button formaction=\"/add\">b</button></body>");
        assert!(!q.html.contains("script"), "{}", q.html);
        assert!(!q.html.contains("refresh") && !q.html.contains("preload") && !q.html.contains("icon"));
        assert!(!q.html.contains("onload") && !q.html.contains("onclick") && !q.html.contains("ping"));
        assert!(!q.html.contains("formaction"));
        // Relative to the <base>, which is gone.
        assert!(q.html.contains("<a href=\"/page/https://cdn.example.net/a\">a</a><a>j</a>"), "{}", q.html);
        assert!(q.html.contains("<use href=\"#i\"></use><use></use>"));
        assert!(!q.html.contains("<base"));
    }

    #[test]
    fn script_finished_css() {
        let q = run("<head><link rel=\"preload\" as=\"style\" href=\"/a.css\" onload=\"this.rel='stylesheet'\">\
                     <link rel=\"stylesheet\" href=\"/b.css\" media=\"print\" onload=\"this.media='all'\">\
                     <link rel=\"stylesheet\" href=\"/c.css\" media=\"screen\">\
                     <link rel=\"stylesheet\" href=\"https://www.googletagmanager.com/x.css\"></head><body></body>");
        assert!(q.html.contains("<link rel=\"stylesheet\" href=\"/css/https://www.example.com/a.css\">"), "{}", q.html);
        assert!(q.html.contains("<link rel=\"stylesheet\" href=\"/css/https://www.example.com/b.css\">"));
        assert!(q.html.contains("<link rel=\"stylesheet\" href=\"/css/https://www.example.com/c.css\" media=\"screen\">"));
        assert!(!q.html.contains("googletagmanager"));
        assert!(q.info.contains("sheets=3"), "{}", q.info);
    }

    #[test]
    fn images() {
        let q = run("<body><img class=\"lazyload\" src=\"data:image/gif;base64,R0l\" data-src=\"/a.jpg\" \
                     data-srcset=\"/a.jpg 1x, /a2.jpg 2x\">\
                     <picture><source data-srcset=\"/p.webp\"><img src=\"/p.jpg\"></picture>\
                     <img src=\"https://pixel.wp.com/g.gif\"><img src=\"/t.gif\" width=\"1\" height=\"1\">\
                     <img src=\"data:image/png;base64,iVBO\" alt=\"inline\">\
                     <noscript><img src=\"/n.jpg\"></noscript><noscript>Turn on JavaScript</noscript>\
                     <div data-bg=\"/bg.jpg\">x</div></body>");
        assert_eq!(
            body(&q),
            "<img class=\"lazyloaded\" src=\"/page-img/https://www.example.com/a.jpg\" data-src=\"/a.jpg\" \
             data-srcset=\"/a.jpg 1x, /a2.jpg 2x\" srcset=\"/page-img/https://www.example.com/a.jpg 1x, \
             /page-img/https://www.example.com/a2.jpg 2x\">\
             <picture><source data-srcset=\"/p.webp\" srcset=\"/page-img/https://www.example.com/p.webp\">\
             <img src=\"/page-img/https://www.example.com/p.jpg\"></picture>\
             <img src=\"data:image/png;base64,iVBO\" alt=\"inline\">\
             <img src=\"/page-img/https://www.example.com/n.jpg\">\
             <div data-bg=\"/bg.jpg\" style=\"background-image:url(&quot;/page-img/https://www.example.com/bg.jpg&quot;)\">x</div>"
        );
    }

    #[test]
    fn noise() {
        let q = run("<body><div class=\"ad-slot\">AD</div><div id=\"onetrust-banner-sdk\">cookies?</div>\
                     <marquee>Breaking</marquee><dialog open>Subscribe!</dialog>\
                     <video autoplay muted src=\"/v.mp4\" poster=\"/v.jpg\"></video>\
                     <iframe src=\"https://www.youtube.com/embed/abc\" title=\"Clip\"></iframe>\
                     <iframe src=\"https://securepubads.g.doubleclick.net/x\"></iframe>\
                     <p>Story text that is the main part of the page, long enough to matter.</p></body>");
        let b = body(&q);
        assert!(!b.contains("AD<") && !b.contains("cookies?") && !b.contains("Subscribe"), "{b}");
        assert!(!b.contains("marquee") && b.contains("Breaking"));
        assert!(!b.contains("<video") && !b.contains("<iframe") && !b.contains("doubleclick"));
        assert!(b.contains("<a href=\"/page/https://www.example.com/v.mp4\""), "{b}");
        assert!(b.contains("<img src=\"/page-img/https://www.example.com/v.jpg\""));
        assert!(b.contains("<a href=\"https://www.youtube.com/watch?v=abc\" data-angel-media=\"\">Video: Clip</a>"));
    }

    #[test]
    fn form_actions() {
        let q = run("<body><form action=\"/search\"><input name=\"q\"></form>\
                     <form><input name=\"x\"></form>\
                     <form action=\"javascript:go()\"></form></body>");
        let b = body(&q);
        assert!(b.contains("<form action=\"/page/https://www.example.com/search\">"), "{b}");
        assert!(b.contains("<form action=\"/page/https://www.example.com/news/story\">"));
        assert!(b.contains(&format!("<form action=\"{NO_POST}\"></form>")));
    }

    #[test]
    fn post_forms() {
        let q = run("<body><form id=\"a\" method=\"post\" action=\"/translate\"><textarea name=\"text\"></textarea></form>\
                     <form id=\"b\" method=\"POST\" action=\"/add\"><input name=\"entry\"></form>\
                     <form id=\"c\" method=\"post\" enctype=\"application/x-www-form-urlencoded\"><input name=\"x\"></form>\
                     <form id=\"d\" method=\"post\" action=\"/login\"><input name=\"u\"><input type=\"Password\" name=\"p\"></form>\
                     <form id=\"e\" method=\"post\" action=\"/up\"><input type=\"file\" name=\"f\"></form>\
                     <form id=\"f\" method=\"post\" action=\"/up\" enctype=\"multipart/form-data\"><input name=\"f\"></form>\
                     <form id=\"g\" method=\"post\" action=\"/x\"><input name=\"u\"></form>\
                     <input form=\"g\" type=\"password\" name=\"p\"></body>");
        let b = body(&q);
        let action = |id: &str| {
            let at = b.find(&format!("id=\"{id}\"")).unwrap();
            let tag = &b[b[..at].rfind('<').unwrap()..at + b[at..].find('>').unwrap()];
            tag.split("action=\"").nth(1).unwrap().split('"').next().unwrap().to_string()
        };
        assert_eq!(action("a"), "/page/https://www.example.com/translate", "{b}");
        // A site's form cannot reach Angel's own /add.
        assert_eq!(action("b"), "/page/https://www.example.com/add");
        assert_eq!(action("c"), "/page/https://www.example.com/news/story");
        for id in ["d", "e", "f", "g"] {
            assert_eq!(action(id), NO_POST, "{id}");
        }
    }

    #[test]
    fn text_count() {
        let q = run("<body><style>p{color:red;margin:0 auto;padding:1em 2em 3em}</style><p>Hello world</p></body>");
        assert_eq!(q.text_chars, "Helloworld".len());
    }

    fn bbc(html: &str) -> String {
        let data = r#"{"props":{"page":{"sections":[{"content":[
            {"title":"Meet  the architect","href":"/reel/video/p0aa/watch","metadata":{"contentType":"video"}},
            {"title":"Second clip","href":"/reel/video/p0bb/watch","metadata":{"contentType":"video"}},
            {"title":"An article","href":"/culture/article/x","metadata":{"contentType":"article"}},
            {"title":"Elsewhere","href":"https://other.org/reel/video/p0cc","metadata":{"contentType":"video"}}
        ]}]}}}"#;
        let page = format!("<body>{html}<script id=\"__NEXT_DATA__\" type=\"application/json\">{data}</script></body>");
        body(&quiet(&page, &Url::parse("https://www.bbc.com/arts/x").unwrap(), "page"))
    }

    #[test]
    fn play_links() {
        let play = |id: &str, t: &str| {
            format!("<a class=\"angel-play\" href=\"https://www.bbc.com/reel/video/{id}/watch\" aria-label=\"Play: {t}\"></a>")
        };
        // A card: the heading links to the player, and so does the image.
        assert_eq!(
            bbc("<div class=\"card\"><div class=\"m\"><img src=\"g.png\"><img alt=\"x\" src=\"https://ichef.bbci.co.uk/a.jpg\"></div>\
                 <h3>Meet the\n architect</h3></div>"),
            format!("<div class=\"card\"><div class=\"m angel-play-host\"><img src=\"/page-img/https://www.bbc.com/arts/g.png\">\
                     <img alt=\"x\" src=\"/page-img/https://ichef.bbci.co.uk/a.jpg\">{}</div>\
                     <h3><a href=\"https://www.bbc.com/reel/video/p0aa/watch\">Meet the\n architect</a></h3></div>",
                    play("p0aa", "Meet the architect"))
        );
        // No image of its own (the nearest one belongs to a list of
        // cards): the heading only.
        assert_eq!(
            bbc("<ul><li><img alt=\"y\" src=\"/a.jpg\"><h3>Other</h3></li><li><h3>Second clip</h3></li></ul>"),
            "<ul><li><img alt=\"y\" src=\"/page-img/https://www.bbc.com/a.jpg\"><h3>Other</h3></li>\
             <li><h3><a href=\"https://www.bbc.com/reel/video/p0bb/watch\">Second clip</a></h3></li></ul>"
        );
        // Already linked, not a video, or not a player page that links
        // go direct to: left alone.
        for html in [
            "<a href=\"/reel/video/p0aa/watch\"><img alt=\"x\" src=\"/a.jpg\"><h3>Meet the architect</h3></a>",
            "<div><img alt=\"x\" src=\"/a.jpg\"><h3>An article</h3></div>",
            "<div><img alt=\"x\" src=\"/a.jpg\"><h3>Elsewhere</h3></div>",
        ] {
            assert!(!bbc(html).contains("angel-play"), "{html}");
        }
        assert!(!bbc("<div><h3>Elsewhere</h3></div>").contains("<a"));
    }
}
