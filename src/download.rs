//! Background video downloader targeting the user's Windows Downloads folder.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::douyin::{FeedItem, UA};

const DOWNLOAD_WORKERS: usize = 2;
const MAX_QUEUED_DOWNLOADS: usize = 32;

#[derive(Clone, Copy, Debug)]
pub struct DownloadProgress {
    pub queued: bool,
    pub received: u64,
    pub total: u64,
}

pub enum DownloadEvent {
    Done { path: PathBuf, quality: String },
    Err { err: String },
}

struct DownloadJob {
    id: String,
    url: String,
    target: PathBuf,
    quality: String,
    ctx: egui::Context,
}

enum WorkerMsg {
    Started {
        id: String,
    },
    Progress {
        id: String,
        received: u64,
        total: u64,
    },
    Done {
        id: String,
        path: PathBuf,
        quality: String,
    },
    Err {
        id: String,
        err: String,
    },
}

pub struct DownloadManager {
    jobs: SyncSender<DownloadJob>,
    rx: Receiver<WorkerMsg>,
    reserved_paths: HashSet<PathBuf>,
    targets: HashMap<String, PathBuf>,
    active: HashMap<String, DownloadProgress>,
    saved_by_id: HashMap<String, PathBuf>,
    last_saved: Option<PathBuf>,
}

