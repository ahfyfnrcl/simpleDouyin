//! Local video/audio playlist scanning, natural sorting, CLI path collection,
//! and native Windows file/folder dialogs (zero extra crate dependencies).

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "m4v", "avi", "flv", "ts", "m2ts", "mts", "wmv", "mpg", "mpeg",
    "3gp", "ogv", "rmvb", "asf", "f4v",
];

const AUDIO_EXTS: &[&str] = &["mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "wma"];

const MAX_SCAN_FILES: usize = 2000;
const MAX_RECURSIVE_DEPTH: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalMediaItem {
    pub path: PathBuf,
    pub path_str: String,
    pub id_key: String,
    pub name: String,
    pub file_name: String,
    pub dir_name: String,
    pub ext_upper: String,
    pub size_bytes: u64,
    pub modified_secs: i64,
    pub is_audio: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LocalSortMode {
    #[default]
    NameAsc,
    ModifiedDesc,
    SizeDesc,
}

impl LocalSortMode {
    pub fn next(self) -> Self {
        match self {
            Self::NameAsc => Self::ModifiedDesc,
            Self::ModifiedDesc => Self::SizeDesc,
            Self::SizeDesc => Self::NameAsc,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NameAsc => "名称",
            Self::ModifiedDesc => "最新",
            Self::SizeDesc => "大小",
        }
    }

    pub fn chip_label(self) -> &'static str {
        match self {
            Self::NameAsc => "名称 ↑",
            Self::ModifiedDesc => "最新 ↓",
            Self::SizeDesc => "大小 ↓",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NameAsc => "name",
            Self::ModifiedDesc => "modified",
            Self::SizeDesc => "size",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "modified" => Self::ModifiedDesc,
            "size" => Self::SizeDesc,
            _ => Self::NameAsc,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LocalPlaylist {
    pub items: Vec<LocalMediaItem>,
    pub index: usize,
    pub source_label: String,
    pub source_dir: Option<PathBuf>,
    pub sort_mode: LocalSortMode,
}

pub fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| VIDEO_EXTS.iter().any(|&v| ext.eq_ignore_ascii_case(v)))
}

pub fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| AUDIO_EXTS.iter().any(|&a| ext.eq_ignore_ascii_case(a)))
}

pub fn is_supported_media_path(path: &Path) -> bool {
    is_video_path(path) || is_audio_path(path)
}

/// Strips Windows `\\?\` verbatim prefix if present so mpv and UI labels stay clean.
pub fn clean_path_string(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{stripped}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_owned()
    } else {
        raw.into_owned()
    }
}

fn dedup_key(path: &Path) -> String {
    let clean = clean_path_string(path);
    #[cfg(windows)]
    {
        clean.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        clean
    }
}

pub fn item_from_path(path: &Path) -> Option<LocalMediaItem> {
    let is_audio = if is_video_path(path) {
        false
    } else if is_audio_path(path) {
        true
    } else {
        return None;
    };
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let path_str = clean_path_string(path);
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path_str.clone());
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| file_name.clone());
    let dir_name = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            path.parent()
                .map(clean_path_string)
                .unwrap_or_else(|| "本地".to_owned())
        });
    let ext_upper = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_uppercase())
        .unwrap_or_default();
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let id_key = format!("local:{}", dedup_key(path));

    Some(LocalMediaItem {
        path: path.to_path_buf(),
        path_str,
        id_key,
        name,
        file_name,
        dir_name,
        ext_upper,
        size_bytes: meta.len(),
        modified_secs,
        is_audio,
    })
}

