# streamextract

Extract an 80 GB remote archive **without storing it first** — no
download-then-extract double disk usage — and without losing everything
when the connection dies.

```
streamextract <url> <dest-dir> [--mode auto|zip|stream|download] [--jobs N] [--chunk-mib N] [--prefetch-chunks N] [--retries N] [--force]
```

Examples:

```
# ZIP (best case -- see below)
./streamextract-linux-x86_64 "https://mirror.example/game.zip" ./game

# Windows
streamextract-windows-x86_64.exe "https://mirror.example/game.zip" .\game

# RAR / 7z / tar.gz -- auto-detected, streamed through bsdtar/tar
./streamextract-linux-x86_64 "https://mirror.example/game.rar" ./game

# Re-run the exact same command to resume.
```

The URL must be a **direct link** served by a host that supports HTTP
`Range` requests (the tool checks, and fails loudly if not). Mega /
Google Drive share links do not work — they are not plain file servers.

## How it works, per format

| Mode | Formats | Peak disk | Multi-connection | On dropped connection | Resume |
|---|---|---|---|---|---|
| `zip` (auto) | ZIP / ZIP64 | extracted tree + ≤1 entry | yes, per entry | chunk retried; worst case one entry restarted | completed files verified (size+CRC) and skipped |
| `stream` (auto for non-ZIP) | RAR, 7z, tar.* … anything bsdtar handles | extracted tree only; RAM window default 256 MiB | yes, ranged prefetch ahead of the decoder | chunk retried *before* bytes reach the decoder, so the extractor never sees a gap | re-run restarts the stream (files already written stay; bsdtar overwrites) |
| `download` | anything | archive **+** extracted (temp deleted after) | yes | chunk retried | bitmap sidecar; finished 8 MiB chunks are kept |

Why ZIP gets a dedicated engine: ZIP entries are independent and the
central directory (at the end of the file) lists every entry's offset,
so each entry's compressed bytes can be fetched on demand with Range
requests, decompressed, and discarded. Nothing is ever stored twice.

Why RAR can't have that: a *solid* RAR compresses many files as one
block — file 50 cannot be decoded until everything before it has been.
No tool can random-access it. `stream` mode therefore does the next best
thing: parallel ranged downloads into a bounded RAM window feeding
`bsdtar`'s stdin in order. You keep multi-connection speed and zero
double disk usage; the only unrecoverable case is the server being gone
for good mid-stream, where you restart the stream (exactly the bsdtar
behaviour you have today, minus the deaths from transient drops).

`stream` mode prefers `bsdtar`/`tar` on PATH (Linux: normally present;
Windows 10+: `tar.exe` ships with the OS). The Windows build also links
libarchive statically (`third_party/libarchive/`, built from the official
v3.8.11 source by `scripts/build-libarchive-windows.sh`): when no system
bsdtar exists, RAR/7z streams are unpacked in-process with no external
tool and no temp files. ZIP mode is fully self-contained on every
platform.

## Limitations (deliberate, reported loudly)

- ZIP entries: Stored and Deflate only; encrypted entries and other
  methods (bzip2/lzma/zstd-in-zip) fail per-entry with a clear message,
  other entries still extract.
- Multi-disk archives are rejected.
- Servers without Range support are rejected up front (a clear error,
  not a silent full re-download).
- `stream` mode delegates decoding to bsdtar/tar; exotic formats are
  only as good as your local libarchive.

## Build

```
cargo build --release        # -> target/release/streamextract
```

Rust, no C compiler needed for a native build (TLS via `ring`, pure-Rust
deflate). Cross-builds used for the binaries in `dist/`:

- Linux static: `x86_64-unknown-linux-musl`
- Windows: `x86_64-pc-windows-gnu` (via `zig cc` as the cross linker —
  see git history / issue notes; on Windows itself just
  `cargo build --release` with the MSVC toolchain)

## Tests / development

```
./scripts/test.sh           # everything: unit tests + build + both e2e suites
```

Or individually:

```
cargo test                  # unit tests (ZIP/ZIP64 parsing, path safety, resume bitmap)
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
python3 tests/e2e.py        # ZIP64 entries + hostile Range server (dropped connections)
python3 tests/e2e_extra.py  # synthetic ZIP64-EOCD archive, download mode, stream mode
```

The e2e suites run against a local server that truncates in-flight
responses mid-body, verify every extracted file by SHA-256, and check
that a resumed run does not re-download finished files. `e2e_extra.py`
includes a regression test for ZIP64 end-of-central-directory handling
(the shape every >4 GiB archive has). CI (`.github/workflows/ci.yml`)
runs fmt/clippy/unit/e2e on Linux and a release build on Windows.
