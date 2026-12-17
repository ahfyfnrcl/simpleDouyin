//! Crisp vector icons, smooth hardware-interpolated gradients, and small
//! MyDouyin-style visual primitives drawn directly with egui::Painter.

#![allow(dead_code)]

use std::f32::consts::{PI, TAU};

use eframe::egui::{self, Color32, CornerRadius, Mesh, Pos2, Rect, Shape, Stroke, Vec2};

pub const ACCENT: Color32 = Color32::from_rgb(0xfe, 0x2c, 0x55);
pub const PANEL_BG: Color32 = Color32::from_rgb(0x15, 0x16, 0x1c);
pub const DOCK_BG: Color32 = Color32::from_rgba_premultiplied(17, 18, 23, 236);
pub const DOCK_BORDER: Color32 = Color32::from_rgba_premultiplied(24, 24, 24, 24);
pub const POPOVER_BG: Color32 = Color32::from_rgb(0x24, 0x25, 0x2b);
pub const POPOVER_BORDER: Color32 = Color32::from_rgba_premultiplied(34, 34, 34, 34);
pub const SEARCH_BG: Color32 = Color32::from_rgb(0x0c, 0x0d, 0x12);
pub const SEARCH_BORDER: Color32 = Color32::from_rgba_premultiplied(36, 36, 36, 36);

const ICON_HEART_PNG: &[u8] = include_bytes!("../assets/icons/heart.png");
const ICON_STAR_PNG: &[u8] = include_bytes!("../assets/icons/star.png");
const ICON_COMMENT_PNG: &[u8] = include_bytes!("../assets/icons/comment.png");
const ICON_SHARE_PNG: &[u8] = include_bytes!("../assets/icons/share.png");
const ICON_HEADPHONES_PNG: &[u8] = include_bytes!("../assets/icons/headphones.png");
const ICON_DOWNLOAD_PNG: &[u8] = include_bytes!("../assets/icons/download.png");

/// Pre-rendered 128x128 smooth-alpha UI icons (tinted at draw time with any Color32).
pub struct IconSet {
    pub heart: egui::TextureHandle,
    pub star: egui::TextureHandle,
    pub comment: egui::TextureHandle,
    pub share: egui::TextureHandle,
    pub headphones: egui::TextureHandle,
    pub download: egui::TextureHandle,
}

impl IconSet {
    pub fn load(ctx: &egui::Context) -> Self {
        Self {
            heart: load_icon_tex(ctx, "ui_icon_heart", ICON_HEART_PNG),
            star: load_icon_tex(ctx, "ui_icon_star", ICON_STAR_PNG),
            comment: load_icon_tex(ctx, "ui_icon_comment", ICON_COMMENT_PNG),
            share: load_icon_tex(ctx, "ui_icon_share", ICON_SHARE_PNG),
            headphones: load_icon_tex(ctx, "ui_icon_headphones", ICON_HEADPHONES_PNG),
            download: load_icon_tex(ctx, "ui_icon_download", ICON_DOWNLOAD_PNG),
        }
    }
}

fn load_icon_tex(ctx: &egui::Context, name: &str, bytes: &[u8]) -> egui::TextureHandle {
    let img = image::load_from_memory(bytes)
        .expect("embedded icon png")
        .to_rgba8();
    let (w, h) = img.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &img);
    ctx.load_texture(name, color, egui::TextureOptions::LINEAR)
}

/// Draws a crisp anti-aliased icon texture centered at `center`, with optional soft drop shadow.
pub fn paint_icon(
    painter: &egui::Painter,
    tex: &egui::TextureHandle,
    center: Pos2,
    size: f32,
    color: Color32,
    shadow: bool,
) {
    let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    if shadow {
        let s_rect = Rect::from_center_size(center + Vec2::new(0.0, 1.6), Vec2::splat(size));
        painter.image(tex.id(), s_rect, uv, Color32::from_black_alpha(115));
    }
    let rect = Rect::from_center_size(center, Vec2::splat(size));
    painter.image(tex.id(), rect, uv, color);
}

/// Smooth hardware-interpolated vertical gradient (zero banding).
pub fn vertical_gradient(painter: &egui::Painter, rect: Rect, top: Color32, bottom: Color32) {
    let mut mesh = Mesh::default();
    let i0 = mesh.vertices.len() as u32;
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.add_triangle(i0, i0 + 1, i0 + 2);
    mesh.add_triangle(i0, i0 + 2, i0 + 3);
    painter.add(Shape::mesh(mesh));
}

