//! Sanitize extracted article HTML with ammonia, rewriting links and
//! images on the way through.

use std::borrow::Cow;

use url::Url;

use crate::rewrite;

/// `view` is the path word links go back through (see
/// `rewrite::link`).
pub fn clean(html: &str, base: &Url, view: &str) -> String {
    let base = base.clone();
    let view = view.to_string();
    let mut b = ammonia::Builder::default();
    b.add_tags(&["figure", "figcaption", "picture", "section", "article", "time"])
        .add_tag_attributes("img", &["src", "alt", "title"])
        .rm_tag_attributes("img", &["width", "height", "align"])
        .add_tag_attributes("a", &["id"])
        .add_generic_attributes(&["id"])
        .add_allowed_classes("span", &["host", "tweet-handle"])
        .add_allowed_classes("blockquote", &["tweet", "tweet-quote"])
        .add_allowed_classes("p", &["tweet-by", "tweet-text", "tweet-media", "tweet-card", "tweet-foot"])
        .add_allowed_classes("img", &["tweet-avatar"])
        .link_rel(None)
        .strip_comments(true)
        .attribute_filter(move |el, attr, value| -> Option<Cow<'_, str>> {
            match (el, attr) {
                ("a", "href") => rewrite::link(&base, value, &view).map(Cow::Owned),
                ("img", "src") => rewrite::image(&base, value).map(Cow::Owned),
                _ => Some(Cow::Borrowed(value)),
            }
        });
    b.clean(html).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_and_strips() {
        let base = Url::parse("https://example.com/a/").unwrap();
        let out = clean(
            "<p onclick=x>Hi <a href=\"b?x=1&amp;y=2\">b</a> \
             <a href=\"javascript:alert(1)\">j</a>\
             <img src=\"/i.png\" width=900 alt=pic>\
             <script>bad()</script><iframe src=\"//e\"></iframe></p>",
            &base,
            "read",
        );
        assert_eq!(
            out,
            "<p>Hi <a href=\"/read/https://example.com/a/b?x=1&amp;y=2\">b</a> \
             <a>j</a><img src=\"/img/https://example.com/i.png\" alt=\"pic\"></p>"
        );
    }
}