impl Default for DownloadManager {
    fn default() -> Self {
        let (tx, rx) = channel();
        let (jobs, job_rx) = sync_channel::<DownloadJob>(MAX_QUEUED_DOWNLOADS);
        let job_rx = Arc::new(Mutex::new(job_rx));
        for _ in 0..DOWNLOAD_WORKERS {
            let job_rx = Arc::clone(&job_rx);
            let tx = tx.clone();
            std::thread::spawn(move || {
                // One reusable client per worker. Build it off the UI thread.
                let client = reqwest::blocking::Client::builder()
                    .user_agent(UA)
                    .no_gzip()
                    .connect_timeout(Duration::from_secs(12))
                    .timeout(Duration::from_secs(600))
                    .build()
                    .map_err(|e| format!("网络初始化失败：{e}"));
                loop {
                    let job = { job_rx.lock().unwrap().recv() };
                    let Ok(job) = job else { break };
                    let DownloadJob {
                        id,
                        url,
                        target,
                        quality,
                        ctx,
                    } = job;
                    let _ = tx.send(WorkerMsg::Started { id: id.clone() });
                    let result = match &client {
                        Ok(client) => download_to_file(client, &url, &target, |received, total| {
                            let _ = tx.send(WorkerMsg::Progress {
                                id: id.clone(),
                                received,
                                total,
                            });
                            ctx.request_repaint();
                        }),
                        Err(err) => Err(err.clone()),
                    };
                    let msg = match result {
                        Ok(()) => WorkerMsg::Done {
                            id,
                            path: target,
                            quality,
                        },
                        Err(err) => WorkerMsg::Err { id, err },
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            });
        }
        Self {
            jobs,
            rx,
            reserved_paths: HashSet::new(),
            targets: HashMap::new(),
            active: HashMap::new(),
            saved_by_id: HashMap::new(),
            last_saved: None,
        }
    }
}

impl DownloadManager {
    pub fn active_progress(&self, id: &str) -> Option<DownloadProgress> {
        self.active.get(id).copied()
    }

    pub fn is_saved(&self, id: &str) -> bool {
        self.saved_by_id.contains_key(id)
    }

    pub fn saved_path(&self, id: &str) -> Option<&Path> {
        self.saved_by_id
            .get(id)
            .map(PathBuf::as_path)
            .or(self.last_saved.as_deref())
    }

    /// Queue a single photo from a Douyin album (`photo_index` is 0-based).
    pub fn start_album_photo(
        &mut self,
        item: &FeedItem,
        photo_index: usize,
        ctx: egui::Context,
    ) -> Result<String, String> {
        let Some(album) = item.album.as_ref() else {
            return Err("当前作品不是图集".into());
        };
        let Some(photo) = album.photos.get(photo_index) else {
            return Err("图集图片索引无效".into());
        };
        let url = if !photo.download_url.is_empty() {
            photo.download_url.as_str()
        } else {
            photo.url.as_str()
        };
        if url.is_empty() {
            return Err("当前图片没有可用的下载地址".into());
        }
        let key = format!("{}:p{}", item.id, photo_index + 1);
        if self.active.contains_key(&key) {
            return Err("该图片正在下载或排队中…".into());
        }

        let ext = image_ext_from_url(url);
        let dir = downloads_dir();
        let id_tag = format!("{}_p{}", item.id, photo_index + 1);
        let target = unique_path_with_ext(&dir, &item.author, &item.desc, &id_tag, ext, |path| {
            path.exists()
                || part_path_for(path).exists()
                || self.reserved_paths.contains(path)
        });
        let label = format!("图集第 {} 张", photo_index + 1);
        self.jobs
            .try_send(DownloadJob {
                id: key.clone(),
                url: url.to_owned(),
                target: target.clone(),
                quality: label.clone(),
                ctx,
            })
            .map_err(|err| match err {
                std::sync::mpsc::TrySendError::Full(_) => "下载队列已满，请稍后再试".to_owned(),
                std::sync::mpsc::TrySendError::Disconnected(_) => "下载服务已停止".to_owned(),
            })?;
        self.reserved_paths.insert(target.clone());
        self.targets.insert(key.clone(), target);
        self.active.insert(
            key,
            DownloadProgress {
                queued: true,
                received: 0,
                total: 0,
            },
        );
        Ok(label)
    }

    /// Queue a download for the two-worker pool. Pending and running jobs both
    /// count as active, preventing duplicate clicks from enqueuing the same video.
    pub fn start(
        &mut self,
        item: &FeedItem,
        quality_pref: &str,
        ctx: egui::Context,
    ) -> Result<String, String> {
        let key = if !item.id.is_empty() {
            item.id.clone()
        } else {
            item.play_url.clone()
        };
        if self.active.contains_key(&key) {
            return Err("该视频正在下载或排队中…".into());
        }

        let (url, quality) = select_download_url(item, quality_pref);
        if url.is_empty() {
            return Err("当前视频没有可用的下载地址".into());
        }

        let dir = downloads_dir();
        let target = unique_path(&dir, &item.author, &item.desc, &item.id, |path| {
            path.exists()
                || path.with_extension("mp4.part").exists()
                || self.reserved_paths.contains(path)
        });
        self.jobs
            .try_send(DownloadJob {
                id: key.clone(),
                url: url.to_owned(),
                target: target.clone(),
                quality: quality.to_owned(),
                ctx,
            })
            .map_err(|err| match err {
                std::sync::mpsc::TrySendError::Full(_) => "下载队列已满，请稍后再试".to_owned(),
                std::sync::mpsc::TrySendError::Disconnected(_) => "下载服务已停止".to_owned(),
            })?;
        self.reserved_paths.insert(target.clone());
        self.targets.insert(key.clone(), target);
        self.active.insert(
            key,
            DownloadProgress {
                queued: true,
                received: 0,
                total: 0,
            },
        );
        Ok(quality.to_owned())
    }

    pub fn poll(&mut self) -> Vec<DownloadEvent> {
        let mut events = Vec::new();
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Started { id } => {
                    if let Some(p) = self.active.get_mut(&id) {
                        p.queued = false;
                    }
                }
                WorkerMsg::Progress {
                    id,
                    received,
                    total,
                } => {
                    if let Some(p) = self.active.get_mut(&id) {
                        p.received = received;
                        p.total = total;
                    }
                }
                WorkerMsg::Done { id, path, quality } => {
                    self.finish(&id);
                    self.saved_by_id.insert(id, path.clone());
                    self.last_saved = Some(path.clone());
                    events.push(DownloadEvent::Done { path, quality });
                }
                WorkerMsg::Err { id, err } => {
                    self.finish(&id);
                    events.push(DownloadEvent::Err { err });
                }
            }
        }
        events
    }

    fn finish(&mut self, id: &str) {
        self.active.remove(id);
        if let Some(path) = self.targets.remove(id) {
            self.reserved_paths.remove(&path);
        }
    }
}

pub fn select_download_url<'a>(item: &'a FeedItem, quality_pref: &str) -> (&'a str, &'a str) {
    if !quality_pref.is_empty() && quality_pref != "智能" {
        return item.resolve_url(quality_pref);
    }
    if let Some(best) = item.qualities.first() {
        return (&best.url, &best.name);
    }
    (&item.play_url, "原画")
}

