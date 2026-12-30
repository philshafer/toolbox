gexif
=====

Inspect and adjust the EXIF metadata of JPEG files.

::

    cargo build --release
    ./target/release/gexif [options] files...

Options
-------

``--report``, ``-r``
    Display all EXIF fields for each file.  This is the default
    action: if no other action is given, ``--report`` runs.

``--rotate``, ``-O`` (``left`` | ``right``)
    Rotate the image 90 degrees by changing the EXIF Orientation
    value, in place.  Only the Orientation value is rewritten (2
    bytes); no other byte of the file, and no pixel data, changes.
    If a file has no Orientation tag, it is reported and skipped.

``--fix-name``
    Rename the file: upper case to lower case, underscores and
    spaces to ``-``, and ``jpeg`` to ``jpg``.  A rename that would
    overwrite a different, existing file is refused.

``--recurse``, ``-R``
    Recurse into directories named as arguments.  Without this
    option, directories are ignored.  While recursing, only ``*.jpg``
    and ``*.jpeg`` files are visited; dot files/directories and
    ``*~`` backup files are skipped.

``--backup``, ``-b``
    Before modifying a file (``--rotate``, ``--set-time`` or
    ``--fix-name``), copy it to ``name~`` (emacs convention; this
    overwrites an existing ``name~``).  Not done for ``--report``,
    since that makes no change.

``--set-time``, ``-s``
    Set the file's modification time from its EXIF creation time:
    ``DateTimeOriginal``, falling back to ``DateTimeDigitized``, then
    the IFD0 ``DateTime`` field, whichever is present first.  EXIF
    datetimes carry no time zone, so the value is taken as UTC.

``--verbose``, ``-v``
    Show details about each action taken.

When more than one action is given, each file is processed in this
order: backup, rotate, set-time, fix-name, report (so ``--report``,
if also given, reflects the final state and the renamed file).

Orientation values
-------------------

The EXIF Orientation tag has eight defined values (1-8), covering
the four 90-degree rotations combined with an optional horizontal
mirror.  ``--rotate`` rotates whichever orientation is already set by
90 degrees, preserving any existing mirroring, using the same
left/right lookup tables as ``exiftran``/``jhead``.

Notes
-----

- Only the EXIF/TIFF structure is parsed; no image pixels are
  decoded or re-encoded.
- ``--report`` covers IFD0, the Exif sub-IFD, and the GPS IFD (when
  present).  It does not descend into IFD1 (the embedded thumbnail's
  own tags).
