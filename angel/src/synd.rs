//! X's "syndication" endpoint: the one X's own embed script uses to
//! draw a post.  It is the only way we know to get a post's photos,
//! video posters, quoted post and link preview without logging in.
//!
//! EXTRA FRAGILE.  This is not a published API.  X owes outsiders no
//! notice before changing any of it, and nothing here is documented
//! anywhere but in other people's reverse engineering.  Expect, some
//! day, one of:
//!
//! - the token formula changes (see [`token`]), so every request fails
//! - the JSON fields move or are renamed, so [`parse`] finds less or
//!   nothing
//! - the endpoint needs a login, rate-limits hard, or goes away
//!
//! Every failure here is soft: the caller falls back to oEmbed (text
//! only, a real API) and then to the post's text from the page.  When
//! photos stop appearing on cards, start looking here.
//!
//! What was true when this was written (2026-11-14):
//!
//! - `GET https://cdn.syndication.twimg.com/tweet-result?id=ID&lang=en&token=T`
//!   answers JSON: `{"__typename":"Tweet", ...}`, or
//!   `{"__typename":"TweetTombstone"}` for a removed or restricted post.
//! - No token at all gets `{}`.  Any non-empty token was accepted, but
//!   the real one is sent so that a server-side check, if X turns one
//!   on, still passes.

use serde_json::Value;
use url::Url;

use crate::pages::esc;
use crate::tweet::{self, Media, Preview, Tweet};

pub fn url(id: &str) -> Option<Url> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Url::parse(&format!("https://cdn.syndication.twimg.com/tweet-result?id={id}&lang=en&token={}", token(id))).ok()
}

/// EXTRA FRAGILE, and meant to be replaced whole when X changes it.
///
/// The token is what X's `widgets.js` computes from the post ID.  In
/// JavaScript (from the minified script, as widely re-published):
///
/// ```js
/// ((Number(id) / 1e15) * Math.PI).toString(6 ** 2).replace(/(0+|\.)/g, '')
/// ```
///
/// That is: the ID as a double, divided by 1e15, times pi, written in
/// base 36 the way JavaScript does it (fraction digits included), with
/// every `0` and `.` removed.  [`js_radix`] reproduces JavaScript's
/// base-36 formatting exactly; the tests check it against values from
/// node.  If X changes the formula, change only this function.
pub fn token(id: &str) -> String {
    let Ok(n) = id.parse::<f64>() else { return String::new() };
    js_radix(n / 1e15 * std::f64::consts::PI, 36).chars().filter(|&c| c != '0' && c != '.').collect()
}

