//! streamextract: extract a remote archive without storing it.
//!
//! ZIP mode (the important one): fetch the End Of Central Directory with a
//! single Range request, then for each entry fetch only that entry's
//! compressed bytes (in ranged chunks, with retries), decompress on the fly,
//! and discard the compressed bytes. Peak disk use is the extracted tree
//! plus at most one entry's `.part` file -- not archive + extracted.
//! A dropped connection costs one ranged chunk (retried transparently) or
//! at worst one entry. Completed entries are verified (size + CRC32) and
//! skipped on re-run, which is what makes an 80 GB download resumable
//! in practice.
//!
//! Fallback mode (`--mode download`): parallel ranged download of the whole
//! archive to a sibling temp file with a bitmap sidecar (resumable), then
//! extraction via an external tool (`bsdtar`/`tar`/`7z`/`unrar`) if present,
//! then the temp file is deleted. This is the only honest option for solid
//! RAR: entries cannot be addressed independently. Peak disk here *is*
//! archive + extracted until the temp file is removed.
//!
//! Limitations, deliberately: no encrypted entries, ZIP methods other than
//! Stored (0) and Deflate (8) are reported per-entry, multi-disk archives
//! are rejected, and the server must support `Range` (we check).

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;

#[cfg(embedded_libarchive)]
mod embedded;

#[cfg(windows)]
mod gui;

#[derive(Clone, Debug)]
struct Opts {
    url: String,
    dest: PathBuf,
    jobs: usize,
    chunk_bytes: u64,
    retries: u32,
    mode: Mode,
    force: bool,
    prefetch_chunks: usize,
    archive_name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Auto,
    Zip,
    Download,
    Stream,
}

fn print_help_and_exit() -> ! {
    println!(
        r#"streamextract -- download and extract a big archive in ONE step,
without saving the full archive to disk first.

BASIC USE (this is all most people need):

    streamextract "<link-to-file>" <folder>

    Example:
    streamextract "https://example.com/game.zip" ./game

    A live progress dashboard shows how much is downloaded, the
    speed, the time remaining, and (where known) the file being
    unpacked right now.

    It downloads piece by piece, unpacks each piece straight into
    <folder>, and throws the downloaded piece away. You only need
    enough free disk space for the UNPACKED files -- not double.

    If it stops (internet cut, server gone), run the EXACT SAME
    command again to continue. Finished files are checked and kept.

    On Windows, double-clicking the .exe with no arguments opens a
    small window instead: paste the link, check the destination
    folder, press Start. All options from this help are available
    there under "Advanced options".

    The link must be a DIRECT download link from a server that allows
    resuming. Mega / Google Drive share-page links will not work.

OPTIONS (all optional -- the defaults below are already sensible):

    --mode auto|zip|stream|download     (default: auto)
        auto    Let the tool choose. Best for almost everyone.
        zip     For .zip files. Fastest, and if it stops, it resumes
                file-by-file. Needs nothing else installed.
        stream  For .rar / .7z / .tar files. Also extracts straight
                to disk (no double space). Uses the free tool
                "bsdtar" or "tar" if installed (already on Linux;
                Windows 10+ includes tar). The Windows build also
                has an unpacker built in for .rar/.7z, so it works
                with nothing else installed. Keeps some data in RAM.
        download
                Old way: saves the whole archive file first, then
                unpacks it, then deletes it. Needs free space for
                archive + unpacked files together. Only use this if
                auto/stream cannot work on your computer.

    --jobs N                            (default: 4)
        How many pieces to download at the same time. More = maybe
        faster, but too many can make some servers angry/block you.
        4 is a safe default. Try 8 on a fast connection.

    --retries N                         (default: 6)
        If one piece fails to download, try again -- up to N times --
        before giving up. A bigger number survives longer server or
        internet hiccups. 6 is fine; 20 if your connection is flaky.

    --prefetch-chunks N                 (default: 32, stream mode only)
        How many pieces to keep waiting in memory (RAM) ready for the
        unpacker. Each piece is 8 MB, so:
            32  = about 256 MB of RAM    (default)
            64  = about 512 MB of RAM
            16  = about 128 MB of RAM
        More RAM here can make unpacking smoother. It is NOT saved
        to disk -- it is just a waiting room in memory.

    --chunk-mib N                       (default: 4, zip mode only)
        Size of each downloaded piece, in megabytes. Leave at 4.
        Only change this if you know why.

    --force                             (default: off)
        Download and unpack EVERYTHING again, even files that are
        already finished and correct. Normally leave this OFF, so a
        re-run skips finished files and resumes.

WHAT HAPPENS WITH JUST:  streamextract "<link>" ./folder

    mode=auto, jobs=4, retries=6, prefetch-chunks=32, chunk-mib=4,
    force=off. In plain words: 4 downloads at once, auto-retry a
    failed piece 6 times, keep ~256 MB in RAM (rar/7z/tar only), and
    resume/skip finished files if you run it again. That is the
    recommended way to use this tool.
"#
    );
    std::process::exit(0);
}

fn usage_and_exit(code: i32) -> ! {
    eprintln!(
        "usage: streamextract <url> <dest-dir> [--mode auto|zip|stream|download] [--jobs N] [--chunk-mib N] [--prefetch-chunks N] [--retries N] [--force]\n\
         \n  Run `streamextract --help` for a plain-language explanation\n\
         \n  Most people only need:  streamextract \"<link>\" <folder>"
    );
    std::process::exit(code);
}

fn parse_args() -> Opts {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help_and_exit();
    }
    if args.len() < 2 {
        usage_and_exit(2);
    }
    let mut opts = Opts {
        url: args[0].clone(),
        dest: PathBuf::from(&args[1]),
        jobs: 4,
        chunk_bytes: 4 * MIB,
        retries: 6,
        mode: Mode::Auto,
        force: false,
        prefetch_chunks: 32,
        archive_name: None,
    };
    let mut i = 2;
    while i < args.len() {
        let take = |i: &mut usize| -> String {
            *i += 1;
            args.get(*i).cloned().unwrap_or_else(|| usage_and_exit(2))
        };
        match args[i].as_str() {
            "--mode" => {
                opts.mode = match take(&mut i).as_str() {
                    "auto" => Mode::Auto,
                    "zip" => Mode::Zip,
                    "stream" => Mode::Stream,
                    "download" => Mode::Download,
                    _ => usage_and_exit(2),
                }
            }
            "--jobs" => {
                opts.jobs = take(&mut i)
                    .trim()
                    .parse()
                    .unwrap_or_else(|_| usage_and_exit(2))
            }
            "--chunk-mib" => {
                opts.chunk_bytes = take(&mut i)
                    .trim()
                    .parse::<u64>()
                    .unwrap_or_else(|_| usage_and_exit(2))
                    * MIB;
            }
            "--retries" => {
                opts.retries = take(&mut i)
                    .trim()
                    .parse()
                    .unwrap_or_else(|_| usage_and_exit(2))
            }
            "--prefetch-chunks" => {
                opts.prefetch_chunks = take(&mut i)
                    .trim()
                    .parse()
                    .unwrap_or_else(|_| usage_and_exit(2))
            }
            "--force" => opts.force = true,
            other => {
                eprintln!("unknown argument: {other}");
                usage_and_exit(2);
            }
        }
        i += 1;
    }
    if opts.jobs == 0 || opts.chunk_bytes == 0 {
        usage_and_exit(2);
    }
    opts
}

