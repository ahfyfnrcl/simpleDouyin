//! Asynchronous image fetcher & bounded GPU texture cache for Douyin covers,
//! avatars, emojis, and comment images/stickers (static JPEG/WebP/PNG plus
//! animated GIF, animated WebP, and APNG).

use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Shape, Vec2};
use image::{AnimationDecoder, ImageDecoder, ImageFormat};

use crate::douyin::UA;

const WORKER_COUNT: usize = 4;
const MAX_TEXTURES: usize = 224;
const MAX_PENDING: usize = 96;
const FAILED_RETRY_TTL: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TEXTURE_BYTES: usize = 80 * 1024 * 1024;
const MAX_DIM: u32 = 1280;
const MAX_SOURCE_DIM: u32 = 8192;

/// Scheduling priority for background image fetches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FetchPriority {
    /// Background preloads & scrolling thumbnails (served LIFO so newest visible wins).
    Normal = 0,
    /// Upcoming photos in the currently open album (+1, +2, -1), served FIFO in order.
    Prefetch = 1,
    /// The photo currently displayed on screen right now — always served first.
    Immediate = 2,
}

/// Animated images cap per-frame side length, decoded frames, and RAM budget
/// so comment GIFs / animated WebP stickers stay crisp without bloating RAM.
const MAX_ANIM_DIM: u32 = 320;
const MAX_ANIM_DECODE_FRAMES: usize = 180;
const MAX_ANIM_FRAMES: usize = 48;
const MAX_ANIM_IMAGE_BYTES: usize = 6 * 1024 * 1024;
const MIN_FRAME_DELAY_MS: u64 = 20;
const DEFAULT_FRAME_DELAY_MS: u64 = 100;
const MAX_FRAME_DELAY_MS: u64 = 5000;
const ANIM_PROGRESS_INTERVAL: Duration = Duration::from_millis(80);
const ANIM_FIRST_PLAY_FRAMES: usize = 4;

/// Blurred ambient backdrop thumbnail size & separable box-blur passes.
const BLUR_DIM: u32 = 72;
const BLUR_RADIUS: usize = 5;
const BLUR_PASSES: usize = 3;

#[derive(Clone, Debug)]
struct ImageKey {
    url: Arc<str>,
    max_dim: u32,
    blurred: bool,
}

impl ImageKey {
    fn new(url: &str, max_dim: u32, blurred: bool) -> Self {
        Self {
            url: Arc::from(url),
            max_dim,
            blurred,
        }
    }
}

trait ImageKeyRef {
    fn key_parts(&self) -> (&str, u32, bool);
}

impl ImageKeyRef for ImageKey {
    #[inline]
    fn key_parts(&self) -> (&str, u32, bool) {
        (&self.url, self.max_dim, self.blurred)
    }
}

#[derive(Clone, Copy)]
struct ImageKeyLookup<'a> {
    url: &'a str,
    max_dim: u32,
    blurred: bool,
}

impl ImageKeyRef for ImageKeyLookup<'_> {
    #[inline]
    fn key_parts(&self) -> (&str, u32, bool) {
        (self.url, self.max_dim, self.blurred)
    }
}

impl<'a> Borrow<dyn ImageKeyRef + 'a> for ImageKey {
    #[inline]
    fn borrow(&self) -> &(dyn ImageKeyRef + 'a) {
        self
    }
}

impl PartialEq for ImageKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for ImageKey {}

impl Hash for ImageKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

impl PartialEq for dyn ImageKeyRef + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn ImageKeyRef + '_ {}

impl Hash for dyn ImageKeyRef + '_ {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key_parts().hash(state);
    }
}

enum DecodedImage {
    Static(egui::ColorImage),
    Animated {
        frames: Vec<Arc<egui::ColorImage>>,
        delays_ms: Vec<u64>,
        downscaled: bool,
    },
}

struct LoadedImage {
    key: ImageKey,
    image: Option<DecodedImage>,
    blurred: Option<egui::ColorImage>,
}

enum WorkerMsg {
    /// Progressive animation snapshot emitted as soon as frame 1 and early batches
    /// finish decoding, so long GIF/WebP animations appear and start playing right away.
    AnimProgress {
        key: ImageKey,
        frames: Vec<Arc<egui::ColorImage>>,
        delays_ms: Vec<u64>,
        downscaled: bool,
    },
    Finished(LoadedImage),
}

struct AnimatedEntry {
    texture: egui::TextureHandle,
    frames: Vec<Arc<egui::ColorImage>>,
    cumulative_ms: Vec<u64>,
    total_ms: u64,
    started_at: Instant,
    current_frame: usize,
    bytes: usize,
    downscaled: bool,
}

enum CacheEntry {
    Failed(Instant),
    Static {
        texture: egui::TextureHandle,
        bytes: usize,
    },
    Animated(AnimatedEntry),
}

impl CacheEntry {
    fn bytes(&self) -> usize {
        match self {
            Self::Failed(_) => 0,
            Self::Static { bytes, .. } => *bytes,
            Self::Animated(anim) => anim.bytes,
        }
    }

    fn resolution_vec2(&self) -> Option<Vec2> {
        match self {
            Self::Failed(_) => None,
            Self::Static { texture, .. } => Some(texture.resolution_vec2()),
            Self::Animated(anim) => Some(anim.texture.resolution_vec2()),
        }
    }
}

struct TimedEntry {
    entry: CacheEntry,
    last_used: u64,
}

#[derive(Clone, Debug)]
struct FetchJob {
    key: ImageKey,
    also_blurred: bool,
}

struct QueueState {
    immediate: VecDeque<FetchJob>,
    prefetch: VecDeque<FetchJob>,
    normal: VecDeque<FetchJob>,
    shutdown: bool,
}

impl QueueState {
    fn new() -> Self {
        Self {
            immediate: VecDeque::new(),
            prefetch: VecDeque::new(),
            normal: VecDeque::new(),
            shutdown: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.immediate.is_empty() && self.prefetch.is_empty() && self.normal.is_empty()
    }

    fn clear(&mut self) {
        self.immediate.clear();
        self.prefetch.clear();
        self.normal.clear();
    }

    fn pop_next(&mut self) -> Option<FetchJob> {
        // Immediate uses LIFO so rapid flipping serves the most recently selected photo first.
        // Prefetch uses FIFO so +1 completes before +2 / -1.
        // Normal uses LIFO so newly scrolled-into-view covers/avatars win over stale ones.
        self.immediate
            .pop_back()
            .or_else(|| self.prefetch.pop_front())
            .or_else(|| self.normal.pop_back())
    }
}

pub struct ImageCache {
    ctx: egui::Context,
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    rx: Receiver<WorkerMsg>,
    textures: HashMap<ImageKey, TimedEntry>,
    /// Tracks queued or active jobs; the bool indicates whether the job also
    /// produces a `BLUR_DIM` ambient backdrop for the same URL in one fetch.
    in_flight: HashMap<ImageKey, bool>,
    lru_clock: u64,
    texture_bytes: usize,
}

impl ImageCache {
    pub fn spawn(ctx: egui::Context) -> Self {
        let queue = Arc::new((Mutex::new(QueueState::new()), Condvar::new()));
        let (tx, rx) = sync_channel::<WorkerMsg>(32);

        // Share a single reqwest::blocking::Client (Arc-backed connection pool) across
        // all workers so TLS sessions and HTTP/2 streams are reused across CDN fetches.
        match reqwest::blocking::Client::builder()
            .user_agent(UA)
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(12))
            .build()
        {
            Ok(http) => {
                for _ in 0..WORKER_COUNT {
                    let q = Arc::clone(&queue);
                    let tx = tx.clone();
                    let ctx = ctx.clone();
                    let http = http.clone();
                    thread::spawn(move || worker_loop(q, tx, ctx, http));
                }
            }
            Err(e) => {
                eprintln!("image_cache http init: {e}");
            }
        }

