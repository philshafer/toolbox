//! gexif: read and patch EXIF metadata embedded in JPEG files.
//!
//! This only understands the EXIF/TIFF structure well enough to list
//! fields, read the Orientation and DateTime tags, and overwrite the
//! Orientation value in place. It does not decode or re-encode image
//! pixels.

mod datetime;
mod report;
mod rotate;
mod tags;

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

pub use datetime::exif_datetime_to_system_time;
pub use report::format_report;
pub use rotate::{Direction, RotateOutcome, rotate_orientation_in_place};

/// Tag numbers used in this module (IFD0 and the Exif sub-IFD share a
/// namespace with the TIFF spec; GPS has its own, separate table).
pub const TAG_ORIENTATION: u16 = 0x0112;
pub const TAG_EXIF_OFFSET: u16 = 0x8769;
pub const TAG_GPS_OFFSET: u16 = 0x8825;
pub const TAG_DATE_TIME: u16 = 0x0132; // IFD0: file change date/time
pub const TAG_DATE_TIME_ORIGINAL: u16 = 0x9003; // Exif sub-IFD
pub const TAG_DATE_TIME_DIGITIZED: u16 = 0x9004; // Exif sub-IFD

#[derive(Debug)]
pub enum ExifError {
    Io(io::Error),
    NotJpeg,
    Truncated,
}

impl fmt::Display for ExifError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExifError::Io(e) => write!(f, "{e}"),
            ExifError::NotJpeg => write!(f, "not a JPEG file"),
            ExifError::Truncated => write!(f, "truncated or malformed EXIF data"),
        }
    }
}

impl std::error::Error for ExifError {}

impl From<io::Error> for ExifError {
    fn from(e: io::Error) -> Self {
        ExifError::Io(e)
    }
}