// ---------------------------------------------------------------- HTTP ----

type Agent = ureq::Agent;

fn new_agent() -> Agent {
    // ureq is built without a TLS crypto provider; install ring's once.
    // (ring offers no post-quantum key exchange; acceptable for file hosts.)
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_per_read(Some(Duration::from_secs(120)))
            .build(),
    )
}

/// One ranged GET, retried. Returns exactly `len` bytes starting at `start`.
/// A server that ignores Range (200 to a non-zero/range request) is fatal:
/// retrying would just re-download the whole file into the wrong offset.
fn read_range(
    agent: &Agent,
    url: &str,
    start: u64,
    len: usize,
    total: u64,
    retries: u32,
) -> Result<Vec<u8>, String> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let end = start + len as u64 - 1;
    let mut last_err = String::new();
    for attempt in 0..=retries {
        if attempt > 0 {
            let backoff = Duration::from_millis((500u64 << attempt.min(5)).min(16_000));
            std::thread::sleep(backoff);
        }
        let resp = match agent
            .get(url)
            .header("Range", format!("bytes={start}-{end}"))
            .call()
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{e}");
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 200 && !(start == 0 && len as u64 == total) {
            return Err("server ignored the Range header (returned 200) --\
                        it does not support resumable/range downloads"
                .into());
        }
        if status != 206 && status != 200 {
            last_err = format!("HTTP {status} for range {start}-{end}");
            continue;
        }
        // Read exactly len bytes; a short read means the connection died.
        let mut buf = vec![0u8; len];
        let read_res = {
            let mut body = resp.into_body();
            // ureq caps body reads unless configured; read via reader instead.
            let mut reader = body.as_reader();
            reader.read_exact(&mut buf)
        };
        match read_res {
            Ok(()) => return Ok(buf),
            Err(e) => {
                last_err = format!("short read on range {start}-{end}: {e}");
                continue;
            }
        }
    }
    Err(format!(
        "range {start}-{end} failed after {} retries: {last_err}",
        retries
    ))
}

fn header_u64(resp: &ureq::http::Response<ureq::Body>, name: &str) -> Option<u64> {
    resp.headers().get(name)?.to_str().ok()?.trim().parse().ok()
}

/// Probe total size and Range support. Prefers a 1-byte ranged GET because
/// HEAD is mishandled by many file hosts.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn filename_from_disposition(value: &str) -> Option<String> {
    for part in value.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("filename*=") {
            // RFC 5987: charset'lang'percent-encoded -- take the last segment.
            let encoded = v.rsplit('\'').next().unwrap_or(v);
            let name = percent_decode(encoded.trim().trim_matches('"'));
            if !name.is_empty() {
                return Some(name);
            }
        } else if let Some(v) = part.strip_prefix("filename=") {
            let name = v.trim().trim_matches('"');
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn filename_from_url(url: &str) -> Option<String> {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let seg = no_query.rsplit('/').next().unwrap_or("");
    if seg.contains('.') && !seg.is_empty() {
        Some(percent_decode(seg))
    } else {
        None
    }
}

fn response_filename(resp: &ureq::http::Response<ureq::Body>, url: &str) -> Option<String> {
    resp.headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .and_then(filename_from_disposition)
        .or_else(|| filename_from_url(url))
}

fn probe(agent: &Agent, url: &str, retries: u32) -> Result<(u64, Option<String>), String> {
    // Try Content-Range from a bytes=0-0 request.
    let mut last_err = String::new();
    for attempt in 0..=retries.min(2) {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500 << attempt));
        }
        match agent.get(url).header("Range", "bytes=0-0").call() {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if status == 206 {
                    if let Some(cr) = resp.headers().get("content-range") {
                        if let Ok(s) = cr.to_str() {
                            if let Some(total) =
                                s.rsplit('/').next().and_then(|t| t.trim().parse().ok())
                            {
                                let name = response_filename(&resp, url);
                                return Ok((total, name));
                            }
                        }
                    }
                    if let Some(n) = header_u64(&resp, "content-length") {
                        // 1-byte range: unknown total, cannot proceed usefully.
                        let _ = n;
                    }
                    last_err = "206 without a parseable Content-Range".into();
                    continue;
                }
                if status == 200 {
                    if let Some(n) = header_u64(&resp, "content-length") {
                        return Err(format!(
                            "server does not support Range requests (served {n} bytes with 200). \
                             ZIP streaming needs Range; use a direct mirror/link that does, or \
                             download with a normal resuming downloader first."
                        ));
                    }
                    last_err = "200 without Content-Length".into();
                    continue;
                }
                // Redirects are followed by ureq; anything else is retried.
                last_err = format!("HTTP {status} on probe");
            }
            Err(e) => last_err = format!("{e}"),
        }
    }
    // Fall back to HEAD for the size, but Range is still unproven.
    match agent.head(url).call() {
        Ok(resp) if resp.status().is_success() => {
            if let Some(n) = header_u64(&resp, "content-length") {
                let name = response_filename(&resp, url);
                return Ok((n, name));
            }
            Err(format!(
                "could not determine remote size ({last_err}); HEAD gave no Content-Length"
            ))
        }
        _ => Err(format!("probe failed: {last_err}")),
    }
}

// ------------------------------------------------------- ranged reader ----

/// `Read` over one remote byte range, fetching ranged chunks on demand.
/// Each chunk is fetched with `read_range` (retried), so a dropped
/// connection loses at most the in-flight chunk.
struct ChunkReader {
    agent: Agent,
    url: String,
    next: u64,
    end: u64, // exclusive
    buf: Vec<u8>,
    pos: usize,
    total: u64,
    chunk: usize,
    retries: u32,
    counter: Option<std::sync::Arc<AtomicU64>>,
}

#[allow(clippy::too_many_arguments)]
impl ChunkReader {
    fn new(
        agent: Agent,
        url: String,
        start: u64,
        len: u64,
        total: u64,
        chunk: usize,
        retries: u32,
        counter: Option<std::sync::Arc<AtomicU64>>,
    ) -> Self {
        Self {
            agent,
            url,
            next: start,
            end: start + len,
            buf: Vec::new(),
            pos: 0,
            total,
            chunk,
            retries,
            counter,
        }
    }
}

impl Read for ChunkReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.buf.len() {
            if self.next >= self.end {
                return Ok(0);
            }
            let want = ((self.end - self.next) as usize).min(self.chunk);
            let data = read_range(
                &self.agent,
                &self.url,
                self.next,
                want,
                self.total,
                self.retries,
            )
            .map_err(io::Error::other)?;
            if let Some(c) = &self.counter {
                c.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            self.next += data.len() as u64;
            self.buf = data;
            self.pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

// ----------------------------------------------------------------- ZIP ----

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    method: u16,
    flags: u16,
    crc: u32,
    comp_size: u64,
    uncomp_size: u64,
    local_offset: u64, // already adjusted for any SFX prefix
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        b[at],
        b[at + 1],
        b[at + 2],
        b[at + 3],
        b[at + 4],
        b[at + 5],
        b[at + 6],
        b[at + 7],
    ])
}

