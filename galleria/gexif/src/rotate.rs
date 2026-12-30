//! Rewriting the EXIF Orientation value in place, without touching
//! any other byte of the file.

use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use crate::{ExifError, TAG_ORIENTATION, Value, read_exif};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
}

/// Orientation -> new orientation when rotating the displayed image
/// 90 degrees clockwise ("right"), preserving any existing mirroring.
/// This is the standard dihedral-group table used by exiftran/jhead.
const ROTATE_RIGHT: [u16; 9] = [0, 6, 7, 8, 5, 2, 3, 4, 1];
// index:                       0  1  2  3  4  5  6  7  8

fn rotate_right(o: u16) -> Option<u16> {
    ROTATE_RIGHT.get(o as usize).copied().filter(|&v| v != 0)
}

fn rotate_left(o: u16) -> Option<u16> {
    // The inverse permutation of ROTATE_RIGHT.
    (1..=8).find(|&candidate| rotate_right(candidate) == Some(o))
}

pub enum RotateOutcome {
    Rotated { from: u16, to: u16 },
    NoOrientationTag,
}

/// Rotate the image 90 degrees left or right by patching the 2-byte
/// Orientation value already present in the file's EXIF data. The
/// file is modified in place: only those 2 bytes are rewritten, so
/// its size and every other byte are unchanged.
pub fn rotate_orientation_in_place(path: &Path, dir: Direction) -> Result<RotateOutcome, ExifError> {
    let Some(data) = read_exif(path)? else {
        return Err(ExifError::NotJpeg);
    };
    let Some(entry) = data.ifd0.iter().find(|e| e.tag == TAG_ORIENTATION) else {
        return Ok(RotateOutcome::NoOrientationTag);
    };
    let Value::Short(v) = &entry.value else {
        return Ok(RotateOutcome::NoOrientationTag);
    };
    let Some(&current) = v.first() else {
        return Ok(RotateOutcome::NoOrientationTag);
    };

    let new_value = match dir {
        Direction::Right => rotate_right(current),
        Direction::Left => rotate_left(current),
    }
    .unwrap_or(current);

    let bytes = if data.little_endian {
        new_value.to_le_bytes()
    } else {
        new_value.to_be_bytes()
    };

    let mut f = OpenOptions::new().write(true).open(path)?;
    f.seek(SeekFrom::Start(entry.value_field_offset as u64))?;
    f.write_all(&bytes)?;

    Ok(RotateOutcome::Rotated {
        from: current,
        to: new_value,
    })
}
