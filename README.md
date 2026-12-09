# streamextract

**Download and extract large archives directly to disk — no temporary copy, no double disk usage.**

`streamextract` fetches a remote archive over HTTP in parallel range requests, decompresses it on the fly, and discards the compressed bytes as it goes. You only need free space for the extracted files. Transient connection drops are retried per piece, invisible to the extractor, and interrupted runs can be resumed by re-running the same command (ZIP and download modes resume cleanly; stream mode restarts the stream — see [Resume behaviour](#resume-behaviour)).

![platform](https://img.shields.io/badge/platform-Linux%20%7C%20Windows-blue) ![license](https://img.shields.io/badge/license-MIT-green) ![rust](https://img.shields.io/badge/built%20with-Rust-orange)

## Quick start

### Pre-built binaries

Download the latest build from [Releases](https://github.com/Rofocale11/streamextract/releases/latest):

| Platform | File | Notes |
|---|---|---|
| Linux x86_64 | `streamextract-linux-x86_64` | static (musl), no runtime dependencies |
| Windows x86_64 | `streamextract-windows-x86_64.exe` | built-in libarchive for RAR/7z |

Verify downloads against `SHA256SUMS.txt` in the same release.

### Usage

<pre>
streamextract "&lt;direct-download-link&gt;" "&lt;destination-folder&gt;"
</pre>

```bash
# Linux
./streamextract-linux-x86_64 "https://mirror.example/backup-2026-12.zip" "/data/restores/backup-2026-12"

# Windows (PowerShell / cmd)
.\streamextract-windows-x86_64.exe "https://mirror.example/backup-2026-12.rar" "E:\Archives\backup-2026-12"
```

The destination folder is created if it does not exist. Run with `--help` for a plain-language explanation of every option:

```bash
streamextract --help
```

> The link must be a **direct download link** served by a host that supports HTTP `Range` requests (checked up front — the tool fails immediately with a clear message if not). Web-page share links (e.g. Google Drive, MEGA) are not direct file servers and will not work.

### GUI (Windows)

Double-clicking `streamextract-windows-x86_64.exe` with no arguments opens a small window: paste a link (the file name and size are detected and shown immediately), confirm the destination folder (pre-filled under Downloads, or pick your own with Browse), optionally adjust advanced options (connections, memory buffer, retries, mode, force), and press Start. Progress, speed, ETA, and the current file are shown live, with a log and Cancel/Open-folder controls. Passing arguments on the command line runs the CLI exactly as before.

## Features

- **No double disk usage for ZIP and stream modes** — the archive is never stored on disk; only extracted files are written.
- **Parallel ranged downloads** — multiple connections fetch ahead of the decompressor, so multi-gigabyte archives saturate fast links and NVMe storage.
- **Fault-tolerant** — a dropped connection retries the affected piece (configurable) before the extractor ever sees a gap.
- **Resumable where the format allows it** — ZIP entries are verified (size + CRC32) and skipped on re-run; download mode keeps a resume bitmap.
- **Single-file binaries** — Windows builds include a statically linked libarchive for RAR/7z; ZIP needs no external tools anywhere.
- **Optional GUI on Windows** — double-click to open, paste link, choose folder, Start.
- **Live terminal dashboard** — filename, progress bar, speed (current/average), ETA, elapsed time, and current file — with a plain single-line fallback when output is piped.

## How it works

| Mode | Formats | Peak disk | Parallel | On a permanently dropped connection |
|---|---|---|---|---|
| `zip` (auto) | ZIP, ZIP64 | extracted tree + ≤ 1 entry | per entry | **Resume:** completed files verified and skipped |
| `stream` (auto) | RAR, 7z, tar, tar.gz, … (via libarchive) | extracted tree only; bounded RAM window (default 256 MiB) | ranged prefetch ahead of decoder | Restart stream from byte 0 (files already written are overwritten) |
| `download` | any | archive + extracted (temp file deleted after) | yes | **Resume:** finished 8 MiB chunks kept (bitmap sidecar) |

**ZIP** entries are independent and located via the central directory, so each entry's compressed bytes can be fetched on demand with `Range` requests, decompressed, verified, and discarded.

**Stream mode** exists for sequentially-decoded formats. A *solid* RAR/7z archive compresses many files as one block — a later file cannot be decoded without all preceding data — so random access per file is impossible in principle. Instead, ranged chunks are prefetched in parallel into a bounded in-memory window and fed to the extractor in order. RAM use is capped by `--prefetch-chunks` (default 32 × 8 MiB ≈ 256 MiB, plus in-flight pieces).

### Format support

| Format | ZIP engine | Stream (libarchive) | Download mode |
|---|---|---|---|
| ZIP / ZIP64 (stored, deflate) | ✅ | ✅ | ✅ |
| RAR (incl. solid, RAR5) | — | ✅ | ✅ |
| 7z | — | ✅ | ✅ |
| tar, tar.gz, tar.xz, tar.zst, … | — | ✅ | ✅ |

Encrypted entries and ZIP compression methods other than Stored/Deflate are reported per-entry and skipped; other entries still extract. Multi-disk archives are rejected.

## Resume behaviour

- **ZIP:** re-running the same command verifies completed files (size + CRC32) and downloads only what remains. An interrupted file restarts that single entry.
- **Download mode:** finished chunks are recorded in `<dest>.partial-archive.bitmap`; re-running fetches only missing chunks, then extracts and deletes the temp archive.
- **Stream mode:** transient drops are retried in-run per chunk. If the run ends (server gone beyond the retry window, token expired, killed), re-running restarts the stream from byte 0 and overwrites already-extracted files. Disk usage never doubles either way.

## Options reference

```
streamextract <url> <dest-dir> [--mode auto|zip|stream|download]
              [--jobs N] [--chunk-mib N] [--prefetch-chunks N]
              [--retries N] [--force]
```

| Option | Default | Meaning |
|---|---|---|
| `--mode` | `auto` | `auto` picks ZIP engine for ZIP, stream for everything else (download fallback if no extractor). `zip` forces the ZIP engine. `stream` forces libarchive streaming (system `bsdtar`/`tar`, or built-in on Windows). `download` saves the archive to `<dest>.partial-archive` first (resumable), then extracts. |
| `--jobs` | `4` | Simultaneous connections. Raise on fast links / throttling servers; lower if getting rate-limited. |
| `--retries` | `6` | Attempts per failed piece (1 initial + N retries) with exponential backoff capped at 16 s (≈1 min window; `--retries 20` ≈ 5 min). |
| `--prefetch-chunks` | `32` | Stream-mode RAM window in 8 MiB pieces (32 ≈ 256 MiB, 64 ≈ 512 MiB). |
| `--chunk-mib` | `4` | ZIP-mode piece size in MiB. |
| `--force` | off | Re-download everything, ignoring verified files already present. |

External extractor lookup (stream/download modes): a tool sitting **next to `streamextract`** is preferred, then `PATH` (`bsdtar`, then `tar`; `7z`/`unrar` also tried in download mode). The Windows binary additionally embeds libarchive for RAR/7z when no system `bsdtar` exists.

## Building from source

Requires Rust ≥ 1.85. A native build needs no C toolchain beyond what your platform provides for `ring`:

```bash
cargo build --release
# -> target/release/streamextract
```

Cross-builds used for release binaries:

- **Linux (static musl):** `cargo build --release --target x86_64-unknown-linux-musl` (needs `musl-gcc`, e.g. `musl-tools` on Debian/Ubuntu).
- **Windows (MinGW, embedded libarchive):** the vendored `third_party/libarchive/x86_64-pc-windows-gnu/libarchive.a` is built from the official libarchive v3.8.11 source by `scripts/build-libarchive-windows.sh` (zig cc cross-compiler). A plain `cargo build --release` on Windows (MSVC) also works and simply uses system/packaged extractors instead of the embedded one.

## Testing

```bash
./scripts/test.sh   # unit tests + release build + both fault-injection e2e suites
```

Or individually:

```bash
cargo test                                        # ZIP/ZIP64 parsing, path safety, resume bitmap, filename parsing
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
python3 tests/e2e.py        # ZIP extraction + resume against a server that drops connections mid-body
python3 tests/e2e_extra.py  # synthetic ZIP64-EOCD archive, download mode, stream mode
```

The e2e suites verify every extracted file by SHA-256, assert resumed runs do not re-download finished files, and check temp artifacts are cleaned up. CI (`.github/workflows/ci.yml`) runs fmt/clippy/unit/e2e on Linux and a Windows build. `.github/workflows/build.yml` publishes release binaries on every `v*` tag.

## Project layout

```
src/main.rs              CLI, HTTP range engine, ZIP engine, stream/download modes, dashboard
src/embedded.rs          in-process libarchive FFI stream decoder (Windows build)
build.rs                 links vendored libarchive.a when present for the target
third_party/libarchive/  vendored static libarchive (built by scripts/build-libarchive-windows.sh)
tests/                   fault-injection e2e suites + range test server
scripts/                 test.sh, build-libarchive-windows.sh
.github/workflows/       ci.yml (tests), build.yml (release binaries)
```

## License

MIT — see [LICENSE](LICENSE). The vendored libarchive is BSD-licensed (libarchive contributors); see `scripts/build-libarchive-windows.sh` for the exact upstream version and checksum.