/// Find the End Of Central Directory (and ZIP64 end records if present).
/// Returns (entries, adjusted central-directory offset, cd size, prefix adjust).
fn locate_zip(
    agent: &Agent,
    url: &str,
    total: u64,
    retries: u32,
) -> Result<(Vec<Entry>, u64, u64), String> {
    let tail_len = (total.min(65_557 + 22)) as usize; // max comment + EOCD
    let tail_start = total - tail_len as u64;
    let tail = read_range(agent, url, tail_start, tail_len, total, retries)?;

    // Scan backwards for the EOCD signature with a consistent comment length.
    let mut eocd_at = None;
    if tail.len() >= 22 {
        for i in (0..=tail.len() - 22).rev() {
            if u32le(&tail, i) == 0x0605_4b50
                && i + 22 + u16le(&tail, i + 20) as usize == tail.len()
            {
                eocd_at = Some(i);
                break;
            }
        }
    }
    let i = eocd_at
        .ok_or("no End Of Central Directory found -- not a ZIP file (or ZIP comment trickery)")?;
    let eocd_pos = tail_start + i as u64;
    let mut disk = u64::from(u16le(&tail, i + 4));
    let mut cd_disk = u64::from(u16le(&tail, i + 6));
    let mut entries_total = u64::from(u16le(&tail, i + 10));
    let mut cd_size = u64::from(u32le(&tail, i + 12));
    let mut cd_offset = u64::from(u32le(&tail, i + 16));

    // ZIP64: locator sits immediately before the EOCD.
    let mut zip64_tail_gap = 0u64;
    if entries_total == 0xFFFF
        || cd_size == 0xFFFF_FFFF
        || cd_offset == 0xFFFF_FFFF
        || cd_disk == 0xFFFF
    {
        if eocd_pos < 20 {
            return Err("ZIP64 locator missing before EOCD".into());
        }
        let loc = read_range(agent, url, eocd_pos - 20, 20, total, retries)?;
        if u32le(&loc, 0) != 0x0706_4b50 {
            return Err("bad ZIP64 EOCD locator signature".into());
        }
        let z64_pos = u64le(&loc, 8);
        let z64 = read_range(agent, url, z64_pos, 56, total, retries)?;
        if u32le(&z64, 0) != 0x0606_4b50 {
            return Err("bad ZIP64 EOCD signature".into());
        }
        // ZIP64 EOCD: disk fields are u32 at 16/20; counts/size/offset u64 after.
        // (The plain EOCD fields are 0xFFFF/0xFFFFFFFF sentinels in this case,
        // which must not be mistaken for "multi-disk".)
        disk = u64::from(u32le(&z64, 16));
        cd_disk = u64::from(u32le(&z64, 20));
        entries_total = u64le(&z64, 32);
        cd_size = u64le(&z64, 40);
        cd_offset = u64le(&z64, 48);
        zip64_tail_gap = z64_pos.saturating_sub(cd_offset + cd_size);
    }
    if disk != 0 || cd_disk != 0 {
        return Err("multi-disk ZIP archives are not supported".into());
    }
    let _ = zip64_tail_gap;
    // Detect a prefix by checking the CD signature at the raw offset first.
    let probe_cd = |off: u64| -> bool {
        read_range(agent, url, off, 4, total, retries)
            .map(|b| u32le(&b, 0) == 0x0201_4b50)
            .unwrap_or(false)
    };
    let mut adjust: u64 = 0;
    if entries_total > 0 && !probe_cd(cd_offset) {
        // Try the SFX adjustment: bytes between CD end and EOCD/ZIP64.
        // CD end (absolute) = eocd_pos - (zip64 records if any).
        // We do not know the zip64 presence reliably here beyond the branch
        // above; using eocd as the anchor works for plain SFX zips, and for
        // ZIP64 SFX we re-derive from the locator position if needed.
        let anchor = if zip64_tail_gap > 0 || cd_offset == 0xFFFF_FFFF {
            // fall back: assume CD+ZIP64EOCD(56)+locator(20) precede EOCD
            eocd_pos.saturating_sub(cd_size + 76)
        } else {
            eocd_pos.saturating_sub(cd_size)
        };
        if anchor >= cd_offset + cd_size {
            let cand = anchor - (cd_offset + cd_size);
            if probe_cd(cd_offset + cand) {
                adjust = cand;
            }
        }
        if adjust == 0 {
            return Err("central directory not found at the advertised offset".into());
        }
    }

    if cd_size > 512 * MIB {
        return Err(format!(
            "central directory is implausibly large ({cd_size} bytes)"
        ));
    }
    let cd = read_range(
        agent,
        url,
        cd_offset + adjust,
        cd_size as usize,
        total,
        retries,
    )?;
    let entries = parse_central_directory(&cd, adjust)?;
    if entries.len() as u64 != entries_total && entries_total != 0 {
        // Non-fatal: some writers pad; trust what we parsed.
        eprintln!(
            "warning: EOCD advertises {entries_total} entries, parsed {}",
            entries.len()
        );
    }
    Ok((entries, cd_offset + adjust, cd_size))
}

fn parse_central_directory(cd: &[u8], adjust: u64) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 46 <= cd.len() {
        if u32le(cd, p) != 0x0201_4b50 {
            break;
        }
        let flags = u16le(cd, p + 8);
        let method = u16le(cd, p + 10);
        let crc = u32le(cd, p + 16);
        let mut comp_size = u64::from(u32le(cd, p + 20));
        let mut uncomp_size = u64::from(u32le(cd, p + 24));
        let name_len = u16le(cd, p + 28) as usize;
        let extra_len = u16le(cd, p + 30) as usize;
        let comment_len = u16le(cd, p + 32) as usize;
        let disk_start = u16le(cd, p + 34);
        let mut local_offset = u64::from(u32le(cd, p + 42));
        let name_start = p + 46;
        let extra_start = name_start + name_len;
        let next = extra_start + extra_len + comment_len;
        if next > cd.len() {
            return Err("central directory entry overruns the directory".into());
        }
        let name = String::from_utf8_lossy(&cd[name_start..extra_start]).into_owned();
        // ZIP64 extra field 0x0001: values in fixed order, present only
        // for fields that overflowed in the fixed-size header.
        let mut ep = extra_start;
        let extra_end = extra_start + extra_len;
        while ep + 4 <= extra_end {
            let tag = u16le(cd, ep);
            let sz = u16le(cd, ep + 2) as usize;
            let body = ep + 4;
            if body + sz > extra_end {
                break;
            }
            if tag == 0x0001 {
                let mut q = body;
                let take64 = |cur: u64, sentinel: u64, q: &mut usize| -> u64 {
                    if cur == sentinel && *q + 8 <= body + sz {
                        let v = u64le(cd, *q);
                        *q += 8;
                        v
                    } else {
                        cur
                    }
                };
                uncomp_size = take64(uncomp_size, 0xFFFF_FFFF, &mut q);
                comp_size = take64(comp_size, 0xFFFF_FFFF, &mut q);
                local_offset = take64(local_offset, 0xFFFF_FFFF, &mut q);
                if disk_start == 0xFFFF && q + 4 <= body + sz {
                    let _ = u32le(cd, q);
                }
            }
            ep = body + sz;
        }
        if disk_start != 0 && disk_start != 0xFFFF {
            return Err("multi-disk ZIP archives are not supported".into());
        }
        out.push(Entry {
            name,
            method,
            flags,
            crc,
            comp_size,
            uncomp_size,
            local_offset: local_offset + adjust,
        });
        p = next;
    }
    Ok(out)
}

