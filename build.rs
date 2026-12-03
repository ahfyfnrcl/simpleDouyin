// Copies libmpv-2.dll next to the built exe so the spike runs from anywhere.
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Set MPV_DEV_DIR (the folder with libmpv-2.dll) or drop the files in
    // ./mpv-dev next to Cargo.toml.
    let dir = std::env::var("MPV_DEV_DIR").unwrap_or_else(|_| "mpv-dev".to_string());
    let dll = Path::new(&dir).join("libmpv-2.dll");
    if !dll.exists() {
        println!(
            "cargo:warning=libmpv-2.dll not found at {dll:?}; set MPV_DEV_DIR to the mpv-dev folder"
        );
        return;
    }
    // Find the "build" dir in OUT_DIR and take its parent as the profile dir.
    let mut cursor = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let profile_dir = loop {
        if cursor.file_name().and_then(|n| n.to_str()) == Some("build") {
            break cursor.parent().expect("profile dir").to_path_buf();
        }
        cursor = match cursor.parent() {
            Some(p) => p.to_path_buf(),
            None => return,
        };
    };
    let target = profile_dir.join("libmpv-2.dll");
    let _ = std::fs::copy(&dll, &target);
}
