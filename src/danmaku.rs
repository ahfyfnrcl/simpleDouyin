//! Bullet-comment (danmaku) window scheduler, anti-overlap lane layout,
//! frame-paced renderer, and persisted playback settings.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, FontId, Pos2, Rect, Vec2};
use serde::{Deserialize, Serialize};

use crate::douyin::DanmakuItem;

pub const WINDOW_MS: u64 = 32_000;
const BASE_FLIGHT_SECS: f32 = 8.5;
const LANE_GAP_X: f32 = 34.0;
const DEDUP_WINDOW_MS: u64 = 6_000;
/// Shared GPU texture cache bucket for Douyin inline emojis (matches comment rich text).
const EMOJI_TEX_DIM: u32 = 96;
/// Pre-fetch upcoming danmaku emoji textures this many seconds before entering the stage.
const EMOJI_PREFETCH_SECS: f64 = 2.0;
/// Default danmaku refresh cap: 48fps (exact 144/3 divisor on 144Hz panels, smooth and light).
pub const DEFAULT_DANMAKU_FPS: u32 = 48;

#[derive(Debug, PartialEq, Eq)]
pub enum RichToken<'a> {
    Text(&'a str),
    Emoji { name: &'a str, url: &'a str },
}

/// Splits text containing Douyin bracketed emoji codes like `[流泪]` into text and emoji runs.
pub fn split_emoji_tokens<'a>(
    text: &'a str,
    emojis: &'a HashMap<String, String>,
) -> Vec<RichToken<'a>> {
    if emojis.is_empty() || !text.contains('[') {
        return vec![RichToken::Text(text)];
    }
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut seg_start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'[' {
            let mut end = None;
            let mut char_count = 0usize;
            for (off, ch) in text[i + 1..].char_indices() {
                if ch == ']' {
                    if (1..=10).contains(&char_count) {
                        end = Some(i + 1 + off);
                    }
                    break;
                }
                if ch == '[' || ch == '\n' || ch == '\r' || char_count >= 10 {
                    break;
                }
                char_count += 1;
            }
            if let Some(close_idx) = end {
                let candidate = &text[i..=close_idx];
                if let Some(url) = emojis.get(candidate) {
                    if i > seg_start {
                        out.push(RichToken::Text(&text[seg_start..i]));
                    }
                    out.push(RichToken::Emoji {
                        name: candidate,
                        url: url.as_str(),
                    });
                    i = close_idx + 1;
                    seg_start = i;
                    continue;
                }
            }
        }
        let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += ch_len;
    }

    if seg_start < text.len() {
        out.push(RichToken::Text(&text[seg_start..]));
    }
    out
}

fn danmaku_emoji_size(font_size: f32) -> f32 {
    (font_size * 1.18).round().clamp(16.0, 34.0)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DanmakuSettings {
    pub enabled: bool,
    pub opacity: f32,
    pub font_size: f32,
    pub speed: f32,
    pub area_ratio: f32,
    pub dedup: bool,
    /// Target danmaku repaint cap in Hz (`0` = native monitor refresh rate).
    pub fps: u32,
}

impl Default for DanmakuSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            opacity: 0.86,
            font_size: 19.0,
            speed: 1.0,
            area_ratio: 0.50,
            dedup: true,
            fps: DEFAULT_DANMAKU_FPS,
        }
    }
}

impl DanmakuSettings {
    pub fn clamp(&mut self) {
        self.opacity = self.opacity.clamp(0.25, 1.0);
        self.font_size = self.font_size.clamp(14.0, 28.0);
        self.speed = self.speed.clamp(0.6, 1.8);
        self.area_ratio = self.area_ratio.clamp(0.25, 1.0);
        if self.fps != 0 {
            self.fps = self.fps.clamp(24, 144);
        }
    }

    pub fn flight_secs(&self) -> f32 {
        (BASE_FLIGHT_SECS / self.speed.clamp(0.6, 1.8)).clamp(4.0, 15.0)
    }

    /// Delay passed to `ctx.request_repaint_after`. Always non-zero so egui
    /// schedules a single pass instead of setting `outstanding = 1`.
    pub fn frame_interval(&self) -> Duration {
        match self.fps {
            0 => Duration::from_nanos(1),
            fps => {
                let hz = fps.clamp(24, 144) as u64;
                Duration::from_micros((1_000_000 / hz).max(1))
            }
        }
    }
}

