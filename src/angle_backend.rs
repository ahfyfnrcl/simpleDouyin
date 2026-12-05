//! Windows ANGLE/EGL bootstrap for direct D3D11 hardware decoding (`d3d11-egl`).
//!
//! Loads `libGLESv2.dll` and `libEGL.dll` only from an explicit `SIMPLEDOUYIN_ANGLE_DIR`
//! or bundled next to the application executable (`<exe_dir>/angle/` or `<exe_dir>/`).
//! Never discovers DLLs from unrelated user applications. Any failure cleanly falls
//! back to WGL without blocking application startup.
use std::ffi::{OsStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

type Ptr = *mut c_void;
type GetProc = unsafe extern "system" fn(*const c_char) -> Ptr;
type CurrentContext = unsafe extern "system" fn() -> Ptr;

struct Libraries {
    egl: usize,
    gles: usize,
    get_proc: GetProc,
    current: CurrentContext,
}

// Modules intentionally live for the process lifetime: glutin and mpv can retain
// function pointers through window teardown. Never unload them during playback.
static LIBRARIES: OnceLock<Libraries> = OnceLock::new();
static STARTUP_NOTE: OnceLock<String> = OnceLock::new();

#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryExW(path: *const u16, file: Ptr, flags: u32) -> Ptr;
    fn GetProcAddress(module: Ptr, name: *const c_char) -> Ptr;
    fn FreeLibrary(module: Ptr) -> i32;
}

fn has_angle_dlls(dir: &Path) -> bool {
    dir.join("libEGL.dll").is_file() && dir.join("libGLESv2.dll").is_file()
}

fn disabled_by_env() -> bool {
    if let Ok(backend) = std::env::var("SIMPLEDOUYIN_BACKEND") {
        if backend.eq_ignore_ascii_case("wgl") {
            return true;
        }
    }
    if let Ok(disable) = std::env::var("SIMPLEDOUYIN_DISABLE_ANGLE") {
        let trimmed = disable.trim();
        if !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false") {
            return true;
        }
    }
    false
}

fn resolve_angle_dir() -> Option<(PathBuf, bool)> {
    if let Some(explicit) = std::env::var_os("SIMPLEDOUYIN_ANGLE_DIR") {
        if !explicit.is_empty() {
            return Some((PathBuf::from(explicit), true));
        }
    }
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    for candidate in [exe_dir.join("angle"), exe_dir.to_path_buf()] {
        if has_angle_dlls(&candidate) {
            return Some((candidate, false));
        }
    }
    None
}

/// Attempts to preload bundled ANGLE DLLs and opt into EGL-first creation.
/// Never fails startup: if ANGLE is absent or fails to load, WGL remains active.
pub fn prepare() {
    if LIBRARIES.get().is_some() {
        return;
    }
    if disabled_by_env() {
        let _ = STARTUP_NOTE.set("angle: disabled by environment; using WGL".into());
        return;
    }
    let Some((raw_dir, explicit)) = resolve_angle_dir() else {
        return;
    };
    if let Err(err) = load_from_dir(&raw_dir) {
        let prefix = if explicit {
            "angle: SIMPLEDOUYIN_ANGLE_DIR load failed; falling back to WGL"
        } else {
            "angle: bundled DLL load failed; falling back to WGL"
        };
        let _ = STARTUP_NOTE.set(format!("{prefix}: {err}"));
    }
}

fn load_from_dir(directory: &Path) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let directory = directory.canonicalize()?;
    unsafe {
        let load = |filename: &str| -> Result<Ptr, std::io::Error> {
            let path = directory.join(filename);
            let wide: Vec<u16> = OsStr::new(&path).encode_wide().chain(Some(0)).collect();
            // Only this DLL's directory and system32 for transitive dependencies.
            let module = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), 0x100 | 0x800);
            if module.is_null() {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(module)
            }
        };
        let gles = load("libGLESv2.dll")?;
        let egl = match load("libEGL.dll") {
            Ok(egl) => egl,
            Err(err) => {
                FreeLibrary(gles);
                return Err(err.into());
            }
        };
        let get_proc = GetProcAddress(egl, c"eglGetProcAddress".as_ptr());
        let current = GetProcAddress(egl, c"eglGetCurrentContext".as_ptr());
        if get_proc.is_null() || current.is_null() {
            FreeLibrary(egl);
            FreeLibrary(gles);
            return Err("ANGLE DLL is missing required EGL exports".into());
        }
        let _ = LIBRARIES.set(Libraries {
            egl: egl as usize,
            gles: gles as usize,
            get_proc: std::mem::transmute::<Ptr, GetProc>(get_proc),
            current: std::mem::transmute::<Ptr, CurrentContext>(current),
        });
    }
    glutin_winit::simpledouyin_prefer_egl(true);
    Ok(())
}

pub fn startup_note() -> Option<&'static str> {
    STARTUP_NOTE.get().map(String::as_str)
}

pub fn is_current() -> bool {
    LIBRARIES
        .get()
        .is_some_and(|libs| unsafe { !(libs.current)().is_null() })
}

/// Resolve only when this thread has a current EGL context. A failed EGL startup
/// can fall back to WGL in glutin; never mix EGL function pointers into that case.
pub unsafe fn get_proc(name: *const c_char) -> Option<Ptr> {
    if !is_current() {
        return None;
    }
    let libs = LIBRARIES.get()?;
    unsafe {
        let mut address = (libs.get_proc)(name);
        if address.is_null() {
            address = GetProcAddress(libs.gles as Ptr, name);
        }
        if address.is_null() {
            address = GetProcAddress(libs.egl as Ptr, name);
        }
        Some(address)
    }
}