/// Fills a star-shaped polygon (fan around `hub`) with a subtle anti-aliased edge.
fn fill_fan(painter: &egui::Painter, hub: Pos2, ring: &[Pos2], color: Color32) {
    if ring.len() < 3 {
        return;
    }
    let mut mesh = Mesh::default();
    let c_idx = mesh.vertices.len() as u32;
    mesh.colored_vertex(hub, color);
    for &p in ring {
        mesh.colored_vertex(p, color);
    }
    let n = ring.len() as u32;
    for i in 0..n {
        let next = (i + 1) % n;
        mesh.add_triangle(c_idx, c_idx + 1 + i, c_idx + 1 + next);
    }
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::closed_line(ring.to_vec(), Stroke::new(1.0, color)));
}

/// Douyin-inspired rounded square brand badge with cyan/pink offset note.
pub fn draw_brand_mark(painter: &egui::Painter, rect: Rect) {
    painter.rect_filled(rect, CornerRadius::same(7), Color32::from_rgb(0x16, 0x18, 0x22));
    painter.rect_stroke(
        rect,
        CornerRadius::same(7),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 28)),
        egui::StrokeKind::Inside,
    );

    let c = rect.center();
    let s = rect.width().min(rect.height()) * 0.5;
    let draw_note = |offset: Vec2, col: Color32| {
        let o = c + offset;
        let stem_x = o.x + s * 0.12;
        let head_c = Pos2::new(o.x - s * 0.14, o.y + s * 0.28);
        painter.circle_stroke(head_c, s * 0.22, Stroke::new(s * 0.18, col));
        painter.line_segment(
            [
                Pos2::new(stem_x, o.y + s * 0.28),
                Pos2::new(stem_x, o.y - s * 0.42),
            ],
            Stroke::new(s * 0.18, col),
        );
        // Flag curve
        let flag = vec![
            Pos2::new(stem_x, o.y - s * 0.42),
            Pos2::new(stem_x + s * 0.18, o.y - s * 0.24),
            Pos2::new(stem_x + s * 0.40, o.y - s * 0.16),
        ];
        painter.add(Shape::line(flag, Stroke::new(s * 0.17, col)));
    };

    draw_note(Vec2::new(-1.1, -0.8), Color32::from_rgb(0x25, 0xf4, 0xee));
    draw_note(Vec2::new(1.1, 0.8), ACCENT);
    draw_note(Vec2::ZERO, Color32::WHITE);
}

/// Smooth filled heart icon (with soft drop shadow behind it).
pub fn draw_heart(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, shadow: bool) {
    let make_ring = |c: Pos2, r: f32| -> Vec<Pos2> {
        let steps = 36;
        (0..steps)
            .map(|i| {
                let t = (i as f32 / steps as f32) * TAU;
                // Classic parametric heart curve scaled cleanly into [-1, 1]
                let x = 16.0 * t.sin().powi(3);
                let y = -(13.0 * t.cos()
                    - 5.0 * (2.0 * t).cos()
                    - 2.0 * (3.0 * t).cos()
                    - (4.0 * t).cos());
                Pos2::new(c.x + (x / 17.5) * r, c.y + ((y - 1.2) / 17.5) * r)
            })
            .collect()
    };

    let r = size * 0.52;
    if shadow {
        let sc = center + Vec2::new(0.0, 1.5);
        let ring = make_ring(sc, r);
        fill_fan(
            painter,
            sc + Vec2::new(0.0, r * 0.12),
            &ring,
            Color32::from_black_alpha(90),
        );
    }
    let ring = make_ring(center, r);
    fill_fan(painter, center + Vec2::new(0.0, r * 0.12), &ring, color);
}