/// Zip-Slip guard: destination must stay under `dest`.
fn safe_join(dest: &Path, name: &str) -> Result<PathBuf, String> {
    let mut out = dest.to_path_buf();
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("unsafe path in archive: {name:?}"));
            }
        }
    }
    Ok(out)
}

fn crc_of_file(path: &Path) -> Result<u32, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize())
}

struct CountingWriter<'a> {
    inner: &'a mut std::fs::File,
    crc: crc32fast::Hasher,
    written: u64,
}
impl Write for CountingWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(data)?;
        self.crc.update(&data[..n]);
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn extract_entry(
    agent: &Agent,
    opts: &Opts,
    total: u64,
    entry: &Entry,
    dest: &Path,
    counter: &std::sync::Arc<AtomicU64>,
) -> Result<bool, String> {
    // returns Ok(true)=extracted, Ok(false)=skipped (already verified)
    if entry.name.ends_with('/') {
        return Ok(false);
    }
    let out_path = safe_join(dest, &entry.name)?;
    if entry.flags & 1 != 0 {
        return Err(format!(
            "{}: encrypted entries are not supported",
            entry.name
        ));
    }
    if entry.method != 0 && entry.method != 8 {
        return Err(format!(
            "{}: compression method {} not supported (only Stored/Deflate in this build)",
            entry.name, entry.method
        ));
    }
    if !opts.force {
        if let Ok(md) = std::fs::metadata(&out_path) {
            if md.is_file()
                && md.len() == entry.uncomp_size
                && crc_of_file(&out_path)
                    .map(|c| c == entry.crc)
                    .unwrap_or(false)
            {
                return Ok(false);
            }
        }
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    // Local header -> start of compressed data.
    let lh = read_range(
        agent,
        &opts.url,
        entry.local_offset,
        30,
        total,
        opts.retries,
    )?;
    if u32le(&lh, 0) != 0x0403_4b50 {
        return Err(format!(
            "{}: bad local header signature at offset {}",
            entry.name, entry.local_offset
        ));
    }
    let name_len = u16le(&lh, 26) as u64;
    let extra_len = u16le(&lh, 28) as u64;
    let data_offset = entry.local_offset + 30 + name_len + extra_len;

    let mut tmp_os = out_path.clone().into_os_string();
    tmp_os.push(".part-streamextract");
    let tmp_path = PathBuf::from(tmp_os);
    extract_entry_body(
        entry,
        &out_path,
        &tmp_path,
        agent,
        opts,
        total,
        data_offset,
        counter,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_entry_body(
    entry: &Entry,
    out_path: &Path,
    tmp_path: &Path,
    agent: &Agent,
    opts: &Opts,
    total: u64,
    data_offset: u64,
    counter: &std::sync::Arc<AtomicU64>,
) -> Result<bool, String> {
    let outcome: Result<(u64, bool), String> = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(tmp_path)
            .map_err(|e| format!("{}: {e}", tmp_path.display()))?;
        let mut writer = CountingWriter {
            inner: &mut file,
            crc: crc32fast::Hasher::new(),
            written: 0,
        };
        let reader = ChunkReader::new(
            agent.clone(),
            opts.url.clone(),
            data_offset,
            entry.comp_size,
            total,
            opts.chunk_bytes as usize,
            opts.retries,
            Some(counter.clone()),
        );
        let copy_res: Result<(), String> = match entry.method {
            0 => {
                let mut r = reader;
                let mut buf = vec![0u8; 256 * 1024];
                loop {
                    match r.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => writer.write_all(&buf[..n]).map_err(|e| e.to_string())?,
                        Err(e) => return Err(format!("{}: {e}", entry.name)),
                    }
                }
                Ok(())
            }
            8 => {
                let mut dec = flate2::read::DeflateDecoder::new(reader);
                let mut buf = vec![0u8; 256 * 1024];
                loop {
                    match dec.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => writer.write_all(&buf[..n]).map_err(|e| e.to_string())?,
                        Err(e) => return Err(format!("{}: deflate error: {e}", entry.name)),
                    }
                }
                Ok(())
            }
            m => Err(format!("{}: unsupported method {m}", entry.name)),
        };
        copy_res?;
        Ok((writer.written, writer.crc.clone().finalize() == entry.crc))
    })();
    let (written, crc_ok) = match outcome {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(tmp_path);
            return Err(e);
        }
    };
    if written != entry.uncomp_size || !crc_ok {
        let _ = std::fs::remove_file(tmp_path);
        return Err(format!(
            "{}: integrity check failed (wrote {written}/{} bytes, crc {})",
            entry.name,
            entry.uncomp_size,
            if crc_ok { "ok" } else { "MISMATCH" }
        ));
    }
    // Atomic-ish publish: rename over any previous (broken) copy.
    if out_path.exists() {
        let _ = std::fs::remove_file(out_path);
    }
    std::fs::rename(tmp_path, out_path)
        .map_err(|e| format!("rename to {}: {e}", out_path.display()))?;
    Ok(true)
}

fn archive_label(opts: &Opts) -> String {
    opts.archive_name
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "archive".to_string())
}

fn fmt_duration(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn truncate_line(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('\u{2026}');
        t
    }
}

/// Live progress display. On a real terminal this is a small
/// 4-line dashboard redrawn in place; when stderr is piped/logged it
/// degrades to the classic single updating line. `extra` supplies the
/// mode-specific fourth line (files done / current file / chunks).
fn spawn_progress<F>(
    header: String,
    counter: std::sync::Arc<AtomicU64>,
    total: u64,
    extra: std::sync::Arc<F>,
) -> (std::sync::Arc<AtomicBool>, std::thread::JoinHandle<()>)
where
    F: Fn() -> String + Send + Sync + 'static,
{
    use std::io::IsTerminal;
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let handle = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let tty = io::stderr().is_terminal();
            let started = Instant::now();
            let mut last_bytes = 0u64;
            let mut last_t = Instant::now();
            let mut ema_rate = 0.0f64;
            let mut first = true;
            while !stop.load(Ordering::Relaxed) {
                let now = counter.load(Ordering::Relaxed);
                let dt = last_t.elapsed().as_secs_f64().max(0.001);
                let inst = now.saturating_sub(last_bytes) as f64 / dt / MIB as f64;
                ema_rate = if first {
                    inst
                } else {
                    ema_rate * 0.6 + inst * 0.4
                };
                last_bytes = now;
                last_t = Instant::now();
                let elapsed = started.elapsed().as_secs();
                let avg = if elapsed > 0 {
                    now as f64 / elapsed as f64 / MIB as f64
                } else {
                    0.0
                };
                let eta = if avg > 0.05 && total > now {
                    fmt_duration(((total - now) as f64 / (avg * MIB as f64)) as u64)
                } else {
                    "\u{2014}".to_string()
                };
                let pct = if total > 0 {
                    now as f64 * 100.0 / total as f64
                } else {
                    0.0
                };
                let filled = ((pct / 100.0) * 36.0).round() as usize;
                let filled = filled.min(36);
                let bar = format!(
                    "{}{}",
                    "\u{2588}".repeat(filled),
                    "\u{2591}".repeat(36 - filled)
                );
                let extra_line = extra();
                if tty {
                    if !first {
                        eprint!("\x1b[3A");
                    }
                    let lines = [
                        truncate_line(&header, 110),
                        format!(
                            "[{bar}] {:.1}%  {:.2}/{:.2} GiB",
                            pct,
                            now as f64 / 1073741824.0,
                            total as f64 / 1073741824.0
                        ),
                        format!(
                            "speed {:.1} MiB/s (avg {:.1})   ETA {}   elapsed {}",
                            ema_rate,
                            avg,
                            eta,
                            fmt_duration(elapsed)
                        ),
                        truncate_line(&extra_line, 110),
                    ];
                    for (i, l) in lines.iter().enumerate() {
                        eprint!("\r\x1b[2K{l}");
                        if i < lines.len() - 1 {
                            eprint!("\r\n");
                        }
                    }
                } else {
                    eprint!(
                        "\r[{bar}] {:.1}% {:.2}/{:.2} GiB {:.1} MiB/s ETA {} | {}   ",
                        pct,
                        now as f64 / 1073741824.0,
                        total as f64 / 1073741824.0,
                        ema_rate,
                        eta,
                        truncate_line(&extra_line, 70)
                    );
                }
                let _ = io::stderr().flush();
                first = false;
                std::thread::sleep(Duration::from_millis(500));
            }
            eprintln!();
        })
    };
    (stop, handle)
}

