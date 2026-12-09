//! Minimal native Win32 GUI (Windows builds only).
//!
//! Launched when the binary is started with no arguments (double-click).
//! It drives the exact same CLI engine by spawning this same executable
//! as a child process with CLI arguments and parsing its (non-TTY)
//! single-line progress output. No new engine code paths, no extra
//! dependencies beyond the Win32 APIs linked by default on Windows.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

type HWND = *mut c_void;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

const WM_CREATE: u32 = 0x0001;
const WM_DESTROY: u32 = 0x0002;
const WM_COMMAND: u32 = 0x0111;
const WM_TIMER: u32 = 0x0113;
const WM_CTLCOLORSTATIC: u32 = 0x0138;
const WS_BORDER: u32 = 0x0080_0000;
const WM_SETFONT: u32 = 0x0030;
const WM_GETTEXT: u32 = 0x000D;
const WM_GETTEXTLENGTH: u32 = 0x000E;
const EM_SETSEL: u32 = 0x00B1;
const EM_REPLACESEL: u32 = 0x00C2;
const BM_GETCHECK: u32 = 0x00F0;
const BST_CHECKED: isize = 1;
const CB_ADDSTRING: u32 = 0x0143;
const CB_SETCURSEL: u32 = 0x014E;
const CB_GETCURSEL: u32 = 0x0147;
const CBN_SELCHANGE: u16 = 1;
const EN_CHANGE: u16 = 0x0300;
const BN_CLICKED: u16 = 0;
const PBM_SETRANGE32: u32 = 0x0406;
const PBM_SETPOS: u32 = 0x0402;

const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_GROUP: u32 = 0x0002_0000;
const WS_VSCROLL: u32 = 0x0020_0000;
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const ES_LEFT: u32 = 0x0000;
const ES_AUTOHSCROLL: u32 = 0x0080;
const ES_MULTILINE: u32 = 0x0004;
const ES_READONLY: u32 = 0x0800;
const ES_AUTOVSCROLL: u32 = 0x0040;
const BS_PUSHBUTTON: u32 = 0x0000;
const BS_CHECKBOX: u32 = 0x0003;
const BS_AUTORADIOBUTTON: u32 = 0x0009;
const CBS_DROPDOWNLIST: u32 = 0x0003;
const CBS_HASSTRINGS: u32 = 0x0100;
const PBS_SMOOTH: u32 = 0x0001;
const SW_SHOW: i32 = 5;
const SW_SHOWNORMAL: i32 = 1;
const GWLP_USERDATA: i32 = -21; // GWLP_USERDATA (not -125, that's DWLP)
const IDOK_LOCAL: usize = 101;

const IDC_LINK: usize = 201;
const IDC_DEST: usize = 202;
const IDC_BROWSE: usize = 203;
const IDC_START: usize = 204;
const IDC_CANCEL: usize = 205;
const IDC_OPEN: usize = 206;
const IDC_PRESET0: usize = 210;
const IDC_JOBS: usize = 220;
const IDC_MEM: usize = 221;
const IDC_RETRIES: usize = 222;
const IDC_MODE: usize = 230;
const IDC_FORCE: usize = 231;
const TIMER_ID: usize = 1;

