//! galleria: serve a hierarchy of directories of images to a browser.
//!
//! URL layout:
//!   /<dir>/            directory view (the single-page app)
//!   /<dir>/<image>     image display mode (the single-page app)
//!   /<dir>/<file>      any other file is served as-is
//!   /_galleria/list/<dir>   JSON listing of a directory
//!   /_galleria/raw/<path>   raw file bytes (used for images)
//!   /_galleria/stat/<path>  change token for a file (used by rendered
//!                           pages to reload when the source changes)
//!   POST /_galleria/rotate/<path>?dir=left|right
//!                           rotate a JPEG's EXIF orientation in place,
//!                           backing up to "<path>~" first
//!   /_galleria/app.js, /_galleria/style.css   front end

use std::fs;
use std::io::{self, Cursor};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, ResponseBox, Server};

const INDEX_HTML: &str = include_str!("../static/index.html");
const APP_JS: &str = include_str!("../static/app.js");
const STYLE_CSS: &str = include_str!("../static/style.css");
const FAVICON: &[u8] = include_bytes!("../static/favicon.ico");

const PREFIX: &str = "/_galleria/";

/// Extensions a browser can display directly in an <img>.
const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "avif", "bmp", "svg", "ico", "apng",
];

/// Extensions a browser can play directly in a <video>.
const VIDEO_EXTS: &[&str] = &["mp4", "m4v", "mov", "webm"];

/// Characters escaped when building a Location header from a path.
const PATH_ESCAPE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'?')
    .add(b'<')
    .add(b'>')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// Rendered output older than this is removed at startup.
const MAX_AGE_DAYS: u64 = 14;

struct Opts {
    root: PathBuf,
    bind: String,
    port: u16,
    threads: usize,
    hidden: bool,
    config: Option<PathBuf>,
    show_time: bool,
}

const USAGE: &str = "\
usage: galleria [options] [ROOT]

Serve the directory hierarchy under ROOT (default: .) as an image browser.
Symbolic links are followed wherever they point, like ordinary files
and directories.

options:
  --dir DIR        directory to serve (same as giving ROOT)
  --bind ADDR      address to listen on (default 127.0.0.1)
  --port N         port to listen on (default 8080)
  --threads N      worker threads (default 8)
  --hidden         show dot files and dot directories
  --config FILE    renderer configuration
                   (default ~/.config/galleria/render.conf)
  --show-time      log each request's method, path, status and
                   elapsed time to stderr
  --help           show this message

Each non-blank, non-comment line of the renderer configuration gives
a file extension and a shell command that renders such a file into
HTML.  ${INPUT} and ${OUTPUT} are replaced by the (quoted) source and
output file names:

  .rst  rst --render --input ${INPUT} --output ${OUTPUT}
  .md   markdown --render --input ${INPUT} > ${OUTPUT}
";

fn parse_args() -> Result<Opts, lexopt::Error> {
    use lexopt::prelude::*;
    let mut o = Opts {
        root: PathBuf::from("."),
        bind: "127.0.0.1".into(),
        port: 8080,
        threads: 8,
        hidden: false,
        config: None,
        show_time: false,
    };
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Long("dir") | Short('d') => o.root = PathBuf::from(p.value()?),
            Long("bind") => o.bind = p.value()?.string()?,
            Long("port") | Short('p') => o.port = p.value()?.parse()?,
            Long("threads") => o.threads = p.value()?.parse::<usize>()?.max(1),
            Long("hidden") => o.hidden = true,
            Long("config") => o.config = Some(PathBuf::from(p.value()?)),
            Long("show-time") => o.show_time = true,
            Long("help") | Short('h') => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            Value(v) => o.root = PathBuf::from(v),
            _ => return Err(arg.unexpected()),
        }
    }
    Ok(o)
}

struct Ctx {
    root: PathBuf,
    hidden: bool,
    renderers: Vec<Renderer>,
    /// Where rendered output goes: /tmp/galleria-${USER}
    outdir: PathBuf,
    show_time: bool,
}

/// One line of the renderer configuration.
struct Renderer {
    ext: String,     // lower case, without the dot
    command: String, // shell command, with ${INPUT} and ${OUTPUT}
}

