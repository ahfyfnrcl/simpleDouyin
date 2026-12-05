// Embeds Windows executable resources and copies playback runtime DLLs.
use std::path::{Path, PathBuf};

fn copy_if_needed(src: &Path, dst: &Path) {
    if !src.is_file() {
        return;
    }
    let same_len = match (std::fs::metadata(src), std::fs::metadata(dst)) {
        (Ok(a), Ok(b)) => a.len() == b.len(),
        _ => false,
    };
    if !same_len {
        let _ = std::fs::copy(src, dst);
    }
}

fn find_profile_dir() -> Option<PathBuf> {
    let mut cursor = PathBuf::from(std::env::var("OUT_DIR").ok()?);
    loop {
        if cursor.file_name().and_then(|n| n.to_str()) == Some("build") {
            return cursor.parent().map(Path::to_path_buf);
        }
        cursor = cursor.parent()?.to_path_buf();
    }
}

fn copy_angle_dlls(profile_dir: &Path) {
    let base = std::env::var("ANGLE_DEV_DIR").unwrap_or_else(|_| "angle-dev".to_string());
    let base_path = Path::new(&base);
    let candidates = [base_path.to_path_buf(), base_path.join("angle-x64").join("bin")];
    let Some(angle_dir) = candidates
        .into_iter()
        .find(|d| d.join("libEGL.dll").is_file() && d.join("libGLESv2.dll").is_file())
    else {
        return;
    };
    for dll in ["libEGL.dll", "libGLESv2.dll", "d3dcompiler_47.dll"] {
        copy_if_needed(&angle_dir.join(dll), &profile_dir.join(dll));
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=MPV_DEV_DIR");
    println!("cargo:rerun-if-env-changed=ANGLE_DEV_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let mut resources = winresource::WindowsResource::new();
    resources
        .set_icon("assets/icon.ico")
        .set("ProductName", "simpleDouyin")
        .set("FileDescription", "simpleDouyin")
        .set("OriginalFilename", "simpleDouyin.exe");
    resources.compile().expect("failed to embed Windows executable resources");

    // Set MPV_DEV_DIR (the folder with libmpv-2.dll and libmpv.dll.a) or drop
    // the files in ./mpv-dev next to Cargo.toml.
    let dir = std::env::var("MPV_DEV_DIR").unwrap_or_else(|_| "mpv-dev".to_string());
    let dir_path = Path::new(&dir);
    if dir_path.exists() {
        let abs = if dir_path.is_absolute() {
            dir_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(dir_path))
                .unwrap_or_else(|_| dir_path.to_path_buf())
        };
        println!("cargo:rustc-link-search=native={}", abs.display());
    }

    let Some(profile_dir) = find_profile_dir() else {
        return;
    };

    let dll = dir_path.join("libmpv-2.dll");
    if dll.exists() {
        copy_if_needed(&dll, &profile_dir.join("libmpv-2.dll"));
    } else {
        println!(
            "cargo:warning=libmpv-2.dll not found at {dll:?}; set MPV_DEV_DIR to the mpv-dev folder"
        );
    }

    copy_angle_dlls(&profile_dir);
}
