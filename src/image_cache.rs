//! Asynchronous image fetcher & bounded GPU texture cache for Douyin covers
//! and avatars (JPEG / WebP / PNG).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Shape, Vec2};

use crate::douyin::UA;

const WORKER_COUNT: usize = 4;
const MAX_TEXTURES: usize = 384;

struct LoadedImage {
    url: String,
    image: Option<egui::ColorImage>,
}

struct QueueState {
    pending: VecDeque<(String, u32)>,
    shutdown: bool,
}

pub struct ImageCache {
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    rx: Receiver<LoadedImage>,
    textures: HashMap<String, Option<egui::TextureHandle>>,
    in_flight: HashSet<String>,
    order: VecDeque<String>,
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
        let (tx, rx) = channel::<LoadedImage>();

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
        }
    }

    /// Uploads any newly decoded images into GPU textures (non-blocking).
    pub fn pump(&mut self, ctx: &egui::Context) {
        // Upload up to 12 images per frame so emojis & stickers pop in smoothly.
        for _ in 0..12 {
            let Ok(done) = self.rx.try_recv() else {
                break;
            };
            self.in_flight.remove(&done.url);
            let handle = done.image.map(|img| {
                ctx.load_texture(format!("img:{}", done.url), img, egui::TextureOptions::LINEAR)
            });
            self.textures.insert(done.url.clone(), handle);
            self.order.push_back(done.url);

            while self.order.len() > MAX_TEXTURES {
                if let Some(old) = self.order.pop_front() {
                    self.textures.remove(&old);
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
        if let Some(entry) = self.textures.get(url) {
            return entry.as_ref();
        }
        if self.in_flight.insert(url.to_owned()) {
            let (lock, cv) = &*self.queue;
            if let Ok(mut q) = lock.lock() {
                q.pending.push_back((url.to_owned(), max_dim));
                cv.notify_one();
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

fn worker_loop(
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    tx: Sender<LoadedImage>,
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
        if tx.send(LoadedImage { url, image }).is_err() {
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
    let bytes = resp.bytes().ok()?;
    let dyn_img = image::load_from_memory(&bytes).ok()?;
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