/// Filled speech-bubble comment icon with three subtle dots.
pub fn draw_comment(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, shadow: bool) {
    let r = size * 0.45;
    let draw_shape = |c: Pos2, col: Color32| {
        let body_c = Pos2::new(c.x, c.y - r * 0.06);
        // Oval-ish bubble ring with bottom-right tail
        let mut pts = Vec::with_capacity(30);
        let steps = 28;
        for i in 0..steps {
            let a = (i as f32 / steps as f32) * TAU;
            let px = body_c.x + a.cos() * r * 1.04;
            let py = body_c.y + a.sin() * r * 0.88;
            pts.push(Pos2::new(px, py));
        }
        fill_fan(painter, body_c, &pts, col);

        // Little tail on bottom-right
        let tail = vec![
            Pos2::new(body_c.x + r * 0.25, body_c.y + r * 0.65),
            Pos2::new(body_c.x + r * 0.82, body_c.y + r * 1.02),
            Pos2::new(body_c.x + r * 0.72, body_c.y + r * 0.36),
        ];
        fill_fan(painter, body_c + Vec2::new(r * 0.55, r * 0.68), &tail, col);
    };

    if shadow {
        draw_shape(center + Vec2::new(0.0, 1.5), Color32::from_black_alpha(90));
    }
    draw_shape(center, color);

    // Three dark dots inside
    let dot_r = (size * 0.062).max(1.2);
    let dot_col = Color32::from_rgba_unmultiplied(24, 26, 34, 210);
    for dx in [-0.36, 0.0, 0.36] {
        painter.circle_filled(
            Pos2::new(center.x + dx * r, center.y - r * 0.06),
            dot_r,
            dot_col,
        );
    }
}

/// Crisp '←' back arrow icon.
pub fn draw_back(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.36;
    let st = Stroke::new((size * 0.11).max(1.7), color);
    let left = Pos2::new(center.x - r, center.y);
    let right = Pos2::new(center.x + r, center.y);
    painter.line_segment([left, right], st);
    let head = vec![
        Pos2::new(left.x + r * 0.72, left.y - r * 0.72),
        left,
        Pos2::new(left.x + r * 0.72, left.y + r * 0.72),
    ];
    painter.add(Shape::line(head, st));
}

/// Crisp '—' window minimize icon.
pub fn draw_win_minimize(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let half = size * 0.42;
    painter.line_segment(
        [
            Pos2::new(center.x - half, center.y),
            Pos2::new(center.x + half, center.y),
        ],
        Stroke::new(1.35, color),
    );
}

/// Crisp '□' / '❐' window maximize/restore icon.
pub fn draw_win_maximize(
    painter: &egui::Painter,
    center: Pos2,
    size: f32,
    maximized: bool,
    color: Color32,
) {
    let st = Stroke::new(1.3, color);
    if maximized {
        let s = size * 0.62;
        let front = Rect::from_center_size(center + Vec2::new(-1.3, 1.3), Vec2::splat(s));
        let back_top_left = Pos2::new(front.left() + 2.6, front.top() - 2.6);
        let back_top_right = Pos2::new(front.right() + 2.6, front.top() - 2.6);
        let back_bot_right = Pos2::new(front.right() + 2.6, front.bottom() - 2.6);
        painter.add(Shape::line(
            vec![
                Pos2::new(back_top_left.x, front.top()),
                back_top_left,
                back_top_right,
                back_bot_right,
                Pos2::new(front.right(), back_bot_right.y),
            ],
            st,
        ));
        painter.rect_stroke(front, CornerRadius::same(1), st, egui::StrokeKind::Middle);
    } else {
        let r = Rect::from_center_size(center, Vec2::splat(size * 0.72));
        painter.rect_stroke(r, CornerRadius::same(2), st, egui::StrokeKind::Middle);
    }
}

/// Crisp '×' close icon.
pub fn draw_close(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let d = size * 0.34;
    let st = Stroke::new((size * 0.11).max(1.6), color);
    painter.line_segment(
        [
            Pos2::new(center.x - d, center.y - d),
            Pos2::new(center.x + d, center.y + d),
        ],
        st,
    );
    painter.line_segment(
        [
            Pos2::new(center.x + d, center.y - d),
            Pos2::new(center.x - d, center.y + d),
        ],
        st,
    );
}