/// Natural alphanumeric comparison so `ep2.mp4` sorts before `ep10.mp4`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut i = 0usize;
    let mut j = 0usize;
    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let mut ni = i;
            while ni < ab.len() && ab[ni].is_ascii_digit() {
                ni += 1;
            }
            let mut nj = j;
            while nj < bb.len() && bb[nj].is_ascii_digit() {
                nj += 1;
            }
            let sa = &a[i..ni];
            let sb = &b[j..nj];
            let za = sa.trim_start_matches('0');
            let zb = sb.trim_start_matches('0');
            let ord = za
                .len()
                .cmp(&zb.len())
                .then_with(|| za.cmp(zb))
                .then_with(|| sa.len().cmp(&sb.len()));
            if ord != Ordering::Equal {
                return ord;
            }
            i = ni;
            j = nj;
        } else {
            let ca = a[i..].chars().next().unwrap();
            let cb = b[j..].chars().next().unwrap();
            let ord = ca.to_lowercase().cmp(cb.to_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
            i += ca.len_utf8();
            j += cb.len_utf8();
        }
    }
    ab.len().cmp(&bb.len()).then_with(|| a.cmp(b))
}

pub fn sort_items(items: &mut [LocalMediaItem], mode: LocalSortMode) {
    match mode {
        LocalSortMode::NameAsc => {
            items.sort_by(|a, b| {
                natural_cmp(&a.file_name, &b.file_name)
                    .then_with(|| natural_cmp(&a.path_str, &b.path_str))
            });
        }
        LocalSortMode::ModifiedDesc => {
            items.sort_by(|a, b| {
                b.modified_secs
                    .cmp(&a.modified_secs)
                    .then_with(|| natural_cmp(&a.file_name, &b.file_name))
            });
        }
        LocalSortMode::SizeDesc => {
            items.sort_by(|a, b| {
                b.size_bytes
                    .cmp(&a.size_bytes)
                    .then_with(|| natural_cmp(&a.file_name, &b.file_name))
            });
        }
    }
}

fn scan_dir_flat(
    dir: &Path,
    include_video: bool,
    include_audio: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<LocalMediaItem>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        let path = entry.path();
        let wanted = (include_video && is_video_path(&path))
            || (include_audio && is_audio_path(&path));
        if !wanted {
            continue;
        }
        let key = dedup_key(&path);
        if seen.contains(&key) {
            continue;
        }
        if let Some(item) = item_from_path(&path) {
            seen.insert(key);
            out.push(item);
        }
    }
}

fn scan_dir_recursive(
    dir: &Path,
    depth: usize,
    include_video: bool,
    include_audio: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<LocalMediaItem>,
) {
    if depth > MAX_RECURSIVE_DEPTH || out.len() >= MAX_SCAN_FILES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                subdirs.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
        }
        let wanted = (include_video && is_video_path(&path))
            || (include_audio && is_audio_path(&path));
        if !wanted {
            continue;
        }
        let key = dedup_key(&path);
        if seen.contains(&key) {
            continue;
        }
        if let Some(item) = item_from_path(&path) {
            seen.insert(key);
            out.push(item);
        }
    }
    subdirs.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    for sub in subdirs {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        scan_dir_recursive(&sub, depth + 1, include_video, include_audio, seen, out);
    }
}

