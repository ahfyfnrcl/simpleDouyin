//! Debounced settings persistence. Disk I/O runs off the UI thread.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::danmaku::AppSettings;

const SAVE_DELAY: Duration = Duration::from_millis(400);

enum SaveMsg {
    Update(AppSettings),
    Flush(Sender<io::Result<()>>),
    Stop,
}

pub struct SettingsWriter {
    tx: Sender<SaveMsg>,
    worker: Option<JoinHandle<()>>,
}

impl SettingsWriter {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        let path = settings_path();
        let worker = thread::spawn(move || {
            save_loop(rx, SAVE_DELAY, |settings| write_settings(&path, settings))
        });
        Self {
            tx,
            worker: Some(worker),
        }
    }

    pub fn schedule(&self, settings: &AppSettings) {
        let _ = self.tx.send(SaveMsg::Update(settings.clone()));
    }

    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(SaveMsg::Flush(tx)).is_ok() {
            match rx.recv() {
                Ok(Ok(())) => {}
                result => eprintln!("settings flush failed: {result:?}"),
            }
        }
    }
}

impl Drop for SettingsWriter {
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
    mut save: impl FnMut(&AppSettings) -> io::Result<()>,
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
            Ok(SaveMsg::Update(settings)) => {
                pending = Some(settings);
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
                    eprintln!("settings save on exit failed: {e}");
                }
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Keep the latest snapshot on failure and retry with exponential backoff.
                if let Err(e) = save_pending(&mut pending, &mut save) {
                    eprintln!("settings save failed: {e}");
                    retry_delay = retry_delay.saturating_mul(2).min(max_delay);
                } else {
                    retry_delay = base_delay;
                }
            }
        }
    }
}

fn save_pending(
    pending: &mut Option<AppSettings>,
    save: &mut impl FnMut(&AppSettings) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(settings) = pending.as_ref() {
        save(settings)?;
        *pending = None;
    }
    Ok(())
}

fn settings_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata)
                .join("simpleDouyin")
                .join("settings.json");
        }
    }
    PathBuf::from(".simpleDouyin-settings.json")
}

fn legacy_settings_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata)
                .join("douyin-egui")
                .join("settings.json");
        }
    }
    PathBuf::from(".douyin-egui-settings.json")
}

fn load_settings_from(primary: &Path, legacy: &Path) -> AppSettings {
    let (raw, migrated) = if primary.exists() {
        let Ok(raw) = std::fs::read_to_string(primary) else {
            return AppSettings::default();
        };
        (raw, false)
    } else if let Ok(raw) = std::fs::read_to_string(legacy) {
        (raw, true)
    } else {
        return AppSettings::default();
    };
    let mut settings: AppSettings = serde_json::from_str(&raw).unwrap_or_default();
    settings.clamp();
    if migrated {
        let _ = write_settings(primary, &settings);
    }
    settings
}

pub fn load_settings() -> AppSettings {
    load_settings_from(&settings_path(), &legacy_settings_path())
}