/// Curved forward/share arrow icon (Douyin style).
pub fn draw_share(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, shadow: bool) {
    let r = size * 0.48;
    let draw_shape = |c: Pos2, col: Color32| {
        // Curved arrow body built as filled strip + arrow head
        let head = vec![
            Pos2::new(c.x + r * 0.05, c.y - r * 0.85),
            Pos2::new(c.x + r * 0.96, c.y - r * 0.12),
            Pos2::new(c.x + r * 0.05, c.y + r * 0.56),
        ];
        fill_fan(painter, Pos2::new(c.x + r * 0.32, c.y - r * 0.12), &head, col);

        // Curved swooping tail from left-bottom into the arrow head
        let mut curve = Vec::new();
        let steps = 12;
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let p0 = Pos2::new(c.x - r * 0.86, c.y + r * 0.72);
            let p1 = Pos2::new(c.x - r * 0.72, c.y - r * 0.25);
            let p2 = Pos2::new(c.x + r * 0.15, c.y - r * 0.15);
            let mt = 1.0 - t;
            let x = mt * mt * p0.x + 2.0 * mt * t * p1.x + t * t * p2.x;
            let y = mt * mt * p0.y + 2.0 * mt * t * p1.y + t * t * p2.y;
            curve.push(Pos2::new(x, y));
        }
        painter.add(Shape::line(curve, Stroke::new((size * 0.14).max(2.6), col)));
    };

    if shadow {
        draw_shape(center + Vec2::new(0.0, 1.5), Color32::from_black_alpha(90));
    }
    draw_shape(center, color);
}

/// Headphones icon (听抖音 / audio-only mode).
pub fn draw_headphones(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.42;
    let stroke = Stroke::new((size * 0.095).max(1.8), color);
    let steps = 18;
    let arc: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let a = PI + (i as f32 / steps as f32) * PI;
            Pos2::new(center.x + a.cos() * r, center.y + r * 0.10 + a.sin() * r)
        })
        .collect();
    painter.add(Shape::line(arc, stroke));

    let cup_w = size * 0.19;
    let cup_h = size * 0.34;
    let left_cup = Rect::from_center_size(
        Pos2::new(center.x - r * 0.90, center.y + r * 0.36),
        Vec2::new(cup_w, cup_h),
    );
    let right_cup = Rect::from_center_size(
        Pos2::new(center.x + r * 0.90, center.y + r * 0.36),
        Vec2::new(cup_w, cup_h),
    );
    painter.rect_stroke(left_cup, CornerRadius::same(4), stroke, egui::StrokeKind::Middle);
    painter.rect_stroke(right_cup, CornerRadius::same(4), stroke, egui::StrokeKind::Middle);
}

/// Crisp play triangle.
pub fn draw_play(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.48;
    let pts = vec![
        Pos2::new(center.x - r * 0.56, center.y - r * 0.82),
        Pos2::new(center.x + r * 0.90, center.y),
        Pos2::new(center.x - r * 0.56, center.y + r * 0.82),
    ];
    fill_fan(painter, center, &pts, color);
}

/// Crisp double-bar pause icon.
pub fn draw_pause(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let bar_w = (size * 0.24).max(2.5);
    let bar_h = size * 0.78;
    let gap = size * 0.18;
    let left = Rect::from_center_size(
        Pos2::new(center.x - gap - bar_w * 0.5, center.y),
        Vec2::new(bar_w, bar_h),
    );
    let right = Rect::from_center_size(
        Pos2::new(center.x + gap + bar_w * 0.5, center.y),
        Vec2::new(bar_w, bar_h),
    );
    painter.rect_filled(left, CornerRadius::same(2), color);
    painter.rect_filled(right, CornerRadius::same(2), color);
}

/// Volume speaker icon (or muted with cross).
pub fn draw_volume(painter: &egui::Painter, center: Pos2, size: f32, muted: bool, color: Color32) {
    let r = size * 0.45;
    let body = vec![
        Pos2::new(center.x - r * 0.92, center.y - r * 0.34),
        Pos2::new(center.x - r * 0.42, center.y - r * 0.34),
        Pos2::new(center.x + r * 0.08, center.y - r * 0.80),
        Pos2::new(center.x + r * 0.08, center.y + r * 0.80),
        Pos2::new(center.x - r * 0.42, center.y + r * 0.34),
        Pos2::new(center.x - r * 0.92, center.y + r * 0.34),
    ];
    fill_fan(painter, Pos2::new(center.x - r * 0.35, center.y), &body, color);

    let st = Stroke::new((size * 0.10).max(1.5), color);
    if muted {
        let cx = center.x + r * 0.62;
        let d = r * 0.32;
        painter.line_segment(
            [Pos2::new(cx - d, center.y - d), Pos2::new(cx + d, center.y + d)],
            st,
        );
        painter.line_segment(
            [Pos2::new(cx + d, center.y - d), Pos2::new(cx - d, center.y + d)],
            st,
        );
    } else {
        for (rad, span) in [(r * 0.42, 0.72), (r * 0.76, 0.82)] {
            let arc: Vec<Pos2> = (0..=8)
                .map(|i| {
                    let a = -span + (i as f32 / 8.0) * (2.0 * span);
                    Pos2::new(
                        center.x + r * 0.18 + a.cos() * rad,
                        center.y + a.sin() * rad,
                    )
                })
                .collect();
            painter.add(Shape::line(arc, st));
        }
    }
}