/// Rendering is serialized; two requests for the same file would
/// otherwise write the same output file at once.
static RENDER_LOCK: Mutex<()> = Mutex::new(());

fn main() {
    let mut opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("galleria: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    opts.root = match opts.root.canonicalize() {
        Ok(r) if r.is_dir() => r,
        Ok(r) => {
            eprintln!("galleria: {}: not a directory", r.display());
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("galleria: {}: {e}", opts.root.display());
            std::process::exit(1);
        }
    };

    let renderers = match load_config(opts.config.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("galleria: {e}");
            std::process::exit(1);
        }
    };
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "unknown".into());
    let outdir = PathBuf::from(format!("/tmp/galleria-{user}"));
    if !renderers.is_empty() {
        remove_old_files(&outdir, Duration::from_secs(MAX_AGE_DAYS * 24 * 60 * 60));
    }

    let addr = format!("{}:{}", opts.bind, opts.port);
    let server = match Server::http(&addr) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("galleria: cannot listen on {addr}: {e}");
            std::process::exit(1);
        }
    };
    println!("galleria: serving {} at http://{addr}/", opts.root.display());

    let ctx = Arc::new(Ctx {
        root: opts.root,
        hidden: opts.hidden,
        renderers,
        outdir,
        show_time: opts.show_time,
    });
    let workers: Vec<_> = (0..opts.threads)
        .map(|_| {
            let server = Arc::clone(&server);
            let ctx = Arc::clone(&ctx);
            thread::spawn(move || {
                for req in server.incoming_requests() {
                    handle(&ctx, req);
                }
            })
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
}

fn handle(ctx: &Ctx, req: Request) {
    let start = Instant::now();
    let method = req.method().clone();
    let url = req.url().to_string();
    let resp = match &method {
        Method::Get | Method::Head => {
            let path = url.split(['?', '#']).next().unwrap_or("/");
            route(ctx, path)
        }
        Method::Post => post_route(ctx, &url),
        _ => error(405, "method not allowed"),
    };
    let status = resp.status_code().0;
    // Measured up to the end of the reply, including the time spent
    // streaming the body (e.g. reading a large image off disk), since
    // that's what the browser is actually waiting on.
    let _ = req.respond(resp);
    if ctx.show_time {
        eprintln!("galleria: {method:?} {url} -> {status} ({:?})", start.elapsed());
    }
}

fn post_route(ctx: &Ctx, url: &str) -> ResponseBox {
    let url = url.split('#').next().unwrap_or(url);
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let Some(rest) = path.strip_prefix(PREFIX) else {
        return error(404, "not found");
    };
    if let Some(rel) = rest.strip_prefix("rotate/") {
        return rotate(ctx, rel, query);
    }
    error(404, "not found")
}

/// Query string value for `name` (first match), percent-decoded.
fn query_param<'a>(query: &'a str, name: &str) -> Option<std::borrow::Cow<'a, str>> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == name).then(|| percent_decode_str(v).decode_utf8_lossy())
    })
}