extern "system" {
    fn FreeConsole() -> i32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn LoadCursorW(inst: *mut c_void, name: *const u16) -> *mut c_void;
    fn LoadIconW(inst: *mut c_void, name: *const u16) -> *mut c_void;
    fn GetDpiForSystem() -> u32;
    fn RegisterClassExW(wnd: *const WNDCLASSEXW) -> u16;
    fn CreateWindowExW(
        style: u32,
        cls: *const u16,
        name: *const u16,
        style2: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: HWND,
        menu: *mut c_void,
        inst: *mut c_void,
        param: *mut c_void,
    ) -> HWND;
    fn DefWindowProcW(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT;
    fn ShowWindow(hwnd: HWND, cmd: i32) -> i32;
    fn UpdateWindow(hwnd: HWND) -> i32;
    fn GetMessageW(msg: *mut MSG, hwnd: HWND, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const MSG) -> i32;
    fn DispatchMessageW(msg: *const MSG) -> LRESULT;
    fn PostQuitMessage(code: i32);
    fn SetTimer(hwnd: HWND, id: usize, elapse: u32, proc: *mut c_void) -> usize;
    fn KillTimer(hwnd: HWND, id: usize) -> i32;
    fn SendMessageW(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT;
    fn EnableWindow(hwnd: HWND, enable: i32) -> i32;
    fn SetWindowLongPtrW(hwnd: HWND, idx: i32, val: isize) -> isize;
    fn GetWindowLongPtrW(hwnd: HWND, idx: i32) -> isize;
    fn MessageBoxW(hwnd: HWND, text: *const u16, caption: *const u16, typ: u32) -> i32;
    fn GetStockObject(obj: i32) -> *mut c_void;
}

extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
    fn CoUninitialize();
    fn InitCommonControlsEx(info: *const INITCOMMONCONTROLSEX) -> i32;
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: u32,
        italic: u32,
        underline: u32,
        strikeout: u32,
        charset: u8,
        out_prec: u8,
        clip_prec: u8,
        quality: u8,
        pitch_family: u8,
        face: *const u16,
    ) -> *mut c_void;
    fn SHBrowseForFolderW(info: *mut BROWSEINFOW) -> *mut c_void;
    fn SHGetPathFromIDListW(pidl: *mut c_void, path: *mut u16) -> i32;
    fn ILFree(pidl: *mut c_void);
    fn ShellExecuteW(
        hwnd: HWND,
        op: *const u16,
        file: *const u16,
        params: *const u16,
        dir: *const u16,
        show: i32,
    ) -> *mut c_void;
}

#[repr(C)]
struct WNDCLASSEXW {
    size: u32,
    style: u32,
    proc: Option<WndProc>,
    cls_extra: i32,
    wnd_extra: i32,
    inst: *mut c_void,
    icon: *mut c_void,
    cursor: *mut c_void,
    background: *mut c_void,
    menu_name: *const u16,
    class_name: *const u16,
    icon_sm: *mut c_void,
}

#[repr(C)]
struct MSG {
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    time: u32,
    pt_x: i32,
    pt_y: i32,
}

#[repr(C)]
struct INITCOMMONCONTROLSEX {
    size: u32,
    icc: u32,
}

#[repr(C)]
struct BROWSEINFOW {
    owner: HWND,
    root: *mut c_void,
    display: *mut u16,
    title: *const u16,
    flags: u32,
    callback: Option<unsafe extern "system" fn(HWND, u32, LPARAM, LPARAM) -> LRESULT>,
    lparam: LPARAM,
    image: i32,
}

enum Msg {
    Log(String),
    Progress {
        pct: f64,
        downloaded: String,
        total: String,
        speed: String,
        eta: String,
        extra: String,
    },
    Detected(String, Option<String>, u64),
    DetectFailed(String),
    Done(i32),
}

static DPI_SCALE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);

fn scale(v: i32) -> i32 {
    (v as i64 * DPI_SCALE.load(Ordering::Relaxed) as i64 / 100) as i32
}

struct App {
    link: HWND,
    dest: HWND,
    jobs: HWND,
    mem: HWND,
    retries: HWND,
    mode_combo: HWND,
    force: HWND,
    cmd_preview: HWND,
    detected: HWND,
    status: HWND,
    progress: HWND,
    log: HWND,
    start_btn: HWND,
    cancel_btn: HWND,
    open_btn: HWND,
    preset_radios: [HWND; 3],
    browse_btn: HWND,
    ready_link: Option<String>,
    rx: Receiver<Msg>,
    tx: Sender<Msg>,
    child: Option<std::sync::Arc<std::sync::Mutex<Child>>>,
    cancelled: bool,
    last_probed: String,
    probe_running: bool,
    dest_dirty: bool,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = SendMessageW(hwnd, WM_GETTEXTLENGTH, 0, 0) as usize;
        let mut buf = vec![0u16; len + 1];
        SendMessageW(hwnd, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as LPARAM);
        String::from_utf16_lossy(&buf[..len])
    }
}

fn set_text(hwnd: HWND, s: &str) {
    let w = wide(s);
    unsafe {
        SendMessageW(hwnd, 0x000C, 0, w.as_ptr() as LPARAM);
    }
}