/// Page fullscreen / theater-fill icon (window frame with fill corners, matching MyDouyin's 网页全屏).
pub fn draw_page_fullscreen(
    painter: &egui::Painter,
    center: Pos2,
    size: f32,
    active: bool,
    color: Color32,
) {
    let outer = Rect::from_center_size(center, Vec2::new(size * 0.94, size * 0.74));
    let st = Stroke::new((size * 0.095).max(1.5), color);
    painter.rect_stroke(outer, CornerRadius::same(3), st, egui::StrokeKind::Middle);
    if active {
        // Inner smaller frame indicating "restore to windowed layout"
        let inner = Rect::from_center_size(center, Vec2::new(size * 0.44, size * 0.34));
        painter.rect_filled(inner, CornerRadius::same(1), color);
    } else {
        // Two diagonal corner ticks inside the frame indicating "fill window"
        let pad = size * 0.16;
        let arm = size * 0.17;
        let tl = Pos2::new(outer.left() + pad, outer.top() + pad);
        painter.line_segment([tl, tl + Vec2::new(arm, 0.0)], st);
        painter.line_segment([tl, tl + Vec2::new(0.0, arm)], st);
        let br = Pos2::new(outer.right() - pad, outer.bottom() - pad);
        painter.line_segment([br, br - Vec2::new(arm, 0.0)], st);
        painter.line_segment([br, br - Vec2::new(0.0, arm)], st);
    }
}

/// Fullscreen / exit fullscreen corner brackets.
pub fn draw_fullscreen(
    painter: &egui::Painter,
    center: Pos2,
    size: f32,
    is_full: bool,
    color: Color32,
) {
    let r = size * 0.40;
    let arm = size * 0.25;
    let st = Stroke::new((size * 0.10).max(1.6), color);
    for &(sx, sy) in &[(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        if !is_full {
            let corner = Pos2::new(center.x + sx * r, center.y + sy * r);
            painter.line_segment(
                [corner, Pos2::new(corner.x - sx * arm, corner.y)],
                st,
            );
            painter.line_segment(
                [corner, Pos2::new(corner.x, corner.y - sy * arm)],
                st,
            );
        } else {
            let corner = Pos2::new(center.x + sx * (r * 0.45), center.y + sy * (r * 0.45));
            painter.line_segment(
                [corner, Pos2::new(corner.x + sx * arm, corner.y)],
                st,
            );
            painter.line_segment(
                [corner, Pos2::new(corner.x, corner.y + sy * arm)],
                st,
            );
        }
    }
}

/// 8-spoke starburst icon (matches MyDouyin's 推荐 dock icon).
pub fn draw_starburst(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let inner = size * 0.18;
    let outer = size * 0.46;
    let st = Stroke::new((size * 0.09).max(1.6), color);
    for i in 0..8 {
        let a = (i as f32) * (TAU / 8.0);
        let p0 = Pos2::new(center.x + a.cos() * inner, center.y + a.sin() * inner);
        let p1 = Pos2::new(center.x + a.cos() * outer, center.y + a.sin() * outer);
        painter.line_segment([p0, p1], st);
    }
}

/// Circular refresh icon.
#[allow(dead_code)]
pub fn draw_refresh(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.38;
    let st = Stroke::new((size * 0.10).max(1.6), color);
    let steps = 16;
    let start = -PI * 0.35;
    let sweep = PI * 1.55;
    let arc: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let a = start + (i as f32 / steps as f32) * sweep;
            Pos2::new(center.x + a.cos() * r, center.y + a.sin() * r)
        })
        .collect();
    painter.add(Shape::line(arc, st));

    // Tiny arrow head at start
    let tip = Pos2::new(center.x + start.cos() * r, center.y + start.sin() * r);
    painter.line_segment([tip, tip + Vec2::new(-size * 0.19, -size * 0.04)], st);
    painter.line_segment([tip, tip + Vec2::new(size * 0.02, -size * 0.21)], st);
}

