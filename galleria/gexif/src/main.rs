//! gexif: inspect and adjust EXIF metadata in JPEG files.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use gexif::{Direction, RotateOutcome, exif_datetime_to_system_time, format_report, read_exif};

const USAGE: &str = "\
usage: gexif [options] files...

Inspect or adjust the EXIF metadata of JPEG files. Directories given
as arguments are ignored unless --recurse is given.

options:
  --report, -r          display all EXIF fields for each file
                        (the default action, if no other is given)
  --rotate, -O left|right
                        rotate the image 90 degrees by changing the
                        EXIF Orientation value, in place
  --fix-name            rename the file: upper case to lower case,
                        underscores and spaces to '-', 'jpeg' to
                        'jpg'
  --recurse, -R         recurse into directories named as arguments
                        (filtered to *.jpg / *.jpeg; dot-files and
                        backup '~' files are skipped)
  --backup, -b          before modifying a file, copy it to 'name~'
                        (emacs convention; overwrites an existing one)
  --set-time, -s        set the file's modification time from its
                        EXIF DateTimeOriginal (or DateTimeDigitized,
                        or IFD0 DateTime), if present
  --verbose, -v         show details about each action taken
  --help, -h            show this message

With no action option given, --report runs. When more than one
action is given, each file is processed in this order: backup,
rotate, set-time, fix-name, report (so report, if also given,
reflects the final state and the renamed file).
";

struct Opts {
    report: bool,
    rotate: Option<Direction>,
    fix_name: bool,
    recurse: bool,
    backup: bool,
    set_time: bool,
    verbose: bool,
    files: Vec<PathBuf>,
}

fn parse_args() -> Result<Opts, lexopt::Error> {
    use lexopt::prelude::*;
    let mut o = Opts {
        report: false,
        rotate: None,
        fix_name: false,
        recurse: false,
        backup: false,
        set_time: false,
        verbose: false,
        files: Vec::new(),
    };
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Long("report") | Short('r') => o.report = true,
            Long("rotate") | Short('O') => {
                let v = p.value()?.string()?;
                o.rotate = Some(match v.as_str() {
                    "left" => Direction::Left,
                    "right" => Direction::Right,
                    _ => return Err(lexopt::Error::from("--rotate wants 'left' or 'right'")),
                });
            }
            Long("fix-name") => o.fix_name = true,
            Long("recurse") | Short('R') => o.recurse = true,
            Long("backup") | Short('b') => o.backup = true,
            Long("set-time") | Short('s') => o.set_time = true,
            Long("verbose") | Short('v') => o.verbose = true,
            Long("help") | Short('h') => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            Value(v) => o.files.push(PathBuf::from(v)),
            _ => return Err(arg.unexpected()),
        }
    }
    if !o.report && o.rotate.is_none() && !o.set_time && !o.fix_name {
        o.report = true;
    }
    Ok(o)
}

/// Files gexif will walk into when recursing.
fn is_recurse_target(path: &Path) -> bool {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return false,
    };
    if name.starts_with('.') || name.ends_with('~') {
        return false;
    }
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("jpg") | Some("jpeg")
    )
}

fn collect(path: &Path, recurse: bool, verbose: bool, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        if !recurse {
            if verbose {
                eprintln!("gexif: {}: skipping directory (use --recurse)", path.display());
            }
            return;
        }
        if verbose {
            eprintln!("gexif: {}: recursing into directory", path.display());
        }
        let Ok(rd) = fs::read_dir(path) else {
            eprintln!("gexif: {}: cannot read directory", path.display());
            return;
        };
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        children.sort();
        for child in children {
            if child.is_dir() {
                collect(&child, recurse, verbose, out);
            } else if is_recurse_target(&child) {
                out.push(child);
            }
        }
        return;
    }
    out.push(path.to_path_buf());
}

fn backup(path: &Path, verbose: bool) -> bool {
    let mut bak = path.as_os_str().to_os_string();
    bak.push("~");
    let bak = PathBuf::from(bak);
    if verbose {
        eprintln!("gexif: {}: backing up to {}", path.display(), bak.display());
    }
    if let Err(e) = fs::copy(path, &bak) {
        eprintln!("gexif: {}: backup failed: {e}", path.display());
        return false;
    }
    true
}