        Self {
            ctx,
            queue,
            rx,
            textures: HashMap::new(),
            in_flight: HashMap::new(),
            lru_clock: 0,
            texture_bytes: 0,
        }
    }

    #[inline]
    fn next_stamp(&mut self) -> u64 {
        self.lru_clock += 1;
        self.lru_clock
    }

    fn evict_if_needed(&mut self) {
        while self.textures.len() > MAX_TEXTURES || self.texture_bytes > MAX_TEXTURE_BYTES {
            let Some(old_key) = least_recently_used_key(&self.textures) else {
                break;
            };
            if let Some(evicted) = self.textures.remove(&old_key) {
                self.texture_bytes = self.texture_bytes.saturating_sub(evicted.entry.bytes());
            }
        }
    }

    fn insert_entry(&mut self, key: ImageKey, entry: CacheEntry) {
        let stamp = self.next_stamp();
        self.texture_bytes += entry.bytes();
        if let Some(prev) = self.textures.insert(
            key,
            TimedEntry {
                entry,
                last_used: stamp,
            },
        ) {
            self.texture_bytes = self.texture_bytes.saturating_sub(prev.entry.bytes());
        }
        self.evict_if_needed();
    }

    fn upsert_animated_entry(
        &mut self,
        ctx: &egui::Context,
        key: ImageKey,
        frames: Vec<Arc<egui::ColorImage>>,
        delays_ms: Vec<u64>,
        downscaled: bool,
    ) {
        if frames.is_empty() {
            return;
        }
        let bytes: usize = frames.iter().map(|f| color_image_bytes(f)).sum::<usize>()
            + color_image_bytes(&frames[0]);
        let cumulative_ms = build_cumulative_ms(&delays_ms);
        let total_ms = cumulative_ms
            .last()
            .copied()
            .unwrap_or(DEFAULT_FRAME_DELAY_MS)
            .max(MIN_FRAME_DELAY_MS);
        let stamp = self.next_stamp();

        if let Some(slot) = self.textures.get_mut(&key) {
            if let CacheEntry::Animated(existing) = &mut slot.entry {
                let was_single = existing.frames.len() <= 1;
                self.texture_bytes = self.texture_bytes.saturating_sub(existing.bytes) + bytes;
                existing.frames = frames;
                existing.cumulative_ms = cumulative_ms;
                existing.total_ms = total_ms;
                existing.bytes = bytes;
                existing.downscaled = downscaled;
                if was_single && existing.frames.len() > 1 {
                    existing.started_at = Instant::now();
                    existing.current_frame = 0;
                    ctx.request_repaint();
                } else if existing.current_frame >= existing.frames.len() {
                    existing.current_frame = 0;
                }
                slot.last_used = stamp;
                self.evict_if_needed();
                return;
            }
        }

        let first = Arc::clone(&frames[0]);
        let texture = ctx.load_texture(
            format!("anim:{}:{}:{}", key.url, key.max_dim, key.blurred),
            egui::ImageData::Color(first),
            egui::TextureOptions::LINEAR,
        );
        self.insert_entry(
            key,
            CacheEntry::Animated(AnimatedEntry {
                texture,
                frames,
                cumulative_ms,
                total_ms,
                started_at: Instant::now(),
                current_frame: 0,
                bytes,
                downscaled,
            }),
        );
    }

    /// Uploads any newly decoded images into GPU textures (non-blocking).
    pub fn pump(&mut self, ctx: &egui::Context) {
        // Upload up to 32 messages per frame (progress updates reuse existing texture handles).
        for _ in 0..32 {
            let Ok(msg) = self.rx.try_recv() else {
                break;
            };
            match msg {
                WorkerMsg::AnimProgress {
                    key,
                    frames,
                    delays_ms,
                    downscaled,
                } => {
                    if self.in_flight.contains_key(&key) {
                        self.upsert_animated_entry(ctx, key, frames, delays_ms, downscaled);
                    }
                }
                WorkerMsg::Finished(done) => {
                    self.in_flight.remove(&done.key);
                    let url_for_blur = done.blurred.as_ref().map(|_| Arc::clone(&done.key.url));
                    match done.image {
                        None => {
                            self.insert_entry(done.key, CacheEntry::Failed(Instant::now()));
                        }
                        Some(DecodedImage::Static(img)) => {
                            let bytes = color_image_bytes(&img);
                            let texture = ctx.load_texture(
                                format!(
                                    "img:{}:{}:{}",
                                    done.key.url, done.key.max_dim, done.key.blurred
                                ),
                                img,
                                egui::TextureOptions::LINEAR,
                            );
                            self.insert_entry(done.key, CacheEntry::Static { texture, bytes });
                        }
                        Some(DecodedImage::Animated {
                            frames,
                            delays_ms,
                            downscaled,
                        }) => {
                            self.upsert_animated_entry(
                                ctx,
                                done.key,
                                frames,
                                delays_ms,
                                downscaled,
                            );
                        }
                    }

                    if let (Some(blur_img), Some(url)) = (done.blurred, url_for_blur) {
                        let blur_key = ImageKey {
                            url,
                            max_dim: BLUR_DIM,
                            blurred: true,
                        };
                        let already_ok = matches!(
                            self.textures.get(&blur_key),
                            Some(TimedEntry {
                                entry: CacheEntry::Static { .. },
                                ..
                            })
                        );
                        if !already_ok {
                            let bytes = color_image_bytes(&blur_img);
                            let texture = ctx.load_texture(
                                format!("img:{}:{}:true", blur_key.url, blur_key.max_dim),
                                blur_img,
                                egui::TextureOptions::LINEAR,
                            );
                            self.insert_entry(blur_key, CacheEntry::Static { texture, bytes });
                        }
                    }
                }
            }
        }
    }

    /// Returns a cached texture if already decoded (advancing animation frames
    /// for animated GIF/WebP/APNG), or schedules a background fetch.
    pub fn get(&mut self, url: &str, max_dim: u32) -> Option<&egui::TextureHandle> {
        self.get_with_animate(url, max_dim, true)
    }

    /// Returns a cached texture or schedules a fetch with the given priority,
    /// generating its `BLUR_DIM` ambient backdrop from the same HTTP download
    /// and decode pass (avoiding duplicate fetches for album photos).
    pub fn get_priority_with_blur(
        &mut self,
        url: &str,
        max_dim: u32,
        priority: FetchPriority,
    ) -> Option<&egui::TextureHandle> {
        self.get_key(url, max_dim, false, true, priority, true)
    }

    /// Schedules a prioritized fetch (plus derived blurred backdrop) without
    /// advancing animation frames, refreshing LRU timestamps if already cached.
    pub fn prefetch_with_blur(&mut self, url: &str, max_dim: u32, priority: FetchPriority) {
        let _ = self.get_key(url, max_dim, false, false, priority, true);
    }

    /// Returns a softly blurred, tiny GPU texture suitable for an ambient
    /// pillarbox backdrop behind portrait videos (decoded & blurred once on a
    /// background worker thread; zero per-frame blur cost).
    pub fn get_blurred(&mut self, url: &str) -> Option<&egui::TextureHandle> {
        self.get_key(url, BLUR_DIM, true, false, FetchPriority::Normal, false)
    }

    /// Returns an already-cached blurred backdrop (refreshing its LRU stamp)
    /// without scheduling a standalone HTTP fetch.
    pub fn peek_blurred(&mut self, url: &str) -> Option<&egui::TextureHandle> {
        if url.is_empty() {
            return None;
        }
        let lookup = ImageKeyLookup {
            url,
            max_dim: BLUR_DIM,
            blurred: true,
        };
        let slot = self.textures.get_mut(&lookup as &dyn ImageKeyRef)?;
        match &slot.entry {
            CacheEntry::Static { texture, .. } => {
                self.lru_clock += 1;
                slot.last_used = self.lru_clock;
                Some(texture)
            }
            _ => None,
        }
    }