pub const MAX_JUMP_HISTORY: usize = 30;
pub const DEFAULT_VOLUME: f64 = 70.0;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JumpHistoryKind {
    Author,
    Video,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpHistoryEntry {
    pub kind: JumpHistoryKind,
    /// Author `sec_uid` for `Author`, or aweme `video_id` for `Video`.
    pub target_id: String,
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub image_url: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedTab {
    #[default]
    Feed,
    Following,
    Liked,
    Collected,
    History,
    Local,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSessionSettings {
    /// Last opened directory or file path in local playback mode.
    pub source_path: String,
    /// Exact file path last playing in local mode (restores selection index on relaunch).
    pub last_file_path: String,
    /// Last sort mode: `"name"` | `"modified"` | `"size"`.
    pub sort_mode: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub danmaku: DanmakuSettings,
    pub quality_pref: String,
    pub volume: f64,
    pub muted: bool,
    pub auto_next: bool,
    #[serde(default)]
    pub jump_history: Vec<JumpHistoryEntry>,
    #[serde(default)]
    pub last_tab: SavedTab,
    #[serde(default)]
    pub local_session: LocalSessionSettings,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            danmaku: DanmakuSettings::default(),
            quality_pref: "智能".to_owned(),
            volume: DEFAULT_VOLUME,
            muted: false,
            auto_next: false,
            jump_history: Vec::new(),
            last_tab: SavedTab::Feed,
            local_session: LocalSessionSettings::default(),
        }
    }
}

impl AppSettings {
    pub fn clamp(&mut self) {
        self.danmaku.clamp();
        if !matches!(self.quality_pref.as_str(), "智能" | "4K" | "2K" | "1080P" | "720P" | "540P") {
            self.quality_pref = "智能".to_owned();
        }
        if !self.volume.is_finite() {
            self.volume = DEFAULT_VOLUME;
        }
        self.volume = self.volume.clamp(0.0, 100.0);
        self.jump_history.retain(|e| !e.target_id.trim().is_empty());
        if self.jump_history.len() > MAX_JUMP_HISTORY {
            self.jump_history.truncate(MAX_JUMP_HISTORY);
        }
        if !matches!(self.local_session.sort_mode.as_str(), "" | "name" | "modified" | "size") {
            self.local_session.sort_mode.clear();
        }
    }

    pub fn record_jump_history(&mut self, entry: JumpHistoryEntry) -> bool {
        if entry.target_id.trim().is_empty() {
            return false;
        }
        self.jump_history
            .retain(|e| !(e.kind == entry.kind && e.target_id == entry.target_id));
        self.jump_history.insert(0, entry);
        if self.jump_history.len() > MAX_JUMP_HISTORY {
            self.jump_history.truncate(MAX_JUMP_HISTORY);
        }
        true
    }

    pub fn remove_jump_history(&mut self, kind: &JumpHistoryKind, target_id: &str) -> bool {
        let before = self.jump_history.len();
        self.jump_history
            .retain(|e| !(e.kind == *kind && e.target_id == target_id));
        self.jump_history.len() != before
    }

    pub fn clear_jump_history(&mut self) -> bool {
        if self.jump_history.is_empty() {
            return false;
        }
        self.jump_history.clear();
        true
    }
}

/// Retains only the animation time, never text meshes/UVs into egui's font atlas.
#[derive(Default)]
struct MotionFrame {
    pos: f64,
    next_at: Option<Instant>,
}

impl MotionFrame {
    fn sample(&mut self, now: Instant, pos: f64, interval: Duration, force: bool) -> f64 {
        if force || self.next_at.is_none_or(|next| now >= next) {
            self.pos = pos;
            // Extra video/input repaints must neither advance motion nor postpone
            // this deadline. Late ticks start a new interval; never catch up in bursts.
            self.next_at = Some(now + interval);
        }
        self.pos
    }

    fn remaining(&self, now: Instant) -> Duration {
        self.next_at.map(|next| next.saturating_duration_since(now))
            .unwrap_or_default().max(Duration::from_nanos(1))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum DanmakuRun {
    Text { x: f32, text: String },
    Emoji { x: f32, url: String },
}

#[derive(Clone, Debug)]
struct PlacedDanmaku {
    start_sec: f64,
    flight_sec: f64,
    lane: usize,
    runs: Vec<DanmakuRun>,
    text_w: f32,
    badge_text: Option<String>,
    badge_w: f32,
    total_w: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LayoutKey {
    stage_w_q: i32,
    stage_h_q: i32,
    ppp_q: i32,
    font_q: i32,
    speed_q: i32,
    area_q: i32,
    dedup: bool,
    raw_len: usize,
    raw_rev: u64,
    emoji_count: usize,
}

pub struct DanmakuOverlay {
    aweme_id: String,
    duration_ms: u64,
    requested_windows: HashSet<u64>,
    loaded_windows: HashSet<u64>,
    raw: Vec<DanmakuItem>,
    raw_rev: u64,
    placed: Vec<PlacedDanmaku>,
    layout_key: Option<LayoutKey>,
    // Smooth interpolation clock between mpv's 80ms status polls.
    clock_base_pos: f64,
    clock_base_at: Instant,
    clock_last_mpv: f64,
    motion_frame: MotionFrame,
    last_motion_state: Option<(bool, f64, u32)>,
}

impl Default for DanmakuOverlay {
    fn default() -> Self {
        Self {
            aweme_id: String::new(),
            duration_ms: 0,
            requested_windows: HashSet::new(),
            loaded_windows: HashSet::new(),
            raw: Vec::new(),
            raw_rev: 0,
            placed: Vec::new(),
            layout_key: None,
            clock_base_pos: 0.0,
            clock_base_at: Instant::now(),
            clock_last_mpv: -1.0,
            motion_frame: MotionFrame::default(),
            last_motion_state: None,
        }
    }
}

impl DanmakuOverlay {
    pub fn reset_for_video(&mut self, aweme_id: &str, duration_ms: u64) {
        if self.aweme_id == aweme_id && !aweme_id.is_empty() {
            if duration_ms > 0 {
                self.duration_ms = duration_ms;
            }
            return;
        }
        self.aweme_id = aweme_id.to_owned();
        self.duration_ms = duration_ms;
        self.requested_windows.clear();
        self.loaded_windows.clear();
        self.raw.clear();
        self.raw_rev = self.raw_rev.wrapping_add(1);
        self.placed.clear();
        self.layout_key = None;
        self.clock_base_pos = 0.0;
        self.clock_base_at = Instant::now();
        self.clock_last_mpv = -1.0;
        self.motion_frame = MotionFrame::default();
        self.last_motion_state = None;
    }

    pub fn clear(&mut self) {
        self.aweme_id.clear();
        self.duration_ms = 0;
        self.requested_windows.clear();
        self.loaded_windows.clear();
        self.raw.clear();
        self.placed.clear();
        self.layout_key = None;
        self.motion_frame = MotionFrame::default();
        self.last_motion_state = None;
    }

    pub fn loaded_count(&self) -> usize {
        self.raw.len()
    }

    /// Returns any `(start_ms, end_ms)` windows that should be fetched now.
    pub fn next_windows_to_fetch(
        &mut self,
        pos_sec: f64,
        dur_sec: f64,
        enabled: bool,
    ) -> Vec<(u64, u64)> {
        if !enabled || self.aweme_id.is_empty() {
            return Vec::new();
        }
        let dur_ms = if dur_sec > 0.5 {
            (dur_sec * 1000.0).round() as u64
        } else {
            self.duration_ms
        };
        if dur_ms > 0 {
            self.duration_ms = dur_ms;
        }

        let pos_ms = (pos_sec.max(0.0) * 1000.0) as u64;
        let cur_win = (pos_ms / WINDOW_MS) * WINDOW_MS;
        let mut to_fetch = Vec::new();

        let mut enqueue = |start: u64| {
            if dur_ms > 0 && start >= dur_ms + WINDOW_MS {
                return;
            }
            if !self.requested_windows.contains(&start) {
                self.requested_windows.insert(start);
                to_fetch.push((start, start + WINDOW_MS));
            }
        };

        enqueue(cur_win);
        // Pre-fetch the next 32s window once we are past halfway through the current window
        // (or right after the first window is queued if the video is longer than 32s).
        let into_win = pos_ms.saturating_sub(cur_win);
        if into_win >= WINDOW_MS / 2 && (dur_ms == 0 || cur_win + WINDOW_MS < dur_ms) {
            enqueue(cur_win + WINDOW_MS);
        }
        to_fetch
    }

    pub fn ingest_window(&mut self, aweme_id: &str, start_ms: u64, items: Vec<DanmakuItem>) {
        if self.aweme_id != aweme_id {
            return;
        }
        self.loaded_windows.insert(start_ms);
        if items.is_empty() {
            return;
        }
        // Replace any existing items inside this window range to stay idempotent.
        let end_ms = start_ms + WINDOW_MS;
        self.raw.retain(|d| d.offset_ms < start_ms || d.offset_ms >= end_ms);
        self.raw.extend(items);
        self.raw.sort_by_key(|d| d.offset_ms);
        self.raw_rev = self.raw_rev.wrapping_add(1);
        self.layout_key = None;
    }

    pub fn mark_window_failed(&mut self, aweme_id: &str, start_ms: u64) {
        if self.aweme_id != aweme_id {
            return;
        }
        // Keep in requested_windows to avoid hot-loop retries on transient errors;
        // switching videos resets requested_windows automatically.
        let _ = start_ms;
    }

    fn smooth_pos(&mut self, mpv_pos: f64, paused: bool, speed: f64) -> f64 {
        let now = Instant::now();
        let spd = speed.clamp(0.25, 4.0);
        if paused || mpv_pos <= 0.001 {
            self.clock_base_pos = mpv_pos.max(0.0);
            self.clock_base_at = now;
            self.clock_last_mpv = mpv_pos;
            return self.clock_base_pos;
        }
        let est = self.clock_base_pos + self.clock_base_at.elapsed().as_secs_f64() * spd;
        let mpv_moved = (mpv_pos - self.clock_last_mpv).abs() > 1e-4;
        if mpv_moved {
            self.clock_last_mpv = mpv_pos;
            // Snap immediately on seek/loop/large drift; gently blend small jitter.
            if (est - mpv_pos).abs() > 0.28 || mpv_pos + 0.15 < est {
                self.clock_base_pos = mpv_pos;
            } else {
                self.clock_base_pos = est * 0.65 + mpv_pos * 0.35;
            }
            self.clock_base_at = now;
            self.clock_base_pos
        } else {
            // Cap forward extrapolation in case mpv is buffering.
            est.min(mpv_pos + 0.35)
        }
    }

    /// Lays out and paints all active scrolling bullet comments inside `stage_rect`.
    /// Returns `true` if any danmaku is currently flying (so caller can keep repainting).
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        stage_rect: Rect,
        mpv_pos: f64,
        paused: bool,
        playback_speed: f64,
        settings: &DanmakuSettings,
        emojis: &HashMap<String, String>,
        mut images: Option<&mut crate::image_cache::ImageCache>,
    ) -> bool {
        if !settings.enabled || self.raw.is_empty() || stage_rect.width() < 120.0 || stage_rect.height() < 80.0 {
            self.last_motion_state = None;
            return false;
        }

        let now = Instant::now();
        let discontinuity = mpv_pos + 0.001 < self.clock_last_mpv
            || (mpv_pos - self.clock_last_mpv).abs() > 0.6;
        let smooth_pos = self.smooth_pos(mpv_pos, paused, playback_speed);
        let key = LayoutKey {
            stage_w_q: (stage_rect.width() / 16.0).round() as i32,
            stage_h_q: (stage_rect.height() / 16.0).round() as i32,
            ppp_q: (ctx.pixels_per_point() * 100.0).round() as i32,
            font_q: (settings.font_size * 2.0).round() as i32,
            speed_q: (settings.speed * 20.0).round() as i32,
            area_q: (settings.area_ratio * 20.0).round() as i32,
            dedup: settings.dedup,
            raw_len: self.raw.len(),
            raw_rev: self.raw_rev,
            emoji_count: emojis.len(),
        };

        let lane_h = (settings.font_size * 1.48).round().max(22.0);
        let layout_changed = self.layout_key != Some(key);
        if layout_changed {
            self.rebuild_layout(painter, stage_rect, lane_h, settings, emojis);
            self.layout_key = Some(key);
        }
        let motion_state = (paused, playback_speed, settings.fps);
        let force = layout_changed || discontinuity || self.last_motion_state != Some(motion_state);
        self.last_motion_state = Some(motion_state);
        let pos = self.motion_frame.sample(now, smooth_pos, settings.frame_interval(), force);

        let font = FontId::proportional(settings.font_size);
        let badge_font = FontId::proportional((settings.font_size * 0.68).clamp(10.0, 16.0));
        let emoji_size = danmaku_emoji_size(settings.font_size);
        let clip = painter.with_clip_rect(stage_rect);
        let text_row_h = clip
            .layout_no_wrap("国".to_owned(), font.clone(), Color32::WHITE)
            .size()
            .y
            .max(settings.font_size);
        let top_pad = 12.0;
        let alpha_fg = (settings.opacity.clamp(0.25, 1.0) * 255.0).round() as u8;
        let alpha_shadow = (settings.opacity.clamp(0.25, 1.0) * 190.0).round() as u8;
        let fg = Color32::from_rgba_unmultiplied(255, 255, 255, alpha_fg);
        let shadow = Color32::from_rgba_unmultiplied(0, 0, 0, alpha_shadow);
        let emoji_tint = Color32::from_rgba_unmultiplied(255, 255, 255, alpha_fg);
        let emoji_placeholder = Color32::from_rgba_unmultiplied(255, 255, 255, (alpha_fg / 6).max(16));
        let badge_bg = Color32::from_rgba_unmultiplied(18, 22, 28, (alpha_fg as f32 * 0.72) as u8);
        let badge_fg = Color32::from_rgba_unmultiplied(105, 232, 245, alpha_fg);

        let mut any_visible = false;
        let stage_w = stage_rect.width() as f64;

        // `self.placed` is ordered by `start_sec` with uniform `flight_sec`, so expired items form a prefix.
        let first_live = self
            .placed
            .partition_point(|dm| pos - dm.start_sec > dm.flight_sec);
        for dm in &self.placed[first_live..] {
            let elapsed = pos - dm.start_sec;
            if elapsed < -EMOJI_PREFETCH_SECS {
                // `self.placed` is ordered by `start_sec`; remaining items are further in the future.
                break;
            }
            if elapsed < 0.0 {
                // Pre-fetch upcoming emoji textures off-screen so they appear ready on entry.
                if let Some(img_cache) = images.as_deref_mut() {
                    for run in &dm.runs {
                        if let DanmakuRun::Emoji { url, .. } = run {
                            let _ = img_cache.get_with_animate(url, EMOJI_TEX_DIM, false);
                        }
                    }
                }
                continue;
            }
            if elapsed > dm.flight_sec {
                continue;
            }
            any_visible = true;
            let progress = (elapsed / dm.flight_sec) as f32;
            let travel = stage_w as f32 + dm.total_w;
            let x = stage_rect.right() - progress * travel;
            let y = stage_rect.top() + top_pad + (dm.lane as f32) * lane_h;
            if y + lane_h > stage_rect.bottom() - 42.0 {
                continue;
            }

            // egui owns the galley cache and invalidates it when the atlas resets.
            // Reacquire visible text every UI pass, even when motion is frame-capped.
            for run in &dm.runs {
                match run {
                    DanmakuRun::Text { x: rx, text } => {
                        let galley = clip.layout_no_wrap(text.clone(), font.clone(), Color32::WHITE);
                        clip.galley_with_override_text_color(
                            Pos2::new(x + *rx + 1.2, y + 1.4),
                            Arc::clone(&galley),
                            shadow,
                        );
                        clip.galley_with_override_text_color(Pos2::new(x + *rx, y), galley, fg);
                    }
                    DanmakuRun::Emoji { x: rx, url } => {
                        let er = Rect::from_center_size(
                            Pos2::new(x + *rx + emoji_size * 0.5 + 1.0, y + text_row_h * 0.5),
                            Vec2::splat(emoji_size),
                        );
                        if let Some(tex) = images
                            .as_deref_mut()
                            .and_then(|c| c.get(url, EMOJI_TEX_DIM))
                        {
                            crate::image_cache::paint_contain_image(
                                &clip,
                                er,
                                CornerRadius::ZERO,
                                tex,
                                emoji_tint,
                            );
                        } else {
                            clip.circle_filled(er.center(), emoji_size * 0.30, emoji_placeholder);
                        }
                    }
                }
            }

            if let Some(badge_text) = &dm.badge_text {
                if dm.badge_w > 0.0 {
                    let bx = x + dm.text_w + 5.0;
                    let bh = (settings.font_size * 0.92).max(15.0);
                    let by = y + (text_row_h - bh) * 0.5;
                    let brect = Rect::from_min_size(Pos2::new(bx, by), Vec2::new(dm.badge_w, bh));
                    clip.rect_filled(brect, CornerRadius::same((bh * 0.5) as u8), badge_bg);
                    let galley = clip.layout_no_wrap(badge_text.clone(), badge_font.clone(), Color32::WHITE);
                    let text_pos = brect.center() - galley.size() * 0.5;
                    clip.galley_with_override_text_color(text_pos, galley, badge_fg);
                }
            }
        }

        if any_visible && !paused {
            ctx.request_repaint_after(self.motion_frame.remaining(Instant::now()));
        }
        any_visible
    }

    fn rebuild_layout(
        &mut self,
        painter: &egui::Painter,
        stage_rect: Rect,
        lane_h: f32,
        settings: &DanmakuSettings,
        emojis: &HashMap<String, String>,
    ) {
        self.placed.clear();
        let usable_h = ((stage_rect.height() - 56.0) * settings.area_ratio.clamp(0.25, 1.0)).max(lane_h);
        let max_lanes = ((usable_h / lane_h).floor() as usize).clamp(1, 24);
        let stage_w = stage_rect.width().max(200.0);
        let flight = settings.flight_secs() as f64;
        let font = FontId::proportional(settings.font_size);
        let badge_font = FontId::proportional((settings.font_size * 0.68).clamp(10.0, 16.0));
        let emoji_advance = danmaku_emoji_size(settings.font_size) + 2.0;

        // Optional deduplication within DEDUP_WINDOW_MS.
        let mut merged: Vec<(u64, String, u32)> = Vec::with_capacity(self.raw.len());
        let mut recent: HashMap<&str, usize> = HashMap::new();
        for item in &self.raw {
            if settings.dedup {
                if let Some(&idx) = recent.get(item.text.as_str()) {
                    if item.offset_ms.saturating_sub(merged[idx].0) <= DEDUP_WINDOW_MS {
                        merged[idx].2 = merged[idx].2.saturating_add(1);
                        continue;
                    }
                }
                let idx = merged.len();
                recent.insert(item.text.as_str(), idx);
                merged.push((item.offset_ms, item.text.clone(), 1));
            } else {
                merged.push((item.offset_ms, item.text.clone(), 1));
            }
        }

        #[derive(Clone, Copy)]
        struct LaneTail {
            start_sec: f64,
            total_w: f32,
            speed_px: f64,
        }
        let mut lanes: Vec<Option<LaneTail>> = vec![None; max_lanes];

        for (offset_ms, text, count) in merged {
            let start_sec = offset_ms as f64 / 1000.0;
            let tokens = split_emoji_tokens(&text, emojis);
            let mut runs = Vec::with_capacity(tokens.len());
            let mut cur_x = 0.0f32;
            for tok in tokens {
                match tok {
                    RichToken::Text(seg) if !seg.is_empty() => {
                        let seg_owned = seg.to_owned();
                        let w = painter
                            .layout_no_wrap(seg_owned.clone(), font.clone(), Color32::WHITE)
                            .size()
                            .x;
                        runs.push(DanmakuRun::Text {
                            x: cur_x,
                            text: seg_owned,
                        });
                        cur_x += w;
                    }
                    RichToken::Text(_) => {}
                    RichToken::Emoji { url, .. } => {
                        runs.push(DanmakuRun::Emoji {
                            x: cur_x,
                            url: url.to_owned(),
                        });
                        cur_x += emoji_advance;
                    }
                }
            }
            let text_w = cur_x;
            let badge_text = (count > 1).then(|| format!("×{count}"));
            let badge_w = badge_text.as_ref().map(|text| {
                painter.layout_no_wrap(text.clone(), badge_font.clone(), Color32::WHITE).size().x + 10.0
            }).unwrap_or(0.0);
            let total_w = text_w + if badge_w > 0.0 { 5.0 + badge_w } else { 0.0 };
            let speed_px = (stage_w as f64 + total_w as f64) / flight;

            let mut chosen = None;
            for (li, tail_slot) in lanes.iter().enumerate() {
                let fits = match tail_slot {
                    None => true,
                    Some(prev) => {
                        let dt = start_sec - prev.start_sec;
                        if dt <= 0.0 {
                            false
                        } else {
                            // 1. Previous comment's tail must already be inside the right edge + gap.
                            let tail_cleared = prev.speed_px * dt >= (prev.total_w + LANE_GAP_X) as f64;
                            // 2. When previous exits left edge, this comment's head must not overtake it.
                            let prev_end = prev.start_sec + flight;
                            let remain = (prev_end - start_sec).max(0.0);
                            let no_catchup = speed_px * remain <= (stage_w - LANE_GAP_X).max(0.0) as f64;
                            tail_cleared && no_catchup
                        }
                    }
                };
                if fits {
                    chosen = Some(li);
                    break;
                }
            }

            if let Some(lane) = chosen {
                lanes[lane] = Some(LaneTail {
                    start_sec,
                    total_w,
                    speed_px,
                });
                self.placed.push(PlacedDanmaku {
                    start_sec,
                    flight_sec: flight,
                    lane,
                    runs,
                    text_w,
                    badge_text,
                    badge_w,
                    total_w,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_scheduler_fetches_current_and_prefetch() {
        let mut dm = DanmakuOverlay::default();
        dm.reset_for_video("v1", 90_000);
        let w1 = dm.next_windows_to_fetch(1.0, 90.0, true);
        assert_eq!(w1, vec![(0, 32_000)]);
        // Still early in window 0 -> no duplicate fetch
        assert!(dm.next_windows_to_fetch(5.0, 90.0, true).is_empty());
        // Past halfway of window 0 -> prefetches window 1
        let w2 = dm.next_windows_to_fetch(18.0, 90.0, true);
        assert_eq!(w2, vec![(32_000, 64_000)]);
        // Disabled -> fetches nothing
        assert!(dm.next_windows_to_fetch(50.0, 90.0, false).is_empty());
    }

    #[test]
    fn motion_is_capped_even_when_video_repaints_faster() {
        let start = Instant::now();
        let interval = Duration::from_secs_f64(1.0 / 30.0);
        let mut frame = MotionFrame::default();
        assert_eq!(frame.sample(start, 1.0, interval, false), 1.0);
        let early = start + Duration::from_millis(17);
        assert_eq!(frame.sample(early, 1.017, interval, false), 1.0);
        assert_eq!(frame.remaining(early), interval - Duration::from_millis(17));
        let due = start + interval;
        assert_eq!(frame.sample(due, 1.034, interval, false), 1.034);
        assert_eq!(frame.sample(due + Duration::from_millis(1), 1.035, interval, false), 1.034);
        // A seek, pause, FPS change, or layout change bypasses the cap immediately.
        assert_eq!(frame.sample(due + Duration::from_millis(2), 10.0, interval, true), 10.0);
        let late = due + Duration::from_secs(2);
        assert_eq!(frame.sample(late, 12.0, interval, false), 12.0);
        assert_eq!(frame.remaining(late), interval);
    }

    #[test]
    fn native_motion_updates_each_pass() {
        let mut frame = MotionFrame::default();
        let now = Instant::now();
        let interval = Duration::from_nanos(1);
        frame.sample(now, 1.0, interval, false);
        assert_eq!(frame.sample(now + interval, 1.001, interval, false), 1.001);
    }

    #[test]
    fn old_settings_and_invalid_quality_keep_safe_defaults() {
        let mut old: AppSettings = serde_json::from_str(r#"{"loudness_norm":false,"danmaku":{"opacity":0.5}}"#).unwrap();
        old.clamp();
        assert_eq!(old.quality_pref, "智能");
        assert_eq!(old.danmaku.opacity, 0.5);
        assert_eq!(old.danmaku.fps, DEFAULT_DANMAKU_FPS);
        for pref in ["智能", "4K", "2K", "1080P", "720P", "540P", "invalid", ""] {
            old.quality_pref = pref.to_owned();
            old.clamp();
            assert_eq!(old.quality_pref, if matches!(pref, "invalid" | "") { "智能" } else { pref });
        }
    }

    #[test]
    fn paint_reacquires_text_after_font_atlas_replacement() {
        let ctx = egui::Context::default();
        let mut overlay = DanmakuOverlay::default();
        overlay.reset_for_video("test", 32_000);
        overlay.ingest_window("test", 0, vec![
            DanmakuItem { offset_ms: 0, text: "test text".into() },
            DanmakuItem { offset_ms: 1, text: "test text".into() },
        ]);
        let settings = DanmakuSettings::default();
        let emojis = HashMap::new();
        let stage = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let paint = |overlay: &mut DanmakuOverlay| {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                assert!(overlay.paint(
                    &ctx,
                    ui.painter(),
                    stage,
                    1.0,
                    true,
                    1.0,
                    &settings,
                    &emojis,
                    None,
                ));
            });
            output.drop_without_applying_deltas();
        };
        paint(&mut overlay);
        let old = ctx.fonts_mut(|f| f.layout_no_wrap("test text".into(), FontId::proportional(settings.font_size), Color32::WHITE));
        // Change definitions to force the same atlas invalidation as a font reload.
        ctx.set_fonts(egui::FontDefinitions::empty());
        paint(&mut overlay);
        let new = ctx.fonts_mut(|f| f.layout_no_wrap("test text".into(), FontId::proportional(settings.font_size), Color32::WHITE));
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(
            overlay.placed[0].runs,
            vec![DanmakuRun::Text {
                x: 0.0,
                text: "test text".to_owned(),
            }]
        );
        assert_eq!(overlay.placed[0].badge_text.as_deref(), Some("×2"));
    }

    #[test]
    fn danmaku_layout_parses_inline_emojis_and_rebuilds_when_emoji_map_arrives() {
        let ctx = egui::Context::default();
        let mut overlay = DanmakuOverlay::default();
        overlay.reset_for_video("emoji_test", 32_000);
        overlay.ingest_window(
            "emoji_test",
            0,
            vec![DanmakuItem {
                offset_ms: 0,
                text: "快跑[流泪][流泪][流泪]".into(),
            }],
        );
        let settings = DanmakuSettings::default();
        let stage = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));

        // Before emoji map arrives, the raw text stays intact.
        let empty_emojis = HashMap::new();
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(overlay.paint(
                &ctx,
                ui.painter(),
                stage,
                1.0,
                true,
                1.0,
                &settings,
                &empty_emojis,
                None,
            ));
        });
        out.drop_without_applying_deltas();
        assert_eq!(overlay.placed[0].runs.len(), 1);
        assert!(matches!(&overlay.placed[0].runs[0], DanmakuRun::Text { text, .. } if text == "快跑[流泪][流泪][流泪]"));

        // Once the official emoji map arrives, LayoutKey invalidates and rebuilds with emoji runs.
        let mut emojis = HashMap::new();
        emojis.insert("[流泪]".into(), "https://e/cry.png".into());
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(overlay.paint(
                &ctx,
                ui.painter(),
                stage,
                1.0,
                true,
                1.0,
                &settings,
                &emojis,
                None,
            ));
        });
        out.drop_without_applying_deltas();
        let runs = &overlay.placed[0].runs;
        assert_eq!(runs.len(), 4);
        assert!(matches!(&runs[0], DanmakuRun::Text { x, text } if *x == 0.0 && text == "快跑"));
        let adv = danmaku_emoji_size(settings.font_size) + 2.0;
        let x1 = match &runs[1] {
            DanmakuRun::Emoji { x, url } => {
                assert_eq!(url, "https://e/cry.png");
                *x
            }
            other => panic!("expected emoji run, got {other:?}"),
        };
        assert!(matches!(&runs[2], DanmakuRun::Emoji { x, .. } if (*x - (x1 + adv)).abs() < 0.01));
        assert!(matches!(&runs[3], DanmakuRun::Emoji { x, .. } if (*x - (x1 + 2.0 * adv)).abs() < 0.01));
        assert!((overlay.placed[0].text_w - (x1 + 3.0 * adv)).abs() < 0.01);
    }

    #[test]
    fn danmaku_fps_clamp_and_intervals() {
        let mut s = DanmakuSettings::default();
        assert_eq!(s.fps, 48);
        assert_eq!(s.frame_interval(), Duration::from_micros(20_833));

        s.fps = 0;
        s.clamp();
        assert_eq!(s.fps, 0);
        assert_eq!(s.frame_interval(), Duration::from_nanos(1));

        s.fps = 10;
        s.clamp();
        assert_eq!(s.fps, 24);

        s.fps = 240;
        s.clamp();
        assert_eq!(s.fps, 144);
    }

    #[test]
    fn jump_history_dedups_caps_and_persists() {
        let mut s = AppSettings::default();
        assert!(!s.record_jump_history(JumpHistoryEntry {
            kind: JumpHistoryKind::Author,
            target_id: "   ".into(),
            title: "empty".into(),
            subtitle: String::new(),
            image_url: String::new(),
        }));
        for i in 0..(MAX_JUMP_HISTORY + 5) {
            assert!(s.record_jump_history(JumpHistoryEntry {
                kind: JumpHistoryKind::Video,
                target_id: format!("vid_{i}"),
                title: format!("Video {i}"),
                subtitle: String::new(),
                image_url: String::new(),
            }));
        }
        assert_eq!(s.jump_history.len(), MAX_JUMP_HISTORY);
        assert_eq!(s.jump_history[0].target_id, format!("vid_{}", MAX_JUMP_HISTORY + 4));

        // Recording an existing entry moves it to the top with updated metadata.
        assert!(s.record_jump_history(JumpHistoryEntry {
            kind: JumpHistoryKind::Video,
            target_id: "vid_10".into(),
            title: "Updated".into(),
            subtitle: "@author".into(),
            image_url: String::new(),
        }));
        assert_eq!(s.jump_history.len(), MAX_JUMP_HISTORY);
        assert_eq!(s.jump_history[0].target_id, "vid_10");
        assert_eq!(s.jump_history[0].title, "Updated");

        assert!(s.remove_jump_history(&JumpHistoryKind::Video, "vid_10"));
        assert!(!s.remove_jump_history(&JumpHistoryKind::Video, "vid_10"));
        assert!(s.clear_jump_history());
        assert!(!s.clear_jump_history());
    }

    #[test]
    fn playback_settings_default_clamp_and_backward_compat() {
        // Legacy settings.json without volume / muted / auto_next must deserialize cleanly.
        let mut legacy: AppSettings = serde_json::from_str(r#"{"quality_pref":"1080P"}"#).unwrap();
        legacy.clamp();
        assert_eq!(legacy.quality_pref, "1080P");
        assert_eq!(legacy.volume, DEFAULT_VOLUME);
        assert!(!legacy.muted);
        assert!(!legacy.auto_next);

        let mut s = AppSettings::default();
        s.volume = 180.0;
        s.clamp();
        assert_eq!(s.volume, 100.0);

        s.volume = -10.0;
        s.clamp();
        assert_eq!(s.volume, 0.0);

        s.volume = f64::NAN;
        s.clamp();
        assert_eq!(s.volume, DEFAULT_VOLUME);
        assert_eq!(legacy.last_tab, SavedTab::Feed);
        assert_eq!(legacy.local_session, LocalSessionSettings::default());

        s.last_tab = SavedTab::Local;
        s.local_session = LocalSessionSettings {
            source_path: r"C:\Users\lin\Downloads".into(),
            last_file_path: r"C:\Users\lin\Downloads\a - b.mp4".into(),
            sort_mode: "bogus".into(),
        };
        s.clamp();
        assert!(s.local_session.sort_mode.is_empty());
        s.local_session.sort_mode = "modified".into();
        let json = serde_json::to_string(&s).unwrap();
        let parsed: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.last_tab, SavedTab::Local);
        assert_eq!(parsed.local_session, s.local_session);
    }
}