fn do_rotate(path: &Path, dir: Direction, verbose: bool) -> bool {
    match gexif::rotate_orientation_in_place(path, dir) {
        Ok(RotateOutcome::Rotated { from, to }) => {
            if verbose {
                eprintln!("gexif: {}: orientation {from} -> {to}", path.display());
            }
            true
        }
        Ok(RotateOutcome::NoOrientationTag) => {
            eprintln!("gexif: {}: no Orientation tag present, not rotated", path.display());
            false
        }
        Err(e) => {
            eprintln!("gexif: {}: {e}", path.display());
            false
        }
    }
}

fn do_set_time(path: &Path, verbose: bool) -> bool {
    let data = match read_exif(path) {
        Ok(Some(d)) => d,
        Ok(None) => {
            eprintln!("gexif: {}: no EXIF data, not setting time", path.display());
            return false;
        }
        Err(e) => {
            eprintln!("gexif: {}: {e}", path.display());
            return false;
        }
    };
    let Some(when) = data.creation_time() else {
        eprintln!("gexif: {}: no creation time in EXIF data", path.display());
        return false;
    };
    let Some(t) = exif_datetime_to_system_time(when) else {
        eprintln!("gexif: {}: unparseable EXIF date '{when}'", path.display());
        return false;
    };
    let f = match fs::OpenOptions::new().write(true).open(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("gexif: {}: {e}", path.display());
            return false;
        }
    };
    if let Err(e) = f.set_modified(t) {
        eprintln!("gexif: {}: {e}", path.display());
        return false;
    }
    if verbose {
        eprintln!("gexif: {}: set modification time to {when}", path.display());
    }
    true
}

/// Apply the --fix-name transform to a bare file name: upper case to
/// lower case, underscores and spaces to '-', 'jpeg' to 'jpg'.
fn fixed_name(name: &str) -> String {
    name.to_lowercase().replace([' ', '_'], "-").replace("jpeg", "jpg")
}

/// Rename `path` per `fixed_name`, unless the name is already fixed.
/// Refuses to overwrite an existing, different file; tolerates the
/// case-only rename colliding with itself on a case-insensitive
/// filesystem.
fn do_fix_name(path: &Path, verbose: bool) -> Option<PathBuf> {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        eprintln!("gexif: {}: non-UTF-8 name, not renaming", path.display());
        return None;
    };
    let new_name = fixed_name(name);
    if new_name == name {
        return Some(path.to_path_buf());
    }
    let new_path = path.with_file_name(&new_name);

    if new_path.exists() {
        let same = fs::metadata(path)
            .and_then(|a| Ok((a, fs::metadata(&new_path)?)))
            .map(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
            .unwrap_or(false);
        if !same {
            eprintln!("gexif: {}: {} already exists, not renaming", path.display(), new_path.display());
            return None;
        }
    }

    if let Err(e) = fs::rename(path, &new_path) {
        eprintln!("gexif: {}: rename to {}: {e}", path.display(), new_path.display());
        return None;
    }
    if verbose {
        eprintln!("gexif: {} -> {}", path.display(), new_path.display());
    }
    Some(new_path)
}

fn do_report(path: &Path) -> bool {
    match read_exif(path) {
        Ok(Some(data)) => {
            print!("{}", format_report(&path.display().to_string(), &data));
            true
        }
        Ok(None) => {
            eprintln!("gexif: {}: no EXIF data", path.display());
            false
        }
        Err(e) => {
            eprintln!("gexif: {}: {e}", path.display());
            false
        }
    }
}

fn main() -> ExitCode {
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("gexif: {e}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };

    if opts.files.is_empty() {
        eprintln!("gexif: no files given\n\n{USAGE}");
        return ExitCode::FAILURE;
    }
    let mut files = Vec::new();
    for arg in &opts.files {
        collect(arg, opts.recurse, opts.verbose, &mut files);
    }

    let mut had_error = false;
    for orig in &files {
        if !orig.exists() {
            eprintln!("gexif: {}: not found", orig.display());
            had_error = true;
            continue;
        }

        let modifies = opts.rotate.is_some() || opts.set_time || opts.fix_name;
        if opts.backup && modifies && !backup(orig, opts.verbose) {
            had_error = true;
            continue;
        }

        let mut path = orig.clone();
        let mut ok = true;
        if let Some(dir) = opts.rotate {
            ok &= do_rotate(&path, dir, opts.verbose);
        }
        if opts.set_time {
            ok &= do_set_time(&path, opts.verbose);
        }
        if opts.fix_name {
            match do_fix_name(&path, opts.verbose) {
                Some(new_path) => path = new_path,
                None => ok = false,
            }
        }
        if opts.report {
            ok &= do_report(&path);
        }
        had_error |= !ok;
    }

    if had_error { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}