/// Builds a playable local playlist from dropped/selected/CLI paths:
/// - Single supported file -> scans sibling files of the same class (video/audio) in its folder
///   and selects the opened file.
/// - Single directory -> scans top-level videos (or falls back to recursive video/audio scan if empty).
/// - Multiple paths -> collects all supported media files from files and directories.
pub fn build_playlist_from_paths(
    paths: &[PathBuf],
    preferred_sort: LocalSortMode,
) -> Result<LocalPlaylist, String> {
    if paths.is_empty() {
        return Err("没有可打开的本地文件".into());
    }

    // 1) Single file -> build sibling playlist centered on that file.
    if paths.len() == 1 && paths[0].is_file() {
        let target = &paths[0];
        let Some(opened) = item_from_path(target) else {
            return Err("不支持的文件格式（仅支持常见视频与音频文件）".into());
        };
        let target_key = opened.id_key.clone();
        let parent = target.parent().map(Path::to_path_buf);
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        if let Some(dir) = parent.as_deref() {
            scan_dir_flat(dir, !opened.is_audio, opened.is_audio, &mut seen, &mut items);
        }
        if !items.iter().any(|it| it.id_key == target_key) {
            items.push(opened.clone());
        }
        sort_items(&mut items, preferred_sort);
        let index = items
            .iter()
            .position(|it| it.id_key == target_key)
            .unwrap_or(0);
        let source_label = parent
            .as_deref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| opened.dir_name.clone());
        return Ok(LocalPlaylist {
            items,
            index,
            source_label,
            source_dir: parent,
            sort_mode: preferred_sort,
        });
    }

    // 2) Single directory -> scan videos directly inside; if none, scan subfolders, then audio.
    if paths.len() == 1 && paths[0].is_dir() {
        let dir = &paths[0];
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        scan_dir_flat(dir, true, false, &mut seen, &mut items);
        if items.is_empty() {
            scan_dir_recursive(dir, 0, true, false, &mut seen, &mut items);
        }
        if items.is_empty() {
            scan_dir_flat(dir, false, true, &mut seen, &mut items);
        }
        if items.is_empty() {
            return Err("该文件夹下没有找到可播放的视频或音频文件".into());
        }
        sort_items(&mut items, preferred_sort);
        let source_label = dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| clean_path_string(dir));
        return Ok(LocalPlaylist {
            items,
            index: 0,
            source_label,
            source_dir: Some(dir.to_path_buf()),
            sort_mode: preferred_sort,
        });
    }

    // 3) Multiple files/folders -> aggregate all supported media files.
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut common_dir: Option<PathBuf> = None;
    let mut mixed_dirs = false;
    for path in paths {
        if path.is_file() {
            if let Some(item) = item_from_path(path) {
                let key = dedup_key(path);
                if seen.insert(key) {
                    if let Some(p) = path.parent() {
                        match &common_dir {
                            None => common_dir = Some(p.to_path_buf()),
                            Some(existing) if existing != p => mixed_dirs = true,
                            _ => {}
                        }
                    }
                    items.push(item);
                }
            }
        } else if path.is_dir() {
            mixed_dirs = true;
            let before = items.len();
            scan_dir_flat(path, true, false, &mut seen, &mut items);
            if items.len() == before {
                scan_dir_recursive(path, 0, true, false, &mut seen, &mut items);
            }
        }
    }
    if items.is_empty() {
        return Err("所选项目中没有可播放的视频或音频文件".into());
    }
    sort_items(&mut items, preferred_sort);
    let source_dir = if mixed_dirs { None } else { common_dir };
    let source_label = source_dir
        .as_deref()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("多选列表 ({})", items.len()));
    Ok(LocalPlaylist {
        items,
        index: 0,
        source_label,
        source_dir,
        sort_mode: preferred_sort,
    })
}

/// Restores a previously saved local folder/file session, selecting `last_file_path`
/// if it still exists in the rebuilt playlist.
pub fn restore_saved_playlist(
    source_path: &str,
    last_file_path: &str,
    sort_mode: LocalSortMode,
) -> Option<LocalPlaylist> {
    let source = PathBuf::from(source_path);
    let last_file = PathBuf::from(last_file_path);
    let mut playlist = if !source_path.is_empty() && source.exists() {
        build_playlist_from_paths(&[source], sort_mode).ok()?
    } else if !last_file_path.is_empty() && last_file.is_file() {
        build_playlist_from_paths(&[last_file.clone()], sort_mode).ok()?
    } else {
        return None;
    };
    if !last_file_path.is_empty() {
        let wanted = dedup_key(&last_file);
        if let Some(pos) = playlist
            .items
            .iter()
            .position(|it| dedup_key(&it.path) == wanted)
        {
            playlist.index = pos;
        }
    }
    Some(playlist)
}

/// Collects existing local file/folder paths passed as command-line arguments.
pub fn collect_startup_media_paths() -> Vec<PathBuf> {
    std::env::args_os()
        .skip(1)
        .filter_map(|arg| {
            let s = arg.to_string_lossy();
            if s.is_empty() || s.starts_with('-') {
                return None;
            }
            let p = PathBuf::from(arg);
            if p.exists() && (p.is_dir() || is_supported_media_path(&p)) {
                Some(p)
            } else {
                None
            }
        })
        .collect()
}

pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Parses the null-separated UTF-16 buffer returned by `GetOpenFileNameW` with
/// `OFN_ALLOWMULTISELECT | OFN_EXPLORER`.
#[cfg(any(test, windows))]
fn parse_ofn_multiselect_buf(buf: &[u16]) -> Vec<PathBuf> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    while start < buf.len() {
        let end = buf[start..]
            .iter()
            .position(|&c| c == 0)
            .map(|rel| start + rel)
            .unwrap_or(buf.len());
        if end == start {
            break;
        }
        parts.push(String::from_utf16_lossy(&buf[start..end]));
        start = end + 1;
    }
    match parts.len() {
        0 => Vec::new(),
        1 => vec![PathBuf::from(&parts[0])],
        _ => {
            let dir = Path::new(&parts[0]);
            parts[1..].iter().map(|name| dir.join(name)).collect()
        }
    }
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Opens the native Windows file picker for selecting one or more video/audio files.
/// Safe to invoke on a background worker thread so the GUI never stalls.
#[cfg(windows)]
pub fn pick_local_files_dialog() -> Vec<PathBuf> {
    use std::ffi::c_void;
    use std::ptr;

    const OFN_ALLOWMULTISELECT: u32 = 0x0000_0200;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_EXPLORER: u32 = 0x0008_0000;

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: *mut c_void,
        h_instance: *mut c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: *const c_void,
        lp_template_name: *const u16,
        pv_reserved: *mut c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "comdlg32")]
    unsafe extern "system" {
        fn GetOpenFileNameW(lpofn: *mut OpenFileNameW) -> i32;
    }

    let filter_str = concat!(
        "视频文件 (*.mp4;*.mkv;*.mov;*.webm;*.avi;*.flv;*.ts)\0",
        "*.mp4;*.mkv;*.mov;*.webm;*.m4v;*.avi;*.flv;*.ts;*.m2ts;*.mts;*.wmv;*.mpg;*.mpeg;*.3gp;*.ogv;*.rmvb;*.f4v\0",
        "音频文件 (*.mp3;*.flac;*.wav;*.m4a;*.ogg;*.opus)\0",
        "*.mp3;*.flac;*.wav;*.m4a;*.aac;*.ogg;*.opus;*.wma\0",
        "所有文件 (*.*)\0*.*\0\0"
    );
    let filter_w: Vec<u16> = filter_str.encode_utf16().collect();
    let title_w = to_wide_null("选择本地视频或音频文件");
    let mut file_buf = vec![0u16; 32_768];

    let mut ofn = OpenFileNameW {
        l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
        hwnd_owner: ptr::null_mut(),
        h_instance: ptr::null_mut(),
        lpstr_filter: filter_w.as_ptr(),
        lpstr_custom_filter: ptr::null_mut(),
        n_max_cust_filter: 0,
        n_filter_index: 1,
        lpstr_file: file_buf.as_mut_ptr(),
        n_max_file: file_buf.len() as u32,
        lpstr_file_title: ptr::null_mut(),
        n_max_file_title: 0,
        lpstr_initial_dir: ptr::null(),
        lpstr_title: title_w.as_ptr(),
        flags: OFN_ALLOWMULTISELECT
            | OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR,
        n_file_offset: 0,
        n_file_extension: 0,
        lpstr_def_ext: ptr::null(),
        l_cust_data: 0,
        lpfn_hook: ptr::null(),
        lp_template_name: ptr::null(),
        pv_reserved: ptr::null_mut(),
        dw_reserved: 0,
        flags_ex: 0,
    };

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return Vec::new();
    }
    parse_ofn_multiselect_buf(&file_buf)
}

#[cfg(not(windows))]
pub fn pick_local_files_dialog() -> Vec<PathBuf> {
    Vec::new()
}

