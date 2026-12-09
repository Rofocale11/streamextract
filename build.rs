//! Link the vendored static libarchive when a build artifact is present
//! for the target triple (see scripts/build-libarchive-windows.sh).
//! Targets without an artifact simply build without the embedded decoder
//! and keep using the system bsdtar/tar as before.
use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(embedded_libarchive)");
    println!("cargo:rerun-if-changed=third_party/libarchive");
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
    // GUI (src/gui.rs)Win32 libraries on Windows targets.
    if target.contains("windows") {
        for l in ["user32", "shell32", "comctl32", "gdi32"] {
            println!("cargo:rustc-link-lib={l}");
        }
    }
}