/// Magnifying glass icon for the top search pill.
pub fn draw_search(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.29;
    let c = center + Vec2::new(-size * 0.08, -size * 0.08);
    let st = Stroke::new((size * 0.11).max(1.5), color);
    painter.circle_stroke(c, r, st);
    let h0 = c + Vec2::splat(r * 0.72);
    let h1 = center + Vec2::splat(size * 0.38);
    painter.line_segment([h0, h1], st);
}

/// Crisp 5-pointed star icon (我的收藏).
pub fn draw_star(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let outer = size * 0.48;
    let inner = outer * 0.45;
    let mut pts = Vec::with_capacity(10);
    for i in 0..10 {
        let angle = -PI * 0.5 + (i as f32) * (TAU / 10.0);
        let r = if i % 2 == 0 { outer } else { inner };
        pts.push(Pos2::new(
            center.x + angle.cos() * r,
            center.y + angle.sin() * r,
        ));
    }
    fill_fan(painter, center, &pts, color);
}

/// MyDouyin-style compact pill toggle switch ("连播", "清屏").
pub fn toggle_chip(ui: &mut egui::Ui, label: &str, on: &mut bool) -> bool {
    let font = egui::FontId::proportional(12.5);
    let text_color = if *on {
        Color32::WHITE
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 195)
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, text_color);
    let desired = Vec2::new(26.0 + 6.0 + galley.size().x + 12.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(8),
            Color32::from_rgba_unmultiplied(255, 255, 255, 24),
        );
    }

    let switch_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 6.0, rect.center().y - 7.5),
        Vec2::new(26.0, 15.0),
    );
    let track_bg = if *on {
        ACCENT
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 76)
    };
    ui.painter()
        .rect_filled(switch_rect, CornerRadius::same(8), track_bg);

    let knob_x = if *on {
        switch_rect.right() - 7.5
    } else {
        switch_rect.left() + 7.5
    };
    ui.painter()
        .circle_filled(Pos2::new(knob_x, switch_rect.center().y), 5.5, Color32::WHITE);

    let text_pos = Pos2::new(switch_rect.right() + 6.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, text_color);

    if resp.clicked() {
        *on = !*on;
        return true;
    }
    false
}

/// Crisp two-bar sliders icon for compact settings triggers (e.g. danmaku settings).
pub fn draw_sliders(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let half = size * 0.44;
    let y1 = center.y - size * 0.19;
    let y2 = center.y + size * 0.19;
    let st = Stroke::new((size * 0.105).max(1.4), color);
    painter.line_segment([Pos2::new(center.x - half, y1), Pos2::new(center.x + half, y1)], st);
    painter.line_segment([Pos2::new(center.x - half, y2), Pos2::new(center.x + half, y2)], st);
    let kr = (size * 0.15).max(2.1);
    painter.circle_filled(Pos2::new(center.x - half * 0.32, y1), kr, color);
    painter.circle_filled(Pos2::new(center.x + half * 0.34, y2), kr, color);
}

/// Crisp megaphone / announcement icon for the top-bar notice button.
pub fn draw_notice(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let s = size * 0.5;
    let st = Stroke::new((size * 0.105).max(1.35), color);
    // Horn body (trapezoid pointing right)
    let horn = vec![
        Pos2::new(center.x - s * 0.72, center.y - s * 0.24),
        Pos2::new(center.x - s * 0.15, center.y - s * 0.24),
        Pos2::new(center.x + s * 0.52, center.y - s * 0.66),
        Pos2::new(center.x + s * 0.52, center.y + s * 0.46),
        Pos2::new(center.x - s * 0.15, center.y + s * 0.16),
        Pos2::new(center.x - s * 0.72, center.y + s * 0.16),
    ];
    painter.add(Shape::closed_line(horn, st));
    // Handle under the horn
    painter.line_segment(
        [
            Pos2::new(center.x - s * 0.42, center.y + s * 0.18),
            Pos2::new(center.x - s * 0.28, center.y + s * 0.72),
        ],
        st,
    );
    // Subtle sound wave arc on the right
    painter.line_segment(
        [
            Pos2::new(center.x + s * 0.78, center.y - s * 0.30),
            Pos2::new(center.x + s * 0.86, center.y - s * 0.10),
        ],
        st,
    );
    painter.line_segment(
        [
            Pos2::new(center.x + s * 0.86, center.y - s * 0.10),
            Pos2::new(center.x + s * 0.78, center.y + s * 0.14),
        ],
        st,
    );
}