/// POST /_galleria/rotate/<path>?dir=left|right -- the logical
/// equivalent of "gexif --verbose --backup --rotate <dir>": back up
/// the file to "<path>~", then rewrite its EXIF Orientation in place.
fn rotate(ctx: &Ctx, rel: &str, query: &str) -> ResponseBox {
    let Some((full, clean)) = resolve(ctx, rel) else {
        return error(404, "not found");
    };
    if !full.is_file() {
        return error(404, "not found");
    }
    let dir = match query_param(query, "dir").as_deref() {
        Some("left") => gexif::Direction::Left,
        Some("right") => gexif::Direction::Right,
        _ => return error(400, "dir must be 'left' or 'right'"),
    };

    let mut bak = full.as_os_str().to_os_string();
    bak.push("~");
    let bak = PathBuf::from(bak);
    if let Err(e) = fs::copy(&full, &bak) {
        eprintln!("galleria: {clean}: backup failed: {e}");
        return error(500, &format!("backup failed: {e}"));
    }
    eprintln!("galleria: {clean}: backing up to {}", bak.display());

    match gexif::rotate_orientation_in_place(&full, dir) {
        Ok(gexif::RotateOutcome::Rotated { from, to }) => {
            eprintln!("galleria: {clean}: orientation {from} -> {to}");
            let mut r = Response::from_string(format!(r#"{{"from":{from},"to":{to}}}"#));
            r.add_header(header("Content-Type", "application/json"));
            r.boxed()
        }
        Ok(gexif::RotateOutcome::NoOrientationTag) => {
            eprintln!("galleria: {clean}: no Orientation tag present, not rotated");
            error(422, "no Orientation tag present, not rotated")
        }
        Err(e) => {
            eprintln!("galleria: {clean}: {e}");
            error(500, &e.to_string())
        }
    }
}

fn route(ctx: &Ctx, path: &str) -> ResponseBox {
    if let Some(rest) = path.strip_prefix(PREFIX) {
        return match rest {
            "app.js" => text(APP_JS, "text/javascript; charset=utf-8"),
            "style.css" => text(STYLE_CSS, "text/css; charset=utf-8"),
            _ => {
                if let Some(rel) = rest.strip_prefix("list/") {
                    list(ctx, rel)
                } else if let Some(rel) = rest.strip_prefix("raw/") {
                    raw(ctx, rel)
                } else if let Some(rel) = rest.strip_prefix("stat/") {
                    stat(ctx, rel)
                } else {
                    error(404, "not found")
                }
            }
        };
    }
    if path == "/favicon.ico" {
        return bytes(FAVICON, "image/x-icon");
    }

    let Some((full, _)) = resolve(ctx, path) else {
        return error(404, "not found");
    };
    if full.is_dir() {
        if !path.ends_with('/') {
            return redirect(&format!("{path}/"));
        }
        return text(INDEX_HTML, "text/html; charset=utf-8");
    }
    if is_image(&full) || is_video(&full) {
        return text(INDEX_HTML, "text/html; charset=utf-8");
    }
    if let Some(r) = renderer_for(ctx, &full) {
        return render(ctx, r, &full, path);
    }
    send_file(&full)
}

/// Map a URL path (still percent-encoded) to a file under the root.
/// Returns the full path and the cleaned relative path.
///
/// The path is checked lexically ("..", "." and, unless --hidden, dot
/// names are refused, and "*~" backup files are always refused), so
/// only entries that actually appear in the tree are reachable.
/// Symlinks are then followed wherever they point, just like plain
/// files and directories.
fn resolve(ctx: &Ctx, urlpath: &str) -> Option<(PathBuf, String)> {
    let decoded = percent_decode_str(urlpath).decode_utf8().ok()?;
    let mut parts = Vec::new();
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains('\0') || seg.contains('\\') {
            return None;
        }
        if !ctx.hidden && seg.starts_with('.') {
            return None;
        }
        if seg.ends_with('~') {
            return None;
        }
        parts.push(seg);
    }
    let mut p = ctx.root.clone();
    p.extend(&parts);
    // Must exist (following symlinks); dangling links are not found.
    fs::metadata(&p).ok()?;
    Some((p, parts.join("/")))
}

fn is_image(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| IMAGE_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
        .unwrap_or(false)
}

fn is_video(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| VIDEO_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
        .unwrap_or(false)
}

struct Entry {
    name: String,
    mtime: f64,
    size: u64,
    is_dir: bool,
    is_image: bool,
    is_video: bool,
}

fn list(ctx: &Ctx, rel: &str) -> ResponseBox {
    let Some((dir, clean)) = resolve(ctx, rel) else {
        return error(404, "not found");
    };
    let rd = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => return io_error(&e),
    };

    let mut entries = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !ctx.hidden && name.starts_with('.') {
            continue;
        }
        if name.ends_with('~') {
            continue;
        }
        // Follow symlinks; skip dangling ones.
        let Ok(md) = fs::metadata(ent.path()) else {
            continue;
        };
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let is_dir = md.is_dir();
        entries.push(Entry {
            is_image: !is_dir && is_image(Path::new(&name)),
            is_video: !is_dir && is_video(Path::new(&name)),
            name,
            mtime,
            size: md.len(),
            is_dir,
        });
    }

    let mut dirs: Vec<&Entry> = entries.iter().filter(|e| e.is_dir).collect();
    let mut media: Vec<&Entry> = entries.iter().filter(|e| e.is_image || e.is_video).collect();
    dirs.sort_by(|a, b| name_cmp(&a.name, &b.name));

    let (mode, files) = if media.is_empty() {
        let mut files: Vec<&Entry> = entries.iter().filter(|e| !e.is_dir).collect();
        files.sort_by(|a, b| name_cmp(&a.name, &b.name));
        ("files", files)
    } else {
        // Most recent first; ties broken by name for a stable order.
        media.sort_by(|a, b| {
            b.mtime
                .total_cmp(&a.mtime)
                .then_with(|| name_cmp(&a.name, &b.name))
        });
        ("media", media)
    };

    let to_json = |e: &&Entry| -> Value {
        json!({
            "name": e.name,
            "mtime": e.mtime,
            "size": e.size,
            "image": e.is_image,
            "video": e.is_video,
        })
    };
    let body = json!({
        "path": clean,
        "mode": mode,
        "dirs": dirs.iter().map(to_json).collect::<Vec<_>>(),
        "files": files.iter().map(to_json).collect::<Vec<_>>(),
    });
    let mut r = Response::from_data(body.to_string().into_bytes());
    r.add_header(header("Content-Type", "application/json"));
    r.add_header(header("Cache-Control", "no-cache"));
    r.boxed()
}

