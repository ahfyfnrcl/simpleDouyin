mod douyin;
mod mpv_player;
mod sign;

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;

enum FetchMsg {
    Page(Vec<douyin::FeedItem>),
    Err(String),
}

/// Owns the Douyin client on its own thread: the client is not Send-friendly
/// (blocking reqwest + its own state), and fetching must never stall the UI.
fn spawn_fetcher() -> (Sender<()>, Receiver<FetchMsg>) {
    let (req_tx, req_rx) = channel::<()>();
    let (msg_tx, msg_rx) = channel();

    std::thread::spawn(move || {
        let mut client = match douyin::Client::new() {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = msg_tx.send(FetchMsg::Err(e));
                None
            }
        };
        while req_rx.recv().is_ok() {
            let Some(c) = client.as_mut() else { break };
            match c.feed() {
                Ok(items) => {
                    if msg_tx.send(FetchMsg::Page(items)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    if msg_tx.send(FetchMsg::Err(e)).is_err() {
                        break;
                    }
                }
            }
        }
    });

    (req_tx, msg_rx)
}

struct PlayerApp {
    player: mpv_player::Player,
    fetcher: Sender<()>,
    pages: Receiver<FetchMsg>,
    items: Vec<douyin::FeedItem>,
    index: usize,
    texture: Option<egui::TextureHandle>,
    aspect: f32,
    muted: bool,
    scroll: f32,
    auto_paused: bool,
    focused: bool,
    last_error: Option<String>,
    fetching: bool,
}

impl PlayerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        install_chinese_font(&cc.egui_ctx);

        let (fetcher, pages) = spawn_fetcher();
        let _ = fetcher.send(());

        Self {
            player: mpv_player::Player::spawn(),
            fetcher,
            pages,
            items: Vec::new(),
            index: 0,
            texture: None,
            aspect: 9.0 / 16.0,
            muted: false,
            scroll: 0.0,
            auto_paused: false,
            focused: true,
            last_error: None,
            fetching: false,
        }
    }

    fn current(&self) -> Option<&douyin::FeedItem> {
        self.items.get(self.index)
    }

    fn play_index(&mut self, index: usize) {
        if self.items.is_empty() {
            return;
        }
        self.index = index.min(self.items.len() - 1);
        if let Some(item) = self.items.get(self.index) {
            self.player.load(&item.play_url);
        }
        // A new video may arrive in a different aspect ratio; the old frame
        // stays on screen until the first new one lands.
        self.scroll = 0.0;
    }

    fn next(&mut self) {
        if self.index + 1 < self.items.len() {
            self.play_index(self.index + 1);
        }
        self.maybe_fetch_more();
    }

    fn prev(&mut self) {
        if self.index > 0 {
            self.play_index(self.index - 1);
        }
    }

    /// Keeps a few videos buffered ahead of the cursor.
    fn maybe_fetch_more(&mut self) {
        if !self.fetching && self.items.len() < self.index + 4 {
            self.fetching = true;
            let _ = self.fetcher.send(());
        }
    }

    fn pump_feed(&mut self) {
        while let Ok(msg) = self.pages.try_recv() {
            self.fetching = false;
            match msg {
                FetchMsg::Page(items) => {
                    let first = self.items.is_empty();
                    self.items.extend(items);
                    if first {
                        self.play_index(0);
                    }
                }
                FetchMsg::Err(e) => {
                    eprintln!("feed: {e}");
                    self.last_error = Some(e);
                }
            }
        }
    }

    /// Pulls the newest decoded frame, if any. Updating the existing texture in
    /// place is what keeps memory flat.
    fn pump_video(&mut self, ctx: &egui::Context) {
        let mut newest = None;
        while let Ok(frame) = self.player.frames().try_recv() {
            newest = Some(frame);
        }
        let Some(frame) = newest else { return };

        self.aspect = frame.width as f32 / frame.height as f32;
        let pixels = frame
            .rgba
            .chunks_exact(4)
            .map(|p| egui::Color32::from_rgb(p[0], p[1], p[2]))
            .collect();
        let image =
            egui::ColorImage::new([frame.width as usize, frame.height as usize], pixels);
        match &mut self.texture {
            Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
            None => {
                self.texture =
                    Some(ctx.load_texture("video", image, egui::TextureOptions::LINEAR));
            }
        }
    }

    fn handle_input(&mut self, ui: &egui::Ui) {
        let (down, up, space, left, right, mute, focused, wheel) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowDown) || i.key_pressed(egui::Key::J),
                i.key_pressed(egui::Key::ArrowUp) || i.key_pressed(egui::Key::K),
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::M),
                i.viewport().focused.unwrap_or(true),
                i.smooth_scroll_delta.y,
            )
        });

        // Pause while the window is in the background, resume when it returns.
        if focused != self.focused {
            self.focused = focused;
            if !focused && !self.auto_paused {
                self.player.toggle_pause();
                self.auto_paused = true;
            } else if focused && self.auto_paused {
                self.player.toggle_pause();
                self.auto_paused = false;
            }
        }

        if down {
            self.next();
        }
        if up {
            self.prev();
        }
        if space {
            self.player.toggle_pause();
        }
        if left {
            self.player.seek_relative(-5.0);
        }
        if right {
            self.player.seek_relative(5.0);
        }
        if mute {
            self.muted = !self.muted;
            self.player.set_muted(self.muted);
        }

        self.scroll += wheel;
        if self.scroll < -80.0 {
            self.next();
        } else if self.scroll > 80.0 {
            self.prev();
        }
    }
}