/// Opens the modern Windows Explorer folder picker (`IFileOpenDialog` + `FOS_PICKFOLDERS`).
/// Safe to invoke on a background worker thread so the GUI never stalls.
#[cfg(windows)]
pub fn pick_local_folder_dialog() -> Option<PathBuf> {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const CLSID_FILE_OPEN_DIALOG: Guid = Guid {
        data1: 0xdc1c_5a9c,
        data2: 0xe88a,
        data3: 0x4dde,
        data4: [0xa5, 0xa1, 0x60, 0xf8, 0x2a, 0x20, 0xae, 0xf7],
    };
    const IID_IFILE_DIALOG: Guid = Guid {
        data1: 0x42f8_5136,
        data2: 0xdb7e,
        data3: 0x439c,
        data4: [0x85, 0xf1, 0xe4, 0x07, 0x5d, 0x13, 0x5f, 0xc8],
    };

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    const FOS_NOCHANGEDIR: u32 = 0x0000_0008;
    const FOS_PICKFOLDERS: u32 = 0x0000_0020;
    const FOS_FORCEFILESYSTEM: u32 = 0x0000_0040;
    const FOS_PATHMUSTEXIST: u32 = 0x0000_0800;
    const SIGDN_FILESYSPATH: u32 = 0x8005_8000;

    #[repr(C)]
    struct ComObject {
        vtbl: *const *const c_void,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(pv: *mut c_void);
    }

    unsafe {
        let co_hr = CoInitializeEx(
            ptr::null_mut(),
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        );
        let should_uninit = co_hr == 0 || co_hr == 1; // S_OK or S_FALSE

        let mut raw_dlg: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_DIALOG,
            &mut raw_dlg,
        );
        if hr < 0 || raw_dlg.is_null() {
            if should_uninit {
                CoUninitialize();
            }
            return None;
        }

        let dlg = raw_dlg as *mut ComObject;
        let vtbl = (*dlg).vtbl;

        type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
        type ShowFn = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;
        type SetOptionsFn = unsafe extern "system" fn(*mut c_void, u32) -> i32;
        type GetOptionsFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;
        type SetTitleFn = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;
        type GetResultFn = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
        type GetDisplayNameFn =
            unsafe extern "system" fn(*mut c_void, u32, *mut *mut u16) -> i32;

        let release: ReleaseFn = std::mem::transmute(*vtbl.add(2));
        let show: ShowFn = std::mem::transmute(*vtbl.add(3));
        let set_options: SetOptionsFn = std::mem::transmute(*vtbl.add(9));
        let get_options: GetOptionsFn = std::mem::transmute(*vtbl.add(10));
        let set_title: SetTitleFn = std::mem::transmute(*vtbl.add(17));
        let get_result: GetResultFn = std::mem::transmute(*vtbl.add(20));

        let mut opts = 0u32;
        let _ = get_options(raw_dlg, &mut opts);
        let _ = set_options(
            raw_dlg,
            opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR,
        );
        let title_w = to_wide_null("选择本地视频文件夹");
        let _ = set_title(raw_dlg, title_w.as_ptr());

        let mut picked = None;
        if show(raw_dlg, ptr::null_mut()) >= 0 {
            let mut raw_item: *mut c_void = ptr::null_mut();
            if get_result(raw_dlg, &mut raw_item) >= 0 && !raw_item.is_null() {
                let item = raw_item as *mut ComObject;
                let item_vtbl = (*item).vtbl;
                let item_release: ReleaseFn = std::mem::transmute(*item_vtbl.add(2));
                let get_display_name: GetDisplayNameFn = std::mem::transmute(*item_vtbl.add(5));

                let mut raw_path: *mut u16 = ptr::null_mut();
                if get_display_name(raw_item, SIGDN_FILESYSPATH, &mut raw_path) >= 0
                    && !raw_path.is_null()
                {
                    let mut len = 0usize;
                    while *raw_path.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(raw_path, len);
                    let path = PathBuf::from(String::from_utf16_lossy(slice));
                    CoTaskMemFree(raw_path as *mut c_void);
                    if !path.as_os_str().is_empty() {
                        picked = Some(path);
                    }
                }
                item_release(raw_item);
            }
        }

        release(raw_dlg);
        if should_uninit {
            CoUninitialize();
        }
        picked
    }
}