    /// Like [`Self::get`], but lets callers pause frame advancement and repaint
    /// scheduling for off-screen / preloaded items.
    pub fn get_with_animate(
        &mut self,
        url: &str,
        max_dim: u32,
        animate: bool,
    ) -> Option<&egui::TextureHandle> {
        self.get_key(url, max_dim, false, animate, FetchPriority::Normal, false)
    }

    /// Like [`Self::get_with_animate`], with an explicit queue priority tier
    /// (e.g. `FetchPriority::Prefetch` for on-screen comment GIFs/stickers so
    /// off-screen LIFO thumbnails do not starve visible animations).
    pub fn get_with_priority(
        &mut self,
        url: &str,
        max_dim: u32,
        animate: bool,
        priority: FetchPriority,
    ) -> Option<&egui::TextureHandle> {
        self.get_key(url, max_dim, false, animate, priority, false)
    }

    /// Returns the highest-resolution non-blurred cached texture already loaded
    /// for `url` (if any) without scheduling a new fetch — useful for showing a
    /// list thumbnail or already-decoded animation immediately in the lightbox
    /// while a full-resolution static image loads.
    pub fn peek_any_cached(&mut self, url: &str, animate: bool) -> Option<&egui::TextureHandle> {
        if url.is_empty() {
            return None;
        }
        let best_key = self
            .textures
            .iter()
            .filter(|(k, slot)| {
                !k.blurred
                    && k.url.as_ref() == url
                    && !matches!(slot.entry, CacheEntry::Failed(_))
            })
            .max_by_key(|(k, _)| k.max_dim)
            .map(|(k, _)| k.clone())?;
        let slot = self.textures.get_mut(&best_key)?;
        self.lru_clock += 1;
        slot.last_used = self.lru_clock;
        advance_and_texture(&self.ctx, &mut slot.entry, animate)
    }

    fn find_reusable_animated_key(&self, url: &str, req_max_dim: u32) -> Option<ImageKey> {
        let anim_target = req_max_dim.min(MAX_ANIM_DIM);
        self.textures
            .iter()
            .filter_map(|(k, slot)| {
                if k.blurred || k.url.as_ref() != url {
                    return None;
                }
                match &slot.entry {
                    CacheEntry::Animated(anim)
                        if k.max_dim >= anim_target || !anim.downscaled =>
                    {
                        Some((k, k.max_dim))
                    }
                    _ => None,
                }
            })
            .max_by_key(|(_, dim)| *dim)
            .map(|(k, _)| k.clone())
    }

    fn has_valid_blurred(&self, url: &str) -> bool {
        let lookup = ImageKeyLookup {
            url,
            max_dim: BLUR_DIM,
            blurred: true,
        };
        matches!(
            self.textures.get(&lookup as &dyn ImageKeyRef),
            Some(TimedEntry {
                entry: CacheEntry::Static { .. },
                ..
            })
        )
    }

    fn touch_blurred_if_present(&mut self, url: &str) -> bool {
        let lookup = ImageKeyLookup {
            url,
            max_dim: BLUR_DIM,
            blurred: true,
        };
        if let Some(slot) = self.textures.get_mut(&lookup as &dyn ImageKeyRef) {
            if matches!(slot.entry, CacheEntry::Static { .. }) {
                self.lru_clock += 1;
                slot.last_used = self.lru_clock;
                return true;
            }
        }
        false
    }

    fn blur_covered_in_flight(&self, url: &str) -> bool {
        self.in_flight
            .iter()
            .any(|(k, &also_blur)| also_blur && !k.blurred && k.url.as_ref() == url)
    }

    fn schedule_blurred_fallback(&mut self, url: &str) {
        if self.blur_covered_in_flight(url) {
            return;
        }
        let lookup = ImageKeyLookup {
            url,
            max_dim: BLUR_DIM,
            blurred: true,
        };
        let lookup_ref: &dyn ImageKeyRef = &lookup;
        if let Some(TimedEntry {
            entry: CacheEntry::Failed(failed_at),
            ..
        }) = self.textures.get(lookup_ref)
        {
            if failed_at.elapsed() < FAILED_RETRY_TTL {
                return;
            }
            self.textures.remove(lookup_ref);
        } else if self.textures.contains_key(lookup_ref) {
            return;
        }
        if self.in_flight.contains_key(lookup_ref) {
            return;
        }
        let (lock, cv) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            if !q.shutdown {
                let key = ImageKey::new(url, BLUR_DIM, true);
                if enqueue_pending(
                    &mut q,
                    &mut self.in_flight,
                    FetchJob {
                        key,
                        also_blurred: false,
                    },
                    FetchPriority::Normal,
                    MAX_PENDING,
                ) {
                    cv.notify_one();
                }
            }
        }
    }

    fn get_key(
        &mut self,
        url: &str,
        max_dim: u32,
        blurred: bool,
        animate: bool,
        priority: FetchPriority,
        also_blurred: bool,
    ) -> Option<&egui::TextureHandle> {
        if url.is_empty() {
            return None;
        }
        let max_dim = max_dim.clamp(1, MAX_DIM);
        let lookup = ImageKeyLookup {
            url,
            max_dim,
            blurred,
        };
        let lookup_ref: &dyn ImageKeyRef = &lookup;
        let expired_failed = matches!(
            self.textures.get(lookup_ref),
            Some(TimedEntry {
                entry: CacheEntry::Failed(failed_at),
                ..
            }) if failed_at.elapsed() >= FAILED_RETRY_TTL
        );
        if expired_failed {
            self.textures.remove(lookup_ref);
        } else if self.textures.contains_key(lookup_ref) {
            if matches!(
                self.textures.get(lookup_ref),
                Some(TimedEntry {
                    entry: CacheEntry::Failed(_),
                    ..
                })
            ) {
                return None;
            }
            // Keep the paired blurred backdrop warm in LRU when the main album photo is hit;
            // if the main photo was previously cached without a backdrop, queue just the blur.
            if also_blurred && !blurred && !self.touch_blurred_if_present(url) {
                self.schedule_blurred_fallback(url);
            }
            let slot = self.textures.get_mut(lookup_ref)?;
            self.lru_clock += 1;
            slot.last_used = self.lru_clock;
            return advance_and_texture(&self.ctx, &mut slot.entry, animate);
        }

        // Animated images are internally capped at MAX_ANIM_DIM (or kept at native
        // resolution when smaller), so opening a cached list animation in the 1280px
        // lightbox can reuse it directly without a redundant HTTP fetch & decode.
        if !blurred {
            if let Some(reusable_key) = self.find_reusable_animated_key(url, max_dim) {
                if also_blurred && !self.touch_blurred_if_present(url) {
                    self.schedule_blurred_fallback(url);
                }
                let slot = self.textures.get_mut(&reusable_key)?;
                self.lru_clock += 1;
                slot.last_used = self.lru_clock;
                return advance_and_texture(&self.ctx, &mut slot.entry, animate);
            }
        }

        // Avoid a redundant HTTP download for a standalone blurred backdrop if a
        // main-image job for the same URL is already producing it in flight.
        if blurred && self.blur_covered_in_flight(url) {
            return None;
        }

        let want_blur = also_blurred && !blurred && !self.has_valid_blurred(url);
        let (lock, cv) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            if !q.shutdown {
                if self.in_flight.contains_key(lookup_ref) {
                    if promote_pending(&mut q, &mut self.in_flight, lookup_ref, priority, want_blur)
                    {
                        cv.notify_one();
                    }
                } else {
                    let key = ImageKey::new(url, max_dim, blurred);
                    if enqueue_pending(
                        &mut q,
                        &mut self.in_flight,
                        FetchJob {
                            key,
                            also_blurred: want_blur,
                        },
                        priority,
                        MAX_PENDING,
                    ) {
                        cv.notify_one();
                    }
                }
            }
        }
        None
    }

    /// Returns `true` if a decoded texture for `(url, max_dim)` is currently cached.
    pub fn has_texture(&self, url: &str, max_dim: u32) -> bool {
        if url.is_empty() {
            return false;
        }
        let lookup = ImageKeyLookup {
            url,
            max_dim: max_dim.clamp(1, MAX_DIM),
            blurred: false,
        };
        matches!(
            self.textures.get(&lookup as &dyn ImageKeyRef),
            Some(TimedEntry {
                entry: CacheEntry::Static { .. } | CacheEntry::Animated(_),
                ..
            })
        )
    }

    /// Queries the decoded dimensions without scheduling a fetch or advancing
    /// animation frames (useful for sizing scroll items before visibility check).
    pub fn peek_resolution(&self, url: &str, max_dim: u32) -> Option<Vec2> {
        if url.is_empty() {
            return None;
        }
        let lookup = ImageKeyLookup {
            url,
            max_dim: max_dim.clamp(1, MAX_DIM),
            blurred: false,
        };
        self.textures
            .get(&lookup as &dyn ImageKeyRef)
            .and_then(|slot| slot.entry.resolution_vec2())
    }

    /// Returns `true` if a previous fetch/decode for `(url, max_dim)` failed.
    pub fn is_failed(&self, url: &str, max_dim: u32) -> bool {
        if url.is_empty() {
            return false;
        }
        let lookup = ImageKeyLookup {
            url,
            max_dim: max_dim.clamp(1, MAX_DIM),
            blurred: false,
        };
        matches!(
            self.textures.get(&lookup as &dyn ImageKeyRef),
            Some(TimedEntry {
                entry: CacheEntry::Failed(failed_at),
                ..
            }) if failed_at.elapsed() < FAILED_RETRY_TTL
        )
    }
}