fn create(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: usize,
    inst: *mut c_void,
) -> HWND {
    let cls = wide(class);
    let txt = wide(text);
    let (x, y, w, h) = (scale(x), scale(y), scale(w), scale(h));
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            cls.as_ptr(),
            txt.as_ptr(),
            style,
            x,
            y,
            w,
            h,
            parent,
            id as *mut c_void,
            inst,
            std::ptr::null_mut(),
        )
    };
    let font_name = wide("Segoe UI");
    let font = unsafe {
        CreateFontW(
            -scale(15),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0x22,
            font_name.as_ptr(),
        )
    };
    let font = if font.is_null() {
        unsafe { GetStockObject(17) } // DEFAULT_GUI_FONT fallback
    } else {
        font
    };
    unsafe {
        SendMessageW(hwnd, WM_SETFONT, font as WPARAM, 1);
    }
    hwnd
}

fn parse_progress(token: &str) -> Option<Msg> {
    if !token.contains(" MiB/s ETA") {
        return None;
    }
    let pct: f64 = token
        .split(']')
        .nth(1)?
        .trim()
        .split('%')
        .next()?
        .trim()
        .parse()
        .ok()?;
    let after_pct = token.split(']').nth(1)?.split('%').nth(1)?.trim();
    let gib = after_pct.split(" GiB").next()?;
    let mut it = gib.split('/');
    let downloaded = it.next()?.trim().to_string();
    let total = it.next()?.trim().to_string();
    let speed = token
        .split(" GiB ")
        .nth(1)?
        .split(" MiB/s")
        .next()?
        .trim()
        .to_string();
    let eta = token
        .split("ETA ")
        .nth(1)?
        .split(" |")
        .next()?
        .trim()
        .to_string();
    let extra = token.split(" | ").nth(1).unwrap_or("").trim().to_string();
    Some(Msg::Progress {
        pct,
        downloaded,
        total,
        speed,
        eta,
        extra,
    })
}

fn pump_reader<R: Read + Send + 'static>(mut r: R, tx: Sender<Msg>) {
    let mut buf = vec![0u8; 8192];
    let mut carry = String::new();
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                carry.push_str(&String::from_utf8_lossy(&buf[..n]));
                while let Some(pos) = carry.find(|c| c == '\r' || c == '\n') {
                    let token: String = carry.drain(..=pos).collect();
                    let token = token.trim();
                    if token.is_empty() {
                        continue;
                    }
                    match parse_progress(token) {
                        Some(m) => {
                            let _ = tx.send(m);
                        }
                        None => {
                            let _ = tx.send(Msg::Log(token.to_string()));
                        }
                    }
                }
            }
        }
    }
    let tail = carry.trim();
    if !tail.is_empty() {
        let _ = tx.send(Msg::Log(tail.to_string()));
    }
}

fn append_log(log: HWND, text: &str) {
    let line = wide(&format!("{text}\r\n"));
    unsafe {
        SendMessageW(log, EM_SETSEL, usize::MAX, usize::MAX as LPARAM);
        SendMessageW(log, EM_REPLACESEL, 1, line.as_ptr() as LPARAM);
    }
}

fn truncate_middle(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max || max < 5 {
        return s.to_string();
    }
    let head = (max - 1) / 2;
    let tail = max - 1 - head;
    let h: String = chars[..head].iter().collect();
    let t: String = chars[chars.len() - tail..].iter().collect();
    format!("{h}\u{2026}{t}")
}

impl App {
    fn preset_values(&self, idx: usize) -> Option<(&str, &str, &str)> {
        match idx {
            0 => Some(("4", "256", "6")),  // Balanced
            1 => Some(("8", "512", "20")), // Fast
            2 => Some(("2", "128", "6")),  // Low memory
            _ => None,                     // Custom
        }
    }

    fn refresh_cmd_preview(&self) {
        let link = get_text(self.link);
        let dest = get_text(self.dest);
        let jobs = get_text(self.jobs);
        let mem = get_text(self.mem);
        let retries = get_text(self.retries);
        let prefetch = mem.trim().parse::<u64>().map(|m| m / 8).unwrap_or(32);
        let mode_idx = unsafe { SendMessageW(self.mode_combo, CB_GETCURSEL, 0, 0) };
        let mode = ["auto", "zip", "stream", "download"]
            .get(mode_idx as usize)
            .copied()
            .unwrap_or("auto");
        let force = unsafe { SendMessageW(self.force, BM_GETCHECK, 0, 0) } == BST_CHECKED;
        let force_txt = if force { " --force" } else { "" };
        let cmd = format!(
            "streamextract \"{}\"\r\n\"{}\"\r\n--mode {mode} --jobs {jobs} --prefetch-chunks {prefetch} --retries {retries}{force_txt}",
            truncate_middle(link.trim(), 44),
            truncate_middle(dest.trim(), 48),
        );
        set_text(self.cmd_preview, &cmd);
    }

