//! Rewrite the URLs in CSS for the page view, so stylesheets, fonts
//! and background images all come through Angel: `@import` to
//! `/css/`, `url()` inside `@font-face` to `/font/`, every other
//! `url()` to `/page-img/` (which filters animations as for `<img>`).
//!
//! A small scanner, not a parser: it knows comments, strings, blocks
//! and `url(...)`, which is all the rewriting needs.  Anything it
//! cannot make into an http(s) URL becomes `about:invalid`, which
//! loads nothing.

use url::Url;

use crate::rewrite;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Sheet,
    Font,
    Image,
}

/// What a `url()` (or `@import` string) is replaced with: a quoted
/// Angel URL, or the original text for in-document and data: refs.
fn target(base: &Url, raw: &str, kind: Kind) -> Option<String> {
    let un = unescape(raw);
    let s = un.trim();
    let low = s.get(..5).unwrap_or(s).to_ascii_lowercase();
    // `url(#clip)` points into the document; data: loads nothing.
    if s.is_empty() || s.starts_with('#') || low.starts_with("data:") {
        return None;
    }
    let to = rewrite::fetchable(base, s)
        .map(|u| match kind {
            Kind::Sheet => rewrite::css_url(&u),
            Kind::Font => rewrite::font_url(&u),
            Kind::Image => rewrite::page_image_url(&u),
        })
        .unwrap_or_else(|| "about:invalid".to_string());
    Some(quote(&to))
}

/// CSS escapes: `\` and 1-6 hex digits (and one optional space) is
/// that code point, `\` before a newline is nothing, `\` before
/// anything else is that character.
fn unescape(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut o = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            o.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && it.peek().is_some_and(|h| h.is_ascii_hexdigit()) {
            hex.push(it.next().unwrap_or('0'));
        }
        if !hex.is_empty() {
            let cp = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32).filter(|&c| c != '\0');
            o.push(cp.unwrap_or('\u{fffd}'));
            if it.peek().is_some_and(|w| w.is_ascii_whitespace()) {
                it.next();
            }
            continue;
        }
        match it.next() {
            Some('\n') | None => {}
            Some(x) => o.push(x),
        }
    }
    o
}

fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' | '\r' => o.push_str("\\a "),
            _ => o.push(c),
        }
    }
    o.push('"');
    o
}

/// End of the string starting at the quote `b[i]`: the index after
/// its closing quote (or the end of the text).
fn string_end(b: &[u8], i: usize) -> usize {
    let q = b[i];
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            c if c == q => return j + 1,
            b'\n' => return j,
            _ => j += 1,
        }
    }
    b.len()
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c >= 0x80
}