impl Drop for ImageCache {
    fn drop(&mut self) {
        let (lock, cv) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.shutdown = true;
            q.clear();
            cv.notify_all();
        }
    }
}

fn advance_and_texture<'a>(
    ctx: &egui::Context,
    entry: &'a mut CacheEntry,
    animate: bool,
) -> Option<&'a egui::TextureHandle> {
    match entry {
        CacheEntry::Static { texture, .. } => Some(texture),
        CacheEntry::Animated(anim) => {
            if animate && anim.frames.len() > 1 {
                let elapsed_ms = anim.started_at.elapsed().as_millis() as u64;
                let (frame_idx, remaining_ms) =
                    animation_frame_at(&anim.cumulative_ms, anim.total_ms, elapsed_ms);
                if frame_idx != anim.current_frame {
                    anim.texture.set(
                        egui::ImageData::Color(Arc::clone(&anim.frames[frame_idx])),
                        egui::TextureOptions::LINEAR,
                    );
                    anim.current_frame = frame_idx;
                }
                ctx.request_repaint_after(Duration::from_millis(
                    remaining_ms.clamp(8, MAX_FRAME_DELAY_MS),
                ));
            }
            Some(&anim.texture)
        }
        CacheEntry::Failed(_) => None,
    }
}

fn color_image_bytes(img: &egui::ColorImage) -> usize {
    let [w, h] = img.resolution();
    w * h * 4
}

fn build_cumulative_ms(delays_ms: &[u64]) -> Vec<u64> {
    let mut sum = 0u64;
    let mut out = Vec::with_capacity(delays_ms.len());
    for &d in delays_ms {
        sum = sum.saturating_add(d.clamp(MIN_FRAME_DELAY_MS, MAX_FRAME_DELAY_MS));
        out.push(sum);
    }
    out
}

fn animation_frame_at(cumulative_ms: &[u64], total_ms: u64, elapsed_ms: u64) -> (usize, u64) {
    if cumulative_ms.is_empty() || total_ms == 0 {
        return (0, DEFAULT_FRAME_DELAY_MS);
    }
    let pos = elapsed_ms % total_ms;
    let idx = cumulative_ms
        .partition_point(|&end| end <= pos)
        .min(cumulative_ms.len() - 1);
    let end = cumulative_ms[idx];
    let remaining = end.saturating_sub(pos).max(1);
    (idx, remaining)
}

fn normalize_frame_delay_ms(delay: image::Delay) -> u64 {
    let (numer, denom) = delay.numer_denom_ms();
    if denom == 0 {
        return DEFAULT_FRAME_DELAY_MS;
    }
    let ms = (u64::from(numer) + u64::from(denom) / 2) / u64::from(denom);
    // Match browser GIF/WebP timing: 0ms or 10ms delays default to 100ms.
    if ms < MIN_FRAME_DELAY_MS {
        DEFAULT_FRAME_DELAY_MS
    } else {
        ms.min(MAX_FRAME_DELAY_MS)
    }
}

fn enqueue_pending(
    q: &mut QueueState,
    in_flight: &mut HashMap<ImageKey, bool>,
    job: FetchJob,
    priority: FetchPriority,
    max_pending: usize,
) -> bool {
    if in_flight.contains_key(&job.key) {
        return false;
    }
    while in_flight.len() >= max_pending {
        // Always evict stale Normal thumbnails first; only evict the furthest
        // Prefetch job when Normal is empty, and never drop Immediate work.
        let evicted = q.normal.pop_front().or_else(|| {
            if priority > FetchPriority::Normal {
                q.prefetch.pop_back()
            } else {
                None
            }
        });
        let Some(evicted) = evicted else {
            break;
        };
        in_flight.remove(&evicted.key);
    }
    if in_flight.len() >= max_pending && priority == FetchPriority::Normal {
        return false;
    }
    in_flight.insert(job.key.clone(), job.also_blurred);
    match priority {
        FetchPriority::Immediate => q.immediate.push_back(job),
        FetchPriority::Prefetch => q.prefetch.push_back(job),
        FetchPriority::Normal => q.normal.push_back(job),
    }
    true
}

/// Promotes an already-queued job to a higher priority tier (or moves an
/// existing `Immediate` job to the front of the LIFO stack) and upgrades its
/// `also_blurred` flag if requested.
fn promote_pending(
    q: &mut QueueState,
    in_flight: &mut HashMap<ImageKey, bool>,
    lookup: &dyn ImageKeyRef,
    priority: FetchPriority,
    also_blurred: bool,
) -> bool {
    let matches_key = |j: &FetchJob| (&j.key as &dyn ImageKeyRef) == lookup;

    if let Some(pos) = q.immediate.iter().position(matches_key) {
        let mut changed = false;
        if also_blurred && !q.immediate[pos].also_blurred {
            q.immediate[pos].also_blurred = true;
            if let Some(flag) = in_flight.get_mut(lookup) {
                *flag = true;
            }
            changed = true;
        }
        if priority == FetchPriority::Immediate && pos + 1 < q.immediate.len() {
            if let Some(job) = q.immediate.remove(pos) {
                q.immediate.push_back(job);
                changed = true;
            }
        }
        return changed;
    }

    if let Some(pos) = q.prefetch.iter().position(matches_key) {
        let mut job = q.prefetch.remove(pos).unwrap();
        let mut changed = false;
        if also_blurred && !job.also_blurred {
            job.also_blurred = true;
            if let Some(flag) = in_flight.get_mut(lookup) {
                *flag = true;
            }
            changed = true;
        }
        if priority == FetchPriority::Immediate {
            q.immediate.push_back(job);
            return true;
        }
        q.prefetch.insert(pos, job);
        return changed;
    }

    if let Some(pos) = q.normal.iter().position(matches_key) {
        let mut job = q.normal.remove(pos).unwrap();
        let mut changed = false;
        if also_blurred && !job.also_blurred {
            job.also_blurred = true;
            if let Some(flag) = in_flight.get_mut(lookup) {
                *flag = true;
            }
            changed = true;
        }
        match priority {
            FetchPriority::Immediate => {
                q.immediate.push_back(job);
                return true;
            }
            FetchPriority::Prefetch => {
                q.prefetch.push_back(job);
                return true;
            }
            FetchPriority::Normal => {
                q.normal.insert(pos, job);
                return changed;
            }
        }
    }

    false
}

