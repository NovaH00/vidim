# vidim

A keyboard-driven terminal video editor with a vim-like modal interface.

`vidim` lets you stage local edits on the source timeline, preview them inline in the terminal, and export the compiled edit as a single ffmpeg pass.

## Features

- Modal editing: normal mode + edit/selection mode
- Frame-accurate source navigation with hold-repeat support
- Local edits scoped to source ranges: cut, speed, volume, crop, resize
- Last-write-wins overlap resolution for same-kind edits
- Undo (`u`) for applied edits and deletions
- Timeline view with one row per applied operation and scrollable stack
- Live inline preview using the cached source proxy
- In-terminal playback of the edited timeline (`Enter`)
- Background export with live progress in the bottom command row
- Export progress and file metadata panels
- Full-screen `:help`

## Requirements

- Rust (edition 2024)
- `ffmpeg` and `ffprobe` available in `PATH`
- A terminal with truecolor and inline image support; WezTerm is the tested target (uses iTerm2 inline image protocol)
- Unix-like OS (uses `libc` poll for terminal cell-size query; falls back to 8x16 cells)

## Build

```bash
cargo build --release
```

Binary: `target/release/vidim`

## Usage

```bash
vidim [video] [proxy_height]
```

- `video`: input path, default `video.mkv`
- `proxy_height`: cached preview proxy max height, default `720`
- Cache directory: `.vidim-cache` in the working directory, or set `VIDIM_CACHE=/path`

The first launch builds a cached low-resolution proxy next to the cache directory; later launches reuse it.

## Interface

Top area:

- Left panel: VIDEO metadata (file, format, resolution, codecs, duration, bitrate) and EXPORT metadata (output duration, encoder settings, effect count)
- Right panel: bordered preview with section-aware border color

Bottom area:

- Timeline: fixed `SRC` master row + up to 10 operation rows (scrollable)
- Status bar: mode, current/total time, selection info in edit mode
- Command/message row: `:` prompt, status messages, export progress

`j` / `k` select the next/previous operation row and auto-scroll the timeline.

## Normal mode

| Key | Action |
| --- | --- |
| `h` / `l` | Previous / next frame |
| `N` + `h` / `l` | Jump `N` frames backward / forward |
| `b` / `e` | Back / forward 1 second |
| `N` + `b` / `e` | Jump `N` seconds backward / forward |
| `gh` / `gl` | Jump to previous / next effective section boundary |
| `j` / `k` | Select next / previous operation row (scrolls timeline) |
| `v` | Enter edit mode, set first anchor |
| `dd` | Delete selected operation row |
| `u` | Undo last edit/delete |
| `Enter` | Play edited preview inline; any key stops |
| `:` | Open command prompt at bottom row |
| `q` | Quit |
| `Ctrl-C` | Force quit |

While an export is running, all input is ignored except `Ctrl-C`.

## Edit mode

Press `v` to set the first anchor at the current cursor position, then move the cursor to set the second anchor using navigation keys.

Selection is unordered: the resulting range is always `min(anchor, cursor) .. max(anchor, cursor)`.

| Key | Action |
| --- | --- |
| `h/l`, `b/e`, `gh/gl`, count prefixes | Move second anchor |
| `Esc` | Cancel selection |
| `:cut` | Cut the selected range |
| `:speed <factor>` | Change playback speed over the selected range |
| `:volume <gain_db>` | Adjust audio gain in dB over the selected range |
| `:crop <x> <y> <width> <height>` | Crop the selected range |
| `:resize <height>` | Resize height, width computed from source aspect ratio |
| `:resize <width> <height>` | Resize to explicit dimensions |

## Commands (`:` prompt)

| Command | Action |
| --- | --- |
| `:12` | Jump to `00:00:12` |
| `:300` | Jump to `00:05:00` |
| `:mm:ss` | Jump to minutes:seconds |
| `:hh:mm:ss` | Jump to hours:minutes:seconds |
| `:w <file>` | Export edited video to file |
| `:wq <file>` | Export and quit |
| `:help` | Open full-screen help (`j/k` scroll, `Esc`/`q` close) |
| `:q` | Quit |

`<file>` is required for `:w` and `:wq`.

## License

MIT License — see [LICENSE](LICENSE).

Copyright (c) 2026 NovaH00
