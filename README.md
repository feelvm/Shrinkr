# Shrinkr

**Shrink video. Shrink images. Convert anything.**

Shrinkr is a fast, batch-friendly media compressor and converter for Windows,
macOS and Linux, with a desktop GUI and a headless CLI. It encodes with your
GPU when available — NVIDIA NVENC, Apple VideoToolbox, Intel Quick Sync or AMD
AMF, including AV1 on supported hardware — and falls back to CPU encoders
automatically. Built in Rust on FFmpeg.

<p align="center">
  <a href="docs/screenshots/shrink.png"><img src="docs/screenshots/shrink.png" alt="Shrinkr's Shrink page: a batch of videos and photos with resolution, size, estimated output and percentage saved" width="860"></a>
</p>

## What it does

- **Shrink** videos and still images in batches. One quality slider, automatic
  hardware selection, resolution policies, target-size mode (`400MB`, `2x`),
  and audio-only passes.
- **Preserve quality** (GUI default): samples the source, picks the strongest
  quality setting that clears a strict SSIM gate, then verifies the complete
  output before keeping it. If it fails, the original stays.
- **Convert** video, audio, images and subtitles, plus documents through
  LibreOffice. Copy-first: remux when possible, re-encode only when needed.
- **Optimize** PDFs (lossless / balanced / small) and losslessly recompress
  PNG/JPEG without touching a pixel.
- **Benchmark** the encoders on your machine and calibrate future size
  estimates to your GPU.
- **Safe by default**: encode to a temp file, re-probe and verify, then place.
  Originals are kept unless you ask to replace them.
- **Persistent settings, queue and history**: pipeline picks, muted codecs and
  tab options survive restarts. An interrupted batch is checkpointed and
  offered on the next launch as a restored queue with Resume and Discard.
  Successfully shrunk files are fingerprinted by path, size and modified time
  so folder scans skip unchanged inputs instead of re-applying a lossy encode.
  The **History** tab lists every processed file since installation with its
  folder, size and age, plus the total space those runs saved, and can be
  cleared there. *Skip files → Already processed* in Shrink's settings turns
  the skip off.

## Install