fn least_recently_used_key(textures: &HashMap<ImageKey, TimedEntry>) -> Option<ImageKey> {
    textures
        .iter()
        .min_by_key(|(_, slot)| slot.last_used)
        .map(|(key, _)| key.clone())
}

fn worker_loop(
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    tx: SyncSender<WorkerMsg>,
    ctx: egui::Context,
    http: reqwest::blocking::Client,
) {
    let (lock, cv) = &*queue;
    loop {
        let job = {
            let mut q = match lock.lock() {
                Ok(q) => q,
                Err(_) => return,
            };
            while q.is_empty() && !q.shutdown {
                q = match cv.wait(q) {
                    Ok(q) => q,
                    Err(_) => return,
                };
            }
            if q.shutdown {
                return;
            }
            let Some(job) = q.pop_next() else {
                continue;
            };
            job
        };

        let key_for_progress = job.key.clone();
        let tx_for_progress = &tx;
        let ctx_for_progress = &ctx;
        let (image, blurred) = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fetch_and_decode(
                &http,
                &job.key.url,
                job.key.max_dim,
                job.key.blurred,
                job.also_blurred,
                &mut |frames, delays_ms, downscaled| {
                    if tx_for_progress
                        .try_send(WorkerMsg::AnimProgress {
                            key: key_for_progress.clone(),
                            frames: frames.to_vec(),
                            delays_ms: delays_ms.to_vec(),
                            downscaled,
                        })
                        .is_ok()
                    {
                        ctx_for_progress.request_repaint();
                    }
                },
            )
        })) {
            Ok(pair) => pair,
            Err(_) => {
                eprintln!("image_cache: decode panicked for {}", job.key.url);
                (None, None)
            }
        };
        if tx
            .send(WorkerMsg::Finished(LoadedImage {
                key: job.key,
                image,
                blurred,
            }))
            .is_err()
        {
            return;
        }
        ctx.request_repaint();
    }
}

fn fetch_and_decode(
    http: &reqwest::blocking::Client,
    url: &str,
    max_dim: u32,
    blurred: bool,
    also_blurred: bool,
    on_anim_progress: &mut dyn FnMut(&[Arc<egui::ColorImage>], &[u64], bool),
) -> (Option<DecodedImage>, Option<egui::ColorImage>) {
    let Ok(resp) = http
        .get(url)
        .header("Referer", "https://www.douyin.com/")
        .send()
    else {
        return (None, None);
    };
    if !resp.status().is_success() {
        return (None, None);
    }
    let Some(bytes) = read_limited(resp, MAX_RESPONSE_BYTES) else {
        return (None, None);
    };
    if blurred {
        (
            decode_blurred_backdrop(&bytes, max_dim).map(DecodedImage::Static),
            None,
        )
    } else {
        decode_bytes_with_blur(&bytes, max_dim, also_blurred, on_anim_progress)
    }
}

fn blur_dynamic_image(dyn_img: &image::DynamicImage, max_dim: u32) -> egui::ColorImage {
    let (w, h) = (dyn_img.width(), dyn_img.height());
    let resized = if w > max_dim || h > max_dim {
        dyn_img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
    } else {
        dyn_img.clone()
    };
    let mut rgba = resized.to_rgba8();
    let (rw, rh) = (rgba.width() as usize, rgba.height() as usize);
    box_blur_rgba(rgba.as_mut(), rw, rh, BLUR_RADIUS, BLUR_PASSES);
    egui::ColorImage::from_rgba_unmultiplied([rw, rh], rgba.as_raw())
}

fn decode_blurred_backdrop(bytes: &[u8], max_dim: u32) -> Option<egui::ColorImage> {
    let dyn_img = decode_image(bytes)?;
    Some(blur_dynamic_image(&dyn_img, max_dim))
}

/// Fast multi-pass separable box blur (3 passes approximate a smooth Gaussian
/// blur) with clamp-to-edge boundaries so ambient backdrops stay evenly lit.
fn box_blur_rgba(buf: &mut [u8], w: usize, h: usize, radius: usize, passes: usize) {
    if w == 0 || h == 0 || radius == 0 || passes == 0 || buf.len() < w * h * 4 {
        return;
    }
    let mut tmp = vec![0u8; w * h * 4];
    let window = (radius * 2 + 1) as u32;

    for _ in 0..passes {
        // Horizontal pass: buf -> tmp
        for y in 0..h {
            let row = y * w;
            let mut sum = [0u32; 4];
            for dx in -(radius as isize)..=(radius as isize) {
                let x = dx.clamp(0, (w - 1) as isize) as usize;
                let idx = (row + x) * 4;
                for c in 0..4 {
                    sum[c] += u32::from(buf[idx + c]);
                }
            }
            for x in 0..w {
                let out = (row + x) * 4;
                for c in 0..4 {
                    tmp[out + c] = ((sum[c] + window / 2) / window) as u8;
                }
                let sub_x = (x as isize - radius as isize).clamp(0, (w - 1) as isize) as usize;
                let add_x = (x as isize + radius as isize + 1).clamp(0, (w - 1) as isize) as usize;
                let sub_idx = (row + sub_x) * 4;
                let add_idx = (row + add_x) * 4;
                for c in 0..4 {
                    sum[c] = sum[c] + u32::from(buf[add_idx + c]) - u32::from(buf[sub_idx + c]);
                }
            }
        }

        // Vertical pass: tmp -> buf
        for x in 0..w {
            let mut sum = [0u32; 4];
            for dy in -(radius as isize)..=(radius as isize) {
                let y = dy.clamp(0, (h - 1) as isize) as usize;
                let idx = (y * w + x) * 4;
                for c in 0..4 {
                    sum[c] += u32::from(tmp[idx + c]);
                }
            }
            for y in 0..h {
                let out = (y * w + x) * 4;
                for c in 0..4 {
                    buf[out + c] = ((sum[c] + window / 2) / window) as u8;
                }
                let sub_y = (y as isize - radius as isize).clamp(0, (h - 1) as isize) as usize;
                let add_y = (y as isize + radius as isize + 1).clamp(0, (h - 1) as isize) as usize;
                let sub_idx = (sub_y * w + x) * 4;
                let add_idx = (add_y * w + x) * 4;
                for c in 0..4 {
                    sum[c] = sum[c] + u32::from(tmp[add_idx + c]) - u32::from(tmp[sub_idx + c]);
                }
            }
        }
    }
}

#[cfg(test)]
fn decode_bytes(bytes: &[u8], max_dim: u32) -> Option<DecodedImage> {
    decode_bytes_with_blur(bytes, max_dim, false, &mut |_, _, _| {}).0
}

fn decode_bytes_with_blur(
    bytes: &[u8],
    max_dim: u32,
    also_blurred: bool,
    on_anim_progress: &mut dyn FnMut(&[Arc<egui::ColorImage>], &[u64], bool),
) -> (Option<DecodedImage>, Option<egui::ColorImage>) {
    if let Some(anim) = try_decode_animated(bytes, max_dim, on_anim_progress) {
        return (Some(anim), None);
    }
    match decode_static_image_with_blur(bytes, max_dim, also_blurred) {
        Some((main, blurred)) => (Some(DecodedImage::Static(main)), blurred),
        None => (None, None),
    }
}

