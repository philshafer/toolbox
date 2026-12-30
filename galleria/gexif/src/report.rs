//! Formatting an ExifData as a human-readable report.

use std::fmt::Write as _;

use crate::{Entry, ExifData, TAG_ORIENTATION, Value, tags};

fn write_entries(out: &mut String, entries: &[Entry], name_of: impl Fn(u16) -> Option<&'static str>) {
    for e in entries {
        let name = name_of(e.tag)
            .map(str::to_string)
            .unwrap_or_else(|| format!("0x{:04X}", e.tag));
        let _ = writeln!(out, "  {name}: {}", e.value);
        if e.tag == TAG_ORIENTATION
            && let Value::Short(v) = &e.value
            && let Some(&o) = v.first()
        {
            let _ = writeln!(out, "    ({})", tags::orientation_meaning(o));
        }
    }
}

pub fn format_report(filename: &str, data: &ExifData) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{filename}:");
    let _ = writeln!(
        out,
        "  byte order: {}",
        if data.little_endian { "little-endian (II)" } else { "big-endian (MM)" }
    );
    write_entries(&mut out, &data.ifd0, tags::name);
    if !data.exif_ifd.is_empty() {
        let _ = writeln!(out, "  -- Exif sub-IFD --");
        write_entries(&mut out, &data.exif_ifd, tags::name);
    }
    if !data.gps_ifd.is_empty() {
        let _ = writeln!(out, "  -- GPS IFD --");
        write_entries(&mut out, &data.gps_ifd, tags::gps_name);
    }
    out
}