    fn apply_preset(&self, idx: usize) {
        if let Some((j, m, r)) = self.preset_values(idx) {
            set_text(self.jobs, j);
            set_text(self.mem, m);
            set_text(self.retries, r);
        }
        self.refresh_cmd_preview();
    }

    fn try_probe(&mut self) {
        if self.probe_running {
            return;
        }
        let link = get_text(self.link);
        let link = link.trim().to_string();
        if link.len() < 12 || !link.starts_with("http") || link == self.last_probed {
            return;
        }
        self.last_probed = link.clone();
        self.probe_running = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let agent = super::new_agent();
            match super::probe(&agent, &link, 2) {
                Ok((total, name)) => {
                    let _ = tx.send(Msg::Detected(link, name, total));
                }
                Err(e) => {
                    let _ = tx.send(Msg::DetectFailed(e));
                }
            }
        });
    }

    fn start(&mut self) {
        let link = get_text(self.link).trim().to_string();
        let dest = get_text(self.dest).trim().to_string();
        if link.is_empty() || dest.is_empty() {
            let t = wide("Please paste a download link and choose a destination folder first.");
            let c = wide("streamextract");
            unsafe {
                MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), 0x10);
            }
            return;
        }
        let jobs = get_text(self.jobs);
        let mem = get_text(self.mem);
        let retries = get_text(self.retries);
        let prefetch = mem
            .trim()
            .parse::<u64>()
            .map(|m| m / 8)
            .unwrap_or(32)
            .to_string();
        let mode_idx = unsafe { SendMessageW(self.mode_combo, CB_GETCURSEL, 0, 0) };
        let mode = ["auto", "zip", "stream", "download"]
            .get(mode_idx as usize)
            .copied()
            .unwrap_or("auto");
        let force = unsafe { SendMessageW(self.force, BM_GETCHECK, 0, 0) } == BST_CHECKED;

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(_) => return,
        };
        let mut cmd = Command::new(exe);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.arg(&link)
            .arg(&dest)
            .args([
                "--mode",
                mode,
                "--jobs",
                jobs.trim(),
                "--prefetch-chunks",
                &prefetch,
                "--retries",
                retries.trim(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if force {
            cmd.arg("--force");
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                append_log(self.log, &format!("Could not start: {e}"));
                return;
            }
        };
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let tx1 = self.tx.clone();
        let pump_out = std::thread::spawn(move || pump_reader(stdout, tx1));
        let tx2 = self.tx.clone();
        let pump_err = std::thread::spawn(move || pump_reader(stderr, tx2));

        let child = std::sync::Arc::new(std::sync::Mutex::new(child));
        self.child = Some(child.clone());
        self.cancelled = false;
        let tx3 = self.tx.clone();
        std::thread::spawn(move || {
            let _ = pump_out.join();
            let _ = pump_err.join();
            let code = loop {
                let mut guard = child.lock().unwrap();
                match guard.try_wait() {
                    Ok(Some(status)) => break status.code().unwrap_or(-1),
                    Ok(None) => {
                        drop(guard);
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => break -1,
                }
            };
            let _ = tx3.send(Msg::Done(code));
        });

        unsafe {
            EnableWindow(self.start_btn, 0);
            EnableWindow(self.cancel_btn, 1);
            EnableWindow(self.open_btn, 0);
            SendMessageW(self.progress, PBM_SETPOS, 0, 0);
        }
        set_text(self.status, "Starting...");
        append_log(self.log, &format!("Starting: {link} -> {dest}"));
    }

    fn cancel(&mut self) {
        self.cancelled = true;
        if let Some(child) = &self.child {
            if let Ok(mut guard) = child.lock() {
                let _ = guard.kill();
            }
        }
        set_text(self.status, "Cancelling...");
    }

    fn handle_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Log(line) => append_log(self.log, &line),
            Msg::Progress {
                pct,
                downloaded,
                total,
                speed,
                eta,
                extra,
            } => {
                unsafe {
                    SendMessageW(self.progress, PBM_SETPOS, (pct * 10.0) as usize, 0);
                }
                set_text(
                    self.status,
                    &format!(
                        "{downloaded}/{total} GiB  ·  {speed} MiB/s  ·  ETA {eta}  ·  {extra}"
                    ),
                );
            }
            Msg::Detected(link, name, total) => {
                self.ready_link = Some(link);
                unsafe {
                    EnableWindow(self.browse_btn, 1);
                }
                self.probe_running = false;
                let gib = total as f64 / 1073741824.0;
                let label = match &name {
                    Some(n) => format!("✓ {n} · {gib:.2} GiB · ready"),
                    None => format!("✓ {gib:.2} GiB · ready"),
                };
                set_text(self.detected, &label);
                if !self.dest_dirty {
                    if let Some(n) = &name {
                        let stem = std::path::Path::new(n)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "archive".to_string());
                        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
                        set_text(self.dest, &format!("{home}\\Downloads\\{stem}"));
                    }
                }
                self.refresh_cmd_preview();
            }
            Msg::DetectFailed(e) => {
                self.probe_running = false;
                self.ready_link = None;
                unsafe {
                    EnableWindow(self.browse_btn, 0);
                }
                let msg = if e.contains("Range") {
                    "✗ This server doesn't allow resuming downloads — try a direct mirror link."
                } else {
                    "✗ Couldn't read this link. Check it's a direct download link (not a web page)."
                };
                set_text(self.detected, msg);
            }
            Msg::Done(code) => {
                unsafe {
                    EnableWindow(self.start_btn, 1);
                    EnableWindow(self.cancel_btn, 0);
                    if code == 0 {
                        EnableWindow(self.open_btn, 1);
                        SendMessageW(self.progress, PBM_SETPOS, 1000, 0);
                    }
                }
                set_text(
                    self.status,
                    if code == 0 {
                        "Finished ✓"
                    } else if self.cancelled {
                        "Download cancelled."
                    } else if code == -1 {
                        "Stopped."
                    } else {
                        "Finished with an error — see log below."
                    },
                );
                self.child = None;
            }
        }
    }
}