/// A decoded EXIF entry value. Rationals keep (numerator, denominator)
/// rather than collapsing to f64, since the raw form is often clearer
/// (and always exact) in a report.
#[derive(Debug, Clone)]
pub enum Value {
    Byte(Vec<u8>),
    Ascii(String),
    Short(Vec<u16>),
    Long(Vec<u32>),
    Rational(Vec<(u32, u32)>),
    SRational(Vec<(i32, i32)>),
    Undefined(Vec<u8>),
    Unknown(Vec<u8>),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn join<T: fmt::Display>(vals: &[T]) -> String {
            vals.iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
        match self {
            Value::Byte(v) => write!(f, "{}", join(v)),
            Value::Ascii(s) => write!(f, "{s}"),
            Value::Short(v) => write!(f, "{}", join(v)),
            Value::Long(v) => write!(f, "{}", join(v)),
            Value::Rational(v) => write!(
                f,
                "{}",
                v.iter()
                    .map(|(n, d)| format!("{n}/{d}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::SRational(v) => write!(
                f,
                "{}",
                v.iter()
                    .map(|(n, d)| format!("{n}/{d}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Undefined(v) | Value::Unknown(v) => {
                if v.len() > 16 {
                    write!(f, "<{} bytes>", v.len())
                } else {
                    write!(f, "{v:02x?}")
                }
            }
        }
    }
}

/// One decoded IFD entry, plus where its inline value field lives in
/// the file (used to patch Orientation in place).
#[derive(Debug, Clone)]
pub struct Entry {
    pub tag: u16,
    pub type_code: u16,
    pub count: u32,
    pub value: Value,
    /// Absolute file offset of this entry's 4-byte value/offset field.
    pub value_field_offset: usize,
}

/// All EXIF data gexif knows how to read out of a JPEG file.
pub struct ExifData {
    pub little_endian: bool,
    pub ifd0: Vec<Entry>,
    pub exif_ifd: Vec<Entry>,
    pub gps_ifd: Vec<Entry>,
}

fn find_entry(entries: &[Entry], tag: u16) -> Option<&Entry> {
    entries.iter().find(|e| e.tag == tag)
}

fn ascii_value(e: &Entry) -> Option<&str> {
    match &e.value {
        Value::Ascii(s) => Some(s.as_str()),
        _ => None,
    }
}

impl ExifData {
    pub fn find<'a>(&self, entries: &'a [Entry], tag: u16) -> Option<&'a Entry> {
        find_entry(entries, tag)
    }

    pub fn orientation(&self) -> Option<u16> {
        match &find_entry(&self.ifd0, TAG_ORIENTATION)?.value {
            Value::Short(v) => v.first().copied(),
            _ => None,
        }
    }

    /// The EXIF field gexif treats as the image's "creation time":
    /// DateTimeOriginal, falling back to DateTimeDigitized, then the
    /// IFD0 DateTime (file change date/time) if neither is present.
    pub fn creation_time(&self) -> Option<&str> {
        find_entry(&self.exif_ifd, TAG_DATE_TIME_ORIGINAL)
            .and_then(ascii_value)
            .or_else(|| find_entry(&self.exif_ifd, TAG_DATE_TIME_DIGITIZED).and_then(ascii_value))
            .or_else(|| find_entry(&self.ifd0, TAG_DATE_TIME).and_then(ascii_value))
    }
}

struct Reader<'a> {
    data: &'a [u8],
    le: bool,
}

impl<'a> Reader<'a> {
    fn u16(&self, off: usize) -> Result<u16, ExifError> {
        let b = self.data.get(off..off + 2).ok_or(ExifError::Truncated)?;
        Ok(if self.le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    }

    fn u32(&self, off: usize) -> Result<u32, ExifError> {
        let b = self.data.get(off..off + 4).ok_or(ExifError::Truncated)?;
        Ok(if self.le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    }

    fn i32(&self, off: usize) -> Result<i32, ExifError> {
        Ok(self.u32(off)? as i32)
    }

    fn slice(&self, off: usize, len: usize) -> Result<&'a [u8], ExifError> {
        self.data.get(off..off + len).ok_or(ExifError::Truncated)
    }
}

/// Byte size of one value of the given TIFF type, or 0 if unknown.
fn type_size(type_code: u16) -> usize {
    match type_code {
        1 | 2 | 6 | 7 => 1,       // BYTE, ASCII, SBYTE, UNDEFINED
        3 | 8 => 2,               // SHORT, SSHORT
        4 | 9 | 11 => 4,          // LONG, SLONG, FLOAT
        5 | 10 | 12 => 8,         // RATIONAL, SRATIONAL, DOUBLE
        _ => 0,
    }
}

fn decode_entry(r: &Reader, tiff_start: usize, entry_offset: usize) -> Result<Entry, ExifError> {
    let tag = r.u16(entry_offset)?;
    let type_code = r.u16(entry_offset + 2)?;
    let count = r.u32(entry_offset + 4)?;
    let value_field_offset = entry_offset + 8;

    let elem_size = type_size(type_code);
    let total = elem_size.checked_mul(count as usize).ok_or(ExifError::Truncated)?;

    // Values of 4 bytes or less are stored inline, left-justified, in
    // the 4-byte value field; larger values are stored elsewhere and
    // the field instead holds a tiff-relative offset to them.
    let data_start = if total <= 4 || elem_size == 0 {
        value_field_offset
    } else {
        tiff_start + r.u32(value_field_offset)? as usize
    };

    let value = match type_code {
        1 => Value::Byte(r.slice(data_start, count as usize)?.to_vec()),
        2 => {
            let raw = r.slice(data_start, count as usize)?;
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            Value::Ascii(String::from_utf8_lossy(&raw[..end]).into_owned())
        }
        3 => {
            let mut v = Vec::with_capacity(count as usize);
            for i in 0..count as usize {
                v.push(r.u16(data_start + i * 2)?);
            }
            Value::Short(v)
        }
        4 => {
            let mut v = Vec::with_capacity(count as usize);
            for i in 0..count as usize {
                v.push(r.u32(data_start + i * 4)?);
            }
            Value::Long(v)
        }
        5 => {
            let mut v = Vec::with_capacity(count as usize);
            for i in 0..count as usize {
                let n = r.u32(data_start + i * 8)?;
                let d = r.u32(data_start + i * 8 + 4)?;
                v.push((n, d));
            }
            Value::Rational(v)
        }
        10 => {
            let mut v = Vec::with_capacity(count as usize);
            for i in 0..count as usize {
                let n = r.i32(data_start + i * 8)?;
                let d = r.i32(data_start + i * 8 + 4)?;
                v.push((n, d));
            }
            Value::SRational(v)
        }
        7 => Value::Undefined(r.slice(data_start, count as usize)?.to_vec()),
        _ => Value::Unknown(r.slice(data_start, total.min(64))?.to_vec()),
    };

    Ok(Entry {
        tag,
        type_code,
        count,
        value,
        value_field_offset,
    })
}

/// Parse one IFD at `tiff_start + ifd_offset`. Returns its entries and
/// the tiff-relative offset of the next IFD (0 if there is none).
fn parse_ifd(r: &Reader, tiff_start: usize, ifd_offset: u32) -> Result<(Vec<Entry>, u32), ExifError> {
    let ifd_start = tiff_start + ifd_offset as usize;
    let count = r.u16(ifd_start)?;
    let mut entries = Vec::with_capacity(count as usize);
    for i in 0..count as usize {
        let entry_offset = ifd_start + 2 + i * 12;
        entries.push(decode_entry(r, tiff_start, entry_offset)?);
    }
    let next_ifd = r.u32(ifd_start + 2 + count as usize * 12)?;
    Ok((entries, next_ifd))
}

/// Locate the first APP1 "Exif\0\0" segment in a JPEG and return its
/// payload's byte range within `data` (the range starts at the TIFF
/// header, i.e. just after "Exif\0\0").
fn find_exif_segment(data: &[u8]) -> Result<Option<(usize, usize)>, ExifError> {
    if data.get(0..2) != Some(&[0xFF, 0xD8]) {
        return Err(ExifError::NotJpeg);
    }
    let mut pos = 2usize;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            break;
        }
        let marker = data[pos + 1];
        // Markers with no payload (stand-alone).
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }
        if marker == 0xD9 {
            break; // end of image
        }
        let seg_len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        if seg_len < 2 {
            return Err(ExifError::Truncated);
        }
        if marker == 0xE1 {
            let payload_start = pos + 4;
            let payload_end = pos + 2 + seg_len;
            if payload_end > data.len() {
                return Err(ExifError::Truncated);
            }
            if data.get(payload_start..payload_start + 6) == Some(b"Exif\0\0") {
                return Ok(Some((payload_start + 6, payload_end)));
            }
        }
        if marker == 0xDA {
            break; // start of scan: no more header segments follow
        }
        pos += 2 + seg_len;
    }
    Ok(None)
}

