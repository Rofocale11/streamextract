//! In-process stream extraction via statically linked libarchive (C FFI).
//!
//! Only compiled when build.rs finds a vendored libarchive.a for the
//! target (currently x86_64-pc-windows-gnu). Used as a fallback when no
//! system bsdtar exists: RAR/7z data is fed from our parallel ranged
//! prefetcher through libarchive's read callbacks and entries are written
//! straight to the destination -- archive bytes are never stored on disk.
//!
//! The vendored build has optional compression libraries disabled, so
//! this path is for RAR/7z/uncompressed-tar payloads; gzip-family formats
//! keep using the system tar/bsdtar (which the caller prefers anyway).

use std::ffi::{c_char, c_int, c_void, CStr};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::{Opts, PrefetchReader, STREAM_CHUNK};

const ARCHIVE_OK: c_int = 0;
const ARCHIVE_EOF: c_int = 1;
const ARCHIVE_RETRY: c_int = -10;
const ARCHIVE_WARN: c_int = -20;
const AE_IFREG: u32 = 0o100000;
const AE_IFDIR: u32 = 0o040000;

#[allow(non_camel_case_types)]
enum Archive {}
#[allow(non_camel_case_types)]
enum ArchiveEntry {}

type ReadCb = unsafe extern "C" fn(*mut Archive, *mut c_void, *mut *const c_void) -> isize;
type SkipCb = unsafe extern "C" fn(*mut Archive, *mut c_void, i64) -> isize;

extern "C" {
    fn archive_read_new() -> *mut Archive;
    fn archive_read_support_format_all(a: *mut Archive) -> c_int;
    fn archive_read_support_filter_all(a: *mut Archive) -> c_int;
    fn archive_read_open2(
        a: *mut Archive,
        client: *mut c_void,
        open_cb: Option<unsafe extern "C" fn(*mut Archive, *mut c_void) -> c_int>,
        read_cb: Option<ReadCb>,
        skip_cb: Option<SkipCb>,
        close_cb: Option<unsafe extern "C" fn(*mut Archive, *mut c_void) -> c_int>,
    ) -> c_int;
    fn archive_read_next_header(a: *mut Archive, entry: *mut *mut ArchiveEntry) -> c_int;
    fn archive_read_data(a: *mut Archive, buf: *mut c_void, len: usize) -> isize;
    fn archive_read_data_skip(a: *mut Archive) -> c_int;
    fn archive_read_free(a: *mut Archive) -> c_int;
    fn archive_error_string(a: *mut Archive) -> *const c_char;
    fn archive_entry_pathname(e: *const ArchiveEntry) -> *const c_char;
    fn archive_entry_filetype(e: *const ArchiveEntry) -> u32;
    fn archive_entry_size(e: *const ArchiveEntry) -> i64;
    fn archive_entry_is_encrypted(e: *const ArchiveEntry) -> c_int;
}

pub struct EmbeddedUi {
    current: std::sync::Mutex<String>,
    files_done: std::sync::atomic::AtomicUsize,
}

