//! Local watch history model and debounced atomic persistence.
//! Stored separately from `settings.json` at `%APPDATA%\simpleDouyin\watch_history.json`.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const MAX_WATCH_HISTORY: usize = 300;
const SAVE_DELAY: Duration = Duration::from_millis(600);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchHistoryEntry {
    pub aweme_id: String,
    pub desc: String,
    pub author: String,
    pub author_sec_uid: String,
    pub cover: String,
    pub duration_ms: u64,
    pub created: i64,
    pub likes: u64,
    pub comments: u64,
    pub album_count: usize,
    pub album_live: bool,
    pub watched_at: i64,
}

impl Default for WatchHistoryEntry {
    fn default() -> Self {
        Self {
            aweme_id: String::new(),
            desc: String::new(),
            author: String::new(),
            author_sec_uid: String::new(),
            cover: String::new(),
            duration_ms: 0,
            created: 0,
            likes: 0,
            comments: 0,
            album_count: 0,
            album_live: false,
            watched_at: 0,
        }
    }
}

impl WatchHistoryEntry {
    pub fn from_feed_item(item: &crate::douyin::FeedItem) -> Self {
        let watched_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let album_count = item.album.as_ref().map(|a| a.photos.len()).unwrap_or(0);
        let album_live = item
            .album
            .as_ref()
            .is_some_and(crate::douyin::PhotoAlbum::has_live_photo);
        Self {
            aweme_id: item.id.clone(),
            desc: item.desc.clone(),
            author: item.author.clone(),
            author_sec_uid: item.author_sec_uid.clone(),
            cover: item.cover.clone(),
            duration_ms: item.duration_ms,
            created: item.created,
            likes: item.likes,
            comments: item.comments,
            album_count,
            album_live,
            watched_at,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchHistory {
    pub entries: Vec<WatchHistoryEntry>,
}

impl WatchHistory {
    pub fn sanitize(&mut self) {
        let mut seen = HashSet::new();
        self.entries.retain(|e| {
            let id = e.aweme_id.trim();
            !id.is_empty() && seen.insert(id.to_owned())
        });
        if self.entries.len() > MAX_WATCH_HISTORY {
            self.entries.truncate(MAX_WATCH_HISTORY);
        }
    }

    /// Inserts or promotes `entry` to the front, deduplicating by `aweme_id`.
    pub fn record(&mut self, entry: WatchHistoryEntry) -> bool {
        if entry.aweme_id.trim().is_empty() {
            return false;
        }
        self.entries.retain(|e| e.aweme_id != entry.aweme_id);
        self.entries.insert(0, entry);
        if self.entries.len() > MAX_WATCH_HISTORY {
            self.entries.truncate(MAX_WATCH_HISTORY);
        }
        true
    }

    pub fn remove(&mut self, aweme_id: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.aweme_id != aweme_id);
        self.entries.len() != before
    }

    pub fn clear(&mut self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        self.entries.clear();
        true
    }
}

enum SaveMsg {
    Update(WatchHistory),
    Flush(Sender<io::Result<()>>),
    Stop,
}

pub struct WatchHistoryWriter {
    tx: Sender<SaveMsg>,
    worker: Option<JoinHandle<()>>,
}

impl WatchHistoryWriter {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        let path = history_path();
        let worker = thread::spawn(move || {
            save_loop(rx, SAVE_DELAY, |history| write_history(&path, history))
        });
        Self {
            tx,
            worker: Some(worker),
        }
    }

    pub fn schedule(&self, history: &WatchHistory) {
        let _ = self.tx.send(SaveMsg::Update(history.clone()));
    }

    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(SaveMsg::Flush(tx)).is_ok() {
            match rx.recv() {
                Ok(Ok(())) => {}
                result => eprintln!("watch_history flush failed: {result:?}"),
            }
        }
    }
}