/// JavaScript's `Number.prototype.toString(radix)` for a finite
/// double: a port of V8's `DoubleToRadixCString`, which writes
/// fraction digits until they pin down the double, rounding the last
/// one to even.
pub fn js_radix(value: f64, radix: u32) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if !value.is_finite() || !(2..=36).contains(&radix) {
        return String::new();
    }
    let r = radix as f64;
    let negative = value < 0.0;
    let value = value.abs();
    let next_up = |x: f64| f64::from_bits(x.to_bits() + 1);
    let mut integer = value.floor();
    let mut fraction = value - integer;
    // Half the gap to the next double: digits below it say nothing.
    let mut delta = (0.5 * (next_up(value) - value)).max(next_up(0.0));
    let mut frac = Vec::new();
    if fraction >= delta {
        loop {
            fraction *= r;
            delta *= r;
            let digit = fraction as usize;
            frac.push(digit);
            fraction -= digit as f64;
            if (fraction > 0.5 || (fraction == 0.5 && digit & 1 == 1)) && fraction + delta > 1.0 {
                // Round up, carrying back through the digits written.
                loop {
                    match frac.pop() {
                        None => {
                            integer += 1.0;
                            break;
                        }
                        Some(d) if d + 1 < radix as usize => {
                            frac.push(d + 1);
                            break;
                        }
                        Some(_) => {}
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }
    // Integer digits; past 2^53 the low ones are not represented and
    // V8 writes zeros for them.
    let mut int = Vec::new();
    while integer / r >= 9007199254740992.0 {
        integer /= r;
        int.push(0);
    }
    loop {
        let rem = integer % r;
        int.push(rem as usize);
        integer = (integer - rem) / r;
        if integer <= 0.0 {
            break;
        }
    }
    let mut s = String::new();
    if negative {
        s.push('-');
    }
    s.extend(int.iter().rev().map(|&d| DIGITS[d] as char));
    if !frac.is_empty() {
        s.push('.');
        s.extend(frac.iter().map(|&d| DIGITS[d] as char));
    }
    s
}

/// The post from the endpoint's JSON; None for a tombstone, an empty
/// answer, or anything we do not recognize.
pub fn parse(body: &[u8]) -> Option<Tweet> {
    let v: Value = serde_json::from_slice(body).ok()?;
    if v["__typename"].as_str() != Some("Tweet") {
        return None;
    }
    one(&v, true)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn one(v: &Value, top: bool) -> Option<Tweet> {
    let id = s(v, "id_str");
    if id.is_empty() {
        return None;
    }
    let user = &v["user"];
    let mut t = Tweet {
        id: id.to_string(),
        name: s(user, "name").to_string(),
        handle: s(user, "screen_name").to_string(),
        date: tweet::date_text(s(v, "created_at")),
        text: text_html(v),
        // A long post ("note tweet") comes cut to 280 characters.
        more: v.get("note_tweet").is_some(),
        avatar: user["profile_image_url_https"]
            .as_str()
            .filter(|a| a.starts_with("https://"))
            // _normal is 48px, which the image proxy drops as tiny.
            .map(|a| a.replace("_normal.", "_bigger.")),
        ..Tweet::default()
    };
    for m in v["mediaDetails"].as_array().into_iter().flatten().take(4) {
        let img = s(m, "media_url_https");
        if !img.starts_with("https://") {
            continue;
        }
        let kind = s(m, "type");
        let href = Some(s(m, "expanded_url")).filter(|h| h.starts_with("https://")).map(str::to_string);
        let alt = Some(s(m, "ext_alt_text")).filter(|a| !a.is_empty()).map(str::to_string);
        t.media.push(match kind {
            "photo" => Media { img: format!("{img}?name=medium"), href, alt, video: None },
            _ => {
                let ms = m["video_info"]["duration_millis"].as_u64();
                let label = match (kind, ms) {
                    ("animated_gif", _) => "GIF".to_string(),
                    (_, Some(ms)) => format!("Video, {}:{:02}", ms / 60000, ms / 1000 % 60),
                    _ => "Video".to_string(),
                };
                Media { img: img.to_string(), href, alt, video: Some(label) }
            }
        });
    }
    if t.media.is_empty() {
        t.preview = preview(v);
    }
    if top && let Some(q) = v.get("quoted_tweet") {
        t.quoted = one(q, false).map(Box::new);
    }
    Some(t)
}

/// The visible text as HTML: links shown as X shows them; media links
/// and the quoted post's link dropped (both are shown instead).
fn text_html(v: &Value) -> String {
    let text = s(v, "text");
    // display_text_range counts UTF-16 units.  Only its start is used
    // (it skips the "@name @name" of a reply): whether it counts
    // "&amp;" as one unit or five is not known, so cutting at its end
    // could cut words.  The links past the end are removed by name.
    let units: Vec<u16> = text.encode_utf16().collect();
    let start = v["display_text_range"][0].as_u64().map_or(0, |n| n as usize).min(units.len());
    let shown = String::from_utf16_lossy(&units[start..]);
    // The API escapes these three in text, as the old v1.1 API did.
    let shown = shown.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    let mut h = esc(&shown);
    let quoted = s(&v["quoted_tweet"], "id_str");
    for u in v["entities"]["urls"].as_array().into_iter().flatten() {
        let (tco, to, show) = (s(u, "url"), s(u, "expanded_url"), s(u, "display_url"));
        if !quoted.is_empty() && tweet::status_id(to).as_deref() == Some(quoted) {
            h = h.replace(tco, "");
        } else if tco.starts_with("https://t.co/") && to.starts_with("http") {
            let show = if show.is_empty() { to } else { show };
            h = h.replace(tco, &format!("<a href=\"{}\">{}</a>", esc(to), esc(show)));
        }
    }
    for m in v["entities"]["media"].as_array().into_iter().flatten() {
        let tco = s(m, "url");
        if tco.starts_with("https://t.co/") {
            h = h.replace(tco, "");
        }
    }
    h.trim().replace('\n', "<br>")
}

/// A link preview ("card"), when it has a title.
fn preview(v: &Value) -> Option<Preview> {
    let card = &v["card"];
    let b = &card["binding_values"];
    let title = s(&b["title"], "string_value");
    if title.is_empty() {
        return None;
    }
    let tco = s(card, "url");
    let href = v["entities"]["urls"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|u| s(u, "url") == tco)
        .map(|u| s(u, "expanded_url"))
        .filter(|h| h.starts_with("http"))
        .unwrap_or(tco);
    if !href.starts_with("http") {
        return None;
    }
    let img = ["photo_image_full_size_large", "summary_photo_image_large", "thumbnail_image_large", "thumbnail_image"]
        .iter()
        .find_map(|k| b[*k]["image_value"]["url"].as_str())
        .filter(|u| u.starts_with("https://"))
        .map(str::to_string);
    let domain = [s(&b["domain"], "string_value"), s(&b["vanity_url"], "string_value")]
        .into_iter()
        .find(|d| !d.is_empty())
        .unwrap_or("")
        .to_string();
    Some(Preview { href: href.to_string(), img, title: title.to_string(), domain })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radix_matches_javascript() {
        // Each right-hand side is node's (x).toString(36) / (x).toString(2).
        for (x, radix, js) in JS_VECTORS {
            assert_eq!(js_radix(*x, *radix), *js, "{x} in base {radix}");
        }
    }

    #[test]
    fn tokens() {
        // From node, using the formula in `token`'s comment.
        for (id, tok) in TOKENS {
            assert_eq!(token(id), *tok, "{id}");
        }
        assert!(url("12a").is_none());
    }

    #[test]
    fn parsing() {
        let t = parse(PHOTO).unwrap();
        assert_eq!((t.name.as_str(), t.handle.as_str()), ("NWS Salt Lake City", "NWSSaltLakeCity"));
        assert_eq!(t.date, "July 12, 2026");
        assert_eq!(t.text, "Record &amp; more<br><br>It is <a href=\"https://example.com/long/path\">example.com/long...</a> #utwx");
        assert_eq!(t.media.len(), 1);
        assert_eq!(t.media[0].img, "https://pbs.twimg.com/media/HNDmPRiWwAEVj-6.jpg?name=medium");
        assert_eq!(t.avatar.as_deref(), Some("https://pbs.twimg.com/profile_images/1/AOf7ktiH_bigger.jpg"));
        assert!(t.more);
        let q = t.quoted.unwrap();
        assert_eq!(q.handle, "Tesla_LatAm");
        assert_eq!(q.media[0].video.as_deref(), Some("Video, 1:00"));
        assert!(parse(br#"{"__typename":"TweetTombstone"}"#).is_none());
        assert!(parse(b"{}").is_none());
    }

    const JS_VECTORS: &[(f64, u32, &str)] = &[
        (0.5, 2, "0.1"),
        (255.0, 36, "73"),
        (6660.785477931141, 36, "550.s9z9attq"),
        (0.1, 36, "0.3lllllllllm"),
        (1e21, 36, "5v1j4f4ds7c000"),
        (-12.375, 36, "-c.di"),
        (123.456, 36, "3f.gez4w97ry"),
    ];

    const TOKENS: &[(&str, &str)] = &[
        ("2120193867374907421", "55s9z9attq"),
        ("2076412971123712242", "5178rvqpvj6"),
        ("2111170182651793862", "548fqd9s5"),
        ("2118787365426893002", "54wd7efo4sq"),
        ("2120065715805823067", "55ds7juofw"),
        ("20", "6dq1a2xwd93"),
        ("1", "bhi2ay3f28n"),
    ];

    const PHOTO: &[u8] = br#"{"__typename":"Tweet","created_at":"2026-07-12T21:06:44.000Z",
      "display_text_range":[0,47],
      "entities":{"urls":[{"url":"https://t.co/abc","expanded_url":"https://example.com/long/path","display_url":"example.com/long..."},
                          {"url":"https://t.co/q","expanded_url":"https://x.com/Tesla_LatAm/status/2118674774440435905"}],
                  "media":[{"url":"https://t.co/kZjmA5tfC5"}]},
      "id_str":"2076412971123712242",
      "text":"Record &amp; more\n\nIt is https://t.co/abc #utwx https://t.co/q https://t.co/kZjmA5tfC5",
      "user":{"name":"NWS Salt Lake City","screen_name":"NWSSaltLakeCity",
              "profile_image_url_https":"https://pbs.twimg.com/profile_images/1/AOf7ktiH_normal.jpg"},
      "mediaDetails":[{"media_url_https":"https://pbs.twimg.com/media/HNDmPRiWwAEVj-6.jpg","type":"photo",
                       "expanded_url":"https://x.com/NWSSaltLakeCity/status/2076412971123712242/photo/1"}],
      "note_tweet":{"id":"x"},
      "quoted_tweet":{"id_str":"2118674774440435905","created_at":"2026-11-06T12:00:03.000Z","text":"Llegamos",
                      "user":{"name":"Tesla","screen_name":"Tesla_LatAm"},
                      "mediaDetails":[{"media_url_https":"https://pbs.twimg.com/amplify_video_thumb/1/img/K.jpg",
                                       "type":"video","video_info":{"duration_millis":60819}}]}}"#;
}