fn download_to_file(
    client: &reqwest::blocking::Client,
    url: &str,
    target: &Path,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建下载目录：{e}"))?;
    }

    let mut resp = client
        .get(url)
        .header("Referer", "https://www.douyin.com/")
        .send()
        .map_err(|e| format!("请求失败：{e}"))?;
    if !resp.status().is_success() {
        return Err(format!("服务器返回 HTTP {}", resp.status().as_u16()));
    }

    let total = resp.content_length().unwrap_or(0);
    let part_path = part_path_for(target);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .map_err(|e| format!("无法写入文件：{e}"))?;

    let mut buf = [0u8; 64 * 1024];
    let mut received = 0u64;
    let mut last_report = Instant::now();
    on_progress(0, total);

    loop {
        let n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(&part_path);
                return Err(format!("下载中断：{e}"));
            }
        };
        if let Err(e) = file.write_all(&buf[..n]) {
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            return Err(format!("写入磁盘失败：{e}"));
        }
        received += n as u64;
        if last_report.elapsed() >= Duration::from_millis(80) {
            on_progress(received, total);
            last_report = Instant::now();
        }
    }

    if let Err(e) = file.flush() {
        drop(file);
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("刷新文件失败：{e}"));
    }
    drop(file);

    if received == 0 {
        let _ = std::fs::remove_file(&part_path);
        return Err("下载内容为空".into());
    }

    std::fs::rename(&part_path, target).map_err(|e| {
        let _ = std::fs::remove_file(&part_path);
        format!("保存文件失败：{e}")
    })?;
    on_progress(received, total.max(received));
    Ok(())
}

/// Resolves the user's system Downloads folder (respecting Windows Known Folder redirection).
pub fn downloads_dir() -> PathBuf {
    #[cfg(windows)]
    if let Some(p) = windows_known_downloads_dir() {
        return p;
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join("Downloads");
        }
    }
    PathBuf::from("Downloads")
}

#[cfg(windows)]
fn windows_known_downloads_dir() -> Option<PathBuf> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_Downloads: {374DE290-123F-4565-9164-39C4925E467B}
    const FOLDERID_DOWNLOADS: Guid = Guid {
        data1: 0x374DE290,
        data2: 0x123F,
        data3: 0x4565,
        data4: [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: *mut c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    unsafe {
        let mut raw: *mut u16 = std::ptr::null_mut();
        let hr = SHGetKnownFolderPath(&FOLDERID_DOWNLOADS, 0, std::ptr::null_mut(), &mut raw);
        if hr != 0 || raw.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw, len);
        let os = std::ffi::OsString::from_wide(slice);
        CoTaskMemFree(raw as *mut c_void);
        if os.is_empty() {
            None
        } else {
            Some(PathBuf::from(os))
        }
    }
}

/// Opens Windows Explorer selecting `file` if it exists, otherwise opens the Downloads folder.
pub fn open_in_explorer(file: Option<&Path>) {
    #[cfg(windows)]
    {
        if let Some(p) = file {
            if p.exists() {
                let target = normalize_windows_shell_path(p);
                std::thread::spawn(move || {
                    if !reveal_file_via_shell_api(&target) {
                        use std::os::windows::process::CommandExt;
                        let _ = std::process::Command::new("explorer.exe")
                            .raw_arg(format!("/select,\"{}\"", target))
                            .spawn();
                    }
                });
                return;
            }
        }
        let dir = downloads_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = file;
    }
}

#[cfg(any(test, windows))]
fn normalize_windows_shell_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(s) = raw.strip_prefix(r"\\?\") {
        s.to_owned()
    } else {
        raw.into_owned()
    };
    stripped.replace('/', "\\")
}

#[cfg(windows)]
fn reveal_file_via_shell_api(path: &str) -> bool {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ILCreateFromPathW(psz_path: *const u16) -> *mut c_void;
        fn ILFree(pidl: *mut c_void);
        fn SHOpenFolderAndSelectItems(
            pidl_folder: *const c_void,
            cidl: u32,
            apidl: *const *const c_void,
            dw_flags: u32,
        ) -> i32;
    }

    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let co_hr = CoInitializeEx(
            ptr::null_mut(),
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        );
        let should_uninit = co_hr == 0 || co_hr == 1;
        let pidl = ILCreateFromPathW(wide.as_ptr());
        let ok = if !pidl.is_null() {
            let hr = SHOpenFolderAndSelectItems(pidl, 0, ptr::null(), 0);
            ILFree(pidl);
            hr >= 0
        } else {
            false
        };
        if should_uninit {
            CoUninitialize();
        }
        ok
    }
}

pub fn sanitize_filename_part(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in raw.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        let mapped = match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(mapped);
            last_space = false;
        }
    }
    out.trim().trim_end_matches('.').to_owned()
}