impl Drop for WatchHistoryWriter {
    fn drop(&mut self) {
        let _ = self.tx.send(SaveMsg::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn save_loop(
    rx: Receiver<SaveMsg>,
    delay: Duration,
    mut save: impl FnMut(&WatchHistory) -> io::Result<()>,
) {
    let mut pending = None;
    let base_delay = delay;
    let max_delay = base_delay.max(Duration::from_secs(30));
    let mut retry_delay = base_delay;
    loop {
        let msg = if pending.is_some() {
            rx.recv_timeout(retry_delay)
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        match msg {
            Ok(SaveMsg::Update(history)) => {
                pending = Some(history);
                retry_delay = base_delay;
            }
            Ok(SaveMsg::Flush(ack)) => {
                let res = save_pending(&mut pending, &mut save);
                if res.is_ok() {
                    retry_delay = base_delay;
                }
                let _ = ack.send(res);
            }
            Ok(SaveMsg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Err(e) = save_pending(&mut pending, &mut save) {
                    eprintln!("watch_history save on exit failed: {e}");
                }
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Err(e) = save_pending(&mut pending, &mut save) {
                    eprintln!("watch_history save failed: {e}");
                    retry_delay = retry_delay.saturating_mul(2).min(max_delay);
                } else {
                    retry_delay = base_delay;
                }
            }
        }
    }
}

fn save_pending(
    pending: &mut Option<WatchHistory>,
    save: &mut impl FnMut(&WatchHistory) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(history) = pending.as_ref() {
        save(history)?;
        *pending = None;
    }
    Ok(())
}

fn history_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata)
                .join("simpleDouyin")
                .join("watch_history.json");
        }
    }
    PathBuf::from(".simpleDouyin-watch-history.json")
}

fn load_history_from(path: &Path) -> WatchHistory {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return WatchHistory::default();
    };
    let mut history: WatchHistory = serde_json::from_str(&raw).unwrap_or_default();
    history.sanitize();
    history
}

pub fn load_history() -> WatchHistory {
    load_history_from(&history_path())
}

fn write_history(path: &Path, history: &WatchHistory) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let data = serde_json::to_vec_pretty(history)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!(
        "json.tmp.{}.{:x}",
        std::process::id(),
        fastrand::u32(..)
    ));
    let mut file = std::fs::File::create(&tmp)?;
    if let Err(e) = file.write_all(&data).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    replace_file(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    }
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>()
    };
    let src = wide(from);
    let dst = wide(to);
    let ok = unsafe {
        MoveFileExW(
            src.as_ptr(),
            dst.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(id: &str, desc: &str, ts: i64) -> WatchHistoryEntry {
        WatchHistoryEntry {
            aweme_id: id.into(),
            desc: desc.into(),
            author: "tester".into(),
            watched_at: ts,
            ..Default::default()
        }
    }

    #[test]
    fn record_dedups_promotes_caps_and_deletes() {
        let mut h = WatchHistory::default();
        assert!(!h.record(mk_entry("   ", "empty", 1)));
        for i in 0..(MAX_WATCH_HISTORY + 10) {
            assert!(h.record(mk_entry(&format!("v{i}"), &format!("t{i}"), i as i64)));
        }
        assert_eq!(h.entries.len(), MAX_WATCH_HISTORY);
        assert_eq!(h.entries[0].aweme_id, format!("v{}", MAX_WATCH_HISTORY + 9));

        // Recording an existing item promotes it to the front with fresh metadata.
        assert!(h.record(mk_entry("v50", "updated", 9999)));
        assert_eq!(h.entries.len(), MAX_WATCH_HISTORY);
        assert_eq!(h.entries[0].aweme_id, "v50");
        assert_eq!(h.entries[0].desc, "updated");

        assert!(h.remove("v50"));
        assert!(!h.remove("v50"));
        assert!(h.clear());
        assert!(!h.clear());
    }

    #[test]
    fn atomic_write_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("sd_watch_hist_{}", fastrand::u64(..)));
        let path = dir.join("watch_history.json");

        let mut h = WatchHistory::default();
        h.record(mk_entry("100", "first", 10));
        h.record(mk_entry("200", "second", 20));
        write_history(&path, &h).unwrap();

        let loaded = load_history_from(&path);
        assert_eq!(loaded, h);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_drops_empty_and_duplicate_ids() {
        let mut h = WatchHistory {
            entries: vec![
                mk_entry("", "bad", 1),
                mk_entry("a", "newer", 20),
                mk_entry("a", "older", 10),
                mk_entry("b", "ok", 15),
            ],
        };
        h.sanitize();
        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.entries[0].aweme_id, "a");
        assert_eq!(h.entries[0].desc, "newer");
        assert_eq!(h.entries[1].aweme_id, "b");
    }
}