/// Crisp dual-person / following icon for the dock navigation rail.
pub fn draw_following(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let s = size * 0.5;
    let st = Stroke::new((size * 0.095).max(1.45), color);
    // Primary person on the left
    let head1 = Pos2::new(center.x - s * 0.22, center.y - s * 0.34);
    painter.circle_stroke(head1, s * 0.28, st);
    let body1: Vec<Pos2> = (0..=10)
        .map(|i| {
            let t = PI + (i as f32 / 10.0) * PI;
            Pos2::new(
                center.x - s * 0.22 + t.cos() * s * 0.54,
                center.y + s * 0.62 + t.sin() * s * 0.42,
            )
        })
        .collect();
    painter.add(Shape::line(body1, st));

    // Secondary person slightly behind on the right
    let head2 = Pos2::new(center.x + s * 0.44, center.y - s * 0.24);
    painter.circle_stroke(head2, s * 0.21, st);
    let body2: Vec<Pos2> = (0..=8)
        .map(|i| {
            let t = PI * 1.28 + (i as f32 / 8.0) * (PI * 0.72);
            Pos2::new(
                center.x + s * 0.42 + t.cos() * s * 0.38,
                center.y + s * 0.60 + t.sin() * s * 0.34,
            )
        })
        .collect();
    painter.add(Shape::line(body2, st));
}

/// Crisp left / right chevron for album photo navigation.
pub fn draw_chevron_lr(painter: &egui::Painter, center: Pos2, size: f32, left: bool, color: Color32) {
    let r = size * 0.30;
    let st = Stroke::new((size * 0.12).max(1.8), color);
    let dir = if left { -1.0 } else { 1.0 };
    let pts = vec![
        Pos2::new(center.x - dir * r * 0.55, center.y - r),
        Pos2::new(center.x + dir * r * 0.55, center.y),
        Pos2::new(center.x - dir * r * 0.55, center.y + r),
    ];
    painter.add(Shape::line(pts, st));
}

/// Crisp crosshair / target icon for locating the currently playing episode.
pub fn draw_locate(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.32;
    let outer = size * 0.48;
    let st = Stroke::new((size * 0.11).max(1.3), color);
    painter.circle_stroke(center, r, st);
    painter.circle_filled(center, (size * 0.12).max(1.4), color);
    let inner = r + 0.4;
    painter.line_segment(
        [Pos2::new(center.x, center.y - outer), Pos2::new(center.x, center.y - inner)],
        st,
    );
    painter.line_segment(
        [Pos2::new(center.x, center.y + inner), Pos2::new(center.x, center.y + outer)],
        st,
    );
    painter.line_segment(
        [Pos2::new(center.x - outer, center.y), Pos2::new(center.x - inner, center.y)],
        st,
    );
    painter.line_segment(
        [Pos2::new(center.x + inner, center.y), Pos2::new(center.x + outer, center.y)],
        st,
    );
}

/// Crisp clock / watch-history icon for the dock navigation rail.
pub fn draw_history(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let r = size * 0.42;
    let st = Stroke::new((size * 0.095).max(1.45), color);
    // Open arc (~305 degrees) ending at upper-left for the rewind arrow head.
    let start_ang = -PI * 0.78;
    let sweep = PI * 1.72;
    let steps = 22;
    let arc: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let a = start_ang + sweep * (i as f32 / steps as f32);
            Pos2::new(center.x + a.cos() * r, center.y + a.sin() * r)
        })
        .collect();
    painter.add(Shape::line(arc, st));

    // Counter-clockwise arrowhead at the start of the arc (upper-left).
    let tip = Pos2::new(center.x + start_ang.cos() * r, center.y + start_ang.sin() * r);
    let ah = r * 0.42;
    painter.add(Shape::line(
        vec![
            Pos2::new(tip.x - ah * 0.12, tip.y - ah * 0.85),
            tip,
            Pos2::new(tip.x + ah * 0.88, tip.y + ah * 0.12),
        ],
        st,
    ));

    // Clock hands (12 o'clock and ~4 o'clock).
    painter.add(Shape::line(
        vec![
            Pos2::new(center.x, center.y - r * 0.50),
            center,
            Pos2::new(center.x + r * 0.40, center.y + r * 0.24),
        ],
        st,
    ));
}