fn name_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b))
}

fn raw(ctx: &Ctx, rel: &str) -> ResponseBox {
    match resolve(ctx, rel) {
        Some((full, _)) if full.is_file() => send_file(&full),
        _ => error(404, "not found"),
    }
}

/// A token that changes whenever the file does: mtime (ns) and size.
fn change_token(md: &fs::Metadata) -> String {
    let ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{ns}-{}", md.len())
}

fn stat(ctx: &Ctx, rel: &str) -> ResponseBox {
    match resolve(ctx, rel) {
        Some((full, _)) => match fs::metadata(&full) {
            Ok(md) => {
                let mut r = Response::from_string(change_token(&md));
                r.add_header(header("Content-Type", "text/plain; charset=utf-8"));
                r.add_header(header("Cache-Control", "no-store"));
                r.boxed()
            }
            Err(e) => io_error(&e),
        },
        None => error(404, "not found"),
    }
}

// ---------- rendering ----------

fn default_config() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(x) if !x.is_empty() => PathBuf::from(x),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("galleria").join("render.conf"))
}

/// Read the renderer configuration.  A missing default file just means
/// nothing is rendered; a missing --config file is an error.
fn load_config(explicit: Option<&Path>) -> Result<Vec<Renderer>, String> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => match default_config() {
            Some(p) => p,
            None => return Ok(Vec::new()),
        },
    };
    let body = match fs::read_to_string(&path) {
        Ok(b) => b,
        Err(e) if explicit.is_none() && e.kind() == io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };

    let mut out = Vec::new();
    for (n, line) in body.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (ext, command) = match line.split_once(char::is_whitespace) {
            Some((e, c)) if !c.trim().is_empty() => (e, c.trim()),
            _ => {
                return Err(format!(
                    "{}:{}: expected \"EXTENSION COMMAND\"",
                    path.display(),
                    n + 1
                ));
            }
        };
        let ext = ext.trim_start_matches('.').to_ascii_lowercase();
        if ext.is_empty() {
            return Err(format!("{}:{}: empty extension", path.display(), n + 1));
        }
        out.push(Renderer {
            ext,
            command: command.to_string(),
        });
    }
    Ok(out)
}

fn renderer_for<'a>(ctx: &'a Ctx, p: &Path) -> Option<&'a Renderer> {
    let ext = p.extension()?.to_str()?.to_ascii_lowercase();
    ctx.renderers.iter().find(|r| r.ext == ext)
}

