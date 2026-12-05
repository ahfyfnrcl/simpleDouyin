//! Isolated local-video test using exactly the application's eframe/mpv path.
//! SIMPLEDOUYIN_PROBE_HWDEC=d3d11va cargo run --example interop_probe -- <local.mp4> [seconds]
#![allow(dead_code)]
#[cfg(windows)]
#[path = "../src/angle_backend.rs"]
mod angle_backend;
#[path = "../src/douyin.rs"]
mod douyin;
#[path = "../src/mpv_player.rs"]
mod mpv_player;
#[path = "../src/playback_diagnostics.rs"]
mod playback_diagnostics;
#[path = "../src/sign.rs"]
mod sign;

use eframe::{egui, glow};
use glow::HasContext;
use std::time::{Duration, Instant};

struct Probe {
    player: mpv_player::Player,
    standby: Option<mpv_player::Player>,
    path: String,
    switches: u64,
    outgoing: Option<(egui::TextureId, Instant)>,
    started: Instant,
    last_report: Instant,
    seconds: u64,
    seq: u64,
    updates: u64,
}

impl eframe::App for Probe {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.updates += 1;
        if let Some(standby) = &mut self.standby {
            standby.ensure_gl_textures(frame);
            let target = self.started.elapsed().as_secs() / 3;
            if target > self.switches && target <= 3 {
                if target == 2 {
                    // Cache miss: exercise the app's GPU snapshot blit + reload path.
                    self.player.request_snapshot();
                    self.outgoing = self
                        .player
                        .snapshot_texture_id()
                        .map(|id| (id, Instant::now()));
                    self.seq = self
                        .player
                        .load_playing("reload", &self.path, true, 0.0, 1.0, true, false, None);
                } else {
                    // Cache hit: activate the already-rendered standby texture.
                    self.outgoing = self.player.texture_id().map(|id| (id, Instant::now()));
                    std::mem::swap(&mut self.player, standby);
                    self.seq = self.player.activate(true, 0.0, 1.0, true, false, None);
                    standby.set_paused(true);
                }
                self.switches = target;
                println!(
                    "switch {target}: {}",
                    if target == 2 {
                        "snapshot/reload"
                    } else {
                        "standby activation"
                    }
                );
            }
        }
        self.player.ensure_gl_textures(frame);
        let rect = ui.max_rect();
        self.player.set_viewport_size(
            (rect.width() * ui.ctx().pixels_per_point()) as u32,
            (rect.height() * ui.ctx().pixels_per_point()) as u32,
        );
        if let Some(callback) = self.player.paint_callback(rect) {
            ui.painter().add(callback);
        }
        if let Some(standby) = &self.standby {
            let ppp = ui.ctx().pixels_per_point();
            standby.set_viewport_size((rect.width() * ppp) as u32, (rect.height() * ppp) as u32);
            if standby.needs_standby_pre_render() {
                if let Some(callback) = standby.paint_callback(rect) {
                    ui.painter().add(callback);
                }
            }
        }
        ui.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);
        if self.player.ready_aspect(self.seq).is_some() {
            if let Some(texture) = self.player.texture_id() {
                ui.painter().image(
                    texture,
                    rect,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        }
        if let Some((texture, at)) = self.outgoing {
            if at.elapsed() < Duration::from_millis(500) {
                ui.painter().image(
                    texture,
                    rect,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    egui::Color32::from_white_alpha(100),
                );
            } else {
                self.outgoing = None;
            }
        }
        if self.last_report.elapsed() >= Duration::from_secs(2) {
            self.last_report = Instant::now();
            let d = self.player.diagnostics();
            println!(
                "sample {}",
                serde_json::json!({
                    "seconds": self.started.elapsed().as_secs_f64(), "ui_updates": self.updates,
                    "render_counts": self.player.render_counts(),
                    "hwdec": d.sample.hwdec, "codec": d.sample.codec,
                    "width": d.sample.width, "height": d.sample.height, "fps": d.sample.fps,
                    "decoder_drops": d.sample.decoder_drops, "output_drops": d.sample.output_drops,
                    "init_error": d.init_error, "ready": self.player.ready_aspect(self.seq).is_some(),
                    "standby": self.standby.as_ref().map(|p| {
                        let d = p.diagnostics();
                        serde_json::json!({"hwdec": d.sample.hwdec, "init_error": d.init_error, "render_counts": p.render_counts()})
                    }),
                })
            );
        }
        if self.started.elapsed() >= Duration::from_secs(self.seconds) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }

    fn on_exit(&mut self, gl: Option<&glow::Context>) {
        if let Some(gl) = gl {
            println!("GL error before teardown: {}", unsafe { gl.get_error() });
        }
        self.player.destroy_gl(gl);
        if let Some(standby) = &self.standby {
            standby.destroy_gl(gl);
        }
    }
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    angle_backend::prepare();
    let mut args = std::env::args().skip(1);
    let path = std::path::PathBuf::from(args.next().expect("provide local video path"));
    assert!(
        path.is_file(),
        "existing local file required; network URLs not accepted"
    );
    let path = path.to_string_lossy().into_owned();
    let seconds = args.next().map(|s| s.parse().unwrap()).unwrap_or(12);
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport: egui::ViewportBuilder::default().with_inner_size([960.0, 540.0]),
        ..Default::default()
    };
    eframe::run_native(
        "simpleDouyin isolated interop probe",
        options,
        Box::new(move |cc| {
            if let Some(gl) = &cc.gl {
                unsafe {
                    println!("GL renderer: {}", gl.get_parameter_string(glow::RENDERER));
                    let extensions = gl.supported_extensions();
                    for name in ["GL_EXT_memory_object_win32", "GL_EXT_semaphore_win32"] {
                        println!("{name}: {}", extensions.contains(name));
                    }
                    #[link(name = "opengl32")]
                    unsafe extern "system" {
                        fn wglGetProcAddress(
                            name: *const std::ffi::c_char,
                        ) -> *mut std::ffi::c_void;
                    }
                    let pointer = wglGetProcAddress(c"wglGetExtensionsStringARB".as_ptr());
                    if !pointer.is_null()
                        && (pointer as usize) > 3
                        && pointer as usize != usize::MAX
                    {
                        #[link(name = "opengl32")]
                        unsafe extern "system" {
                            fn wglGetCurrentDC() -> *const std::ffi::c_void;
                        }
                        let get_extensions: unsafe extern "system" fn(
                            *const std::ffi::c_void,
                        )
                            -> *const std::ffi::c_char = std::mem::transmute(pointer);
                        let text = get_extensions(wglGetCurrentDC());
                        if !text.is_null() {
                            let text = std::ffi::CStr::from_ptr(text).to_string_lossy();
                            for name in ["WGL_NV_DX_interop", "WGL_NV_DX_interop2"] {
                                println!("{name}: {}", text.split_whitespace().any(|s| s == name));
                            }
                        }
                    }
                }
            }
            let mut player = mpv_player::Player::spawn(cc.egui_ctx.clone(), cc.gl.clone());
            let seq = player.load_playing("probe", &path, true, 0.0, 1.0, true, false, None);
            let standby = std::env::var_os("SIMPLEDOUYIN_PROBE_DUAL").map(|_| {
                let mut standby = mpv_player::Player::spawn(cc.egui_ctx.clone(), cc.gl.clone());
                standby.prewarm("standby", &path);
                standby
            });
            Ok(Box::new(Probe {
                player,
                standby,
                path,
                switches: 0,
                outgoing: None,
                started: Instant::now(),
                last_report: Instant::now(),
                seconds,
                seq,
                updates: 0,
            }))
        }),
    )
}