fn run_zip(agent: &Agent, opts: &Opts, total: u64) -> Result<(), String> {
    let started = Instant::now();
    eprintln!("fetching central directory...");
    let (entries, _cd_off, _cd_size) = locate_zip(agent, &opts.url, total, opts.retries)?;
    let files: Vec<Entry> = entries
        .iter()
        .filter(|e| !e.name.ends_with('/'))
        .cloned()
        .collect();
    let total_uncomp: u64 = files.iter().map(|e| e.uncomp_size).sum();
    let total_comp: u64 = files.iter().map(|e| e.comp_size).sum();
    eprintln!(
        "{} files, {:.2} GiB compressed -> {:.2} GiB extracted. Extracting to {}",
        files.len(),
        total_comp as f64 / 1073741824.0,
        total_uncomp as f64 / 1073741824.0,
        opts.dest.display()
    );
    std::fs::create_dir_all(&opts.dest).map_err(|e| e.to_string())?;

    let queue: Mutex<VecDeque<usize>> = Mutex::new((0..files.len()).collect());
    let done = std::sync::Arc::new(AtomicUsize::new(0));
    let skipped = std::sync::Arc::new(AtomicUsize::new(0));
    let downloaded = std::sync::Arc::new(AtomicU64::new(0));
    let errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let (stop_progress, progress_handle) = {
        let done = done.clone();
        let skipped = skipped.clone();
        let n = files.len();
        spawn_progress(
            format!(
                "{}  {:.2} GiB compressed  [zip]",
                archive_label(opts),
                total_comp as f64 / 1073741824.0
            ),
            downloaded.clone(),
            total_comp,
            std::sync::Arc::new(move || {
                format!(
                    "files: {}/{} done ({} skipped)",
                    done.load(Ordering::Relaxed) + skipped.load(Ordering::Relaxed),
                    n,
                    skipped.load(Ordering::Relaxed)
                )
            }),
        )
    };

    std::thread::scope(|scope| {
        for _ in 0..opts.jobs.min(files.len().max(1)) {
            let queue = &queue;
            let files = &files;
            let errors = &errors;
            let done = &done;
            let skipped = &skipped;
            let downloaded = downloaded.clone();
            scope.spawn(move || loop {
                let idx = { queue.lock().unwrap().pop_front() };
                let Some(idx) = idx else { break };
                let entry = &files[idx];
                match extract_entry(agent, opts, total, entry, &opts.dest, &downloaded) {
                    Ok(true) => {
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(false) => {
                        skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        eprintln!("\nFAILED: {e}");
                        errors.lock().unwrap().push(e);
                    }
                }
            });
        }
    });
    stop_progress.store(true, Ordering::Relaxed);
    let _ = progress_handle.join();
    eprintln!();
    let errs = errors.lock().unwrap();
    println!(
        "done in {:.1}s: {} extracted, {} already present & verified, {} failed",
        started.elapsed().as_secs_f64(),
        done.load(Ordering::Relaxed),
        skipped.load(Ordering::Relaxed),
        errs.len()
    );
    if errs.is_empty() {
        Ok(())
    } else {
        for e in errs.iter() {
            eprintln!("  FAILED: {e}");
        }
        eprintln!("re-run the same command to resume: completed files are verified and skipped.");
        Err(format!("{} entries failed", errs.len()))
    }
}

// ----------------------------------------------------------- stream mode --
//
// For formats that must be decoded sequentially (solid RAR, 7z, tar.gz):
// ranged chunks are fetched in parallel by `jobs` workers into a bounded
// reorder buffer and fed to an external extractor's stdin in order.
// A dropped connection is retried at chunk level *before* the bytes reach
// the decoder, so the decoder never sees a gap. RAM use is bounded by
// prefetch_chunks * STREAM_CHUNK (+ jobs in flight). No archive is stored.

const STREAM_CHUNK: u64 = 8 * MIB;

struct PrefetchReader {
    rx: std::sync::mpsc::Receiver<(u64, Result<Vec<u8>, String>)>,
    total_chunks: u64,
    next: u64,
    buf: Vec<u8>,
    pos: usize,
    pending: std::collections::BTreeMap<u64, Vec<u8>>,
    counter: std::sync::Arc<AtomicU64>,
}

impl Read for PrefetchReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.pos < self.buf.len() {
                let n = out.len().min(self.buf.len() - self.pos);
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if self.next >= self.total_chunks {
                return Ok(0);
            }
            if let Some(data) = self.pending.remove(&self.next) {
                self.next += 1;
                self.buf = data;
                self.pos = 0;
                continue;
            }
            match self.rx.recv() {
                Ok((idx, Ok(data))) => {
                    self.counter.fetch_add(data.len() as u64, Ordering::Relaxed);
                    self.pending.insert(idx, data);
                }
                Ok((_, Err(e))) => {
                    return Err(io::Error::other(e));
                }
                Err(_) => {
                    // All producers gone but chunks remain: stream is truncated.
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "prefetch workers ended early (stream truncated)",
                    ));
                }
            }
        }
    }
}

fn beside_exe(prog: &str) -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let base = dir.join(prog);
    if base.is_file() {
        return Some(base);
    }
    for ext in ["exe", "cmd", "bat"] {
        let cand = base.with_extension(ext);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Resolve a tool name: prefer a copy sitting next to streamextract.exe
/// (portable folder), otherwise leave the bare name for PATH lookup.
fn resolved_prog(prog: &str) -> String {
    beside_exe(prog)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| prog.to_string())
}

fn prog_stem(cmd0: &str) -> String {
    Path::new(cmd0)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| cmd0.to_string())
}

fn on_path(prog: &str) -> bool {
    if beside_exe(prog).is_some() {
        return true;
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let base = dir.join(prog);
        if base.is_file() {
            return true;
        }
        // Windows PATHEXT (.exe and friends)
        for ext in ["exe", "cmd", "bat"] {
            if base.with_extension(ext).is_file() {
                return true;
            }
        }
    }
    false
}