/// Quote a string for /bin/sh.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// FNV-1a; just needs to be stable, so the same source file always
/// renders to the same place.
fn path_hash(p: &Path) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in p.as_os_str().as_encoded_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Make a directory that only we can use; refuse one that someone
/// else has planted (or a symlink) in /tmp.
fn private_dir(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let md = fs::symlink_metadata(dir)?;
    let me = std::env::var_os("HOME")
        .and_then(|h| fs::metadata(h).ok())
        .map(|m| m.uid());
    if !md.is_dir() || md.mode() & 0o022 != 0 || me.is_some_and(|u| u != md.uid()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: not a private directory", dir.display()),
        ));
    }
    Ok(())
}

/// Remove files under `top` not written in `age`, then any
/// directories left empty.
fn remove_old_files(top: &Path, age: Duration) {
    let Some(cutoff) = SystemTime::now().checked_sub(age) else {
        return;
    };
    fn walk(dir: &Path, top: &Path, cutoff: SystemTime) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(md) = fs::symlink_metadata(&p) else { continue };
            if md.is_dir() {
                walk(&p, top, cutoff);
            } else if md.modified().is_ok_and(|t| t < cutoff) {
                let _ = fs::remove_file(&p);
            }
        }
        if dir != top {
            let _ = fs::remove_dir(dir); // fails (fine) if not empty
        }
    }
    walk(top, top, cutoff);
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Script added to every rendered page: poll the source file and
/// reload when it changes, keeping the scroll position.
fn reload_script(urlpath: &str, token: &str) -> String {
    let stat = format!("{}stat{}", PREFIX, urlpath);
    // JSON strings are valid JS; escape "</" so they can't end the script.
    let js = |s: &str| Value::from(s).to_string().replace("</", "<\\/");
    format!(
        r#"
<script>
/* added by galleria: reload when the source file changes */
(function () {{
  var url = {stat};
  var seen = {token};
  var key = "galleria-scroll:" + location.pathname;
  window.addEventListener("load", function () {{
    try {{
      var y = sessionStorage.getItem(key);
      if (y !== null) {{
        sessionStorage.removeItem(key);
        window.scrollTo(0, +y);
      }}
    }} catch (e) {{}}
  }});
  function poll() {{
    if (document.hidden) {{ setTimeout(poll, 1000); return; }}
    fetch(url, {{ cache: "no-store" }}).then(function (r) {{
      return r.ok ? r.text() : null;
    }}).then(function (t) {{
      if (t !== null && t !== seen) {{
        try {{ sessionStorage.setItem(key, String(window.scrollY)); }} catch (e) {{}}
        location.reload();
        return;
      }}
      setTimeout(poll, 1000);
    }}, function () {{ setTimeout(poll, 2000); }});
  }}
  setTimeout(poll, 1000);
}})();
</script>
"#,
        stat = js(&stat),
        token = js(token),
    )
}

/// Insert `script` before the last </body>, or append it.
fn inject(mut html: String, script: &str) -> String {
    let lower = html.to_ascii_lowercase();
    match lower.rfind("</body") {
        Some(i) => html.insert_str(i, script),
        None => html.push_str(script),
    }
    html
}

fn html_response(code: u16, body: String) -> ResponseBox {
    Response::from_data(body.into_bytes())
        .with_status_code(code)
        .with_header(header("Content-Type", "text/html; charset=utf-8"))
        .with_header(header("Cache-Control", "no-cache"))
        .boxed()
}

