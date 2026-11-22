//! Files from the static directory (`--static`, default `static/`),
//! served at their own paths: `static/favicon.ico` is
//! `/favicon.ico`.  Angel's own paths come first; a file is only
//! looked for where Angel would otherwise answer 404.
//!
//! Only regular files inside the directory are served: no `.` or
//! `..` segments, no hidden names, and no symlinks that lead out.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

/// Larger files are refused.
pub const MAX_SIZE: u64 = 16 * 1024 * 1024;

pub enum Found {
    File { body: Vec<u8>, mime: &'static str },
    Missing,
    TooLarge,
}

/// The file under `dir` for a request path (`/a/b.png`, before
/// percent-decoding; any query already removed).
pub fn lookup(dir: &Path, path: &str) -> Result<Found, String> {
    let Some(rel) = relative(path) else { return Ok(Found::Missing) };
    let Ok(root) = dir.canonicalize() else { return Ok(Found::Missing) };
    // Resolves symlinks, so a link that leads out of `dir` is caught.
    let Ok(file) = root.join(&rel).canonicalize() else { return Ok(Found::Missing) };
    if !file.starts_with(&root) {
        return Ok(Found::Missing);
    }
    let Ok(meta) = fs::metadata(&file) else { return Ok(Found::Missing) };
    if !meta.is_file() {
        return Ok(Found::Missing);
    }
    if meta.len() > MAX_SIZE {
        return Ok(Found::TooLarge);
    }
    let mut body = Vec::with_capacity(meta.len() as usize);
    fs::File::open(&file)
        .and_then(|f| f.take(MAX_SIZE + 1).read_to_end(&mut body))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    if body.len() as u64 > MAX_SIZE {
        return Ok(Found::TooLarge);
    }
    Ok(Found::File { body, mime: mime(&file) })
}

/// The request path as a path relative to the directory, or None if
/// it is not one Angel serves.
fn relative(path: &str) -> Option<PathBuf> {
    let decoded = percent_decode_str(path.strip_prefix('/')?).decode_utf8().ok()?;
    let mut rel = PathBuf::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg.starts_with('.') || seg.contains(['\\', '\0']) {
            return None;
        }
        rel.push(seg);
    }
    (!rel.as_os_str().is_empty()).then_some(rel)
}

fn mime(file: &Path) -> &'static str {
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "ico" => "image/x-icon",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "json" => "application/json",
        "xml" => "application/xml",
        "webmanifest" => "application/manifest+json",
        "pdf" => "application/pdf",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serving_files() {
        let base = std::env::temp_dir().join(format!("angel-static-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let dir = base.join("static");
        fs::create_dir_all(dir.join("img")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("favicon.ico"), b"ico").unwrap();
        fs::write(dir.join("img/a b.PNG"), b"png").unwrap();
        fs::write(dir.join(".hidden"), b"x").unwrap();
        fs::write(dir.join(".git/config"), b"x").unwrap();
        fs::write(base.join("secret.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(base.join("secret.txt"), dir.join("out.txt")).unwrap();
        std::os::unix::fs::symlink(dir.join("favicon.ico"), dir.join("in.ico")).unwrap();

        let get = |p: &str| match lookup(&dir, p).unwrap() {
            Found::File { body, mime } => Some((String::from_utf8(body).unwrap(), mime)),
            Found::Missing => None,
            Found::TooLarge => panic!("too large"),
        };
        assert_eq!(get("/favicon.ico"), Some(("ico".into(), "image/x-icon")));
        assert_eq!(get("/img/a%20b.PNG"), Some(("png".into(), "image/png")));
        assert_eq!(get("/in.ico"), Some(("ico".into(), "image/x-icon")));
        for p in [
            "/",
            "/img",
            "/img/",
            "//favicon.ico",
            "/.hidden",
            "/.git/config",
            "/../secret.txt",
            "/%2e%2e/secret.txt",
            "/img/..%2f..%2fsecret.txt",
            "/out.txt",
            "/nope.png",
            "favicon.ico",
        ] {
            assert_eq!(get(p), None, "{p}");
        }
        // No directory: nothing is served.
        assert!(matches!(lookup(&base.join("none"), "/favicon.ico").unwrap(), Found::Missing));
        let _ = fs::remove_dir_all(&base);
    }
}