/// Read and decode the EXIF metadata from a JPEG file, if present.
pub fn read_exif(path: &Path) -> Result<Option<ExifData>, ExifError> {
    let data = fs::read(path)?;
    let Some((tiff_start, _tiff_end)) = find_exif_segment(&data)? else {
        return Ok(None);
    };

    let byte_order = data.get(tiff_start..tiff_start + 2).ok_or(ExifError::Truncated)?;
    let le = match byte_order {
        b"II" => true,
        b"MM" => false,
        _ => return Err(ExifError::Truncated),
    };
    let r = Reader { data: &data, le };

    let magic = r.u16(tiff_start + 2)?;
    if magic != 42 {
        return Err(ExifError::Truncated);
    }
    let ifd0_offset = r.u32(tiff_start + 4)?;
    let (ifd0, _next) = parse_ifd(&r, tiff_start, ifd0_offset)?;

    let exif_ifd = match ifd0
        .iter()
        .find(|e| e.tag == TAG_EXIF_OFFSET)
        .and_then(|e| match &e.value {
            Value::Long(v) => v.first().copied(),
            _ => None,
        }) {
        Some(off) => parse_ifd(&r, tiff_start, off)?.0,
        None => Vec::new(),
    };

    let gps_ifd = match ifd0
        .iter()
        .find(|e| e.tag == TAG_GPS_OFFSET)
        .and_then(|e| match &e.value {
            Value::Long(v) => v.first().copied(),
            _ => None,
        }) {
        Some(off) => parse_ifd(&r, tiff_start, off)?.0,
        None => Vec::new(),
    };

    Ok(Some(ExifData {
        little_endian: le,
        ifd0,
        exif_ifd,
        gps_ifd,
    }))
}