impl EmbeddedUi {
    fn new() -> Self {
        Self {
            current: std::sync::Mutex::new("starting...".to_string()),
            files_done: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

struct Client {
    reader: PrefetchReader,
    buf: Vec<u8>,
    scratch: Vec<u8>,
}

unsafe extern "C" fn read_cb(
    _a: *mut Archive,
    client: *mut c_void,
    out: *mut *const c_void,
) -> isize {
    let c = unsafe { &mut *(client as *mut Client) };
    match c.reader.read(&mut c.buf) {
        Ok(0) => 0,
        Ok(n) => {
            unsafe { *out = c.buf.as_ptr().cast() };
            n as isize
        }
        Err(_) => -1,
    }
}

unsafe extern "C" fn skip_cb(_a: *mut Archive, client: *mut c_void, request: i64) -> isize {
    let c = unsafe { &mut *(client as *mut Client) };
    let mut remaining = request;
    while remaining > 0 {
        let want = (remaining as usize).min(c.scratch.len());
        match c.reader.read(&mut c.scratch[..want]) {
            Ok(0) => break,
            Ok(n) => remaining -= n as i64,
            Err(_) => break,
        }
    }
    (request - remaining) as isize
}

fn err_string(a: *mut Archive) -> String {
    unsafe {
        let p = archive_error_string(a);
        if p.is_null() {
            "libarchive error".to_string()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

pub fn run_embedded_stream(
    agent: &super::Agent,
    opts: &Opts,
    total: u64,
    counter: &Arc<AtomicU64>,
) -> Result<(), String> {
    std::fs::create_dir_all(&opts.dest).map_err(|e| e.to_string())?;
    eprintln!(
        "stream mode: built-in libarchive ({} connections, {:.0} MiB RAM window) -> {}",
        opts.jobs,
        opts.prefetch_chunks as u64 * STREAM_CHUNK / super::MIB,
        opts.dest.display()
    );
    let total_chunks = total.div_ceil(STREAM_CHUNK);
    let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, Result<Vec<u8>, String>)>(
        opts.prefetch_chunks.max(1),
    );
    let next_chunk = AtomicU64::new(0);
    let ui = Arc::new(EmbeddedUi::new());
    let (stop_progress, progress_handle) = {
        let ui = ui.clone();
        super::spawn_progress(
            format!(
                "{}  {:.2} GiB  [stream \u{b7} built-in]",
                super::archive_label(opts),
                total as f64 / 1073741824.0
            ),
            counter.clone(),
            total,
            Arc::new(move || {
                let cur = ui.current.lock().unwrap().clone();
                let cur = if cur.chars().count() > 64 {
                    format!(
                        "\u{2026}{}",
                        cur.chars()
                            .skip(cur.chars().count() - 63)
                            .collect::<String>()
                    )
                } else {
                    cur
                };
                format!(
                    "current: {cur}   files done: {}",
                    ui.files_done.load(Ordering::Relaxed)
                )
            }),
        )
    };
    let result: Result<(), String> = std::thread::scope(|scope| {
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
                let res = super::read_range(agent, &opts.url, start, len, total, opts.retries);
                if tx.send((idx, res)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        let mut client = Client {
            reader: PrefetchReader {
                rx,
                total_chunks,
                next: 0,
                buf: Vec::new(),
                pos: 0,
                pending: Default::default(),
                counter: counter.clone(),
            },
            buf: vec![0u8; 256 * 1024],
            scratch: vec![0u8; 64 * 1024],
        };
        decode(&mut client, &opts.dest, &ui)
    });
    stop_progress.store(true, Ordering::Relaxed);
    let _ = progress_handle.join();
    eprintln!();
    result
}

fn decode(client: &mut Client, dest: &Path, ui: &EmbeddedUi) -> Result<(), String> {
    unsafe {
        let a = archive_read_new();
        if a.is_null() {
            return Err("archive_read_new failed".into());
        }
        let finish = |a: *mut Archive, r: Result<(), String>| -> Result<(), String> {
            archive_read_free(a);
            r
        };
        archive_read_support_format_all(a);
        archive_read_support_filter_all(a);
        let rc = archive_read_open2(
            a,
            client as *mut Client as *mut c_void,
            None,
            Some(read_cb),
            Some(skip_cb),
            None,
        );
        if rc != ARCHIVE_OK {
            return finish(a, Err(format!("libarchive open failed: {}", err_string(a))));
        }
        loop {
            let mut entry: *mut ArchiveEntry = std::ptr::null_mut();
            let rc = archive_read_next_header(a, &mut entry);
            if rc == ARCHIVE_EOF {
                break;
            }
            if rc < 0 && rc != ARCHIVE_WARN {
                return finish(
                    a,
                    Err(format!("libarchive header error: {}", err_string(a))),
                );
            }
            if entry.is_null() {
                let _ = archive_read_data_skip(a);
                continue;
            }
            if archive_entry_is_encrypted(entry) != 0 {
                return finish(
                    a,
                    Err("libarchive: encrypted entries are not supported".into()),
                );
            }
            let path_ptr = archive_entry_pathname(entry);
            if path_ptr.is_null() {
                let _ = archive_read_data_skip(a);
                continue;
            }
            let name = CStr::from_ptr(path_ptr).to_string_lossy().into_owned();
            *ui.current.lock().unwrap() = name.clone();
            let ftype = archive_entry_filetype(entry);
            let expected = archive_entry_size(entry);
            let out_path = match super::safe_join(dest, &name) {
                Ok(p) => p,
                Err(e) => {
                    let _ = archive_read_data_skip(a);
                    eprintln!("skipping entry: {e}");
                    continue;
                }
            };
            if ftype & 0o170000 == AE_IFDIR {
                let _ = std::fs::create_dir_all(&out_path);
                let _ = archive_read_data_skip(a);
                continue;
            }
            if ftype & 0o170000 != AE_IFREG {
                // symlinks/hardlinks/devices: not recreated by the embedded
                // fallback (regular game files are unaffected)
                let _ = archive_read_data_skip(a);
                continue;
            }
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut file = match std::fs::File::create(&out_path) {
                Ok(f) => f,
                Err(e) => {
                    let _ = archive_read_data_skip(a);
                    return finish(a, Err(format!("{}: {e}", out_path.display())));
                }
            };
            let mut buf = vec![0u8; 256 * 1024];
            let mut written: i64 = 0;
            let mut retries = 0;
            loop {
                let n = archive_read_data(a, buf.as_mut_ptr().cast(), buf.len());
                if n > 0 {
                    if let Err(e) = file.write_all(&buf[..n as usize]) {
                        return finish(a, Err(format!("{}: {e}", out_path.display())));
                    }
                    written += n as i64;
                } else if n == 0 {
                    break;
                } else if n == ARCHIVE_RETRY as isize && retries < 10 {
                    retries += 1;
                    continue;
                } else {
                    return finish(
                        a,
                        Err(format!(
                            "libarchive data error on {name}: {}",
                            err_string(a)
                        )),
                    );
                }
            }
            drop(file);
            if expected >= 0 && written != expected {
                let _ = std::fs::remove_file(&out_path);
                return finish(
                    a,
                    Err(format!(
                        "{name}: integrity check failed (wrote {written}/{expected} bytes)"
                    )),
                );
            }
            ui.files_done.fetch_add(1, Ordering::Relaxed);
        }
        finish(a, Ok(()))
    }
}
