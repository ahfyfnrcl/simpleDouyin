//! Asynchronous image fetcher & bounded GPU texture cache for Douyin covers
//! and avatars (JPEG / WebP / PNG).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Cursor, Read};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Shape, Vec2};

use crate::douyin::UA;

const WORKER_COUNT: usize = 4;
const MAX_TEXTURES: usize = 384;
const MAX_PENDING: usize = 96;
const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DECODE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TEXTURE_BYTES: usize = 96 * 1024 * 1024;
const MAX_DIM: u32 = 1280;

type ImageKey = (String, u32);

struct LoadedImage {
    key: ImageKey,
    image: Option<egui::ColorImage>,
}

struct QueueState {
    pending: VecDeque<(String, u32)>,
    shutdown: bool,
}

pub struct ImageCache {
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    rx: Receiver<LoadedImage>,
    textures: HashMap<ImageKey, Option<egui::TextureHandle>>,
    in_flight: HashSet<ImageKey>,
    order: VecDeque<ImageKey>,
    texture_bytes: usize,
}

impl ImageCache {
    pub fn spawn(ctx: egui::Context) -> Self {
        let queue = Arc::new((
            Mutex::new(QueueState {
                pending: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx) = sync_channel::<LoadedImage>(8);

        for _ in 0..WORKER_COUNT {
            let q = Arc::clone(&queue);
            let tx = tx.clone();
            let ctx = ctx.clone();
            thread::spawn(move || worker_loop(q, tx, ctx));
        }

        Self {
            queue,
            rx,
            textures: HashMap::new(),
            in_flight: HashSet::new(),
            order: VecDeque::new(),
            texture_bytes: 0,
        }
    }

    /// Uploads any newly decoded images into GPU textures (non-blocking).
    pub fn pump(&mut self, ctx: &egui::Context) {
        // Upload up to 12 images per frame so emojis & stickers pop in smoothly.
        for _ in 0..12 {
            let Ok(done) = self.rx.try_recv() else {
                break;
            };
            self.in_flight.remove(&done.key);
            let handle = done.image.map(|img| {
                let [w, h] = img.resolution();
                self.texture_bytes += w * h * 4;
                ctx.load_texture(format!("img:{:?}", done.key), img, egui::TextureOptions::LINEAR)
            });
            self.textures.insert(done.key.clone(), handle);
            touch_lru(&mut self.order, &done.key);

            while self.order.len() > MAX_TEXTURES || self.texture_bytes > MAX_TEXTURE_BYTES {
                if let Some(old) = self.order.pop_front() {
                    if let Some(Some(tex)) = self.textures.remove(&old) {
                        let [w, h] = tex.resolution();
                        self.texture_bytes -= w * h * 4;
                    }
                }
            }
        }
    }

    /// Returns a cached texture if already decoded, or schedules a background
    /// fetch (`max_dim` caps the decoded thumbnail side length to keep RAM low).
    pub fn get(&mut self, url: &str, max_dim: u32) -> Option<&egui::TextureHandle> {
        if url.is_empty() {
            return None;
        }
        let key = (url.to_owned(), max_dim.clamp(1, MAX_DIM));
        if self.textures.contains_key(&key) {
            touch_lru(&mut self.order, &key);
            return self.textures.get(&key).and_then(Option::as_ref);
        }
        if !self.in_flight.contains(&key) && self.in_flight.len() < MAX_PENDING {
            let (lock, cv) = &*self.queue;
            if let Ok(mut q) = lock.lock() {
                if !q.shutdown {
                    q.pending.push_back(key.clone());
                    self.in_flight.insert(key);
                    cv.notify_one();
                }
            }
        }
        None
    }
}

impl Drop for ImageCache {
    fn drop(&mut self) {
        let (lock, cv) = &*self.queue;
        if let Ok(mut q) = lock.lock() {
            q.shutdown = true;
            q.pending.clear();
            cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn lru_hit_moves_key_to_back_without_duplicates() {
        let small = ("image".to_owned(), 96);
        let large = ("image".to_owned(), 1280);
        let mut order = VecDeque::new();
        touch_lru(&mut order, &small);
        touch_lru(&mut order, &large);
        touch_lru(&mut order, &small);
        assert_eq!(order.into_iter().collect::<Vec<_>>(), vec![large, small]);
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
}

fn touch_lru(order: &mut VecDeque<ImageKey>, key: &ImageKey) {
    if let Some(index) = order.iter().position(|entry| entry == key) {
        order.remove(index);
    }
    order.push_back(key.clone());
}

fn worker_loop(
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    tx: SyncSender<LoadedImage>,
    ctx: egui::Context,
) {
    let http = match reqwest::blocking::Client::builder()
        .user_agent(UA)
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(12))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("image_cache http init: {e}");
            return;
        }
    };

    let (lock, cv) = &*queue;
    loop {
        let (url, max_dim) = {
            let mut q = match lock.lock() {
                Ok(q) => q,
                Err(_) => return,
            };
            while q.pending.is_empty() && !q.shutdown {
                q = match cv.wait(q) {
                    Ok(q) => q,
                    Err(_) => return,
                };
            }
            if q.shutdown {
                return;
            }
            let Some(job) = q.pending.pop_front() else {
                continue;
            };
            job
        };

        let image = fetch_and_decode(&http, &url, max_dim);
        if tx.send(LoadedImage { key: (url, max_dim), image }).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

fn fetch_and_decode(
    http: &reqwest::blocking::Client,
    url: &str,
    max_dim: u32,
) -> Option<egui::ColorImage> {
    let resp = http
        .get(url)
        .header("Referer", "https://www.douyin.com/")
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = read_limited(resp, MAX_RESPONSE_BYTES)?;
    let dyn_img = decode_image(&bytes)?;
    let (w, h) = (dyn_img.width(), dyn_img.height());
    let resized = if w > max_dim || h > max_dim {
        dyn_img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
    } else {
        dyn_img
    };
    let rgba = resized.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

fn read_limited(reader: impl Read, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn decode_image(bytes: &[u8]) -> Option<image::DynamicImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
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