fn try_decode_animated(
    bytes: &[u8],
    max_dim: u32,
    on_progress: &mut dyn FnMut(&[Arc<egui::ColorImage>], &[u64], bool),
) -> Option<DecodedImage> {
    let format = image::guess_format(bytes).ok()?;
    let anim_max_dim = max_dim.min(MAX_ANIM_DIM);

    match format {
        ImageFormat::Gif => {
            let mut decoder = image::codecs::gif::GifDecoder::new(Cursor::new(bytes)).ok()?;
            check_source_dimensions(decoder.dimensions())?;
            decoder.set_limits(decode_limits()).ok()?;
            collect_animation_frames(decoder, anim_max_dim, on_progress)
        }
        ImageFormat::WebP => {
            let decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            check_source_dimensions(decoder.dimensions())?;
            collect_animation_frames(decoder, anim_max_dim, on_progress)
        }
        ImageFormat::Png => {
            let mut decoder = image::codecs::png::PngDecoder::new(Cursor::new(bytes)).ok()?;
            if !decoder.is_apng().unwrap_or(false) {
                return None;
            }
            check_source_dimensions(decoder.dimensions())?;
            decoder.set_limits(decode_limits()).ok()?;
            let apng = decoder.apng().ok()?;
            collect_animation_frames(apng, anim_max_dim, on_progress)
        }
        _ => None,
    }
}

fn check_source_dimensions((w, h): (u32, u32)) -> Option<()> {
    if w == 0 || h == 0 || w > MAX_SOURCE_DIM || h > MAX_SOURCE_DIM {
        return None;
    }
    let frame_bytes = u64::from(w).checked_mul(u64::from(h))?.checked_mul(4)?;
    (frame_bytes <= MAX_DECODE_BYTES).then_some(())
}

fn collect_animation_frames<'a, D: AnimationDecoder<'a>>(
    decoder: D,
    max_dim: u32,
    on_progress: &mut dyn FnMut(&[Arc<egui::ColorImage>], &[u64], bool),
) -> Option<DecodedImage> {
    let mut frames = Vec::new();
    let mut delays_ms: Vec<u64> = Vec::new();
    let mut total_bytes = 0usize;
    let mut stride = 1usize;
    let mut seen_frames = 0usize;
    let mut downscaled = false;
    let mut last_emitted_seen = 0usize;
    let mut last_emit = Instant::now();
    let mut emitted_playable = false;

    for item in decoder.into_frames().take(MAX_ANIM_DECODE_FRAMES) {
        let Ok(frame) = item else {
            // Keep already decoded frames if a network GIF is truncated at the tail.
            break;
        };
        let delay = normalize_frame_delay_ms(frame.delay());
        let idx = seen_frames;
        seen_frames += 1;

        if idx % stride != 0 {
            if let Some(last_delay) = delays_ms.last_mut() {
                *last_delay = last_delay.saturating_add(delay).min(MAX_FRAME_DELAY_MS);
            }
            continue;
        }

        let rgba = frame.into_buffer();
        let (w, h) = (rgba.width(), rgba.height());
        if w == 0 || h == 0 || w > MAX_SOURCE_DIM || h > MAX_SOURCE_DIM {
            continue;
        }
        let resized = if w > max_dim || h > max_dim {
            downscaled = true;
            image::DynamicImage::ImageRgba8(rgba)
                .resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
                .into_rgba8()
        } else {
            rgba
        };
        let size = [resized.width() as usize, resized.height() as usize];
        let img = Arc::new(egui::ColorImage::from_rgba_unmultiplied(
            size,
            resized.as_raw(),
        ));
        total_bytes = total_bytes.saturating_add(color_image_bytes(&img));
        frames.push(img);
        delays_ms.push(delay);

        // Online streaming compaction: bound peak RAM during decoding instead
        // of buffering all 180 decoded frames before compacting at the end.
        while (frames.len() > MAX_ANIM_FRAMES || total_bytes > MAX_ANIM_IMAGE_BYTES)
            && frames.len() > 2
        {
            compact_animation_once(&mut frames, &mut delays_ms);
            stride = stride.saturating_mul(2);
            total_bytes = frames.iter().map(|f| color_image_bytes(f)).sum();
        }

        // Emit frame 1 immediately so the UI replaces the placeholder at once,
        // emit again once an initial playable batch is ready, and stream subsequent
        // batches periodically while decoding long GIF/WebP animations.
        let should_emit = if frames.len() == 1 && last_emitted_seen == 0 {
            true
        } else if !emitted_playable && frames.len() >= ANIM_FIRST_PLAY_FRAMES {
            emitted_playable = true;
            true
        } else {
            frames.len() >= 2
                && seen_frames > last_emitted_seen
                && last_emit.elapsed() >= ANIM_PROGRESS_INTERVAL
        };
        if should_emit {
            on_progress(&frames, &delays_ms, downscaled);
            last_emitted_seen = seen_frames;
            last_emit = Instant::now();
            if frames.len() >= 2 {
                emitted_playable = true;
            }
        }
    }

    if frames.len() < 2 {
        return None;
    }

    frames.shrink_to_fit();
    delays_ms.shrink_to_fit();

    Some(DecodedImage::Animated {
        frames,
        delays_ms,
        downscaled,
    })
}

fn compact_animation_once(
    frames: &mut Vec<Arc<egui::ColorImage>>,
    delays_ms: &mut Vec<u64>,
) {
    let mut next_frames = Vec::with_capacity(frames.len().div_ceil(2));
    let mut next_delays = Vec::with_capacity(delays_ms.len().div_ceil(2));
    let mut i = 0;
    while i < frames.len() {
        next_frames.push(Arc::clone(&frames[i]));
        let mut delay = delays_ms[i];
        if i + 1 < delays_ms.len() {
            delay = delay.saturating_add(delays_ms[i + 1]).min(MAX_FRAME_DELAY_MS);
        }
        next_delays.push(delay);
        i += 2;
    }
    *frames = next_frames;
    *delays_ms = next_delays;
}

#[cfg(test)]
fn compact_animation_frames(
    frames: &mut Vec<Arc<egui::ColorImage>>,
    delays_ms: &mut Vec<u64>,
    max_frames: usize,
    max_bytes: usize,
) {
    loop {
        let total_bytes: usize = frames.iter().map(|f| color_image_bytes(f)).sum();
        if (frames.len() <= max_frames && total_bytes <= max_bytes) || frames.len() <= 2 {
            break;
        }
        compact_animation_once(frames, delays_ms);
    }
}

fn decode_static_image_with_blur(
    bytes: &[u8],
    max_dim: u32,
    also_blurred: bool,
) -> Option<(egui::ColorImage, Option<egui::ColorImage>)> {
    let dyn_img = decode_image(bytes)?;
    let (w, h) = (dyn_img.width(), dyn_img.height());
    let resized = if w > max_dim || h > max_dim {
        dyn_img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
    } else {
        dyn_img
    };
    let blurred = also_blurred.then(|| blur_dynamic_image(&resized, BLUR_DIM));
    let rgba = resized.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some((
        egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
        blurred,
    ))
}

fn read_limited(reader: impl Read, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIM);
    limits.max_image_height = Some(MAX_SOURCE_DIM);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits
}

fn decode_image(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.limits(decode_limits());
    reader.decode().ok()
}

/// Computes aspect-fill ("object-fit: cover") UVs so cover images and avatars
/// fill their box cleanly without stretching.
pub fn cover_uv(tex_size: Vec2, target_size: Vec2) -> Rect {
    if tex_size.x <= 0.0 || tex_size.y <= 0.0 || target_size.x <= 0.0 || target_size.y <= 0.0 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }
    let tex_aspect = tex_size.x / tex_size.y;
    let dst_aspect = target_size.x / target_size.y;
    if tex_aspect > dst_aspect {
        let keep = dst_aspect / tex_aspect;
        let pad = (1.0 - keep) * 0.5;
        Rect::from_min_max(Pos2::new(pad, 0.0), Pos2::new(1.0 - pad, 1.0))
    } else {
        let keep = tex_aspect / dst_aspect;
        let pad = (1.0 - keep) * 0.5;
        Rect::from_min_max(Pos2::new(0.0, pad), Pos2::new(1.0, 1.0 - pad))
    }
}