#[cfg(not(windows))]
pub fn pick_local_folder_dialog() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_sort_orders_numbers_numerically() {
        let mut names = vec!["ep10.mp4", "ep2.mp4", "ep1.mp4", "ep02.mp4", "Ep11.mp4"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["ep1.mp4", "ep2.mp4", "ep02.mp4", "ep10.mp4", "Ep11.mp4"]);
    }

    #[test]
    fn parse_ofn_single_and_multi_selection() {
        let single: Vec<u16> = "C:\\Videos\\clip.mp4\0\0".encode_utf16().collect();
        assert_eq!(
            parse_ofn_multiselect_buf(&single),
            vec![PathBuf::from(r"C:\Videos\clip.mp4")]
        );

        let multi: Vec<u16> = "C:\\Videos\0a.mp4\0b.mkv\0\0".encode_utf16().collect();
        assert_eq!(
            parse_ofn_multiselect_buf(&multi),
            vec![
                PathBuf::from(r"C:\Videos\a.mp4"),
                PathBuf::from(r"C:\Videos\b.mkv"),
            ]
        );
    }

    #[test]
    fn single_file_scans_sibling_videos_and_selects_target() {
        let tmp = std::env::temp_dir().join(format!(
            "simpledouyin_local_test_{}",
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let f1 = tmp.join("clip1.mp4");
        let f2 = tmp.join("clip2.mkv");
        let f10 = tmp.join("clip10.mp4");
        let txt = tmp.join("notes.txt");
        let mp3 = tmp.join("song.mp3");
        std::fs::write(&f1, b"1").unwrap();
        std::fs::write(&f2, b"22").unwrap();
        std::fs::write(&f10, b"1010").unwrap();
        std::fs::write(&txt, b"ignore").unwrap();
        std::fs::write(&mp3, b"audio").unwrap();

        let pl = build_playlist_from_paths(std::slice::from_ref(&f2), LocalSortMode::NameAsc)
            .expect("playlist");
        let names: Vec<&str> = pl.items.iter().map(|i| i.file_name.as_str()).collect();
        assert_eq!(names, vec!["clip1.mp4", "clip2.mkv", "clip10.mp4"]);
        assert_eq!(pl.index, 1);
        assert_eq!(pl.items[pl.index].file_name, "clip2.mkv");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clean_path_strips_verbatim_prefix() {
        assert_eq!(
            clean_path_string(Path::new(r"\\?\C:\Users\test\a.mp4")),
            r"C:\Users\test\a.mp4"
        );
        assert_eq!(
            clean_path_string(Path::new(r"\\?\UNC\server\share\a.mp4")),
            r"\\server\share\a.mp4"
        );
    }

    #[test]
    fn format_file_size_human_readable() {
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(2048), "2 KB");
        assert_eq!(format_file_size(15 * 1024 * 1024), "15.0 MB");
        assert_eq!(format_file_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn restore_saved_playlist_resumes_exact_file_and_sort_mode() {
        let tmp = std::env::temp_dir().join(format!(
            "simpledouyin_restore_test_{}",
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let f1 = tmp.join("a.mp4");
        let f2 = tmp.join("b.mp4");
        let f3 = tmp.join("c.mp4");
        std::fs::write(&f1, b"1").unwrap();
        std::fs::write(&f2, b"2222").unwrap();
        std::fs::write(&f3, b"33").unwrap();

        let pl = restore_saved_playlist(
            &clean_path_string(&tmp),
            &clean_path_string(&f3),
            LocalSortMode::SizeDesc,
        )
        .expect("restored");
        // SizeDesc: b (4 bytes), c (2 bytes), a (1 byte) -> c is at index 1.
        assert_eq!(pl.sort_mode, LocalSortMode::SizeDesc);
        assert_eq!(pl.index, 1);
        assert_eq!(pl.items[pl.index].file_name, "c.mp4");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