impl eframe::App for PlayerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.pump_feed();
        self.maybe_fetch_more();
        self.pump_video(&ctx);
        self.handle_input(ui);
        ctx.request_repaint_after(Duration::from_millis(8));

        let rect = ui.max_rect();
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 0.0, egui::Color32::BLACK);

        // Video, letterboxed inside the window.
        if let Some(texture) = &self.texture {
            let mut size = egui::vec2(rect.height() * self.aspect, rect.height());
            if size.x > rect.width() {
                size = egui::vec2(rect.width(), rect.width() / self.aspect);
            }
            let placed = egui::Rect::from_center_size(rect.center(), size);
            ui.put(placed, egui::Image::new(texture).fit_to_exact_size(size).maintain_aspect_ratio(true));
        }

        let status = self.player.status();
        let bottom = rect.bottom() - 14.0;

        // Author and caption, with a shadow so it reads over bright frames.
        if let Some(item) = self.current() {
            let x = rect.left() + 14.0;
            shadow_text(
                &painter,
                egui::pos2(x, bottom - 46.0),
                &format!("@{}", item.author),
                egui::FontId::proportional(15.0),
                egui::Color32::WHITE,
            );
            let mut y = bottom - 24.0;
            for line in wrap(&item.desc, 26).into_iter().take(2) {
                shadow_text(
                    &painter,
                    egui::pos2(x, y),
                    &line,
                    egui::FontId::proportional(13.0),
                    egui::Color32::from_gray(235),
                );
                y += 17.0;
            }

            // Right rail: the counts Douyin shows, minus the ones needing login.
            let rx = rect.right() - 26.0;
            for (i, (label, value)) in [
                ("赞", item.likes),
                ("评", item.comments),
                ("转", item.shares),
            ]
            .into_iter()
            .enumerate()
            {
                let y = bottom - 60.0 - (i as f32) * 34.0;
                shadow_text(
                    &painter,
                    egui::pos2(rx, y),
                    &short_count(value),
                    egui::FontId::proportional(14.0),
                    egui::Color32::WHITE,
                );
                shadow_text(
                    &painter,
                    egui::pos2(rx, y + 15.0),
                    label,
                    egui::FontId::proportional(11.0),
                    egui::Color32::from_gray(210),
                );
            }
        }

        // Position in the feed, top-left.
        shadow_text(
            &painter,
            egui::pos2(rect.left() + 14.0, rect.top() + 10.0),
            &format!("{}/{}", self.index + 1, self.items.len()),
            egui::FontId::proportional(11.0),
            egui::Color32::from_gray(200),
        );
        if self.muted {
            shadow_text(
                &painter,
                egui::pos2(rect.right() - 40.0, rect.top() + 10.0),
                "静音",
                egui::FontId::proportional(11.0),
                egui::Color32::from_gray(200),
            );
        }

        // Progress bar and a pause glyph.
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.left(), bottom + 8.0),
            egui::pos2(rect.right(), bottom + 10.0),
        );
        painter.rect_filled(bar, 0.0, egui::Color32::from_gray(70));
        if status.dur > 0.0 {
            let ratio = (status.pos / status.dur).clamp(0.0, 1.0) as f32;
            let filled = egui::Rect::from_min_max(
                bar.min,
                egui::pos2(bar.left() + bar.width() * ratio, bar.bottom()),
            );
            painter.rect_filled(filled, 0.0, egui::Color32::from_gray(230));
        }
        if status.paused {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "▶",
                egui::FontId::proportional(42.0),
                egui::Color32::from_white_alpha(170),
            );
        }

        if let Some(err) = &self.last_error {
            shadow_text(
                &painter,
                egui::pos2(rect.left() + 14.0, rect.top() + 30.0),
                err,
                egui::FontId::proportional(11.0),
                egui::Color32::from_rgb(255, 140, 140),
            );
        }
    }
}

fn shadow_text(
    painter: &egui::Painter,
    pos: egui::Pos2,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
) {
    painter.text(
        pos + egui::vec2(1.0, 1.0),
        egui::Align2::LEFT_TOP,
        text,
        font.clone(),
        egui::Color32::from_black_alpha(160),
    );
    painter.text(pos, egui::Align2::LEFT_TOP, text, font, color);
}

/// Splits by character count; good enough for a two-line caption.
fn wrap(text: &str, per_line: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(per_line)
        .map(|c| c.iter().collect::<String>())
        .collect()
}

fn short_count(n: u64) -> String {
    if n >= 10_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

/// egui ships no CJK glyphs; borrow the system's Microsoft YaHei.
fn install_chinese_font(ctx: &egui::Context) {
    let candidates = [
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/msyhbd.ttc",
        "C:/Windows/Fonts/simhei.ttf",
    ];
    let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) else {
        eprintln!("no Chinese font found; captions will show as boxes");
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "cjk".to_owned(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([405.0, 720.0])
            .with_min_inner_size([240.0, 320.0])
            .with_title("douyin-gpui"),
        ..Default::default()
    };

    eframe::run_native(
        "douyin-gpui",
        options,
        Box::new(|cc| Ok(Box::new(PlayerApp::new(cc)))),
    )
}