fn is_rar_magic(b: &[u8]) -> bool {
    b.starts_with(b"Rar!\x1a\x07")
}
fn is_7z_magic(b: &[u8]) -> bool {
    b.starts_with(b"7z\xbc\xaf\x27\x1c")
}
fn peek_magic(agent: &Agent, url: &str, total: u64, retries: u32) -> Vec<u8> {
    if total == 0 {
        return Vec::new();
    }
    read_range(agent, url, 0, total.min(8) as usize, total, retries).unwrap_or_default()
}

fn stream_candidates(dest: &Path) -> Vec<Vec<String>> {
    vec![
        vec![
            resolved_prog("bsdtar"),
            "-xf".into(),
            "-".into(),
            "-C".into(),
            dest.display().to_string(),
        ],
        // GNU tar does not auto-detect gzip from a pipe (bsdtar and
        // Windows tar do), so try the gzip flag explicitly before plain.
        vec![
            resolved_prog("tar"),
            "-xzf".into(),
            "-".into(),
            "-C".into(),
            dest.display().to_string(),
        ],
        vec![
            resolved_prog("tar"),
            "-xf".into(),
            "-".into(),
            "-C".into(),
            dest.display().to_string(),
        ],
    ]
}

fn run_stream_attempt(
    agent: &Agent,
    opts: &Opts,
    total: u64,
    cmd: &[String],
    counter: &std::sync::Arc<AtomicU64>,
) -> Result<(), String> {
    let dest_s = cmd.last().unwrap().clone();
    eprintln!(
        "stream mode: {} ({} connections, {:.0} MiB RAM window) -> {dest_s}",
        cmd[0],
        opts.jobs,
        opts.prefetch_chunks as u64 * STREAM_CHUNK / MIB
    );
    let mut child = std::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", cmd[0]))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let (stop_progress, progress_handle) = {
        let prog = prog_stem(&cmd[0]);
        spawn_progress(
            format!(
                "{}  {:.2} GiB  [stream \u{b7} {}]",
                archive_label(opts),
                total as f64 / 1073741824.0,
                prog
            ),
            counter.clone(),
            total,
            {
                let prog = prog.clone();
                std::sync::Arc::new(move || format!("unpacking via {prog}"))
            },
        )
    };
    let total_chunks = total.div_ceil(STREAM_CHUNK);
    let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, Result<Vec<u8>, String>)>(
        opts.prefetch_chunks.max(1),
    );
    let next_chunk = AtomicU64::new(0);
    let copy_result: Result<(), String> = std::thread::scope(|scope| {
        for _ in 0..opts.jobs.max(1) {
            let tx = tx.clone();
            let next_chunk = &next_chunk;
            scope.spawn(move || loop {
                let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                if idx >= total_chunks {
                    break;
                }
                let start = idx * STREAM_CHUNK;
                let len = (total - start).min(STREAM_CHUNK) as usize;
                let res = read_range(agent, &opts.url, start, len, total, opts.retries);
                if tx.send((idx, res)).is_err() {
                    break;
                } // reader gone (extractor died)
            });
        }
        drop(tx);
        let mut reader = PrefetchReader {
            rx,
            total_chunks,
            next: 0,
            buf: Vec::new(),
            pos: 0,
            pending: std::collections::BTreeMap::new(),
            counter: counter.clone(),
        };
        let mut buf = vec![0u8; 1024 * 1024];
        let mut result: Result<(), String> = Ok(());
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = stdin.write_all(&buf[..n]) {
                        result = Err(format!(
                            "writing to {} stdin: {e} (extractor exited?)",
                            cmd[0]
                        ));
                        break;
                    }
                }
                Err(e) => {
                    result = Err(format!("download stream failed: {e}"));
                    break;
                }
            }
        }
        drop(reader);
        result
    });
    stop_progress.store(true, Ordering::Relaxed);
    let _ = progress_handle.join();
    eprintln!();
    drop(stdin); // EOF for the extractor, before waiting on it
    let status = child.wait().map_err(|e| format!("wait {}: {e}", cmd[0]))?;
    copy_result?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} exited with {}", cmd[0], status))
    }
}

fn run_stream(agent: &Agent, opts: &Opts, total: u64) -> Result<(), String> {
    // RAR/7z streaming needs bsdtar's reader. Plain tar (GNU tar, and
    // Windows' built-in tar.exe) cannot unpack these from a stream and
    // fails cryptically (e.g. "Header CRC error"). Fail fast -- or, if
    // 7-Zip is installed, fall back to download mode, where 7z works on
    // the seekable temp file.
    let magic = peek_magic(agent, &opts.url, total, opts.retries);
    if (is_rar_magic(&magic) || is_7z_magic(&magic)) && !on_path("bsdtar") {
        #[cfg(embedded_libarchive)]
        {
            eprintln!("note: no system bsdtar found; using built-in libarchive unpacker");
            let counter0 = std::sync::Arc::new(AtomicU64::new(0));
            match embedded::run_embedded_stream(agent, opts, total, &counter0) {
                Ok(()) => {
                    println!(
                        "streamed {:.2} GiB archive (built-in unpacker)",
                        counter0.load(Ordering::Relaxed) as f64 / 1073741824.0
                    );
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("built-in unpacker failed: {e}; falling back to external tools")
                }
            }
        }
        if on_path("7z") {
            eprintln!(
                "note: this needs bsdtar (or 7-Zip) to stream; 7-Zip found,                  switching to download mode (archive saved to a temp file first, then extracted)"
            );
            return run_download(agent, opts, total);
        }
        return Err(
            "This is a RAR/7z file, but no suitable unpacker was found on PATH.\n\
             Windows' built-in tar and GNU tar cannot unpack RAR from a stream.\n\
             Fix: install bsdtar (libarchive) or 7-Zip, then run the same command again."
                .into(),
        );
    }
    std::fs::create_dir_all(&opts.dest).map_err(|e| e.to_string())?;
    let candidates: Vec<Vec<String>> = stream_candidates(&opts.dest)
        .into_iter()
        .filter(|c| on_path(&c[0]))
        .collect();
    if candidates.is_empty() {
        return Err("no streaming extractor found on PATH (need bsdtar or tar in PATH)".into());
    }
    let counter = std::sync::Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let mut last_err = String::new();
    for cmd in &candidates {
        // Each attempt re-streams from byte 0; only used when an extractor
        // fails -- with bsdtar present the first attempt handles rar/7z/tar.
        counter.store(0, Ordering::Relaxed);
        match run_stream_attempt(agent, opts, total, cmd, &counter) {
            Ok(()) => {
                println!(
                    "streamed {:.2} GiB archive in {:.1}s (dropped connections were retried per chunk, invisible to the extractor)",
                    counter.load(Ordering::Relaxed) as f64 / 1073741824.0,
                    started.elapsed().as_secs_f64()
                );
                return Ok(());
            }
            Err(e) => {
                eprintln!("stream attempt with {} failed: {e}", cmd[0]);
                last_err = if is_rar_magic(&magic) && prog_stem(&cmd[0]) == "tar" {
                    format!("{e} -- hint: 'tar' likely cannot stream RAR; install bsdtar or 7-Zip")
                } else {
                    e
                };
            }
        }
    }
    Err(format!(
        "streaming extraction failed: {last_err} (re-run to retry; partial files may exist in {})",
        opts.dest.display()
    ))
}

// -------------------------------------------------------- download mode ---

fn bitmap_path(archive: &Path) -> PathBuf {
    let mut s = archive.to_path_buf().into_os_string();
    s.push(".bitmap");
    PathBuf::from(s)
}
fn meta_path(archive: &Path) -> PathBuf {
    let mut s = archive.to_path_buf().into_os_string();
    s.push(".meta");
    PathBuf::from(s)
}