Grab the latest [release](https://github.com/feelvm/Shrinkr/releases). No
dependencies are required for core functionality: the archives bundle `ffmpeg`
and `ffprobe`. A GPU driver enables hardware encoding; LibreOffice is only
needed for document conversion.

| Platform | Download |
| --- | --- |
| Windows x64 | `Shrinkr-Setup-<version>-x64.exe` (installer) or `shrinkr-x86_64-pc-windows-msvc.zip` (portable) |
| macOS (Apple Silicon) | `shrinkr-aarch64-apple-darwin.dmg` or `.zip` |
| Linux x64 | `shrinkr-x86_64-unknown-linux-gnu.zip` |

- **Windows**: the installer is per-user (no admin prompt) and unsigned, so
  SmartScreen may ask for confirmation (*More info → Run anyway*).
- **macOS**: builds are not notarized. Right-click the app and choose *Open*,
  or run `xattr -cr .` inside the unzipped folder.
- **Linux**: the GUI needs WebKitGTK 4.1 and GTK 3 at runtime
  (`sudo apt install libwebkitgtk-4.1-0 libgtk-3-0` on Debian/Ubuntu).
  `shrinkr-cli` has no such requirement.
- **Verify a download**: every release publishes `SHA256SUMS.txt`, and the
  self-update archives carry an embedded signature the app checks before
  installing. The bundled `ffmpeg`/`ffprobe` are pinned and checksum-verified
  builds (`FFMPEG-PINS.sha256`).

> **Updating from v1.6.0 or earlier:** those builds shipped a broken in-app
> updater — it saved the release archive under the GitHub asset id, so the
> signature check rejected it as a plain file. Install **v1.6.1** once by
> hand (installer or portable archive); in-app updates work from v1.6.1
> onward.

## Quick start

Launch Shrinkr, pick a page on the left, and drop files or folders onto the
window. Settings sit on the right; the bar along the bottom starts the job and
shows its progress.

| Page | Purpose |
| --- | --- |
| **Shrink** | Compress videos and images. *Benchmark encoders on this machine* sits under the file list |
| **Convert** | Change file types |
| **Optimize** | Shrink PDFs, losslessly optimize PNG/JPEG |
| **History** | Every file shrunk since installation and the space saved |

The CLI drives the same pipeline:

```sh
# Shrink a folder in place; originals are deleted only after verified encodes
shrinkr-cli --shrink D:\Videos --replace

# Hit a size target
shrinkr-cli --shrink movie.mkv --target 400MB

# Force encoder, quality and resolution
shrinkr-cli --shrink . --backend av1 --cq 30 --scale 1080p

# Shrink PDFs and losslessly optimize PNG/JPEG in one pass
shrinkr-cli --optimize D:\Docs --pdf-level balanced

# Inspect without encoding
shrinkr-cli --probe file.mkv
shrinkr-cli --caps
shrinkr-cli --shrink D:\Videos --dry-run
```

Run `shrinkr-cli --help` for every flag.

## Screenshots

**Convert** — change file types row by row. Streams are copied when the new
container allows it and re-encoded only when they have to be.

<p>
  <a href="docs/screenshots/convert.png"><img src="docs/screenshots/convert.png" alt="Convert page with video, audio, image and subtitle files and per-row target formats" width="860"></a>
</p>

**Optimize** — shrink PDFs and losslessly recompress PNG and JPEG files. The
summary strip reports what the last run saved.

<p>
  <a href="docs/screenshots/optimize.png"><img src="docs/screenshots/optimize.png" alt="Optimize page showing a finished PDF and image optimization run with per-file savings" width="860"></a>
</p>

**History** — every file shrunk since installation, its folder, size and age,
plus the total space those runs gave back.

<p>
  <a href="docs/screenshots/history.png"><img src="docs/screenshots/history.png" alt="History page showing 2.37 GB saved across 20 files" width="860"></a>
</p>

## Documentation

- **[Technical deep dive](TECHNICAL.md)** — architecture, encoder ladder,
  capability detection, quality search and verification, target solver, film
  grain, image and PDF internals, benchmark calibration, and release
  engineering.
- [Full CLI reference](TECHNICAL.md#cli-reference)
- [Troubleshooting](TECHNICAL.md#troubleshooting)

## Build from source

A stable [Rust](https://rustup.rs) toolchain is required. At runtime you also
need `ffmpeg` on `PATH` or next to the binary.

```sh
git clone https://github.com/feelvm/shrinkr.git
cd shrinkr
cargo build --release -p shrinkr
cargo build --release -p shrinkr-cli
```

Binaries land in `target/release/`. For the Windows installer, run
`./installer/windows/build-installer.ps1`; it builds the native setup exe and
its uninstaller from `installer/windows` (no Inno Setup required).

## Project layout

| Crate | Purpose |
| --- | --- |
| `core` (`shrinkr-core`) | UI-agnostic engine |
| `dioxus-app` (`shrinkr`) | Dioxus desktop GUI |
| `cli` (`shrinkr-cli`) | Headless CLI |

Releases are cut by tagging `v0.x.y`; GitHub Actions builds and publishes the
platform archives, the Windows installer and the macOS DMG.

## License

Copyright (C) 2026 feelvm

Shrinkr is free software: you can redistribute it and/or modify it under the
terms of the **GNU General Public License, version 3** as published by the Free
Software Foundation. It is distributed in the hope that it will be useful, but
**without any warranty**; without even the implied warranty of
merchantability or fitness for a particular purpose. See the
[GNU General Public License](LICENSE) for the full terms.

Shrinkr is built on FFmpeg; the bundled `ffmpeg`/`ffprobe` builds and their
licensing are described in [FFMPEG-NOTES.txt](FFMPEG-NOTES.txt).
