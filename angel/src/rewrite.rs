//! URL rewriting: every link goes back through Angel (`/read/`, or
//! the view the page was asked for), every image through `/img/`, and
//! in the page view stylesheets and fonts through `/css/` and
//! `/font/`.
//!
//! Rewritten URLs are root-relative (`/read/https://...`) so they
//! work whatever host name the client used to reach us.  In proxy
//! mode ([`DIRECT`]) links stay the original addresses, since the
//! browser comes back through Angel by itself, while images and
//! stylesheets stay root-relative: the proxy answers those paths on
//! every site it shows.

use url::Url;

use crate::{clean, tracker};

/// Rewrite an `<a href>` found in a page whose URL is `base`, to
/// `/<view>/<url>` (`view` is a path word: read, reader, page).
/// Returns None to drop the attribute (javascript: and friends).
pub fn link(base: &Url, href: &str, view: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() {
        return None;
    }
    if href.starts_with('#') {
        return Some(href.to_string());
    }
    let lower = href.get(..7).unwrap_or(href).to_ascii_lowercase();
    if lower.starts_with("mailto:") || lower.starts_with("tel:") {
        return Some(href.to_string());
    }

    let mut abs = base.join(href).ok()?;
    if abs.scheme() != "http" && abs.scheme() != "https" {
        return None;
    }
    tracker::strip_params(&mut abs);

    // A link to a spot on this same page stays a bare fragment.
    if let Some(frag) = abs.fragment() {
        let mut a = abs.clone();
        a.set_fragment(None);
        let mut b = base.clone();
        b.set_fragment(None);
        if a == b {
            return Some(format!("#{frag}"));
        }
    }
    // Players and apps are useless through the reader; go direct.
    if clean::is_direct(&abs) {
        return Some(abs.to_string());
    }
    Some(view_url(view, &abs))
}

/// The links word of a page shown through the proxy: links are left
/// as the original addresses.
pub const DIRECT: &str = "direct";

/// Where a link to `u` goes from a page whose links word is `view`:
/// `/<view>/<url>`, or for [`DIRECT`] the URL itself.
pub fn view_url(view: &str, u: &Url) -> String {
    if view == DIRECT { u.to_string() } else { mode_url(view, u) }
}

/// Rewrite an `<img src>`.  Placeholders (data: URIs) are dropped,
/// and so are trackers ([`fetchable`]).
pub fn image(base: &Url, src: &str) -> Option<String> {
    fetchable(base, src).map(|u| image_url(&u))
}

/// `src` (in a page at `base`) as an image, stylesheet or font Angel
/// may fetch: http(s), without tracking parameters (Wikimedia's
/// thumbnails carry `utm_source=en.wikipedia.org`), not a tracker,
/// and not telling a third party about the page.
pub fn fetchable(base: &Url, src: &str) -> Option<Url> {
    let mut abs = base.join(src.trim()).ok()?;
    if abs.scheme() != "http" && abs.scheme() != "https" {
        return None;
    }
    tracker::strip_params(&mut abs);
    (!tracker::is_tracker(&abs) && !tracker::reports_page(base, &abs)).then_some(abs)
}

/// An image URL in the page view, through `/page-img/`.  data: URIs
/// are kept: the page's own inline icons.
pub fn page_image(base: &Url, src: &str) -> Option<String> {
    if src.trim().get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:")) {
        return Some(src.to_string());
    }
    fetchable(base, src).map(|u| page_image_url(&u))
}

/// Rewrite a page view `srcset`, each candidate's URL through
/// `/page-img/` with its descriptor kept.  data: candidates stay; others that cannot be
/// fetched are left out.
pub fn srcset(base: &Url, value: &str) -> String {
    let mut out = Vec::new();
    for c in clean::split_srcset(value) {
        let (u, desc) = c.split_once(char::is_whitespace).unwrap_or((&c, ""));
        if let Some(u) = page_image(base, u) {
            out.push(if desc.trim().is_empty() { u } else { format!("{u} {}", desc.trim()) });
        }
    }
    out.join(", ")
}

/// `/img/<url>`, `/css/<url>`, `/font/<url>` for an absolute URL.
pub fn image_url(u: &Url) -> String {
    format!("/img/{}", u.as_str())
}

/// `/page-img/<url>`: an image in the page view, where small images
/// (icons) are part of the look and are kept.
pub fn page_image_url(u: &Url) -> String {
    format!("/page-img/{}", u.as_str())
}