fn write_settings(path: &Path, settings: &AppSettings) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(settings)?;
    // Use the same directory/volume for atomic rename, and never truncate the
    // previous valid settings file before the replacement is fully written.
    let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), fastrand::u64(..)));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_are_coalesced_and_flush_saves_latest() {
        let (tx, rx) = mpsc::channel();
        let (saved_tx, saved_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            save_loop(rx, Duration::from_secs(60), |s| {
                saved_tx.send(s.danmaku.font_size).unwrap();
                Ok(())
            })
        });
        for size in [18.0, 20.0, 24.0] {
            let mut settings = AppSettings::default();
            settings.danmaku.font_size = size;
            tx.send(SaveMsg::Update(settings)).unwrap();
        }
        let (ack_tx, ack_rx) = mpsc::channel();
        tx.send(SaveMsg::Flush(ack_tx)).unwrap();
        ack_rx.recv().unwrap().unwrap();
        assert_eq!(saved_rx.try_recv().unwrap(), 24.0);
        assert!(saved_rx.try_recv().is_err());
        tx.send(SaveMsg::Stop).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn idle_timeout_saves_without_explicit_flush() {
        let (tx, rx) = mpsc::channel();
        let (saved_tx, saved_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            save_loop(rx, Duration::from_millis(20), |_| {
                saved_tx.send(()).unwrap();
                Ok(())
            })
        });
        tx.send(SaveMsg::Update(AppSettings::default())).unwrap();
        saved_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        tx.send(SaveMsg::Stop).unwrap();
        worker.join().unwrap();
        assert!(saved_rx.try_recv().is_err());
    }

    #[test]
    fn stop_flushes_pending_update() {
        let (tx, rx) = mpsc::channel();
        let (saved_tx, saved_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            save_loop(rx, Duration::from_secs(60), |_| {
                saved_tx.send(()).unwrap();
                Ok(())
            })
        });
        tx.send(SaveMsg::Update(AppSettings::default())).unwrap();
        tx.send(SaveMsg::Stop).unwrap();
        worker.join().unwrap();
        saved_rx.try_recv().unwrap();
    }

    #[test]
    fn failed_save_retains_pending_snapshot() {
        let mut pending = Some(AppSettings::default());
        assert!(save_pending(&mut pending, &mut |_| Err(io::Error::other("test"))).is_err());
        assert!(pending.is_some());
        save_pending(&mut pending, &mut |_| Ok(())).unwrap();
        assert!(pending.is_none());
    }

    #[test]
    fn atomic_save_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!("simpledouyin-settings-{}", fastrand::u64(..)));
        let path = dir.join("settings.json");
        let mut settings = AppSettings::default();
        write_settings(&path, &settings).unwrap();
        settings.danmaku.font_size = 25.0;
        settings.quality_pref = "4K".to_owned();
        settings.volume = 42.5;
        settings.muted = true;
        settings.auto_next = true;
        write_settings(&path, &settings).unwrap();
        let loaded: AppSettings = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(loaded.danmaku.font_size, 25.0);
        assert_eq!(loaded.quality_pref, "4K");
        assert_eq!(loaded.volume, 42.5);
        assert!(loaded.muted);
        assert!(loaded.auto_next);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migrates_legacy_settings_when_primary_missing() {
        let base = std::env::temp_dir().join(format!("simpledouyin-migrate-{}", fastrand::u64(..)));
        let primary = base.join("simpleDouyin").join("settings.json");
        let legacy = base.join("douyin-egui").join("settings.json");

        let mut old = AppSettings::default();
        old.quality_pref = "2K".to_owned();
        old.danmaku.font_size = 22.0;
        write_settings(&legacy, &old).unwrap();

        let loaded = load_settings_from(&primary, &legacy);
        assert_eq!(loaded.quality_pref, "2K");
        assert_eq!(loaded.danmaku.font_size, 22.0);
        assert!(primary.is_file());

        // Primary takes precedence once created.
        let mut newer = AppSettings::default();
        newer.quality_pref = "4K".to_owned();
        write_settings(&primary, &newer).unwrap();
        assert_eq!(load_settings_from(&primary, &legacy).quality_pref, "4K");

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn failed_save_backs_off_retry_delay() {
        let (tx, rx) = mpsc::channel();
        let (attempt_tx, attempt_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut attempts = 0usize;
            save_loop(rx, Duration::from_millis(25), |_| {
                attempts += 1;
                let _ = attempt_tx.send((attempts, std::time::Instant::now()));
                if attempts < 3 {
                    Err(io::Error::other("disk full"))
                } else {
                    Ok(())
                }
            })
        });
        tx.send(SaveMsg::Update(AppSettings::default())).unwrap();
        let (_, t1) = attempt_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (_, t2) = attempt_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let (_, t3) = attempt_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(t3.duration_since(t2) > t2.duration_since(t1));
        tx.send(SaveMsg::Stop).unwrap();
        worker.join().unwrap();
    }
}