/// Paints a texture with rounded corners (or a circle when `radius >= size/2`)
/// and aspect-fill cropping.
pub fn paint_cover_image(
    painter: &egui::Painter,
    rect: Rect,
    radius: CornerRadius,
    tex: &egui::TextureHandle,
    tint: Color32,
) {
    let uv = cover_uv(tex.resolution_vec2(), rect.size());
    painter.add(Shape::Rect(
        egui::epaint::RectShape::filled(rect, radius, tint).with_texture(tex.id(), uv),
    ));
}

/// Paints a slightly overscaled aspect-fill blurred backdrop (similar to
/// Douyin web's `filter: blur(...) transform: scale(1.12)`) so edges remain
/// uniformly colored without letterbox bars bleeding into the corners.
pub fn paint_ambient_backdrop(
    painter: &egui::Painter,
    rect: Rect,
    radius: CornerRadius,
    tex: &egui::TextureHandle,
    tint: Color32,
) {
    let base = cover_uv(tex.resolution_vec2(), rect.size());
    let inset_x = base.width() * 0.06;
    let inset_y = base.height() * 0.06;
    let uv = Rect::from_min_max(
        Pos2::new(base.left() + inset_x, base.top() + inset_y),
        Pos2::new(base.right() - inset_x, base.bottom() - inset_y),
    );
    painter.add(Shape::Rect(
        egui::epaint::RectShape::filled(rect, radius, tint).with_texture(tex.id(), uv),
    ));
}

