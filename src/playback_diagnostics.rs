//! Small, bounded runtime diagnostics. Never retain media URLs or HTTP headers.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct DropPoint {
    at: Instant,
    decoder: Option<i64>,
    output: Option<i64>,
}

#[derive(Clone, Default)]
pub struct DropHistory {
    points: VecDeque<DropPoint>,
}

impl DropHistory {
    fn push(&mut self, at: Instant, sample: &VideoSample) {
        if self.points.back().is_some_and(|old| {
            matches!((old.decoder, sample.decoder_drops), (Some(a), Some(b)) if b < a)
                || matches!((old.output, sample.output_drops), (Some(a), Some(b)) if b < a)
        }) {
            self.points.clear(); // mpv resets counters on some seek/reconfigure paths.
        }
        self.points.push_back(DropPoint {
            at,
            decoder: sample.decoder_drops,
            output: sample.output_drops,
        });
        // Keep a baseline before the 30s boundary plus a hard capacity cap.
        while self.points.len() > 2
            && at.duration_since(self.points[1].at) > Duration::from_secs(30)
        {
            self.points.pop_front();
        }
        while self.points.len() > 128 {
            self.points.pop_front();
        }
    }

    fn summary(&self, seconds: u64) -> String {
        let Some(last) = self.points.back() else {
            return "等待采样".into();
        };
        let span = Duration::from_secs(seconds);
        let first = self
            .points
            .iter()
            .rev()
            .find(|p| last.at.duration_since(p.at) >= span)
            .or_else(|| self.points.front())
            .unwrap();
        let elapsed = last.at.duration_since(first.at).as_secs_f64();
        if elapsed < 0.1 {
            return "等待更多采样".into();
        }
        let delta = |a: Option<i64>, b: Option<i64>| match (a, b) {
            (Some(a), Some(b)) => (b - a).max(0).to_string(),
            _ => "—".into(),
        };
        format!(
            "解码 +{} / 输出 +{}（采样 {:.1}s）",
            delta(first.decoder, last.decoder),
            delta(first.output, last.output),
            elapsed
        )
    }
}

#[derive(Clone, Default, Debug)]
pub struct VideoSample {
    pub hwdec: Option<String>,
    pub codec: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<f64>,
    pub decoder_drops: Option<i64>,
    pub output_drops: Option<i64>,
}

impl VideoSample {
    pub fn decode_label(&self) -> String {
        match self.hwdec.as_deref() {
            None | Some("") => "待检测 / 信息不可用".into(),
            Some("no") => "软件解码（CPU）".into(),
            Some(name) if name.ends_with("-copy") => format!("硬件解码（回拷）：{name}"),
            Some(name) => format!("硬件解码：{name}"),
        }
    }

    pub fn copy_label(&self) -> &'static str {
        match self.hwdec.as_deref() {
            None | Some("") => "未知，等待实际解码后端",
            Some("no") => "不适用：当前为软件解码",
            Some(name) if name.ends_with("-copy") => "是：解码结果会回拷至系统内存",
            Some(_) => "后端名称未标记回拷；不代表已验证整条渲染链零拷贝",
        }
    }
}

#[derive(Clone, Default)]
pub struct PlaybackDiagnostics {
    pub load_seq: u64,
    pub sample: VideoSample,
    pub gl_renderer: String,
    pub init_error: Option<String>,
    pub logs: VecDeque<String>,
    pub drops: DropHistory,
    pub last_action: String,
    changed_at: Option<Instant>,
}

impl PlaybackDiagnostics {
    pub fn reset(&mut self, seq: u64) {
        self.load_seq = seq;
        self.sample = VideoSample::default();
        self.mark_action("加载 / 切换视频");
    }

    pub fn mark_action(&mut self, action: &str) {
        self.last_action = action.to_owned();
        self.changed_at = Some(Instant::now());
        self.drops = DropHistory::default();
    }

