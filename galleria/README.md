# galleria

Browse a hierarchy of image directories from a web browser.

    cargo build --release
    ./target/release/galleria [--dir DIR] [--bind ADDR] [--port N] [--hidden] [ROOT]

`--dir DIR` (or a bare ROOT argument) sets the directory to serve;
the default is the current directory.

Then open http://127.0.0.1:8080/.

## Directory view

- A directory with no images lists its subdirectories and files by
  name.  Selecting a directory enters it; selecting a file shows it
  (text files as plain text, others as the browser chooses).
- A directory with images lists its subdirectories, then its images
  (no thumbnails) sorted by modification time, newest first.  Other
  files in that directory are not shown.
- Returning from display mode highlights the last image you viewed.

## Display mode

| Key / action                          | Effect                         |
|---------------------------------------|--------------------------------|
| click                                 | toggle fit-to-window and 1:1   |
| cmd-plus / cmd-minus                  | zoom in / out (about 25%)      |
| cmd-0                                 | back to fit-to-window          |
| right, down, page down, space         | next image                     |
| left, up, page up, tab, shift-space   | previous image                 |
| home / end                            | first / last image             |
| escape, backspace, browser Back       | back to the directory list     |
| i                                     | pin or unpin the info bar      |

Zoom is reset when moving to another image or back to the list.
Moving between images replaces the browser history entry, so Back
always returns to the list.

## Notes

- Dot files and dot directories are hidden (and refused) unless
  `--hidden` is given.
- Symlinks are treated like the files or directories they point to,
  even when the target is outside ROOT.  Dangling links are not shown.
- Image types: jpg, jpeg, png, apng, gif, webp, avif, bmp, svg, ico.
- The front end (`static/`) is compiled into the binary.