/// Paints a texture aspect-contained inside `rect` without cropping (ideal for
/// stickers, emojis, and full-image lightbox previews).
pub fn paint_contain_image(
    painter: &egui::Painter,
    rect: Rect,
    radius: CornerRadius,
    tex: &egui::TextureHandle,
    tint: Color32,
) {
    let ts = tex.resolution_vec2();
    let dst = if ts.x > 0.0 && ts.y > 0.0 && rect.width() > 0.0 && rect.height() > 0.0 {
        let scale = (rect.width() / ts.x).min(rect.height() / ts.y);
        let size = Vec2::new(ts.x * scale, ts.y * scale);
        Rect::from_center_size(rect.center(), size)
    } else {
        rect
    };
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    painter.add(Shape::Rect(
        egui::epaint::RectShape::filled(dst, radius, tint).with_texture(tex.id(), uv),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn lru_hit_refreshes_entry_and_borrowed_lookup_matches() {
        let small = ImageKey::new("image", 96, false);
        let large = ImageKey::new("image", 1280, false);
        let mut textures = HashMap::new();
        textures.insert(
            small.clone(),
            TimedEntry {
                entry: CacheEntry::Failed(Instant::now()),
                last_used: 1,
            },
        );
        textures.insert(
            large.clone(),
            TimedEntry {
                entry: CacheEntry::Failed(Instant::now()),
                last_used: 2,
            },
        );

        let lookup = ImageKeyLookup {
            url: "image",
            max_dim: 96,
            blurred: false,
        };
        let slot = textures
            .get_mut(&lookup as &dyn ImageKeyRef)
            .expect("borrowed lookup should hit");
        slot.last_used = 3;

        assert_eq!(least_recently_used_key(&textures), Some(large));
    }

    #[test]
    fn response_size_limit_is_enforced() {
        assert_eq!(read_limited(&b"1234"[..], 4), Some(b"1234".to_vec()));
        assert!(read_limited(&b"12345"[..], 4).is_none());
        assert!(read_limited(&b"12345"[..], 0).is_none());
    }

    #[test]
    fn oversized_image_dimensions_are_rejected() {
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&vec![0; 8193 * 4], 8193, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        assert!(decode_image(&bytes).is_none());
    }

    #[test]
    fn animated_gif_decodes_multiple_frames_and_delays() {
        let mut bytes = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut bytes);
            let f1 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(80, 1),
            );
            let f2 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 255, 0, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(120, 1),
            );
            enc.encode_frames([f1, f2]).unwrap();
        }

        let decoded = decode_bytes(&bytes, 240).expect("should decode gif");
        match decoded {
            DecodedImage::Animated {
                frames,
                delays_ms,
                downscaled,
            } => {
                assert_eq!(frames.len(), 2);
                assert_eq!(delays_ms, vec![80, 120]);
                assert!(!downscaled);
                assert_eq!(frames[0].pixels()[0], Color32::from_rgb(255, 0, 0));
                assert_eq!(frames[1].pixels()[0], Color32::from_rgb(0, 255, 0));
            }
            DecodedImage::Static(_) => panic!("expected animated gif"),
        }
    }

    #[test]
    fn single_frame_gif_falls_back_to_static() {
        let mut bytes = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut bytes);
            let f1 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            );
            enc.encode_frames([f1]).unwrap();
        }

        let decoded = decode_bytes(&bytes, 240).expect("should decode static gif");
        assert!(matches!(decoded, DecodedImage::Static(_)));
    }

    #[test]
    fn frame_timeline_wraps_and_reports_remaining_delay() {
        let cum = build_cumulative_ms(&[100, 150, 50]);
        assert_eq!(cum, vec![100, 250, 300]);
        assert_eq!(animation_frame_at(&cum, 300, 0), (0, 100));
        assert_eq!(animation_frame_at(&cum, 300, 99), (0, 1));
        assert_eq!(animation_frame_at(&cum, 300, 100), (1, 150));
        assert_eq!(animation_frame_at(&cum, 300, 250), (2, 50));
        assert_eq!(animation_frame_at(&cum, 300, 310), (0, 90));
    }

    #[test]
    fn frame_delay_normalization_clamps_tiny_and_huge_values() {
        assert_eq!(
            normalize_frame_delay_ms(image::Delay::from_numer_denom_ms(0, 1)),
            DEFAULT_FRAME_DELAY_MS
        );
        assert_eq!(
            normalize_frame_delay_ms(image::Delay::from_numer_denom_ms(10, 1)),
            DEFAULT_FRAME_DELAY_MS
        );
        assert_eq!(
            normalize_frame_delay_ms(image::Delay::from_numer_denom_ms(40, 1)),
            40
        );
        assert_eq!(
            normalize_frame_delay_ms(image::Delay::from_numer_denom_ms(99999, 1)),
            MAX_FRAME_DELAY_MS
        );
    }

    #[test]
    fn compact_animation_preserves_total_duration() {
        let img = Arc::new(egui::ColorImage::new([4, 4], vec![Color32::WHITE; 16]));
        let mut frames = vec![Arc::clone(&img); 10];
        let mut delays = vec![50u64; 10];
        compact_animation_frames(&mut frames, &mut delays, 5, MAX_ANIM_IMAGE_BYTES);
        assert_eq!(frames.len(), 5);
        assert_eq!(delays.iter().sum::<u64>(), 500);
    }

    #[test]
    fn streaming_animation_decode_bounds_frames_and_preserves_duration() {
        let mut bytes = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut bytes);
            let mut input_frames = Vec::with_capacity(100);
            for i in 0..100u8 {
                input_frames.push(image::Frame::from_parts(
                    image::RgbaImage::from_pixel(4, 4, image::Rgba([i, 20, 30, 255])),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(50, 1),
                ));
            }
            enc.encode_frames(input_frames).unwrap();
        }

        let decoded = decode_bytes(&bytes, 240).expect("should decode long gif");
        match decoded {
            DecodedImage::Animated {
                frames, delays_ms, ..
            } => {
                assert!(frames.len() <= MAX_ANIM_FRAMES, "frames={}", frames.len());
                assert!(frames.len() >= 20, "frames={}", frames.len());
                assert_eq!(delays_ms.iter().sum::<u64>(), 5000);
            }
            DecodedImage::Static(_) => panic!("expected animated gif"),
        }
    }

    #[test]
    fn box_blur_preserves_flat_color_and_softens_sharp_edges() {
        let mut flat = vec![0u8; 8 * 8 * 4];
        for px in flat.chunks_exact_mut(4) {
            px.copy_from_slice(&[80, 140, 200, 255]);
        }
        box_blur_rgba(&mut flat, 8, 8, 3, 3);
        for px in flat.chunks_exact(4) {
            assert_eq!(px, &[80, 140, 200, 255]);
        }

        // Left half black, right half white -> center column becomes smooth mid-gray.
        let mut split = vec![0u8; 16 * 8 * 4];
        for y in 0..8 {
            for x in 0..16 {
                let v = if x < 8 { 0 } else { 255 };
                let idx = (y * 16 + x) * 4;
                split[idx..idx + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        box_blur_rgba(&mut split, 16, 8, 3, 3);
        let left_mid = split[(4 * 16 + 7) * 4];
        let right_mid = split[(4 * 16 + 8) * 4];
        assert!(left_mid > 60 && left_mid < 160, "left_mid={left_mid}");
        assert!(right_mid > 95 && right_mid < 195, "right_mid={right_mid}");
    }

    #[test]
    fn enqueue_pending_evicts_oldest_normal_and_serves_by_priority() {
        let mut q = QueueState::new();
        let mut in_flight = HashMap::new();
        let k1 = ImageKey::new("https://example.com/1.jpg", 360, false);
        let k2 = ImageKey::new("https://example.com/2.jpg", 360, false);
        let k3 = ImageKey::new("https://example.com/3.jpg", 360, false);

        assert!(enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: k1.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            2,
        ));
        assert!(enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: k2.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            2,
        ));
        // Duplicate is ignored without evicting.
        assert!(!enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: k2.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            2,
        ));
        // Full queue drops oldest normal job (k1) from both queue and in_flight.
        assert!(enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: k3.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            2,
        ));
        assert!(!in_flight.contains_key(&k1));
        assert!(in_flight.contains_key(&k2));
        assert!(in_flight.contains_key(&k3));
        // Normal tier serves LIFO (newest first).
        assert_eq!(q.pop_next().map(|j| j.key), Some(k3));
        assert_eq!(q.pop_next().map(|j| j.key), Some(k2));
        assert!(q.pop_next().is_none());
    }

    #[test]
    fn priority_tiers_serve_immediate_then_prefetch_fifo_then_normal_lifo() {
        let mut q = QueueState::new();
        let mut in_flight = HashMap::new();
        let norm1 = ImageKey::new("https://example.com/norm1.jpg", 360, false);
        let norm2 = ImageKey::new("https://example.com/norm2.jpg", 360, false);
        let next1 = ImageKey::new("https://example.com/album_next1.jpg", 1280, false);
        let next2 = ImageKey::new("https://example.com/album_next2.jpg", 1280, false);
        let cur = ImageKey::new("https://example.com/album_cur.jpg", 1280, false);

        // Enqueue album prefetch before normal thumbnails, and current last.
        enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: next1.clone(),
                also_blurred: true,
            },
            FetchPriority::Prefetch,
            16,
        );
        enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: next2.clone(),
                also_blurred: true,
            },
            FetchPriority::Prefetch,
            16,
        );
        enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: norm1.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            16,
        );
        enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: norm2.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            16,
        );
        enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: cur.clone(),
                also_blurred: true,
            },
            FetchPriority::Immediate,
            16,
        );

        // Immediate first, then Prefetch in FIFO order (+1 before +2), then Normal LIFO.
        assert_eq!(q.pop_next().map(|j| j.key), Some(cur));
        assert_eq!(q.pop_next().map(|j| j.key), Some(next1));
        assert_eq!(q.pop_next().map(|j| j.key), Some(next2));
        assert_eq!(q.pop_next().map(|j| j.key), Some(norm2));
        assert_eq!(q.pop_next().map(|j| j.key), Some(norm1));
        assert!(q.pop_next().is_none());
    }

    #[test]
    fn promote_pending_upgrades_queued_job_and_enables_blur() {
        let mut q = QueueState::new();
        let mut in_flight = HashMap::new();
        let next1 = ImageKey::new("https://example.com/p1.jpg", 1280, false);
        let next2 = ImageKey::new("https://example.com/p2.jpg", 1280, false);

        enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: next1.clone(),
                also_blurred: false,
            },
            FetchPriority::Prefetch,
            8,
        );
        enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: next2.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            8,
        );

        let lookup = ImageKeyLookup {
            url: "https://example.com/p2.jpg",
            max_dim: 1280,
            blurred: false,
        };
        assert!(promote_pending(
            &mut q,
            &mut in_flight,
            &lookup,
            FetchPriority::Immediate,
            true,
        ));
        assert_eq!(in_flight.get(&next2), Some(&true));

        let first = q.pop_next().expect("promoted job should pop first");
        assert_eq!(first.key, next2);
        assert!(first.also_blurred);
        assert_eq!(q.pop_next().map(|j| j.key), Some(next1));
    }

    #[test]
    fn normal_overflow_never_evicts_high_priority_album_jobs() {
        let mut q = QueueState::new();
        let mut in_flight = HashMap::new();
        let cur = ImageKey::new("https://example.com/cur.jpg", 1280, false);
        let next1 = ImageKey::new("https://example.com/next1.jpg", 1280, false);
        let thumb = ImageKey::new("https://example.com/thumb.jpg", 360, false);

        assert!(enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: cur.clone(),
                also_blurred: true,
            },
            FetchPriority::Immediate,
            2,
        ));
        assert!(enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: next1.clone(),
                also_blurred: true,
            },
            FetchPriority::Prefetch,
            2,
        ));
        // Queue is already full of high-priority jobs; a Normal thumbnail must not evict them.
        assert!(!enqueue_pending(
            &mut q,
            &mut in_flight,
            FetchJob {
                key: thumb.clone(),
                also_blurred: false,
            },
            FetchPriority::Normal,
            2,
        ));
        assert!(in_flight.contains_key(&cur));
        assert!(in_flight.contains_key(&next1));
        assert!(!in_flight.contains_key(&thumb));
    }

    #[test]
    fn decode_bytes_with_blur_produces_main_and_backdrop_in_one_pass() {
        let mut bytes = Vec::new();
        let pixels = vec![120u8; 160 * 120 * 4];
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&pixels, 160, 120, image::ExtendedColorType::Rgba8)
            .unwrap();

        let (main, blurred) = decode_bytes_with_blur(&bytes, 1280, true, &mut |_, _, _| {});
        let Some(DecodedImage::Static(main_img)) = main else {
            panic!("expected static main image");
        };
        let blur_img = blurred.expect("expected derived blurred backdrop");
        assert_eq!(main_img.resolution(), [160, 120]);
        assert!(blur_img.resolution()[0] <= BLUR_DIM as usize);
        assert!(blur_img.resolution()[1] <= BLUR_DIM as usize);
    }

    #[test]
    fn progressive_animation_decode_emits_first_frame_and_early_batch() {
        let mut bytes = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut bytes);
            let mut input_frames = Vec::with_capacity(8);
            for i in 0..8u8 {
                input_frames.push(image::Frame::from_parts(
                    image::RgbaImage::from_pixel(4, 4, image::Rgba([i * 20, 40, 80, 255])),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(60, 1),
                ));
            }
            enc.encode_frames(input_frames).unwrap();
        }

        let mut progress_counts = Vec::new();
        let (decoded, _) = decode_bytes_with_blur(&bytes, 240, false, &mut |frames, _, _| {
            progress_counts.push(frames.len());
        });
        assert!(
            matches!(decoded, Some(DecodedImage::Animated { ref frames, .. }) if frames.len() == 8),
            "expected 8 decoded frames"
        );
        assert_eq!(progress_counts.first().copied(), Some(1));
        assert!(
            progress_counts.contains(&ANIM_FIRST_PLAY_FRAMES),
            "progress_counts={progress_counts:?}"
        );
    }
}