/// Run the renderer for `src` and serve the result, with the reload
/// script added.  Output goes to /tmp/galleria-${USER}/${HASH}/${BASENAME}.html.
fn render(ctx: &Ctx, r: &Renderer, src: &Path, urlpath: &str) -> ResponseBox {
    let token = fs::metadata(src).map(|m| change_token(&m)).unwrap_or_default();
    let script = reload_script(urlpath, &token);
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let fail = |msg: &str| -> ResponseBox {
        let body = format!(
            "<!doctype html>\n<html><head><meta charset=\"utf-8\">\
             <title>{t}: render failed</title></head>\n<body>\n\
             <h2>Cannot render {t}</h2>\n<pre>{m}</pre>\n\
             <p>This page reloads when the file changes.</p>\n</body></html>\n",
            t = html_escape(&name),
            m = html_escape(msg),
        );
        html_response(500, inject(body, &script))
    };

    let dir = ctx.outdir.join(path_hash(src));
    if let Err(e) = private_dir(&ctx.outdir).and_then(|()| private_dir(&dir)) {
        return fail(&format!("{}: {e}", dir.display()));
    }
    let out = dir.join(format!("{name}.html"));

    let command = r
        .command
        .replace("${INPUT}", &sh_quote(&src.to_string_lossy()))
        .replace("${OUTPUT}", &sh_quote(&out.to_string_lossy()));

    let _guard = RENDER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Start clean, so a renderer that fails without writing anything
    // doesn't leave us serving stale output.
    let _ = fs::remove_file(&out);
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(&command).stdin(Stdio::null());
    if let Some(parent) = src.parent() {
        cmd.current_dir(parent);
    }
    let res = match cmd.output() {
        Ok(res) => res,
        Err(e) => return fail(&format!("{command}\n{e}")),
    };
    let mut msgs = String::from_utf8_lossy(&res.stderr).into_owned();
    msgs.push_str(&String::from_utf8_lossy(&res.stdout));
    if !res.status.success() {
        return fail(&format!("{command}\n{}\n\n{msgs}", res.status));
    }
    match fs::read(&out) {
        Ok(bytes) => {
            let html = String::from_utf8_lossy(&bytes).into_owned();
            html_response(200, inject(html, &script))
        }
        Err(e) => fail(&format!(
            "{command}\n{}: {e}\n\n{msgs}",
            out.display()
        )),
    }
}

fn send_file(path: &Path) -> ResponseBox {
    let f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) => return io_error(&e),
    };
    let mut r = Response::from_file(f);
    r.add_header(header("Content-Type", mime_for(path)));
    r.boxed()
}

fn mime_for(p: &Path) -> &'static str {
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" | "apng" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "tif" | "tiff" => "image/tiff",
        "heic" => "image/heic",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "txt" | "text" | "md" | "log" | "c" | "h" | "rs" | "py" | "sh" | "toml" | "yaml"
        | "yml" | "csv" | "conf" | "cfg" | "ini" | "" => "text/plain; charset=utf-8",
        _ => sniff(p),
    }
}

/// For unknown extensions: plain text if the start of the file is
/// valid UTF-8 without NULs, otherwise a download.
fn sniff(p: &Path) -> &'static str {
    use std::io::Read;
    let mut buf = [0u8; 4096];
    let n = fs::File::open(p)
        .and_then(|mut f| f.read(&mut buf))
        .unwrap_or(0);
    let head = &buf[..n];
    let utf8_ok = match std::str::from_utf8(head) {
        Ok(_) => true,
        // A multibyte char cut off at the buffer edge is fine.
        Err(e) => e.error_len().is_none(),
    };
    if utf8_ok && !head.contains(&0) {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("valid header")
}

fn text(body: &'static str, ctype: &str) -> ResponseBox {
    let mut r = Response::new(
        200.into(),
        vec![header("Content-Type", ctype)],
        Cursor::new(body.as_bytes().to_vec()),
        Some(body.len()),
        None,
    );
    r.add_header(header("Cache-Control", "no-cache"));
    r.boxed()
}

fn bytes(body: &'static [u8], ctype: &str) -> ResponseBox {
    let mut r = Response::new(
        200.into(),
        vec![header("Content-Type", ctype)],
        Cursor::new(body.to_vec()),
        Some(body.len()),
        None,
    );
    r.add_header(header("Cache-Control", "no-cache"));
    r.boxed()
}

fn redirect(location: &str) -> ResponseBox {
    let loc = utf8_percent_encode(
        &percent_decode_str(location).decode_utf8_lossy(),
        PATH_ESCAPE,
    )
    .to_string();
    Response::empty(301)
        .with_header(header("Location", &loc))
        .boxed()
}

fn error(code: u16, msg: &str) -> ResponseBox {
    Response::from_string(format!("{code} {msg}\n"))
        .with_status_code(code)
        .with_header(header("Content-Type", "text/plain; charset=utf-8"))
        .boxed()
}

fn io_error(e: &io::Error) -> ResponseBox {
    match e.kind() {
        io::ErrorKind::NotFound => error(404, "not found"),
        io::ErrorKind::PermissionDenied => error(403, "permission denied"),
        _ => error(500, &e.to_string()),
    }
}