pub fn css_url(u: &Url) -> String {
    format!("/css/{}", u.as_str())
}

pub fn font_url(u: &Url) -> String {
    format!("/font/{}", u.as_str())
}

/// `/read/<url>` for an absolute URL.
pub fn read_url(u: &Url) -> String {
    format!("/read/{}", u.as_str())
}

/// `/<word>/<url>`: a view or rendering (`/page/`, `/reader/`,
/// `/article/`, `/headlines/`).
pub fn mode_url(mode: &str, u: &Url) -> String {
    format!("/{mode}/{}", u.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://www.example.com/news/story?id=7").unwrap()
    }

    fn link1(b: &Url, href: &str) -> Option<String> {
        link(b, href, "read")
    }

    #[test]
    fn links() {
        let b = base();
        assert_eq!(link1(&b, "/a/b").unwrap(), "/read/https://www.example.com/a/b");
        assert_eq!(link1(&b, "c?x=1&y=2").unwrap(), "/read/https://www.example.com/news/c?x=1&y=2");
        assert_eq!(link1(&b, "//other.org/x").unwrap(), "/read/https://other.org/x");
        assert_eq!(link1(&b, "http://other.org/x#s").unwrap(), "/read/http://other.org/x#s");
        assert_eq!(link1(&b, "#top").unwrap(), "#top");
        assert_eq!(link1(&b, "https://www.example.com/news/story?id=7#p3").unwrap(), "#p3");
        assert_eq!(link1(&b, "mailto:a@b.c").unwrap(), "mailto:a@b.c");
        assert_eq!(link1(&b, "javascript:void(0)"), None);
        assert_eq!(link1(&b, "ftp://x.org/"), None);
        assert_eq!(link1(&b, "https://www.youtube.com/watch?v=x").unwrap(), "https://www.youtube.com/watch?v=x");
        assert_eq!(link1(&b, ""), None);
        assert_eq!(link(&b, "/a", "page").unwrap(), "/page/https://www.example.com/a");
        assert_eq!(link1(&b, "/a?id=1&utm_source=x&fbclid=y").unwrap(), "/read/https://www.example.com/a?id=1");
        assert_eq!(link1(&b, "https://youtu.be/abc?si=x").unwrap(), "https://youtu.be/abc");
        // Player pages go direct; the rest of the site does not.
        assert_eq!(link1(&b, "https://www.bbc.com/reel/video/p0x/watch").unwrap(), "https://www.bbc.com/reel/video/p0x/watch");
        assert_eq!(link1(&b, "https://www.bbc.com/reel/article/x").unwrap(), "/read/https://www.bbc.com/reel/article/x");
        assert_eq!(link1(&b, "https://www.notbbc.com/reel/video/x").unwrap(), "/read/https://www.notbbc.com/reel/video/x");
        // Through the proxy, links stay the original addresses.
        assert_eq!(link(&b, "/a?utm_source=x", DIRECT).unwrap(), "https://www.example.com/a");
        assert_eq!(link(&b, "#top", DIRECT).unwrap(), "#top");
    }

    #[test]
    fn images() {
        let b = base();
        assert_eq!(image(&b, "/i/a.jpg").unwrap(), "/img/https://www.example.com/i/a.jpg");
        assert_eq!(image(&b, "data:image/gif;base64,R0lGOD"), None);
        assert_eq!(image(&b, "https://www.facebook.com/tr?id=1&ev=PageView"), None);
        assert_eq!(image(&b, "https://px.example.net/p.gif?u=https%3A%2F%2Fwww.example.com%2Fnews"), None);
        assert_eq!(page_image(&b, "https://px.example.net/p.gif?site=example.com"), None);
        assert_eq!(
            image(&b, "https://thumb.cdn.net/a.png?utm_source=www.example.com&utm_campaign=parser").unwrap(),
            "/img/https://thumb.cdn.net/a.png"
        );
    }

    #[test]
    fn srcsets() {
        let b = base();
        assert_eq!(
            srcset(&b, "a.jpg 320w, /b.jpg 2x,data:image/gif;base64,R0l 1x, javascript:x 3x"),
            "/page-img/https://www.example.com/news/a.jpg 320w, /page-img/https://www.example.com/b.jpg 2x, \
             data:image/gif;base64,R0l 1x"
        );
        assert_eq!(srcset(&b, "c.jpg"), "/page-img/https://www.example.com/news/c.jpg");
    }
}