fn save_bitmap(archive: &Path, total: u64, chunk: u64, done: &[bool]) -> Result<(), String> {
    let mut bytes = Vec::with_capacity(done.len().div_ceil(8));
    for (i, d) in done.iter().enumerate() {
        if i % 8 == 0 {
            bytes.push(0);
        }
        if *d {
            let last = bytes.len() - 1;
            bytes[last] |= 1 << (i % 8);
        }
    }
    std::fs::write(bitmap_path(archive), &bytes).map_err(|e| e.to_string())?;
    std::fs::write(meta_path(archive), format!("{total} {chunk}")).map_err(|e| e.to_string())
}

fn load_bitmap(archive: &Path, total: u64, chunk: u64, n: usize) -> Vec<bool> {
    let mut done = vec![false; n];
    let meta_ok = std::fs::read_to_string(meta_path(archive))
        .map(|s| s.trim() == format!("{total} {chunk}"))
        .unwrap_or(false);
    if !meta_ok {
        return done;
    }
    if let Ok(bytes) = std::fs::read(bitmap_path(archive)) {
        for (i, d) in done.iter_mut().enumerate() {
            if let Some(b) = bytes.get(i / 8) {
                *d = b & (1 << (i % 8)) != 0;
            }
        }
    }
    done
}

fn run_download(agent: &Agent, opts: &Opts, total: u64) -> Result<(), String> {
    eprintln!(
        "download mode: archive will be stored next to the destination while it downloads \
         (peak disk = archive + extracted). Extracted afterwards and deleted."
    );
    // sibling temp: <dest>.partial-archive
    let mut os = opts.dest.clone().into_os_string();
    os.push(".partial-archive");
    let archive_path = PathBuf::from(os);
    if let Some(parent) = archive_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let chunk = 8 * MIB;
    let n_chunks = total.div_ceil(chunk) as usize;
    let mut done = load_bitmap(&archive_path, total, chunk, n_chunks);
    let have_file = std::fs::metadata(&archive_path)
        .map(|m| m.len() == total)
        .unwrap_or(false);
    if !have_file {
        done.iter_mut().for_each(|d| *d = false);
        std::fs::remove_file(bitmap_path(&archive_path)).ok();
    }
    // Create/truncate to full size (sparse where the FS supports it).
    {
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&archive_path)
            .map_err(|e| e.to_string())?;
        f.set_len(total).map_err(|e| e.to_string())?;
    }
    let state: Mutex<Vec<bool>> = Mutex::new(done.clone());
    let already: usize = done.iter().filter(|d| **d).count();
    eprintln!("{} of {} chunks already present", already, n_chunks);
    let queue: Mutex<VecDeque<usize>> = Mutex::new((0..n_chunks).filter(|&i| !done[i]).collect());
    let downloaded = std::sync::Arc::new(AtomicU64::new(0));
    let finished = std::sync::Arc::new(AtomicUsize::new(already));
    let (stop_progress, progress_handle) = {
        let finished = finished.clone();
        spawn_progress(
            format!(
                "{}  {:.2} GiB  [download -> {}]",
                archive_label(opts),
                total as f64 / 1073741824.0,
                archive_path.display()
            ),
            downloaded.clone(),
            total,
            std::sync::Arc::new(move || {
                format!(
                    "pieces: {}/{} stored (resumable)",
                    finished.load(Ordering::Relaxed),
                    n_chunks
                )
            }),
        )
    };

    std::thread::scope(|scope| {
        for _ in 0..opts.jobs {
            let queue = &queue;
            scope.spawn(|| loop {
                let idx = { queue.lock().unwrap().pop_front() };
                let Some(idx) = idx else { break };
                let start = idx as u64 * chunk;
                let len = (total - start).min(chunk) as usize;
                match read_range(agent, &opts.url, start, len, total, opts.retries) {
                    Ok(data) => {
                        let mut f = std::fs::OpenOptions::new()
                            .write(true)
                            .open(&archive_path)
                            .unwrap();
                        let _ = f.seek(SeekFrom::Start(start));
                        if f.write_all(&data).is_ok() {
                            downloaded.fetch_add(data.len() as u64, Ordering::Relaxed);
                            finished.fetch_add(1, Ordering::Relaxed);
                            let mut st = state.lock().unwrap();
                            st[idx] = true;
                            let snapshot = st.clone();
                            drop(st);
                            let _ = save_bitmap(&archive_path, total, chunk, &snapshot);
                        }
                    }
                    Err(e) => {
                        eprintln!("\nchunk {idx} failed: {e} (re-run to resume)");
                    }
                }
            });
        }
    });
    stop_progress.store(true, Ordering::Relaxed);
    let _ = progress_handle.join();
    eprintln!();
    let st = state.lock().unwrap().clone();
    if st.iter().all(|d| *d)
        && std::fs::metadata(&archive_path)
            .map(|m| m.len() == total)
            .unwrap_or(false)
    {
        std::fs::remove_file(bitmap_path(&archive_path)).ok();
        std::fs::remove_file(meta_path(&archive_path)).ok();
        eprintln!("download complete: {}", archive_path.display());
        extract_with_external_tool(&archive_path, &opts.dest)?;
        std::fs::remove_file(&archive_path).ok();
        Ok(())
    } else {
        let missing = st.iter().filter(|d| !**d).count();
        Err(format!(
            "{missing} chunks missing; re-run the same command to resume"
        ))
    }
}

fn extract_with_external_tool(archive: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let candidates: Vec<Vec<String>> = vec![
        vec![
            resolved_prog("bsdtar"),
            "-xf".into(),
            archive.display().to_string(),
            "-C".into(),
            dest.display().to_string(),
        ],
        vec![
            resolved_prog("tar"),
            "-xf".into(),
            archive.display().to_string(),
            "-C".into(),
            dest.display().to_string(),
        ],
        vec![
            resolved_prog("7z"),
            "x".into(),
            archive.display().to_string(),
            format!("-o{}", dest.display()),
        ],
        vec![
            resolved_prog("unrar"),
            "x".into(),
            archive.display().to_string(),
            format!("{}/", dest.display()),
        ],
    ];
    for cmd in candidates {
        let prog = &cmd[0];
        match std::process::Command::new(prog).args(&cmd[1..]).status() {
            Ok(st) if st.success() => return Ok(()),
            Ok(_) => continue,
            Err(_) => continue,
        }
    }
    Err(format!(
        "downloaded archive kept at {} -- no extractor found on PATH (tried bsdtar, tar, 7z, unrar). \
         Extract it manually into {}",
        archive.display(), dest.display()
    ))
}

// ----------------------------------------------------------------- main ---