#[cfg(test)]
fn build_unique_path(dir: &Path, author: &str, desc: &str, id: &str) -> PathBuf {
    unique_path(dir, author, desc, id, Path::exists)
}

fn part_path_for(target: &Path) -> PathBuf {
    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .unwrap_or("bin");
    target.with_extension(format!("{ext}.part"))
}

fn image_ext_from_url(url: &str) -> &'static str {
    let lower = url.to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or("");
    if path.ends_with(".png") {
        "png"
    } else if path.ends_with(".webp") {
        "webp"
    } else if path.ends_with(".gif") {
        "gif"
    } else {
        "jpg"
    }
}

fn unique_path(
    dir: &Path,
    author: &str,
    desc: &str,
    id: &str,
    occupied: impl Fn(&Path) -> bool,
) -> PathBuf {
    unique_path_with_ext(dir, author, desc, id, "mp4", occupied)
}

fn unique_path_with_ext(
    dir: &Path,
    author: &str,
    desc: &str,
    id: &str,
    ext: &str,
    occupied: impl Fn(&Path) -> bool,
) -> PathBuf {
    let a = sanitize_filename_part(author, 20);
    let d = sanitize_filename_part(desc, 28);
    let id_clean = sanitize_filename_part(id, 24);

    let mut base = match (a.is_empty(), d.is_empty()) {
        (false, false) => format!("{a} - {d}"),
        (false, true) => a,
        (true, false) => d,
        (true, true) => "simpleDouyin".to_owned(),
    };
    if !id_clean.is_empty() {
        base.push('_');
        base.push_str(&id_clean);
    }

    let first = dir.join(format!("{base}.{ext}"));
    if !occupied(&first) {
        return first;
    }
    for n in 2..=999 {
        let candidate = dir.join(format!("{base} ({n}).{ext}"));
        if !occupied(&candidate) {
            return candidate;
        }
    }
    loop {
        let candidate = dir.join(format!("{base}_{}.{ext}", fastrand::u64(..)));
        if !occupied(&candidate) {
            return candidate;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_filenames_are_not_reused() {
        let dir = Path::new("downloads");
        let first = unique_path(dir, "author", "desc", "id", |_| false);
        let next = unique_path(dir, "author", "desc", "id", |p| p == first);
        assert_ne!(first, next);
        assert!(next.to_string_lossy().contains("(2)"));
    }

    #[test]
    fn queued_and_running_states_and_reservations_are_cleared() {
        // Use an unconsumed bounded queue, without touching the real Downloads folder.
        let (jobs, _job_rx) = sync_channel(MAX_QUEUED_DOWNLOADS);
        let (tx, rx) = channel();
        let target = PathBuf::from("test.mp4");
        let mut manager = DownloadManager {
            jobs,
            rx,
            reserved_paths: HashSet::from([target.clone()]),
            targets: HashMap::from([("id".to_owned(), target.clone())]),
            active: HashMap::from([(
                "id".to_owned(),
                DownloadProgress {
                    queued: true,
                    received: 0,
                    total: 0,
                },
            )]),
            saved_by_id: HashMap::new(),
            last_saved: None,
        };
        assert!(manager.active_progress("id").unwrap().queued);
        tx.send(WorkerMsg::Started { id: "id".into() }).unwrap();
        manager.poll();
        assert!(!manager.active_progress("id").unwrap().queued);
        tx.send(WorkerMsg::Err {
            id: "id".into(),
            err: "test".into(),
        })
        .unwrap();
        assert_eq!(manager.poll().len(), 1);
        assert!(manager.active_progress("id").is_none());
        assert!(!manager.reserved_paths.contains(&target));
        assert!(manager.targets.is_empty());
    }

    #[test]
    fn sanitize_and_filename_shape() {
        assert_eq!(
            sanitize_filename_part("测试: /作者*?\n名.", 20),
            "测试 作者 名"
        );
        let dir = Path::new("C:\\nonexistent_simpledouyin_test_dir");
        let p = build_unique_path(dir, "张三", "今天天气真好#生活", "7123456");
        assert_eq!(
            p.file_name().unwrap().to_str().unwrap(),
            "张三 - 今天天气真好#生活_7123456.mp4"
        );
    }

    #[test]
    fn windows_shell_path_normalizes_slashes_and_verbatim_prefix() {
        assert_eq!(
            normalize_windows_shell_path(Path::new(r"\\?\C:\Users\lin/Downloads/a - b, c.mp4")),
            r"C:\Users\lin\Downloads\a - b, c.mp4"
        );
    }
}