/// Rewrite a stylesheet (a `<style>` element or a fetched sheet)
/// whose URLs are relative to `base`.
pub fn rewrite(css: &str, base: &Url) -> String {
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len() + css.len() / 8);
    let mut last = 0;
    let mut i = 0;
    // One entry per open block: is it (inside) an @font-face?
    let mut blocks: Vec<bool> = Vec::new();
    let mut font_next = false;
    let mut import = false;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = css[i + 2..].find("*/").map_or(b.len(), |e| i + 2 + e + 2);
            }
            b'"' | b'\'' => {
                let end = string_end(b, i);
                // `@import "x.css"`: the string is the URL.
                if import && end > i + 1 {
                    let inner = &css[i + 1..end.saturating_sub(1).max(i + 1)];
                    if let Some(to) = target(base, inner, Kind::Sheet) {
                        out.push_str(&css[last..i]);
                        out.push_str(&to);
                        last = end;
                    }
                    import = false;
                }
                i = end;
            }
            b'@' => {
                let mut j = i + 1;
                while j < b.len() && is_ident(b[j]) {
                    j += 1;
                }
                match css[i + 1..j].to_ascii_lowercase().as_str() {
                    "import" => import = true,
                    "font-face" => font_next = true,
                    _ => {}
                }
                i = j;
            }
            b'{' => {
                blocks.push(font_next || blocks.last().copied().unwrap_or(false));
                font_next = false;
                import = false;
                i += 1;
            }
            b'}' => {
                blocks.pop();
                i += 1;
            }
            b';' => {
                import = false;
                font_next = false;
                i += 1;
            }
            b'u' | b'U'
                if b.len() >= i + 4
                    && b[i..i + 4].eq_ignore_ascii_case(b"url(")
                    && (i == 0 || !is_ident(b[i - 1])) =>
            {
                let mut j = i + 4;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                let (inner, mut end) = if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                    let e = string_end(b, j);
                    (&css[j + 1..e.saturating_sub(1).max(j + 1)], e)
                } else {
                    let e = css[j..].find(')').map_or(b.len(), |e| j + e);
                    (&css[j..e], e)
                };
                while end < b.len() && b[end] != b')' {
                    end += 1;
                }
                end = (end + 1).min(b.len());
                let kind = if import {
                    Kind::Sheet
                } else if blocks.last().copied().unwrap_or(false) {
                    Kind::Font
                } else {
                    Kind::Image
                };
                if let Some(to) = target(base, inner, kind) {
                    out.push_str(&css[last..i]);
                    out.push_str("url(");
                    out.push_str(&to);
                    out.push(')');
                    last = end;
                }
                import = false;
                i = end;
            }
            _ => i += 1,
        }
    }
    out.push_str(&css[last..]);
    // The result goes back inside a <style> element, where "</" could
    // end it early; in CSS "\/" is the same "/".
    out.replace("</", "<\\/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://www.example.com/css/site.css").unwrap()
    }

    #[test]
    fn urls() {
        let b = base();
        assert_eq!(
            rewrite("a{background:url(i/bg.png) no-repeat}", &b),
            "a{background:url(\"/page-img/https://www.example.com/css/i/bg.png\") no-repeat}"
        );
        assert_eq!(
            rewrite("a{background-image:URL( '/x.gif' )}", &b),
            "a{background-image:url(\"/page-img/https://www.example.com/x.gif\")}"
        );
        // Fonts by context, imports both ways.
        assert_eq!(
            rewrite("@font-face{font-family:F;src:url(f.woff2) format(\"woff2\"),local(F)}", &b),
            "@font-face{font-family:F;src:url(\"/font/https://www.example.com/css/f.woff2\") format(\"woff2\"),local(F)}"
        );
        assert_eq!(
            rewrite("@import \"more.css\" screen;@import url(//cdn.example.net/a.css);p{}", &b),
            "@import \"/css/https://www.example.com/css/more.css\" screen;\
             @import url(\"/css/https://cdn.example.net/a.css\");p{}"
        );
        // A font face inside @media; the rule after it is not a font.
        assert_eq!(
            rewrite("@media screen{@font-face{src:url(a.woff)}p{background:url(b.png)}}", &b),
            "@media screen{@font-face{src:url(\"/font/https://www.example.com/css/a.woff\")}\
             p{background:url(\"/page-img/https://www.example.com/css/b.png\")}}"
        );
    }

    #[test]
    fn left_alone() {
        let b = base();
        for css in [
            "p{mask:url(#m)}",
            "p{background:url(data:image/png;base64,iVBO)}",
            "/* url(x.png) */p{}",
            "p::before{content:\"url(x.png)\"}",
            "p{background:myurl(x)}",
            "",
        ] {
            assert_eq!(rewrite(css, &b), css);
        }
    }

    #[test]
    fn hostile() {
        let b = base();
        assert_eq!(rewrite("p{background:url(javascript:alert(1))}", &b), "p{background:url(\"about:invalid\"))}");
        assert_eq!(rewrite("p{background:url(\"a\\\"b.png\")}", &b), "p{background:url(\"/page-img/https://www.example.com/css/a%22b.png\")}");
        assert_eq!(rewrite("p{background:url(\\6a avascript:x)}", &b), "p{background:url(\"about:invalid\")}");
        assert!(!rewrite("p{content:\"</style><script>\"}", &b).contains("</"));
        assert_eq!(rewrite("p{background:url(https://www.facebook.com/tr?id=1)}", &b), "p{background:url(\"about:invalid\")}");
        // Unclosed things end at the end of the text.
        assert_eq!(rewrite("p{background:url(x.png", &b), "p{background:url(\"/page-img/https://www.example.com/css/x.png\")");
        assert_eq!(rewrite("/* open", &b), "/* open");
    }
}
