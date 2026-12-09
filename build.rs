//! Link the vendored static libarchive when a build artifact is present
//! for the target triple (see scripts/build-libarchive-windows.sh).
//! Targets without an artifact simply build without the embedded decoder
//! and keep using the system bsdtar/tar as before.
use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(embedded_libarchive)");
    println!("cargo:rerun-if-changed=third_party/libarchive");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/streamextract.ico");
    let target = std::env::var("TARGET").unwrap_or_default();
    let dir = Path::new("third_party/libarchive").join(&target);
    let lib = dir.join("libarchive.a");
    if lib.exists() {
        println!("cargo:rustc-cfg=embedded_libarchive");
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=static=archive");
        if target.contains("windows") {
            for l in ["bcrypt", "xmllite", "uuid"] {
                println!("cargo:rustc-link-lib={l}");
            }
        }
    }
    // GUI (src/gui.rs) Win32 libraries on Windows targets.
    if target.contains("windows") {
        for l in ["user32", "shell32", "comctl32", "gdi32", "ole32"] {
            println!("cargo:rustc-link-lib={l}");
        }
        embed_manifest();
    }
}

/// Embed assets/app.manifest so common controls use the modern visual
/// style instead of the classic Windows theme. Uses windres when
/// available (MinGW/MSYS2), else `zig rc`. Skipped silently otherwise.
fn embed_manifest() {
    use std::path::PathBuf;
    let out_dir = std::env::var("OUT_DIR").unwrap_or_default();
    if out_dir.is_empty() {
        return;
    }
    let obj = PathBuf::from(&out_dir).join("app_manifest.o");
    let rc = PathBuf::from("assets/app.rc");
    let find_prog = |names: &[&str]| -> Option<PathBuf> {
        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            for n in names {
                let cand = dir.join(n);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
        None
    };
    let attempts: Vec<(PathBuf, Vec<String>)> = {
        let mut v = Vec::new();
        if let Some(p) = find_prog(&["windres", "x86_64-w64-mingw32-windres"]) {
            v.push((
                p,
                vec![
                    rc.display().to_string(),
                    "-O".into(),
                    "coff".into(),
                    "-o".into(),
                    obj.display().to_string(),
                ],
            ));
        }
        if let Some(p) = std::env::var_os("ZIG")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| find_prog(&["zig"]))
        {
            v.push((
                p,
                vec![
                    "rc".into(),
                    rc.display().to_string(),
                    obj.display().to_string(),
                ],
            ));
        }
        v
    };
    for (prog, args) in attempts {
        let ok = std::process::Command::new(&prog)
            .args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && obj.is_file() {
            println!("cargo:rustc-link-arg={}", obj.display());
            return;
        }
    }
}