fn main() {
    // No arguments on Windows (e.g. double-click): open the GUI.
    // With arguments (terminal use, or the GUI's own child process):
    // run the CLI exactly as before.
    #[cfg(windows)]
    if std::env::args_os().len() == 1 {
        gui::run();
        return;
    }
    let opts = parse_args();
    if let Err(e) = run(&opts) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(opts: &Opts) -> Result<(), String> {
    let agent = new_agent();
    let (total, archive_name) = probe(&agent, &opts.url, opts.retries)?;
    eprintln!(
        "remote size: {:.2} GiB; server supports Range",
        total as f64 / 1073741824.0
    );
    if let Some(name) = &archive_name {
        eprintln!("archive: {name}");
    }
    let mut opts_owned = opts.clone();
    opts_owned.archive_name = archive_name.clone();
    let opts = &opts_owned;

    let mode = match opts.mode {
        Mode::Auto => {
            if total == 0 {
                Mode::Download
            } else {
                match read_range(&agent, &opts.url, 0, 8, total, opts.retries) {
                    Ok(b)
                        if b.starts_with(b"PK\x03\x04")
                            || b.starts_with(b"PK\x05\x06")
                            || b.starts_with(b"PK\x07\x08") =>
                    {
                        Mode::Zip
                    }
                    // RAR/7z: stream only via bsdtar; run_stream reroutes to
                    // 7-Zip download mode or fails clearly otherwise.
                    Ok(b) if is_rar_magic(&b) || is_7z_magic(&b) => Mode::Stream,
                    // Everything else: stream through bsdtar/tar if available
                    // (no double disk); download-to-temp only as a last resort.
                    _ if on_path("bsdtar") || on_path("tar") => Mode::Stream,
                    _ => Mode::Download,
                }
            }
        }
        m => m,
    };
    let mode_name = match mode {
        Mode::Zip => "zip",
        Mode::Stream => "stream",
        Mode::Download => "download",
        Mode::Auto => "auto",
    };
    eprintln!(
        "settings: mode={mode_name} ({} connections at once, retry a failed piece {} times{})",
        opts.jobs,
        opts.retries,
        if mode == Mode::Stream {
            format!(
                ", ~{} MB kept in RAM",
                opts.prefetch_chunks as u64 * STREAM_CHUNK / MIB
            )
        } else {
            String::new()
        }
    );
    match mode {
        Mode::Auto => unreachable!(),
        Mode::Zip => run_zip(&agent, opts, total),
        Mode::Stream => run_stream(&agent, opts, total),
        Mode::Download => run_download(&agent, opts, total),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn central_entry(
        name: &str,
        crc: u32,
        comp: u32,
        uncomp: u32,
        offset: u32,
        extra: &[u8],
        disk: u16,
        adjust_extra: &[u8],
    ) -> Vec<u8> {
        fn w16(v: &mut Vec<u8>, x: u16) {
            v.extend_from_slice(&x.to_le_bytes());
        }
        fn w32(v: &mut Vec<u8>, x: u32) {
            v.extend_from_slice(&x.to_le_bytes());
        }
        let mut v = Vec::new();
        macro_rules! push16 {
            ($x:expr) => {
                w16(&mut v, $x)
            };
        }
        macro_rules! push32 {
            ($x:expr) => {
                w32(&mut v, $x)
            };
        }
        push32!(0x0201_4b50); // signature
        push16!(45); // version made by
        push16!(45); // version needed
        push16!(0); // flags
        push16!(8); // method = deflate
        push16!(0); // time
        push16!(0); // date
        push32!(crc);
        push32!(comp);
        push32!(uncomp);
        push16!(name.len() as u16);
        push16!(extra.len() as u16);
        push16!(0); // comment
        push16!(disk);
        push16!(0); // internal attrs
        push32!(0); // external attrs
        push32!(offset);
        v.extend_from_slice(name.as_bytes());
        v.extend_from_slice(extra);
        v.extend_from_slice(adjust_extra);
        v
    }

    #[test]
    fn central_directory_parses_plain_entry() {
        let cd = central_entry("dir/a.txt", 0x1234, 100, 200, 40, &[], 0, &[]);
        let entries = parse_central_directory(&cd, 0).unwrap();
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e.name, "dir/a.txt");
        assert_eq!(e.crc, 0x1234);
        assert_eq!(e.comp_size, 100);
        assert_eq!(e.uncomp_size, 200);
        assert_eq!(e.local_offset, 40);
        assert_eq!(e.method, 8);
    }

    /// Regression: archives over 4 GiB carry 0xFFFFFFFF sentinels in the
    /// fixed fields and the real values in the ZIP64 extra field (tag 0x0001,
    /// order: uncompressed, compressed, local offset). Getting this wrong
    /// breaks every large archive.
    #[test]
    fn central_directory_parses_zip64_extra() {
        let mut extra = Vec::new();
        extra.extend_from_slice(&1u16.to_le_bytes());
        extra.extend_from_slice(&24u16.to_le_bytes());
        for v in [9_000_000_000u64, 8_000_000_000, 7_000_000_000] {
            extra.extend_from_slice(&v.to_le_bytes());
        }
        let cd = central_entry(
            "big.bin",
            0xdead,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            &extra,
            0,
            &[],
        );
        let entries = parse_central_directory(&cd, 100).unwrap();
        let e = &entries[0];
        assert_eq!(e.uncomp_size, 9_000_000_000);
        assert_eq!(e.comp_size, 8_000_000_000);
        assert_eq!(e.local_offset, 7_000_000_000 + 100); // + SFX prefix adjust
    }

    #[test]
    fn central_directory_rejects_multi_disk() {
        let cd = central_entry("a", 0, 1, 1, 0, &[], 3, &[]);
        assert!(parse_central_directory(&cd, 0).is_err());
    }

    #[test]
    fn safe_join_blocks_path_escape() {
        let dest = Path::new("/tmp/out");
        assert!(safe_join(dest, "../evil").is_err());
        assert!(safe_join(dest, "a/../../evil").is_err());
        assert!(safe_join(dest, "/abs/path").is_err());
        assert!(safe_join(dest, "ok/nested/file.txt").is_ok());
        assert!(safe_join(dest, "./ok.txt").is_ok());
    }

    #[test]
    fn magic_detection() {
        assert!(is_rar_magic(b"Rar!\x1a\x07\x01\x00rest"));
        assert!(is_rar_magic(b"Rar!\x1a\x07\x00rest")); // RAR4 signature prefix
        assert!(!is_rar_magic(b"PK\x03\x04rest"));
        assert!(!is_rar_magic(b"Ra"));
        assert!(is_7z_magic(b"7z\xbc\xaf\x27\x1crest"));
        assert!(!is_7z_magic(b"Rar!\x1a\x07\x01\x00"));
    }

    #[test]
    fn filename_detection() {
        assert_eq!(
            filename_from_disposition("attachment; filename=\"game.rar\"").as_deref(),
            Some("game.rar")
        );
        assert_eq!(
            filename_from_disposition("attachment; filename*=UTF-8''My%20Game.zip").as_deref(),
            Some("My Game.zip")
        );
        assert_eq!(
            filename_from_url("https://example.com/a/b/file%20name.7z?token=x").as_deref(),
            Some("file name.7z")
        );
        // CDN-style opaque id path carries no filename.
        assert_eq!(
            filename_from_url("https://ts.example/d/ck7nob6r1bcv?v=abc"),
            None
        );
    }

    #[test]
    fn bitmap_roundtrip_and_meta_mismatch() {
        let dir = std::env::temp_dir().join(format!("streamextract-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("a.partial-archive");
        let done = vec![true, false, true, true, false];
        save_bitmap(&archive, 1000, 100, &done).unwrap();
        assert_eq!(load_bitmap(&archive, 1000, 100, 5), done);
        // Different total/chunk => stale state must be discarded, not trusted.
        assert_eq!(load_bitmap(&archive, 2000, 100, 5), vec![false; 5]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