/// Crisp folder-with-play-badge icon for the dock local-player button and empty state.
pub fn draw_local_folder(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let s = size * 0.5;
    let st = Stroke::new((size * 0.095).max(1.4), color);
    let outline = vec![
        Pos2::new(center.x - s * 0.86, center.y - s * 0.56),
        Pos2::new(center.x - s * 0.22, center.y - s * 0.56),
        Pos2::new(center.x - s * 0.04, center.y - s * 0.34),
        Pos2::new(center.x + s * 0.86, center.y - s * 0.34),
        Pos2::new(center.x + s * 0.86, center.y + s * 0.64),
        Pos2::new(center.x - s * 0.86, center.y + s * 0.64),
    ];
    painter.add(Shape::closed_line(outline, st));

    // Tiny centered play triangle inside folder body
    let tri_c = Pos2::new(center.x + s * 0.05, center.y + s * 0.16);
    let tr = s * 0.28;
    let tri = vec![
        Pos2::new(tri_c.x - tr * 0.58, tri_c.y - tr * 0.80),
        Pos2::new(tri_c.x + tr * 0.86, tri_c.y),
        Pos2::new(tri_c.x - tr * 0.58, tri_c.y + tr * 0.80),
    ];
    fill_fan(painter, tri_c, &tri, color);
}

/// Crisp stacked playlist lines icon for opening the local playlist drawer.
pub fn draw_playlist(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let s = size * 0.44;
    let st = Stroke::new((size * 0.10).max(1.6), color);
    for dy in [-0.62_f32, 0.0, 0.62] {
        let y = center.y + dy * s;
        painter.circle_filled(
            Pos2::new(center.x - s * 0.78, y),
            (size * 0.065).max(1.3),
            color,
        );
        painter.line_segment(
            [
                Pos2::new(center.x - s * 0.42, y),
                Pos2::new(center.x + s * 0.86, y),
            ],
            st,
        );
    }
}

/// Crisp up/down sort arrows icon for cycling local playlist sort order.
pub fn draw_sort_arrows(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let s = size * 0.44;
    let st = Stroke::new((size * 0.095).max(1.5), color);
    // Up arrow on left
    let lx = center.x - s * 0.40;
    painter.line_segment(
        [Pos2::new(lx, center.y + s * 0.76), Pos2::new(lx, center.y - s * 0.72)],
        st,
    );
    painter.add(Shape::line(
        vec![
            Pos2::new(lx - s * 0.34, center.y - s * 0.34),
            Pos2::new(lx, center.y - s * 0.72),
            Pos2::new(lx + s * 0.34, center.y - s * 0.34),
        ],
        st,
    ));
    // Down arrow on right
    let rx = center.x + s * 0.40;
    painter.line_segment(
        [Pos2::new(rx, center.y - s * 0.76), Pos2::new(rx, center.y + s * 0.72)],
        st,
    );
    painter.add(Shape::line(
        vec![
            Pos2::new(rx - s * 0.34, center.y + s * 0.34),
            Pos2::new(rx, center.y + s * 0.72),
            Pos2::new(rx + s * 0.34, center.y + s * 0.34),
        ],
        st,
    ));
}

/// Crisp folder outline icon for locating a file in Explorer or choosing a folder.
pub fn draw_folder_outline(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let s = size * 0.46;
    let st = Stroke::new((size * 0.095).max(1.5), color);
    let pts = vec![
        Pos2::new(center.x - s * 0.86, center.y - s * 0.56),
        Pos2::new(center.x - s * 0.22, center.y - s * 0.56),
        Pos2::new(center.x - s * 0.04, center.y - s * 0.32),
        Pos2::new(center.x + s * 0.86, center.y - s * 0.32),
        Pos2::new(center.x + s * 0.86, center.y + s * 0.64),
        Pos2::new(center.x - s * 0.86, center.y + s * 0.64),
    ];
    painter.add(Shape::closed_line(pts, st));
}