fn browse_folder(parent: HWND) -> Option<String> {
    let mut display = vec![0u16; 260];
    let title = wide("Choose destination folder");
    let mut info = BROWSEINFOW {
        owner: parent,
        root: std::ptr::null_mut(),
        display: display.as_mut_ptr(),
        title: title.as_ptr(),
        flags: 0x0040 | 0x0001, // BIF_NEWDIALOGSTYLE | BIF_RETURNONLYFSDIRS
        callback: None,
        lparam: 0,
        image: 0,
    };
    let pidl = unsafe { SHBrowseForFolderW(&mut info) };
    if pidl.is_null() {
        return None;
    }
    let mut path = vec![0u16; 1024];
    let ok = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
    unsafe {
        ILFree(pidl);
    }
    if ok == 0 {
        return None;
    }
    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    Some(String::from_utf16_lossy(&path[..end]))
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let app_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut App;
    match msg {
        WM_CREATE => {
            let app = unsafe { (*(l as *const CREATESTRUCTW)).param as *mut App };
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, app as isize);
            }
            0
        }
        WM_CTLCOLORSTATIC => unsafe { GetStockObject(0) as LRESULT }, // WHITE_BRUSH
        WM_TIMER => {
            if !app_ptr.is_null() {
                let app = unsafe { &mut *app_ptr };
                while let Ok(m) = app.rx.try_recv() {
                    app.handle_msg(m);
                }
                app.try_probe();
                app.refresh_cmd_preview();
            }
            0
        }
        WM_COMMAND => {
            if app_ptr.is_null() {
                return 0;
            }
            let app = unsafe { &mut *app_ptr };
            let id = w & 0xffff;
            let code = (w >> 16) as u16;
            match id {
                IDC_BROWSE => {
                    if code == BN_CLICKED {
                        if let Some(p) = browse_folder(hwnd) {
                            set_text(app.dest, &p);
                            app.dest_dirty = true;
                        }
                    }
                }
                IDC_START => {
                    if code == BN_CLICKED {
                        app.start();
                    }
                }
                IDC_CANCEL => {
                    if code == BN_CLICKED {
                        app.cancel();
                    }
                }
                IDC_OPEN => {
                    if code == BN_CLICKED {
                        let dest = get_text(app.dest);
                        let op = wide("open");
                        let f = wide(&dest);
                        unsafe {
                            ShellExecuteW(
                                hwnd,
                                op.as_ptr(),
                                f.as_ptr(),
                                std::ptr::null(),
                                std::ptr::null(),
                                SW_SHOWNORMAL,
                            );
                        }
                    }
                }
                x if (IDC_PRESET0..=IDC_PRESET0 + 2).contains(&x) => {
                    if code == BN_CLICKED {
                        app.apply_preset(id - IDC_PRESET0);
                    }
                }
                IDC_LINK => {
                    if code == EN_CHANGE {
                        let cur = get_text(app.link);
                        if app.ready_link.as_deref() != Some(cur.as_str()) {
                            unsafe {
                                EnableWindow(app.browse_btn, 0);
                            }
                        }
                        app.refresh_cmd_preview();
                    }
                }
                IDC_DEST => {
                    if code == EN_CHANGE {
                        app.dest_dirty = true;
                        app.refresh_cmd_preview();
                    }
                }
                IDC_JOBS | IDC_MEM | IDC_RETRIES => {
                    if code == EN_CHANGE {
                        app.refresh_cmd_preview();
                    }
                }
                IDC_MODE => {
                    if code == CBN_SELCHANGE {
                        app.refresh_cmd_preview();
                    }
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            if !app_ptr.is_null() {
                let app = unsafe { &mut *app_ptr };
                app.cancel();
                unsafe {
                    KillTimer(hwnd, TIMER_ID);
                }
            }
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

#[repr(C)]
struct CREATESTRUCTW {
    param: *mut c_void,
    inst: *mut c_void,
    menu: WPARAM,
    parent: HWND,
    cy: i32,
    cx: i32,
    y: i32,
    x: i32,
    style: u32,
    name: *const u16,
    class: *const u16,
    extra: u32,
}

pub fn run() {
    unsafe {
        FreeConsole();
        // SHBrowseForFolder (new dialog style) requires COM init.
        CoInitializeEx(std::ptr::null_mut(), 0x2); // COINIT_APARTMENTTHREADED
    }
    let dpi = unsafe { GetDpiForSystem() };
    if dpi > 0 {
        DPI_SCALE.store(dpi * 100 / 96, Ordering::Relaxed);
    }
    let (tx, rx) = channel::<Msg>();
    let inst = unsafe { GetModuleHandleW(std::ptr::null()) };

    let icc = INITCOMMONCONTROLSEX {
        size: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        icc: 0x20,
    };
    unsafe {
        InitCommonControlsEx(&icc);
    }

    // App is leaked intentionally: it owns window controls for the
    // lifetime of the (single, process-lifetime) main window.
    let app: &'static mut App = Box::leak(Box::new(App {
        link: std::ptr::null_mut(),
        dest: std::ptr::null_mut(),
        jobs: std::ptr::null_mut(),
        mem: std::ptr::null_mut(),
        retries: std::ptr::null_mut(),
        mode_combo: std::ptr::null_mut(),
        force: std::ptr::null_mut(),
        cmd_preview: std::ptr::null_mut(),
        detected: std::ptr::null_mut(),
        status: std::ptr::null_mut(),
        progress: std::ptr::null_mut(),
        log: std::ptr::null_mut(),
        start_btn: std::ptr::null_mut(),
        cancel_btn: std::ptr::null_mut(),
        open_btn: std::ptr::null_mut(),
        preset_radios: [std::ptr::null_mut(); 3],
        browse_btn: std::ptr::null_mut(),
        ready_link: None,
        rx,
        tx,
        child: None,
        cancelled: false,
        last_probed: String::new(),
        probe_running: false,
        dest_dirty: false,
    }));

    let class_name = wide("streamextractGui");
    let cursor = unsafe { LoadCursorW(inst, 32512usize as *const u16) };
    let mut window_icon = unsafe { LoadIconW(inst, 1usize as *const u16) };
    if window_icon.is_null() {
        window_icon = unsafe { LoadIconW(inst, 14usize as *const u16) };
    }
    let wc = WNDCLASSEXW {
        size: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        proc: Some(wnd_proc),
        cls_extra: 0,
        wnd_extra: 0,
        inst,
        icon: window_icon,
        cursor,
        background: 6usize as *mut c_void, // COLOR_WINDOW + 1
        menu_name: std::ptr::null(),
        class_name: class_name.as_ptr(),
        icon_sm: std::ptr::null_mut(),
    };
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return;
    }

    let title = wide("streamextract");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            scale(80),
            scale(60),
            scale(560),
            scale(734),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            inst,
            app as *mut App as *mut c_void,
        )
    };
    if hwnd.is_null() {
        return;
    }

    let (
        link,
        dest,
        jobs,
        mem,
        retries,
        mode_combo,
        force,
        cmd_preview,
        detected,
        status,
        progress,
        log,
        start_btn,
        cancel_btn,
        open_btn,
        browse_btn,
        radios,
    ) = unsafe {
        let intro = create(
            hwnd,
            "STATIC",
            "Download and extract large archives straight to disk — no double space.",
            WS_CHILD | WS_VISIBLE,
            20,
            10,
            505,
            32,
            0,
            inst,
        );
        let _ = intro;
        create(
            hwnd,
            "STATIC",
            "Download link",
            WS_CHILD | WS_VISIBLE,
            20,
            50,
            300,
            20,
            0,
            inst,
        );
        let link = create(
            hwnd,
            "EDIT",
            "",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_LEFT | ES_AUTOHSCROLL,
            20,
            72,
            505,
            24,
            IDC_LINK,
            inst,
        );
        let detected = create(
            hwnd,
            "STATIC",
            "Paste a direct link — file name and size appear here.",
            WS_CHILD | WS_VISIBLE,
            20,
            102,
            505,
            20,
            0,
            inst,
        );
        create(
            hwnd,
            "STATIC",
            "Save to",
            WS_CHILD | WS_VISIBLE,
            20,
            130,
            300,
            20,
            0,
            inst,
        );
        let dest = create(
            hwnd,
            "EDIT",
            "",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_LEFT | ES_AUTOHSCROLL,
            20,
            152,
            395,
            24,
            IDC_DEST,
            inst,
        );
        let browse_btn = create(
            hwnd,
            "BUTTON",
            "Browse...",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            425,
            152,
            100,
            24,
            IDC_BROWSE,
            inst,
        );
        EnableWindow(browse_btn, 0); // enabled once a pasted link is verified ready
        create(
            hwnd,
            "STATIC",
            "Preset",
            WS_CHILD | WS_VISIBLE,
            20,
            186,
            300,
            20,
            0,
            inst,
        );
        let r0 = create(
            hwnd,
            "BUTTON",
            "Balanced",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTORADIOBUTTON | WS_GROUP,
            20,
            208,
            110,
            22,
            IDC_PRESET0,
            inst,
        );
        let r1 = create(
            hwnd,
            "BUTTON",
            "Fast",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTORADIOBUTTON,
            140,
            208,
            110,
            22,
            IDC_PRESET0 + 1,
            inst,
        );
        let r2 = create(
            hwnd,
            "BUTTON",
            "Low memory",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTORADIOBUTTON,
            260,
            208,
            140,
            22,
            IDC_PRESET0 + 2,
            inst,
        );
        create(
            hwnd,
            "STATIC",
            "Advanced options",
            WS_CHILD | WS_VISIBLE,
            20,
            240,
            300,
            20,
            0,
            inst,
        );
        create(
            hwnd,
            "STATIC",
            "Connections at once",
            WS_CHILD | WS_VISIBLE,
            20,
            266,
            150,
            20,
            0,
            inst,
        );
        let jobs = create(
            hwnd,
            "EDIT",
            "4",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_LEFT,
            175,
            264,
            60,
            22,
            IDC_JOBS,
            inst,
        );
        create(
            hwnd,
            "STATIC",
            "Memory buffer (MB)",
            WS_CHILD | WS_VISIBLE,
            255,
            266,
            120,
            20,
            0,
            inst,
        );
        let mem = create(
            hwnd,
            "EDIT",
            "256",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_LEFT,
            380,
            264,
            60,
            22,
            IDC_MEM,
            inst,
        );
        create(
            hwnd,
            "STATIC",
            "Retries per piece",
            WS_CHILD | WS_VISIBLE,
            20,
            294,
            150,
            20,
            0,
            inst,
        );
        let retries = create(
            hwnd,
            "EDIT",
            "6",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_LEFT,
            175,
            292,
            60,
            22,
            IDC_RETRIES,
            inst,
        );
        create(
            hwnd,
            "STATIC",
            "Mode",
            WS_CHILD | WS_VISIBLE,
            255,
            294,
            80,
            20,
            0,
            inst,
        );
        let mode_combo = create(
            hwnd,
            "COMBOBOX",
            "",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST | CBS_HASSTRINGS | WS_VSCROLL,
            340,
            292,
            185,
            120,
            IDC_MODE,
            inst,
        );
        for m in ["Auto (recommended)", "ZIP", "Stream", "Download"] {
            let w = wide(m);
            SendMessageW(mode_combo, CB_ADDSTRING, 0, w.as_ptr() as LPARAM);
        }
        SendMessageW(mode_combo, CB_SETCURSEL, 0, 0);
        let _ = SendMessageW(r0, 0x00F1, 1, 0); // BM_SETCHECK checked
        let force = create(
            hwnd,
            "BUTTON",
            "Force re-download everything (ignore finished files)",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_CHECKBOX,
            20,
            322,
            420,
            22,
            IDC_FORCE,
            inst,
        );
        let cmd_preview = create(
            hwnd,
            "STATIC",
            "",
            WS_CHILD | WS_VISIBLE,
            20,
            348,
            505,
            60,
            0,
            inst,
        );
        let start_btn = create(
            hwnd,
            "BUTTON",
            "Start download",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            20,
            414,
            180,
            34,
            IDC_START,
            inst,
        );
        let cancel_btn = create(
            hwnd,
            "BUTTON",
            "Cancel",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            210,
            414,
            120,
            34,
            IDC_CANCEL,
            inst,
        );
        let open_btn = create(
            hwnd,
            "BUTTON",
            "Open destination folder",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
            340,
            414,
            185,
            34,
            IDC_OPEN,
            inst,
        );
        EnableWindow(open_btn, 0);
        EnableWindow(cancel_btn, 0);
        let progress = create(
            hwnd,
            "msctls_progress32",
            "",
            WS_CHILD | WS_VISIBLE | PBS_SMOOTH,
            20,
            460,
            505,
            18,
            0,
            inst,
        );
        SendMessageW(progress, PBM_SETRANGE32, 0, (1000 << 16) as LPARAM);
        let status = create(
            hwnd,
            "STATIC",
            "Ready.",
            WS_CHILD | WS_VISIBLE,
            20,
            484,
            505,
            20,
            0,
            inst,
        );
        let log = create(
            hwnd,
            "EDIT",
            "",
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | ES_LEFT
                | ES_MULTILINE
                | ES_READONLY
                | ES_AUTOVSCROLL
                | WS_VSCROLL,
            20,
            510,
            505,
            150,
            0,
            inst,
        );
        {
            let log_face = wide("Consolas");
            let log_font = {
                CreateFontW(
                    -scale(16),
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    5,
                    0x22,
                    log_face.as_ptr(),
                )
            };
            if !log_font.is_null() {
                SendMessageW(log, WM_SETFONT, log_font as WPARAM, 1);
            }
        }
        (
            link,
            dest,
            jobs,
            mem,
            retries,
            mode_combo,
            force,
            cmd_preview,
            detected,
            status,
            progress,
            log,
            start_btn,
            cancel_btn,
            open_btn,
            browse_btn,
            [r0, r1, r2],
        )
    };

    app.link = link;
    app.dest = dest;
    app.jobs = jobs;
    app.mem = mem;
    app.retries = retries;
    app.mode_combo = mode_combo;
    app.force = force;
    app.cmd_preview = cmd_preview;
    app.detected = detected;
    app.status = status;
    app.progress = progress;
    app.log = log;
    app.start_btn = start_btn;
    app.cancel_btn = cancel_btn;
    app.open_btn = open_btn;
    app.preset_radios = radios;
    app.browse_btn = browse_btn;
    app.refresh_cmd_preview();

    unsafe {
        SetTimer(hwnd, TIMER_ID, 200, std::ptr::null_mut());
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
    }

    let mut msg = MSG {
        hwnd: std::ptr::null_mut(),
        message: 0,
        w: 0,
        l: 0,
        time: 0,
        pt_x: 0,
        pt_y: 0,
    };
    loop {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = IDOK_LOCAL;
    }
    unsafe {
        CoUninitialize();
    }
}
