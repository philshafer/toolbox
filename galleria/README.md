# galleria

Browse a hierarchy of image directories from a web browser.

    cargo build --release
    ./target/release/galleria [--dir DIR] [--bind ADDR] [--port N] [--hidden]
                              [--config FILE] [--show-time] [ROOT]

`--dir DIR` (or a bare ROOT argument) sets the directory to serve;
the default is the current directory.

Then open http://127.0.0.1:8080/.

## Directory view

- A directory with no images or videos lists its subdirectories and
  files by name.  Selecting a directory enters it; selecting a file
  shows it (text files as plain text, others as the browser chooses).
- A directory with images or videos lists its subdirectories, then
  its media files (no thumbnails) sorted by modification time, newest
  first.  Other files in that directory are not shown.
- The Name, Date and Size column headings are buttons that sort the
  listing; selecting the current one again reverses it.  The choice
  lasts for the browser tab's session, and display mode steps through
  the media files in the same order.  Directories always stay above
  files.
- Returning from display mode highlights the last file you viewed.

## Rendered files

Files can be turned into HTML by an external command chosen by
extension.  The configuration (`--config FILE`, default
`~/.config/galleria/render.conf`; see `render.conf` here) has one
renderer per line:

    .rst rst --render --input ${INPUT} --output ${OUTPUT}
    .md markdown --render --input ${INPUT} > ${OUTPUT}

The command is run by `/bin/sh` in the source file's directory, with
`${INPUT}` and `${OUTPUT}` replaced by the quoted file names.  The
output goes to `/tmp/galleria-${USER}/${HASH}/${BASENAME}.html`
(HASH is from the source's full path); files there older than two
weeks are removed at startup.

The file is re-rendered on every request and shown in the current
window.  galleria adds a script to the page that watches the source
file and reloads the page (keeping the scroll position) when it
changes, so saving the file in an editor updates the browser.  If the
command fails, its status and messages are shown instead, on a page
that also reloads when the file changes.

## Display mode

| Key / action                          | Effect                         |
|---------------------------------------|--------------------------------|
| click                                 | toggle fit-to-window and 1:1   |
| cmd-plus / cmd-minus                  | zoom in / out (about 25%)      |
| cmd-0                                 | back to fit-to-window          |
| ctrl-right / ctrl-left                | rotate image right / left      |
| right, down, page down, space         | next image                     |
| left, up, page up, tab, shift-space   | previous image                 |
| home / end                            | first / last image             |
| escape, backspace, browser Back       | back to the directory list     |
| i                                     | pin or unpin the info bar      |

Zoom is reset when moving to another file or back to the list.
Moving between files replaces the browser history entry, so Back
always returns to the list.  Videos play with the browser's native
controls instead of click-to-zoom; the other keys still work.

## Notes

- Dot files and dot directories are hidden (and refused) unless
  `--hidden` is given.
- Files and directories whose name ends in `~` (editor/backup files)
  are always hidden and refused.
- Symlinks are treated like the files or directories they point to,
  even when the target is outside ROOT.  Dangling links are not shown.
- Image types: jpg, jpeg, png, apng, gif, webp, avif, bmp, svg, ico.
- Video types: mp4, m4v, mov, webm.
- The front end (`static/`) is compiled into the binary.
- `--show-time` logs each request's method, path, status and elapsed
  time (through the end of the reply, including any file streamed)
  to stderr.
- Rotating an image (ctrl-right / ctrl-left) backs it up to `name~`
  (overwriting any existing one) and rewrites its EXIF Orientation
  value in place, using the `gexif` library.  Only JPEGs with an
  Orientation tag can be rotated this way.