    pub fn publish(&mut self, seq: u64, sample: VideoSample) {
        if seq != 0 && self.load_seq == seq {
            self.drops.push(Instant::now(), &sample);
            self.sample = sample;
        }
    }

    pub fn log(&mut self, text: &str) {
        let lower = text.to_ascii_lowercase();
        // Drop the entire message rather than risk leaking URLs, signed query
        // strings, cookies, or user-supplied headers through a partial redaction.
        let sensitive = [
            "://",
            "cookie",
            "token",
            "authorization",
            "referer",
            "a_bogus",
            "http-header",
        ]
        .iter()
        .any(|s| lower.contains(s));
        let text = if sensitive {
            "[涉及地址或凭据的日志已隐藏]".to_owned()
        } else {
            text.chars()
                .filter(|c| !c.is_control() || *c == '\n')
                .take(500)
                .collect::<String>()
                .trim()
                .to_owned()
        };
        if text.is_empty() || self.logs.back() == Some(&text) {
            return;
        }
        self.logs.push_back(text);
        while self.logs.len() > 80 {
            self.logs.pop_front();
        }
    }
}

pub fn draw_window(
    ctx: &eframe::egui::Context,
    open: &mut bool,
    active: &PlaybackDiagnostics,
    standby: &PlaybackDiagnostics,
) {
    use eframe::egui;
    egui::Window::new("播放诊断 · F8")
        .open(open)
        .order(egui::Order::Foreground)
        .frame(egui::Frame::new()
            .fill(egui::Color32::from_rgb(25, 26, 30))
            .stroke(egui::Stroke::new(1.0, egui::Color32::from_gray(75)))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::same(12)))
        .default_width(560.0)
        .vscroll(true)
        .show(ctx, |ui| {
            *ui.visuals_mut() = egui::Visuals::dark();
            draw_player(ui, "当前播放器", active);
            ui.separator();
            ui.collapsing("预热播放器（下一条）", |ui| draw_player(ui, "预热状态", standby));
            ui.separator();
            ui.label("OpenGL 渲染 ≠ 硬件解码。后端由 mpv 实时上报，播放时每 500ms、暂停/预热时每 2s 更新；不可用的属性显示 —。");
            ui.small("日志仅保留当前运行期间最近 80 条警告/错误，切视频不清除；涉及 URL/凭据的消息隐藏，不写入磁盘。");
        });
}

fn draw_player(ui: &mut eframe::egui::Ui, title: &str, diagnostics: &PlaybackDiagnostics) {
    use eframe::egui;
    let s = &diagnostics.sample;
    ui.heading(title);
    if let Some(error) = &diagnostics.init_error {
        ui.colored_label(egui::Color32::LIGHT_RED, format!("初始化失败：{error}"));
    }
    egui::Grid::new(ui.make_persistent_id(title))
        .num_columns(2)
        .show(ui, |ui| {
            let size = match (s.width, s.height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => format!("{w} × {h}"),
                _ => "—".into(),
            };
            for (key, value) in [
                ("加载序号", diagnostics.load_seq.to_string()),
                ("实际解码", s.decode_label()),
                ("Copy-back", s.copy_label().to_owned()),
                (
                    "近期状态",
                    if diagnostics
                        .changed_at
                        .is_some_and(|at| at.elapsed() < Duration::from_secs(3))
                    {
                        format!("{} · 过渡阶段", diagnostics.last_action)
                    } else {
                        format!("最近操作：{}", diagnostics.last_action)
                    },
                ),
                ("最近约 5s 丢帧增量", diagnostics.drops.summary(5)),
                ("最近约 30s 丢帧增量", diagnostics.drops.summary(30)),
                ("编码", s.codec.clone().unwrap_or_else(|| "—".into())),
                ("源分辨率", size),
                (
                    "源帧率（容器/估计）",
                    s.fps
                        .map(|v| format!("{v:.2} fps"))
                        .unwrap_or_else(|| "—".into()),
                ),
                (
                    "解码丢帧（mpv 计数）",
                    s.decoder_drops
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".into()),
                ),
                (
                    "输出丢帧（mpv 计数）",
                    s.output_drops
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".into()),
                ),
                (
                    "OpenGL 渲染器",
                    if diagnostics.gl_renderer.is_empty() {
                        "—".into()
                    } else {
                        diagnostics.gl_renderer.clone()
                    },
                ),
            ] {
                ui.label(key);
                ui.label(value);
                ui.end_row();
            }
        });
    ui.small("丢帧计数来自 mpv，不是 egui 整体呈现统计。增量窗口在切换、跳转、暂停/恢复或计数回退时重新采样；不足窗口长度时显示实际采样时间。");
    ui.collapsing("近期 mpv 警告 / 错误", |ui| {
        if diagnostics.logs.is_empty() {
            ui.label("暂无警告 / 错误");
        }
        egui::ScrollArea::vertical()
            .id_salt(title)
            .max_height(180.0)
            .show(ui, |ui| {
                for line in &diagnostics.logs {
                    ui.add(
                        egui::Label::new(egui::RichText::new(line).monospace())
                            .selectable(true)
                            .wrap(),
                    );
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_windows_are_bounded_and_counter_reset_starts_new_window() {
        let mut history = DropHistory::default();
        let now = Instant::now();
        for i in 0..=100 {
            history.push(
                now + Duration::from_secs(i),
                &VideoSample {
                    decoder_drops: Some(0),
                    output_drops: Some(i as i64),
                    ..Default::default()
                },
            );
        }
        assert!(history.points.len() <= 32);
        assert!(history.summary(5).contains("输出 +5"));
        assert!(history.summary(30).contains("输出 +30"));
        history.push(
            now + Duration::from_secs(101),
            &VideoSample {
                decoder_drops: Some(0),
                output_drops: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(history.points.len(), 1);
        assert_eq!(history.summary(5), "等待更多采样");
    }

    #[test]
    fn action_clears_history_without_faking_total_counters() {
        let mut d = PlaybackDiagnostics::default();
        d.reset(1);
        d.publish(
            1,
            VideoSample {
                output_drops: Some(5),
                ..Default::default()
            },
        );
        d.mark_action("跳转进度");
        assert!(d.drops.points.is_empty());
        assert_eq!(d.sample.output_drops, Some(5));
    }

    #[test]
    fn decoder_labels_distinguish_unknown_software_and_copy_back() {
        let mut s = VideoSample::default();
        assert!(s.decode_label().contains("待检测"));
        s.hwdec = Some("no".into());
        assert!(s.decode_label().contains("软件"));
        s.hwdec = Some("d3d11va-copy".into());
        assert!(s.decode_label().contains("回拷"));
        assert!(s.copy_label().starts_with("是"));
        s.hwdec = Some("nvdec".into());
        assert_eq!(s.decode_label(), "硬件解码：nvdec");
    }

    #[test]
    fn reset_and_sequence_check_reject_stale_samples() {
        let mut d = PlaybackDiagnostics::default();
        d.reset(1);
        d.publish(
            1,
            VideoSample {
                hwdec: Some("nvdec".into()),
                ..Default::default()
            },
        );
        d.reset(2);
        assert!(d.sample.hwdec.is_none());
        d.publish(
            1,
            VideoSample {
                hwdec: Some("nvdec".into()),
                ..Default::default()
            },
        );
        assert!(d.sample.hwdec.is_none());
    }

    #[test]
    fn logs_are_bounded_and_sensitive_messages_are_hidden() {
        let mut d = PlaybackDiagnostics::default();
        for i in 0..100 {
            d.log(&format!("warning {i}"));
        }
        assert_eq!(d.logs.len(), 80);
        d.log("failed https://example.invalid/video?secret=123");
        d.log("Cookie: private-session");
        assert!(
            d.logs
                .iter()
                .all(|s| !s.contains("123") && !s.contains("private-session"))
        );
        assert_eq!(d.logs.len(), 80);
    }
}
