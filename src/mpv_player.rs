//! libmpv hardware-accelerated OpenGL playback engine: renders decoded frames
//! directly into an OpenGL FBO texture registered with `egui_glow` (zero CPU
//! pixel readback, zero per-frame texture upload), strictly gated on
//! `START_FILE` -> `PLAYBACK_RESTART` so switching videos never flashes a stale
//! frame from the previous clip.
//!
//! Designed to run in a dual-instance active/standby pair: the standby player
//! opens the next video paused & muted, buffers ahead purely in RAM
//! (`cache-on-disk=no`), and pre-renders frame 0 into its GPU FBO so promoting
//! it to active starts playback virtually instantaneously.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use eframe::glow::{self, HasContext as _};

use crate::douyin::LoudnessMeta;
use crate::playback_diagnostics::{PlaybackDiagnostics, VideoSample};

pub const LOUDNESS_TARGET_LUFS: f32 = -16.0;

/// Globally unique load sequence shared across active & standby `MpvPlayer`
/// instances so promoting standby can never collide with a previous `load_seq`.
static NEXT_LOAD_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_global_load_seq() -> u64 {
    NEXT_LOAD_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Computes the dB gain adjustment toward `LOUDNESS_TARGET_LUFS`, clamped safely.
pub fn compute_loudness_gain_db(meta: LoudnessMeta) -> f32 {
    let mut gain_db = (LOUDNESS_TARGET_LUFS - meta.lufs).clamp(-14.0, 12.0);
    if meta.peak > 0.0 {
        let headroom = -20.0 * meta.peak.log10() - 0.5;
        if gain_db > headroom {
            // Allow modest boost with downstream soft limiter while preventing harsh clipping.
            gain_db = headroom.max(gain_db.min(3.5));
        }
    }
    gain_db
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Status {
    pub pos: f64,
    pub dur: f64,
    pub paused: bool,
    pub eof_reached: bool,
    pub stream_error: bool,
    pub load_seq: u64,
}

#[derive(Clone, Copy, Default, Debug)]
struct RenderGate {
    /// Non-zero only after `START_FILE(path == target_url)` -> `PLAYBACK_RESTART`
    /// and valid video dimensions have been observed.
    ready_seq: u64,
    src_w: u32,
    src_h: u32,
    /// Last `load_seq` actually rendered into this player's GPU FBO.
    rendered_seq: u64,
}

pub enum Command {
    Load {
        url: String,
        seq: u64,
        start_paused: bool,
        start_pos: f64,
        muted: bool,
        volume: f64,
        speed: f64,
        loop_file: bool,
        loudness_norm: bool,
        loudness: Option<LoudnessMeta>,
    },
    Activate {
        muted: bool,
        volume: f64,
        speed: f64,
        loop_file: bool,
        loudness_norm: bool,
        loudness: Option<LoudnessMeta>,
    },
    Stop,
    TogglePause,
    SetPaused(bool),
    SeekRelative(f64),
    SeekAbsolute(f64),
    SetMuted(bool),
    SetVolume(f64),
    SetSpeed(f64),
    SetLoop(bool),
    Shutdown,
}

#[cfg(target_os = "windows")]
struct UpdateNotify {
    dirty: AtomicBool,
    render_calls: AtomicU64,
    update_calls: AtomicU64,
    ctx: egui::Context,
}

#[cfg(target_os = "windows")]
struct MpvHandlePtr(*mut libmpv2_sys::mpv_handle);
#[cfg(target_os = "windows")]
unsafe impl Send for MpvHandlePtr {}

#[cfg(target_os = "windows")]
struct GlSurface {
    rctx: Option<*mut libmpv2_sys::mpv_render_context>,
    notify_ptr: *const UpdateNotify,
    fbo: Option<glow::Framebuffer>,
    tex: Option<glow::Texture>,
    tex_id: Option<egui::TextureId>,
    tex_w: u32,
    tex_h: u32,
    snap_fbo: Option<glow::Framebuffer>,
    snap_tex: Option<glow::Texture>,
    snap_tex_id: Option<egui::TextureId>,
    snap_w: u32,
    snap_h: u32,
    snap_valid: bool,
    pending_snapshot: bool,
    shrink_snap_requested: bool,
    shrink_tex_requested: bool,
}

#[cfg(target_os = "windows")]
unsafe impl Send for GlSurface {}

#[cfg(target_os = "windows")]
impl GlSurface {
    fn new_with_gl(
        handle: *mut libmpv2_sys::mpv_handle,
        gl: &glow::Context,
        notify: Arc<UpdateNotify>,
    ) -> Result<Self, String> {
        use libmpv2_sys as sys;
        use std::ffi::c_void;
        use std::ptr;

        unsafe {
            let (tex, fbo) = create_rgba_fbo(gl, 2, 2)?;
            let (snap_tex, snap_fbo) = create_rgba_fbo(gl, 2, 2)?;

            let mut gl_init = sys::mpv_opengl_init_params {
                get_proc_address: Some(win_gl_get_proc_address),
                get_proc_address_ctx: ptr::null_mut(),
            };
            let mut params = [
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
                    data: sys::MPV_RENDER_API_TYPE_OPENGL.as_ptr() as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                    data: &mut gl_init as *mut sys::mpv_opengl_init_params as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: 0,
                    data: ptr::null_mut(),
                },
            ];
            let mut rctx: *mut sys::mpv_render_context = ptr::null_mut();
            let rc = sys::mpv_render_context_create(&mut rctx, handle, params.as_mut_ptr());
            if rc < 0 || rctx.is_null() {
                gl.delete_framebuffer(fbo);
                gl.delete_texture(tex);
                gl.delete_framebuffer(snap_fbo);
                gl.delete_texture(snap_tex);
                return Err(format!("mpv_render_context_create(opengl) failed: {rc}"));
            }

            let notify_ptr = Arc::into_raw(notify);
            sys::mpv_render_context_set_update_callback(
                rctx,
                Some(mpv_update_cb),
                notify_ptr as *mut c_void,
            );

            Ok(Self {
                rctx: Some(rctx),
                notify_ptr,
                fbo: Some(fbo),
                tex: Some(tex),
                tex_id: None,
                tex_w: 2,
                tex_h: 2,
                snap_fbo: Some(snap_fbo),
                snap_tex: Some(snap_tex),
                snap_tex_id: None,
                snap_w: 2,
                snap_h: 2,
                snap_valid: false,
                pending_snapshot: false,
                shrink_snap_requested: false,
                shrink_tex_requested: false,
            })
        }
    }

    fn ensure_registered(&mut self, frame: &mut eframe::Frame) {
        if self.tex_id.is_none() {
            if let Some(tex) = self.tex {
                self.tex_id = Some(frame.register_native_glow_texture(tex));
            }
        }
        if self.snap_tex_id.is_none() {
            if let Some(stex) = self.snap_tex {
                self.snap_tex_id = Some(frame.register_native_glow_texture(stex));
            }
        }
    }

    /// Runs on the OpenGL thread inside `egui_glow::CallbackFn`.
    fn render_on_gl(
        &mut self,
        gl: &glow::Context,
        gate: &Arc<Mutex<RenderGate>>,
        viewport_w: &Arc<AtomicU32>,
        viewport_h: &Arc<AtomicU32>,
        notify: &Arc<UpdateNotify>,
    ) {
        use libmpv2_sys as sys;
        use std::ffi::c_void;
        use std::ptr;

        let Some(rctx) = self.rctx else { return };
        let (Some(fbo), Some(tex)) = (self.fbo, self.tex) else {
            return;
        };

        // 0) Reclaim idle FBO storage on the GL thread when requested.
        if self.shrink_snap_requested && !self.pending_snapshot {
            self.shrink_snap_requested = false;
            self.snap_valid = false;
            if let Some(stex) = self.snap_tex {
                if self.snap_w > 2 || self.snap_h > 2 {
                    unsafe {
                        resize_rgba_tex(gl, stex, 2, 2);
                    }
                    self.snap_w = 2;
                    self.snap_h = 2;
                }
            }
        }

        // 1) If a video-switch snapshot was requested, GPU-blit the previous live frame
        //    into `snap_fbo` before rendering the incoming video into `fbo`.
        if self.pending_snapshot {
            self.pending_snapshot = false;
            self.shrink_snap_requested = false;
            if let (Some(sfbo), Some(stex)) = (self.snap_fbo, self.snap_tex) {
                let prev_rendered = gate.lock().map(|g| g.rendered_seq).unwrap_or(0);
                if prev_rendered != 0 && self.tex_w > 2 && self.tex_h > 2 {
                    unsafe {
                        let prev_draw_fb = gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING);
                        let prev_read_fb = gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING);
                        gl.disable(glow::SCISSOR_TEST);
                        if self.snap_w != self.tex_w || self.snap_h != self.tex_h {
                            resize_rgba_tex(gl, stex, self.tex_w, self.tex_h);
                            self.snap_w = self.tex_w;
                            self.snap_h = self.tex_h;
                        }
                        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(sfbo));
                        gl.blit_framebuffer(
                            0,
                            0,
                            self.tex_w as i32,
                            self.tex_h as i32,
                            0,
                            0,
                            self.snap_w as i32,
                            self.snap_h as i32,
                            glow::COLOR_BUFFER_BIT,
                            glow::NEAREST,
                        );
                        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, fb_from_i32(prev_draw_fb));
                        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, fb_from_i32(prev_read_fb));
                    }
                    self.snap_valid = true;
                }
            }
        }

        // 2) Gate on `START_FILE` -> `PLAYBACK_RESTART` so stale frames are never rendered.
        let g = gate.lock().map(|g| *g).unwrap_or_default();
        if self.shrink_tex_requested {
            self.shrink_tex_requested = false;
            if g.ready_seq == 0 && (self.tex_w > 2 || self.tex_h > 2) {
                unsafe {
                    resize_rgba_tex(gl, tex, 2, 2);
                }
                self.tex_w = 2;
                self.tex_h = 2;
            }
        }
        if g.ready_seq == 0 || g.src_w == 0 || g.src_h == 0 {
            return;
        }

        let max_w = viewport_w.load(Ordering::Relaxed);
        let max_h = viewport_h.load(Ordering::Relaxed);
        let (rw, rh) = compute_render_size(g.src_w, g.src_h, max_w, max_h);

        let dirty = notify.dirty.swap(false, Ordering::AcqRel);
        // Probe-only A/B switch to quantify the old notification-as-frame rule.
        #[cfg(feature = "interop-probe")]
        let legacy_dirty = std::env::var_os("SIMPLEDOUYIN_PROBE_LEGACY_DIRTY").is_some();
        #[cfg(not(feature = "interop-probe"))]
        let legacy_dirty = false;
        notify.update_calls.fetch_add(1, Ordering::Relaxed);
        let flags = unsafe { sys::mpv_render_context_update(rctx) };
        let has_new_frame =
            (flags & sys::mpv_render_update_flag_MPV_RENDER_UPDATE_FRAME as u64) != 0;
        let need_render =
            has_new_frame || (legacy_dirty && dirty) || g.rendered_seq != g.ready_seq || self.tex_w != rw || self.tex_h != rh;
        if !need_render {
            return;
        }

        unsafe {
            let prev_draw_fb = gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING);
            let prev_read_fb = gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING);

            gl.disable(glow::SCISSOR_TEST);
            if self.tex_w != rw || self.tex_h != rh {
                resize_rgba_tex(gl, tex, rw, rh);
                self.tex_w = rw;
                self.tex_h = rh;
            }

            let mut mpv_fbo = sys::mpv_opengl_fbo {
                fbo: fbo.0.get() as std::os::raw::c_int,
                w: rw as std::os::raw::c_int,
                h: rh as std::os::raw::c_int,
                internal_format: glow::RGBA8 as std::os::raw::c_int,
            };
            // FLIP_Y = 0 writes video top to row 0 (OpenGL texture v=0), matching egui's top-left UV (0, 0).
            let mut flip_y: std::os::raw::c_int = 0;
            let mut block_for_target: std::os::raw::c_int = 0;
            let mut render_params = [
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_FBO,
                    data: &mut mpv_fbo as *mut sys::mpv_opengl_fbo as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_FLIP_Y,
                    data: &mut flip_y as *mut std::os::raw::c_int as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                    data: &mut block_for_target as *mut std::os::raw::c_int as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: 0,
                    data: ptr::null_mut(),
                },
            ];

            notify.render_calls.fetch_add(1, Ordering::Relaxed);
            let rc = sys::mpv_render_context_render(rctx, render_params.as_mut_ptr());
            if rc >= 0 {
                sys::mpv_render_context_report_swap(rctx);
                if let Ok(mut guard) = gate.lock() {
                    if guard.ready_seq == g.ready_seq {
                        guard.rendered_seq = g.ready_seq;
                    }
                }
            } else {
                eprintln!("mpv: opengl render failed ({rc})");
            }

            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, fb_from_i32(prev_draw_fb));
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, fb_from_i32(prev_read_fb));
        }
    }

    fn destroy(&mut self, gl: Option<&glow::Context>) {
        use libmpv2_sys as sys;
        use std::ptr;

        if let Some(rctx) = self.rctx.take() {
            unsafe {
                sys::mpv_render_context_set_update_callback(rctx, None, ptr::null_mut());
                sys::mpv_render_context_free(rctx);
            }
        }
        if !self.notify_ptr.is_null() {
            unsafe {
                drop(Arc::from_raw(self.notify_ptr));
            }
            self.notify_ptr = ptr::null();
        }
        if let Some(gl) = gl {
            unsafe {
                if let Some(fbo) = self.fbo.take() {
                    gl.delete_framebuffer(fbo);
                }
                if let Some(sfbo) = self.snap_fbo.take() {
                    gl.delete_framebuffer(sfbo);
                }
                // Only delete textures if they were never handed off to egui_glow::Painter.
                if self.tex_id.is_none() {
                    if let Some(tex) = self.tex.take() {
                        gl.delete_texture(tex);
                    }
                }
                if self.snap_tex_id.is_none() {
                    if let Some(stex) = self.snap_tex.take() {
                        gl.delete_texture(stex);
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn fb_from_i32(id: i32) -> Option<glow::Framebuffer> {
    std::num::NonZeroU32::new(id.max(0) as u32).map(glow::NativeFramebuffer)
}

#[cfg(target_os = "windows")]
unsafe fn create_rgba_fbo(
    gl: &glow::Context,
    w: u32,
    h: u32,
) -> Result<(glow::Texture, glow::Framebuffer), String> {
    let prev_draw_fb = unsafe { gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) };
    let tex = unsafe { gl.create_texture() }.map_err(|e| format!("gl create_texture: {e}"))?;
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            w as i32,
            h as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
    }

    let fbo = unsafe { gl.create_framebuffer() }.map_err(|e| format!("gl create_framebuffer: {e}"))?;
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(tex),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, fb_from_i32(prev_draw_fb));
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_framebuffer(fbo);
            gl.delete_texture(tex);
            return Err(format!("gl FBO incomplete: 0x{status:x}"));
        }
    }
    Ok((tex, fbo))
}

#[cfg(target_os = "windows")]
unsafe fn resize_rgba_tex(gl: &glow::Context, tex: glow::Texture, w: u32, h: u32) {
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            w as i32,
            h as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
    }
}

#[cfg(target_os = "windows")]
unsafe extern "C" fn mpv_update_cb(cb_ctx: *mut std::ffi::c_void) {
    if !cb_ctx.is_null() {
        let notify = unsafe { &*(cb_ctx as *const UpdateNotify) };
        notify.dirty.store(true, Ordering::Release);
        // egui's `request_repaint()` (Duration::ZERO) sets `viewport.repaint.outstanding = 1`,
        // forcing two full UI passes per video frame (~48/s for 24fps video). A 1ns non-zero
        // delay still wakes the event loop immediately while requesting a single pass.
        notify.ctx.request_repaint_after(Duration::from_nanos(1));
    }
}

#[cfg(target_os = "windows")]
unsafe extern "C" fn win_gl_get_proc_address(
    _ctx: *mut std::ffi::c_void,
    name: *const std::os::raw::c_char,
) -> *mut std::ffi::c_void {
    #[link(name = "opengl32")]
    unsafe extern "system" {
        fn wglGetProcAddress(lpszProc: *const std::os::raw::c_char) -> *mut std::ffi::c_void;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleA(lpModuleName: *const std::os::raw::c_char) -> *mut std::ffi::c_void;
        fn GetProcAddress(
            hModule: *mut std::ffi::c_void,
            lpProcName: *const std::os::raw::c_char,
        ) -> *mut std::ffi::c_void;
    }
    if name.is_null() {
        return std::ptr::null_mut();
    }
    if let Some(address) = unsafe { crate::angle_backend::get_proc(name) } {
        return address;
    }
    let p = unsafe { wglGetProcAddress(name) };
    let addr = p as usize;
    if addr != 0 && addr != 1 && addr != 2 && addr != 3 && addr != usize::MAX {
        return p;
    }
    let gl_mod = unsafe { GetModuleHandleA(c"opengl32.dll".as_ptr()) };
    if gl_mod.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { GetProcAddress(gl_mod, name) }
}

pub struct Player {
    commands: Sender<Command>,
    status: Arc<Mutex<Status>>,
    diagnostics: Arc<Mutex<PlaybackDiagnostics>>,
    gate: Arc<Mutex<RenderGate>>,
    viewport_w: Arc<AtomicU32>,
    viewport_h: Arc<AtomicU32>,
    #[cfg(target_os = "windows")]
    notify: Arc<UpdateNotify>,
    #[cfg(target_os = "windows")]
    surface: Arc<Mutex<Option<GlSurface>>>,
    next_seq: u64,
    current_url: String,
    current_id: String,
}

impl Player {
    pub fn spawn(ctx: egui::Context, gl: Option<Arc<glow::Context>>) -> Self {
        Self::spawn_inner(ctx, gl, false)
    }

    /// Spawns a lightweight audio-only mpv instance (`vo=null`, `vid=no`, no
    /// OpenGL context or FBOs) for photo-album background music playback and
    /// pre-warming so `player` + `standby` remain dedicated to video/Live Photo.
    pub fn spawn_audio_only(ctx: egui::Context) -> Self {
        Self::spawn_inner(ctx, None, true)
    }

    fn spawn_inner(ctx: egui::Context, gl: Option<Arc<glow::Context>>, audio_only: bool) -> Self {
        let (cmd_tx, cmd_rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let diagnostics = Arc::new(Mutex::new(PlaybackDiagnostics::default()));
        if !audio_only {
            if let Some(gl) = gl.as_deref() {
                diagnostics.lock().unwrap().gl_renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };
            }
            #[cfg(target_os = "windows")]
            if let Some(note) = crate::angle_backend::startup_note() {
                diagnostics.lock().unwrap().log(note);
            }
        }
        let gate = Arc::new(Mutex::new(RenderGate::default()));
        let viewport_w = Arc::new(AtomicU32::new(1280));
        let viewport_h = Arc::new(AtomicU32::new(720));

        #[cfg(target_os = "windows")]
        let notify = Arc::new(UpdateNotify {
            dirty: AtomicBool::new(false),
            render_calls: AtomicU64::new(0),
            update_calls: AtomicU64::new(0),
            ctx: ctx.clone(),
        });

        #[cfg(target_os = "windows")]
        let surface = {
            match init_mpv_handle(&diagnostics, audio_only) {
                Ok(handle) => {
                    let surf = if audio_only {
                        None
                    } else {
                        match gl.as_deref() {
                            Some(gl_ctx) => match GlSurface::new_with_gl(handle, gl_ctx, Arc::clone(&notify)) {
                                Ok(s) => Some(s),
                                Err(e) => {
                                    diagnostics.lock().unwrap().init_error = Some(e);
                                    None
                                }
                            },
                            None => {
                                diagnostics.lock().unwrap().init_error = Some("没有可用的 OpenGL 上下文".into());
                                None
                            }
                        }
                    };
                    let handle_ptr = MpvHandlePtr(handle);
                    let shared_status = Arc::clone(&status);
                    let shared_diagnostics = Arc::clone(&diagnostics);
                    let shared_gate = Arc::clone(&gate);
                    let worker_ctx = ctx.clone();
                    thread::spawn(move || {
                        run_worker(
                            handle_ptr,
                            cmd_rx,
                            shared_status,
                            shared_diagnostics,
                            shared_gate,
                            worker_ctx,
                            audio_only,
                        );
                    });
                    Arc::new(Mutex::new(surf))
                }
                Err(e) => {
                    diagnostics.lock().unwrap().init_error = Some(e);
                    Arc::new(Mutex::new(None))
                }
            }
        };

        #[cfg(not(target_os = "windows"))]
        {
            let _ = (cmd_rx, gl, ctx, audio_only);
        }

        Self {
            commands: cmd_tx,
            status,
            diagnostics,
            gate,
            viewport_w,
            viewport_h,
            #[cfg(target_os = "windows")]
            notify,
            #[cfg(target_os = "windows")]
            surface,
            next_seq: 0,
            current_url: String::new(),
            current_id: String::new(),
        }
    }

    /// Registers this player's GPU FBO textures with `egui_glow` once.
    pub fn ensure_gl_textures(&self, frame: &mut eframe::Frame) {
        #[cfg(target_os = "windows")]
        if let Ok(mut guard) = self.surface.lock() {
            if let Some(s) = guard.as_mut() {
                s.ensure_registered(frame);
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = frame;
    }

    /// Requests a GPU-to-GPU snapshot blit of the currently displayed frame before
    /// the next video overwrites the live FBO (used for smooth slide transitions).
    pub fn request_snapshot(&self) {
        #[cfg(target_os = "windows")]
        if let Ok(mut guard) = self.surface.lock() {
            if let Some(s) = guard.as_mut() {
                s.pending_snapshot = true;
                s.shrink_snap_requested = false;
            }
        }
    }

    /// Marks the snapshot FBO unused and schedules a 2x2 shrink on the next GL pass.
    pub fn release_snapshot(&self) {
        #[cfg(target_os = "windows")]
        if let Ok(mut guard) = self.surface.lock() {
            if let Some(s) = guard.as_mut() {
                s.pending_snapshot = false;
                s.snap_valid = false;
                if s.snap_w > 2 || s.snap_h > 2 {
                    s.shrink_snap_requested = true;
                }
            }
        }
    }

    /// True when this player has deferred FBO shrink work waiting for a GL pass.
    pub fn needs_gl_maintenance(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.surface
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.shrink_snap_requested || s.shrink_tex_requested))
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "windows"))]
        false
    }

    /// Returns the `egui::TextureId` of this player's live GPU FBO texture.
    pub fn texture_id(&self) -> Option<egui::TextureId> {
        #[cfg(target_os = "windows")]
        {
            self.surface
                .lock()
                .ok()
                .and_then(|g| g.as_ref().and_then(|s| s.tex_id))
        }
        #[cfg(not(target_os = "windows"))]
        None
    }

    /// Returns the `egui::TextureId` of the GPU snapshot FBO texture (if valid or pending).
    pub fn snapshot_texture_id(&self) -> Option<egui::TextureId> {
        #[cfg(target_os = "windows")]
        {
            self.surface.lock().ok().and_then(|g| {
                g.as_ref()
                    .filter(|s| s.snap_valid || s.pending_snapshot)
                    .and_then(|s| s.snap_tex_id)
            })
        }
        #[cfg(not(target_os = "windows"))]
        None
    }

    /// Returns `(aspect_ratio)` when this player has passed the two-phase load barrier for `seq`.
    pub fn ready_aspect(&self, seq: u64) -> Option<f32> {
        if seq == 0 {
            return None;
        }
        let g = self.gate.lock().ok()?;
        if g.ready_seq == seq && g.src_w > 0 && g.src_h > 0 {
            Some(g.src_w as f32 / g.src_h as f32)
        } else {
            None
        }
    }

    /// True if a pre-warmed standby player has passed the load barrier and hasn't rendered frame 0 yet.
    pub fn needs_standby_pre_render(&self) -> bool {
        self.gate
            .lock()
            .map(|g| g.ready_seq != 0 && g.src_w > 0 && g.src_h > 0 && g.rendered_seq != g.ready_seq)
            .unwrap_or(false)
    }

    /// Creates an `egui::PaintCallback` that renders the latest mpv frame into this
    /// player's GPU FBO on the OpenGL thread (runs strictly before `painter.image`).
    pub fn paint_callback(&self, rect: egui::Rect) -> Option<egui::PaintCallback> {
        #[cfg(target_os = "windows")]
        {
            let surface = Arc::clone(&self.surface);
            let gate = Arc::clone(&self.gate);
            let vw = Arc::clone(&self.viewport_w);
            let vh = Arc::clone(&self.viewport_h);
            let notify = Arc::clone(&self.notify);
            Some(egui::PaintCallback {
                rect,
                callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |_info, painter| {
                    if let Ok(mut guard) = surface.lock() {
                        if let Some(s) = guard.as_mut() {
                            s.render_on_gl(painter.gl(), &gate, &vw, &vh, &notify);
                        }
                    }
                })),
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = rect;
            None
        }
    }

    /// Frees the OpenGL render context and FBOs cleanly on exit (must run on GL thread).
    pub fn destroy_gl(&self, gl: Option<&glow::Context>) {
        #[cfg(target_os = "windows")]
        if let Ok(mut guard) = self.surface.lock() {
            if let Some(mut s) = guard.take() {
                s.destroy(gl);
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = gl;
        let _ = self.commands.send(Command::Shutdown);
    }

    /// Lifetime callback checks and actual render calls, for isolated probes.
    #[allow(dead_code)]
    pub fn render_counts(&self) -> (u64, u64) {
        #[cfg(target_os = "windows")]
        { (self.notify.update_calls.load(Ordering::Relaxed), self.notify.render_calls.load(Ordering::Relaxed)) }
        #[cfg(not(target_os = "windows"))]
        { (0, 0) }
    }

    pub fn diagnostics(&self) -> PlaybackDiagnostics {
        self.diagnostics.lock().map(|d| d.clone()).unwrap_or_default()
    }

    pub fn decode_label(&self) -> String {
        self.diagnostics.lock().map(|d| d.sample.decode_label()).unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn load_playing(
        &mut self,
        id: &str,
        url: &str,
        muted: bool,
        volume: f64,
        speed: f64,
        loop_file: bool,
        loudness_norm: bool,
        loudness: Option<LoudnessMeta>,
    ) -> u64 {
        self.load_inner(
            id,
            url,
            false,
            0.0,
            muted,
            volume,
            speed,
            loop_file,
            loudness_norm,
            loudness,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn load_at(
        &mut self,
        id: &str,
        url: &str,
        start_pos: f64,
        start_paused: bool,
        muted: bool,
        volume: f64,
        speed: f64,
        loop_file: bool,
        loudness_norm: bool,
        loudness: Option<LoudnessMeta>,
    ) -> u64 {
        self.load_inner(
            id,
            url,
            start_paused,
            start_pos,
            muted,
            volume,
            speed,
            loop_file,
            loudness_norm,
            loudness,
        )
    }

    pub fn prewarm(&mut self, id: &str, url: &str) -> u64 {
        self.load_inner(id, url, true, 0.0, true, 0.0, 1.0, true, false, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn load_inner(
        &mut self,
        id: &str,
        url: &str,
        start_paused: bool,
        start_pos: f64,
        muted: bool,
        volume: f64,
        speed: f64,
        loop_file: bool,
        loudness_norm: bool,
        loudness: Option<LoudnessMeta>,
    ) -> u64 {
        let seq = next_global_load_seq();
        self.next_seq = seq;
        self.diagnostics.lock().unwrap().reset(seq);
        self.current_id = id.to_string();
        self.current_url = url.to_string();
        if let Ok(mut g) = self.gate.lock() {
            g.ready_seq = 0;
            g.src_w = 0;
            g.src_h = 0;
        }
        if let Ok(mut s) = self.status.lock() {
            s.pos = if start_pos > 0.2 { start_pos } else { 0.0 };
            s.dur = 0.0;
            s.paused = start_paused;
            s.eof_reached = false;
            s.stream_error = false;
            s.load_seq = seq;
        }
        #[cfg(target_os = "windows")]
        if let Ok(mut guard) = self.surface.lock() {
            if let Some(s) = guard.as_mut() {
                s.shrink_tex_requested = false;
            }
        }
        let _ = self.commands.send(Command::Load {
            url: url.to_string(),
            seq,
            start_paused,
            start_pos: start_pos.max(0.0),
            muted,
            volume,
            speed,
            loop_file,
            loudness_norm,
            loudness,
        });
        seq
    }

    /// Promotes a pre-warmed standby player to active playback immediately.
    pub fn activate(
        &self,
        muted: bool,
        volume: f64,
        speed: f64,
        loop_file: bool,
        loudness_norm: bool,
        loudness: Option<LoudnessMeta>,
    ) -> u64 {
        if let Ok(mut s) = self.status.lock() {
            s.paused = false;
            s.eof_reached = false;
            s.stream_error = false;
            s.load_seq = self.next_seq;
        }
        let _ = self.commands.send(Command::Activate {
            muted,
            volume: volume.clamp(0.0, 100.0),
            speed: speed.clamp(0.25, 4.0),
            loop_file,
            loudness_norm,
            loudness,
        });
        self.next_seq
    }

    pub fn stop(&mut self) {
        self.diagnostics.lock().unwrap().reset(0);
        self.current_id.clear();
        self.current_url.clear();
        if let Ok(mut g) = self.gate.lock() {
            g.ready_seq = 0;
            g.src_w = 0;
            g.src_h = 0;
            g.rendered_seq = 0;
        }
        #[cfg(target_os = "windows")]
        if let Ok(mut guard) = self.surface.lock() {
            if let Some(s) = guard.as_mut() {
                s.pending_snapshot = false;
                s.snap_valid = false;
                if s.snap_w > 2 || s.snap_h > 2 {
                    s.shrink_snap_requested = true;
                }
                if s.tex_w > 2 || s.tex_h > 2 {
                    s.shrink_tex_requested = true;
                }
            }
        }
        if let Ok(mut s) = self.status.lock() {
            s.stream_error = false;
            s.eof_reached = false;
        }
        let _ = self.commands.send(Command::Stop);
    }

    pub fn has_stream_error(&self) -> bool {
        self.status
            .lock()
            .map(|s| s.stream_error)
            .unwrap_or(false)
    }

    pub fn current_id(&self) -> &str {
        &self.current_id
    }

    pub fn current_url(&self) -> &str {
        &self.current_url
    }

    pub fn set_viewport_size(&self, w: u32, h: u32) {
        self.viewport_w.store(w.clamp(320, 3840), Ordering::Relaxed);
        self.viewport_h.store(h.clamp(240, 2160), Ordering::Relaxed);
    }

    pub fn toggle_pause(&self) {
        let _ = self.commands.send(Command::TogglePause);
    }
    pub fn set_paused(&self, paused: bool) {
        let _ = self.commands.send(Command::SetPaused(paused));
    }
    pub fn seek_relative(&self, secs: f64) {
        let _ = self.commands.send(Command::SeekRelative(secs));
    }
    pub fn seek_absolute(&self, secs: f64) {
        let _ = self.commands.send(Command::SeekAbsolute(secs));
    }
    pub fn set_muted(&self, muted: bool) {
        let _ = self.commands.send(Command::SetMuted(muted));
    }
    pub fn set_volume(&self, volume: f64) {
        let _ = self.commands.send(Command::SetVolume(volume.clamp(0.0, 100.0)));
    }
    pub fn set_speed(&self, speed: f64) {
        let _ = self.commands.send(Command::SetSpeed(speed.clamp(0.25, 4.0)));
    }
    pub fn set_loop(&self, enabled: bool) {
        let _ = self.commands.send(Command::SetLoop(enabled));
    }
    pub fn status(&self) -> Status {
        *self.status.lock().expect("status lock")
    }
}

fn compute_render_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (640, 360);
    }
    let scale = (max_w as f32 / src_w as f32)
        .min(max_h as f32 / src_h as f32)
        .min(1.0);
    let rw = ((src_w as f32 * scale).round() as u32).max(64) & !1;
    let rh = ((src_h as f32 * scale).round() as u32).max(64) & !1;
    (rw.max(64), rh.max(64))
}

#[cfg(target_os = "windows")]
fn init_mpv_handle(
    diagnostics: &Mutex<PlaybackDiagnostics>,
    audio_only: bool,
) -> Result<*mut libmpv2_sys::mpv_handle, String> {
    use libmpv2_sys as sys;
    use std::ffi::CString;

    unsafe {
        let handle = sys::mpv_create();
        if handle.is_null() {
            return Err("mpv_create returned null".into());
        }

        let set = |name: &str, value: &str| {
            let n = CString::new(name).unwrap();
            let v = CString::new(value).unwrap();
            let rc = sys::mpv_set_option_string(handle, n.as_ptr(), v.as_ptr());
            if rc < 0 {
                diagnostics.lock().unwrap().log(&format!("mpv: option {name} rejected ({rc})"));
            }
        };
        set("terminal", "no");
        #[cfg(feature = "interop-probe")]
        let probe_hwdec = (!audio_only)
            .then(|| std::env::var("SIMPLEDOUYIN_PROBE_HWDEC").ok())
            .flatten();
        #[cfg(not(feature = "interop-probe"))]
        let probe_hwdec: Option<String> = None;

        if audio_only {
            set("vo", "null");
            set("vid", "no");
        } else {
            set("vo", "libmpv");
            // Opt-in experiment only; ordinary launches retain the safe default.
            let hwdec = probe_hwdec.as_deref().filter(|value|
                matches!(*value, "auto-safe" | "d3d11va" | "dxva2" | "nvdec" | "no")
            ).unwrap_or("auto-safe");
            set("hwdec", hwdec);
            #[cfg(feature = "interop-probe")]
            let probe_interop = std::env::var("SIMPLEDOUYIN_PROBE_INTEROP").ok();
            #[cfg(not(feature = "interop-probe"))]
            let probe_interop: Option<String> = None;
            let explicit_interop = probe_interop.as_deref().filter(|value|
                matches!(*value, "auto" | "d3d11va" | "d3d11-egl" | "dxva2-dxinterop" | "cuda" | "no")
            );
            let default_interop = {
                let gl_renderer = diagnostics.lock().unwrap().gl_renderer.clone();
                if crate::angle_backend::is_current() && is_hardware_d3d11_angle_renderer(&gl_renderer) {
                    "d3d11-egl"
                } else {
                    if crate::angle_backend::is_current() {
                        diagnostics.lock().unwrap().log(&format!(
                            "angle: renderer '{gl_renderer}' is not hardware Direct3D11; keeping gpu-hwdec-interop=auto"
                        ));
                    }
                    "auto"
                }
            };
            let interop = explicit_interop.unwrap_or(default_interop);
            set("gpu-hwdec-interop", interop);
            // Disable dumb mode explicitly (auto still enters dumb mode with bilinear/no-dither),
            // because pass_render_frame_dumb drops D3D11VA coded-width cropping on d3d11-egl
            // and exposes right-edge green padding / horizontal squash. Keep all other lightweight
            // options so 4K60 stays fast on integrated GPUs.
            set("gpu-dumb-mode", "no");
            set("scale", "bilinear");
            set("cscale", "bilinear");
            set("dscale", "bilinear");
            set("dither-depth", "no");
            set("deband", "no");
            set("correct-downscaling", "no");
            set("sigmoid-upscaling", "no");
            set("fbo-format", "rgba8");
        }
        set("audio-display", "no");
        set("keep-open", "yes");
        set("loop-file", "inf");
        set("idle", "yes");
        set("osc", "no");
        set("cache", "yes");
        set("cache-on-disk", "no");
        if audio_only {
            set("demuxer-max-bytes", "8MiB");
            set("demuxer-max-back-bytes", "2MiB");
            set("demuxer-readahead-secs", "15");
        } else {
            set("demuxer-max-bytes", "48MiB");
            set("demuxer-max-back-bytes", "12MiB");
            set("demuxer-readahead-secs", "20");
        }
        set(
            "stream-lavf-o",
            "reconnect=1,reconnect_streamed=1,reconnect_on_network_error=1,reconnect_delay_max=3",
        );
        set(
            "http-header-fields",
            "Referer: https://www.douyin.com/,User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        );
        set("volume", "70");

        let log_level = if probe_hwdec.is_some() { c"v" } else { c"warn" };
        let log_rc = sys::mpv_request_log_messages(handle, log_level.as_ptr());
        if log_rc < 0 {
            diagnostics.lock().unwrap().log(&format!("无法订阅 mpv 警告日志 ({log_rc})"));
        }
        let rc = sys::mpv_initialize(handle);
        if rc < 0 {
            sys::mpv_terminate_destroy(handle);
            return Err(format!("mpv_initialize failed: {rc}"));
        }
        Ok(handle)
    }
}

#[cfg(target_os = "windows")]
unsafe fn sample_video_diagnostics(handle: *mut libmpv2_sys::mpv_handle) -> VideoSample {
    use libmpv2_sys as sys;
    use std::ffi::{CStr, c_void};
    // Property unavailability is represented by None, never by a stale/zero value.
    let text = |name: &CStr| unsafe {
        let raw = sys::mpv_get_property_string(handle, name.as_ptr());
        if raw.is_null() { return None; }
        let value = CStr::from_ptr(raw).to_string_lossy().into_owned();
        sys::mpv_free(raw as *mut c_void);
        Some(value)
    };
    let integer = |name: &CStr| unsafe {
        let mut value = 0i64;
        (sys::mpv_get_property(handle, name.as_ptr(), sys::mpv_format_MPV_FORMAT_INT64,
            &mut value as *mut i64 as *mut c_void) >= 0).then_some(value)
    };
    let double = |name: &CStr| unsafe {
        let mut value = 0f64;
        let rc = sys::mpv_get_property(handle, name.as_ptr(), sys::mpv_format_MPV_FORMAT_DOUBLE,
            &mut value as *mut f64 as *mut c_void);
        (rc >= 0 && value.is_finite() && value > 0.0).then_some(value)
    };
    VideoSample {
        hwdec: text(c"hwdec-current"),
        codec: text(c"video-format"),
        width: integer(c"width"),
        height: integer(c"height"),
        fps: double(c"container-fps").or_else(|| double(c"estimated-vf-fps")),
        decoder_drops: integer(c"decoder-frame-drop-count"),
        output_drops: integer(c"frame-drop-count"),
    }
}

#[cfg(target_os = "windows")]
fn run_worker(
    handle_ptr: MpvHandlePtr,
    commands: Receiver<Command>,
    status: Arc<Mutex<Status>>,
    diagnostics: Arc<Mutex<PlaybackDiagnostics>>,
    gate: Arc<Mutex<RenderGate>>,
    ctx: egui::Context,
    audio_only: bool,
) {
    use libmpv2_sys as sys;
    use std::ffi::{CString, c_void};
    use std::ptr;

    let handle = handle_ptr.0;

    unsafe {
        let prop = |name: &str| CString::new(name).unwrap();
        let c_dwidth = prop("dwidth");
        let c_dheight = prop("dheight");
        let c_pos = prop("time-pos");
        let c_dur = prop("duration");
        let c_start = prop("start");
        let c_none = prop("none");
        let c_pause = prop("pause");
        let c_eof = prop("eof-reached");
        let c_mute = prop("mute");
        let c_volume = prop("volume");
        let c_speed = prop("speed");
        let c_loop = prop("loop-file");
        let c_af = prop("af");
        let c_path = prop("path");
        let c_playlist0_id = prop("playlist/0/id");
        let c_idle_active = prop("idle-active");
        let c_demux_max = prop("demuxer-max-bytes");
        let c_demux_back = prop("demuxer-max-back-bytes");
        let c_demux_ahead = prop("demuxer-readahead-secs");
        let c_active_max = prop(if audio_only { "8MiB" } else { "48MiB" });
        let c_active_back = prop(if audio_only { "2MiB" } else { "12MiB" });
        let c_active_ahead = prop(if audio_only { "15" } else { "20" });
        let c_standby_max = prop(if audio_only { "4MiB" } else { "16MiB" });
        let c_standby_back = prop(if audio_only { "1MiB" } else { "2MiB" });
        let c_standby_ahead = prop("8");
        let c_yes = prop("yes");
        let c_no = prop("no");
        let c_inf = prop("inf");
        let c_empty = prop("");

        let apply_demuxer_budget = |standby_mode: bool| {
            let (max_b, back_b, ahead_s) = if standby_mode {
                (&c_standby_max, &c_standby_back, &c_standby_ahead)
            } else {
                (&c_active_max, &c_active_back, &c_active_ahead)
            };
            let _ = sys::mpv_set_property_string(handle, c_demux_max.as_ptr(), max_b.as_ptr());
            let _ = sys::mpv_set_property_string(handle, c_demux_back.as_ptr(), back_b.as_ptr());
            let _ = sys::mpv_set_property_string(handle, c_demux_ahead.as_ptr(), ahead_s.as_ptr());
        };

        let apply_loudness = |enabled: bool, meta: Option<LoudnessMeta>| {
            if !enabled {
                let _ = sys::mpv_set_property_string(handle, c_af.as_ptr(), c_empty.as_ptr());
                return;
            }
            if let Some(m) = meta {
                let gain_db = compute_loudness_gain_db(m);
                let primary = CString::new(format!(
                    "lavfi=[volume={gain_db:.2}dB,alimiter=limit=0.95:attack=5:release=50]"
                ))
                .unwrap();
                let rc = sys::mpv_set_property_string(handle, c_af.as_ptr(), primary.as_ptr());
                if rc < 0 {
                    let fallback = CString::new(format!("lavfi=[volume={gain_db:.2}dB]")).unwrap();
                    let _ = sys::mpv_set_property_string(handle, c_af.as_ptr(), fallback.as_ptr());
                }
            } else {
                let dyn_af =
                    CString::new("lavfi=[dynaudnorm=f=100:g=5:p=0.90:m=5.0:r=0.5]").unwrap();
                let rc = sys::mpv_set_property_string(handle, c_af.as_ptr(), dyn_af.as_ptr());
                if rc < 0 {
                    let _ = sys::mpv_set_property_string(handle, c_af.as_ptr(), c_empty.as_ptr());
                }
            }
        };

        let mut src_w = 0i64;
        let mut src_h = 0i64;
        let mut current_seq = 0u64;
        let mut target_url = String::new();
        let mut expected_entry_id = 0i64;
        let mut target_entry_id = 0i64;
        let mut last_seen_entry_id = 0i64;
        let mut want_loop_file = true;
        let mut started_target = false;
        let mut playback_ready = false;
        let mut stream_error = false;
        let mut is_standby = true;
        let mut paused_for_poll = true;
        let mut pending_command = None;
        let mut loaded_at = Instant::now();
        let mut last_status = Instant::now();
        let mut last_diagnostics = Instant::now();

        loop {
            while let Some(command) = pending_command.take().or_else(|| commands.try_recv().ok()) {
                match command {
                    Command::Shutdown => {
                        sys::mpv_terminate_destroy(handle);
                        return;
                    }
                    Command::Load {
                        url,
                        seq,
                        start_paused,
                        start_pos,
                        muted,
                        mut volume,
                        mut speed,
                        loop_file,
                        loudness_norm,
                        loudness,
                    } => {
                        let start_val = if start_pos > 0.2 {
                            CString::new(format!("{start_pos:.3}")).unwrap()
                        } else {
                            c_none.clone()
                        };
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_start.as_ptr(),
                            start_val.as_ptr(),
                        );
                        // Apply mute/pause BEFORE loadfile so demoting an active
                        // player to standby silences it immediately.
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_mute.as_ptr(),
                            if muted { c_yes.as_ptr() } else { c_no.as_ptr() },
                        );
                        let mut pflag = if start_paused { 1i32 } else { 0i32 };
                        let _ = sys::mpv_set_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut pflag as *mut i32 as *mut c_void,
                        );
                        apply_demuxer_budget(start_paused);
                        // Always apply loop-file, speed, and volume even when starting paused
                        // (e.g. switching to a Live Photo while paused) so unpausing never
                        // inherits stale loop/speed settings from a previous video.
                        let _ = sys::mpv_set_property(
                            handle,
                            c_volume.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_DOUBLE,
                            &mut volume as *mut f64 as *mut c_void,
                        );
                        let _ = sys::mpv_set_property(
                            handle,
                            c_speed.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_DOUBLE,
                            &mut speed as *mut f64 as *mut c_void,
                        );
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_loop.as_ptr(),
                            if loop_file { c_inf.as_ptr() } else { c_no.as_ptr() },
                        );
                        if !start_paused {
                            apply_loudness(loudness_norm, loudness);
                        } else {
                            apply_loudness(false, None);
                        }

                        let prev_expected_entry_id = expected_entry_id;
                        let mut args = [
                            CString::new("loadfile").unwrap().into_raw(),
                            CString::new(url.as_str()).unwrap().into_raw(),
                            CString::new("replace").unwrap().into_raw(),
                            ptr::null_mut(),
                        ];
                        let rc = sys::mpv_command(handle, args.as_mut_ptr() as *mut *const i8);
                        if rc < 0 {
                            diagnostics.lock().unwrap().log(&format!("mpv: loadfile failed ({rc})"));
                        }
                        for a in args.iter().take(3) {
                            drop(CString::from_raw(*a));
                        }
                        let mut next_entry_id = 0i64;
                        let id_rc = sys::mpv_get_property(
                            handle,
                            c_playlist0_id.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_INT64,
                            &mut next_entry_id as *mut i64 as *mut c_void,
                        );

                        src_w = 0;
                        src_h = 0;
                        current_seq = seq;
                        target_url = url;
                        expected_entry_id = if id_rc >= 0
                            && next_entry_id > 0
                            && next_entry_id != prev_expected_entry_id
                        {
                            next_entry_id
                        } else {
                            0
                        };
                        target_entry_id = expected_entry_id;
                        want_loop_file = loop_file;
                        started_target = false;
                        playback_ready = false;
                        stream_error = rc < 0;
                        is_standby = start_paused;
                        paused_for_poll = start_paused;
                        loaded_at = Instant::now();
                        if let Ok(mut g) = gate.lock() {
                            g.ready_seq = 0;
                            g.src_w = 0;
                            g.src_h = 0;
                        }
                        if let Ok(mut s) = status.lock() {
                            s.pos = if start_pos > 0.2 { start_pos } else { 0.0 };
                            s.dur = 0.0;
                            s.paused = start_paused;
                            s.eof_reached = false;
                            s.stream_error = stream_error;
                            s.load_seq = seq;
                        }
                        if stream_error && !is_standby {
                            ctx.request_repaint();
                        }
                    }
                    Command::Activate {
                        muted,
                        mut volume,
                        mut speed,
                        loop_file,
                        loudness_norm,
                        loudness,
                    } => {
                        diagnostics.lock().unwrap().mark_action("预热转为播放");
                        is_standby = false;
                        paused_for_poll = false;
                        want_loop_file = loop_file;
                        loaded_at = Instant::now();
                        apply_demuxer_budget(false);
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_mute.as_ptr(),
                            if muted { c_yes.as_ptr() } else { c_no.as_ptr() },
                        );
                        let _ = sys::mpv_set_property(
                            handle,
                            c_volume.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_DOUBLE,
                            &mut volume as *mut f64 as *mut c_void,
                        );
                        let _ = sys::mpv_set_property(
                            handle,
                            c_speed.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_DOUBLE,
                            &mut speed as *mut f64 as *mut c_void,
                        );
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_loop.as_ptr(),
                            if loop_file { c_inf.as_ptr() } else { c_no.as_ptr() },
                        );
                        apply_loudness(loudness_norm, loudness);
                        let mut unpaused = 0i32;
                        let _ = sys::mpv_set_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut unpaused as *mut i32 as *mut c_void,
                        );
                        let mut idle_active = 0i32;
                        let idle_rc = sys::mpv_get_property(
                            handle,
                            c_idle_active.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut idle_active as *mut i32 as *mut c_void,
                        );
                        if !stream_error && started_target && idle_rc >= 0 && idle_active != 0 {
                            stream_error = true;
                        }
                        if let Ok(mut s) = status.lock() {
                            s.paused = false;
                            s.eof_reached = false;
                            s.stream_error = stream_error;
                            s.load_seq = current_seq;
                        }
                        ctx.request_repaint();
                    }
                    Command::Stop => {
                        let _ = sys::mpv_set_property_string(handle, c_mute.as_ptr(), c_yes.as_ptr());
                        let mut pflag = 1i32;
                        let _ = sys::mpv_set_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut pflag as *mut i32 as *mut c_void,
                        );
                        let mut args = [CString::new("stop").unwrap().into_raw(), ptr::null_mut()];
                        let _ = sys::mpv_command(handle, args.as_mut_ptr() as *mut *const i8);
                        drop(CString::from_raw(args[0]));
                        target_url.clear();
                        expected_entry_id = 0;
                        target_entry_id = 0;
                        started_target = false;
                        playback_ready = false;
                        stream_error = false;
                        is_standby = true;
                        paused_for_poll = true;
                        src_w = 0;
                        src_h = 0;
                        if let Ok(mut g) = gate.lock() {
                            g.ready_seq = 0;
                            g.src_w = 0;
                            g.src_h = 0;
                        }
                        if let Ok(mut s) = status.lock() {
                            s.eof_reached = false;
                            s.stream_error = false;
                        }
                    }
                    Command::TogglePause => {
                        diagnostics.lock().unwrap().mark_action("暂停 / 恢复");
                        let mut paused = 0i32;
                        let _ = sys::mpv_get_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut paused as *mut i32 as *mut c_void,
                        );
                        let mut next = if paused == 0 { 1i32 } else { 0i32 };
                        paused_for_poll = next != 0;
                        let _ = sys::mpv_set_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut next as *mut i32 as *mut c_void,
                        );
                    }
                    Command::SetPaused(p) => {
                        diagnostics.lock().unwrap().mark_action(if p { "暂停" } else { "恢复播放" });
                        paused_for_poll = p;
                        let mut flag = if p { 1i32 } else { 0i32 };
                        let _ = sys::mpv_set_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut flag as *mut i32 as *mut c_void,
                        );
                    }
                    Command::SeekRelative(secs) => {
                        diagnostics.lock().unwrap().mark_action("跳转进度");
                        let name = CString::new("seek").unwrap();
                        let amount = CString::new(secs.to_string()).unwrap();
                        let mode = CString::new("relative").unwrap();
                        let mut args = [
                            name.as_ptr(),
                            amount.as_ptr(),
                            mode.as_ptr(),
                            ptr::null_mut(),
                        ];
                        let _ = sys::mpv_command(handle, args.as_mut_ptr() as *mut *const i8);
                    }
                    Command::SeekAbsolute(secs) => {
                        diagnostics.lock().unwrap().mark_action("跳转进度");
                        let name = CString::new("seek").unwrap();
                        let amount = CString::new(format!("{:.3}", secs.max(0.0))).unwrap();
                        let mode = CString::new("absolute").unwrap();
                        let mut args = [
                            name.as_ptr(),
                            amount.as_ptr(),
                            mode.as_ptr(),
                            ptr::null_mut(),
                        ];
                        let _ = sys::mpv_command(handle, args.as_mut_ptr() as *mut *const i8);
                    }
                    Command::SetMuted(m) => {
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_mute.as_ptr(),
                            if m { c_yes.as_ptr() } else { c_no.as_ptr() },
                        );
                    }
                    Command::SetVolume(mut v) => {
                        let _ = sys::mpv_set_property(
                            handle,
                            c_volume.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_DOUBLE,
                            &mut v as *mut f64 as *mut c_void,
                        );
                    }
                    Command::SetSpeed(mut sp) => {
                        let _ = sys::mpv_set_property(
                            handle,
                            c_speed.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_DOUBLE,
                            &mut sp as *mut f64 as *mut c_void,
                        );
                    }
                    Command::SetLoop(enabled) => {
                        want_loop_file = enabled;
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_loop.as_ptr(),
                            if enabled { c_inf.as_ptr() } else { c_no.as_ptr() },
                        );
                    }
                }
            }

            // Drain mpv events to advance the strict two-phase load barrier.
            loop {
                let ev = sys::mpv_wait_event(handle, 0.0);
                if ev.is_null() {
                    break;
                }
                let id = (*ev).event_id;
                if id == sys::mpv_event_id_MPV_EVENT_NONE {
                    break;
                }
                if id == sys::mpv_event_id_MPV_EVENT_LOG_MESSAGE {
                    if !(*ev).data.is_null() {
                        let log = &*((*ev).data as *const sys::mpv_event_log_message);
                        let read = |p: *const std::os::raw::c_char| {
                            if p.is_null() { String::new() } else {
                                std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
                            }
                        };
                        let level = read(log.level);
                        let prefix = read(log.prefix);
                        let msg = read(log.text);
                        let text = format!("[{level}] {prefix}: {msg}");
                        #[cfg(feature = "interop-probe")]
                        if std::env::var_os("SIMPLEDOUYIN_PROBE_HWDEC").is_some() {
                            let lower = text.to_ascii_lowercase();
                            if !lower.contains("://") && ["hwdec", "hardware", "interop", "d3d", "dxva", "nvdec", "cuda", "angle", "wgl"]
                                .iter().any(|word| lower.contains(word)) {
                                eprintln!("{}", text.trim());
                            }
                        }
                        diagnostics.lock().unwrap().log(&text);
                        if started_target
                            && !stream_error
                            && is_recoverable_stream_error(&level, &prefix, &msg)
                        {
                            stream_error = true;
                            if let Ok(mut s) = status.lock() {
                                s.stream_error = true;
                                s.eof_reached = false;
                                s.load_seq = current_seq;
                            }
                            if !is_standby {
                                ctx.request_repaint();
                            }
                        }
                    }
                } else if id == sys::mpv_event_id_MPV_EVENT_START_FILE {
                    let ev_entry_id = if !(*ev).data.is_null() {
                        (*((*ev).data as *const sys::mpv_event_start_file)).playlist_entry_id
                    } else {
                        0
                    };
                    let matched = if expected_entry_id > 0 && ev_entry_id > 0 {
                        ev_entry_id == expected_entry_id
                    } else {
                        let raw = sys::mpv_get_property_string(handle, c_path.as_ptr());
                        if !raw.is_null() {
                            let s = std::ffi::CStr::from_ptr(raw).to_string_lossy().into_owned();
                            sys::mpv_free(raw as *mut c_void);
                            s == target_url
                        } else {
                            // If a fast HTTP 403/404 already ended the file and returned mpv to
                            // idle before this queued START_FILE was drained, `path` is NULL.
                            !target_url.is_empty()
                                && !started_target
                                && ev_entry_id > last_seen_entry_id
                        }
                    };
                    if ev_entry_id > last_seen_entry_id {
                        last_seen_entry_id = ev_entry_id;
                    }
                    if matched {
                        started_target = true;
                        playback_ready = false;
                        stream_error = false;
                        target_entry_id = ev_entry_id;
                        src_w = 0;
                        src_h = 0;
                    }
                } else if id == sys::mpv_event_id_MPV_EVENT_END_FILE {
                    if !stream_error && !(*ev).data.is_null() {
                        let ef = &*((*ev).data as *const sys::mpv_event_end_file);
                        let same_entry = if expected_entry_id > 0 && ef.playlist_entry_id > 0 {
                            ef.playlist_entry_id == expected_entry_id
                        } else {
                            started_target
                                && (target_entry_id == 0 || ef.playlist_entry_id == target_entry_id)
                        };
                        let unexpected_end = ef.reason
                            == sys::mpv_end_file_reason_MPV_END_FILE_REASON_ERROR
                            || (want_loop_file
                                && !is_standby
                                && ef.reason == sys::mpv_end_file_reason_MPV_END_FILE_REASON_EOF);
                        if same_entry && unexpected_end {
                            stream_error = true;
                            if let Ok(mut s) = status.lock() {
                                s.stream_error = true;
                                s.eof_reached = false;
                                s.load_seq = current_seq;
                            }
                            if !is_standby {
                                ctx.request_repaint();
                            }
                        }
                    }
                } else if id == sys::mpv_event_id_MPV_EVENT_VIDEO_RECONFIG {
                    src_w = 0;
                    src_h = 0;
                } else if id == sys::mpv_event_id_MPV_EVENT_PLAYBACK_RESTART {
                    if started_target {
                        playback_ready = true;
                        src_w = 0;
                        src_h = 0;
                    }
                }
            }

            // Once playback_ready is true, publish verified dimensions to the GL render gate.
            if !audio_only
                && current_seq != 0
                && started_target
                && playback_ready
                && (src_w <= 0 || src_h <= 0)
            {
                let rc = sys::mpv_get_property(
                    handle,
                    c_dwidth.as_ptr(),
                    sys::mpv_format_MPV_FORMAT_INT64,
                    &mut src_w as *mut i64 as *mut c_void,
                );
                let _ = sys::mpv_get_property(
                    handle,
                    c_dheight.as_ptr(),
                    sys::mpv_format_MPV_FORMAT_INT64,
                    &mut src_h as *mut i64 as *mut c_void,
                );
                if rc >= 0 && src_w > 0 && src_h > 0 {
                    if let Ok(mut g) = gate.lock() {
                        g.ready_seq = current_seq;
                        g.src_w = src_w as u32;
                        g.src_h = src_h as u32;
                    }
                    ctx.request_repaint();
                } else {
                    src_w = 0;
                    src_h = 0;
                }
            }

            let diagnostic_interval = if is_standby || paused_for_poll { 2000 } else { 500 };
            if !audio_only
                && started_target
                && playback_ready
                && last_diagnostics.elapsed() >= Duration::from_millis(diagnostic_interval)
            {
                last_diagnostics = Instant::now();
                let sample = sample_video_diagnostics(handle);
                diagnostics.lock().unwrap().publish(current_seq, sample);
            }

            if !is_standby && last_status.elapsed() >= Duration::from_millis(80) {
                last_status = Instant::now();
                if !started_target || !playback_ready {
                    if let Ok(mut s) = status.lock() {
                        *s = Status {
                            pos: s.pos,
                            dur: 0.0,
                            paused: paused_for_poll,
                            eof_reached: false,
                            stream_error,
                            load_seq: current_seq,
                        };
                    }
                } else {
                    let mut pos = 0f64;
                    let mut dur = 0f64;
                    let mut paused = 0i32;
                    let mut eof = 0i32;
                    let _ = sys::mpv_get_property(
                        handle,
                        c_pos.as_ptr(),
                        sys::mpv_format_MPV_FORMAT_DOUBLE,
                        &mut pos as *mut f64 as *mut c_void,
                    );
                    let _ = sys::mpv_get_property(
                        handle,
                        c_dur.as_ptr(),
                        sys::mpv_format_MPV_FORMAT_DOUBLE,
                        &mut dur as *mut f64 as *mut c_void,
                    );
                    let _ = sys::mpv_get_property(
                        handle,
                        c_pause.as_ptr(),
                        sys::mpv_format_MPV_FORMAT_FLAG,
                        &mut paused as *mut i32 as *mut c_void,
                    );
                    let _ = sys::mpv_get_property(
                        handle,
                        c_eof.as_ptr(),
                        sys::mpv_format_MPV_FORMAT_FLAG,
                        &mut eof as *mut i32 as *mut c_void,
                    );
                    paused_for_poll = paused != 0;
                    let eof_reached = !stream_error
                        && eof != 0
                        && dur > 0.0
                        && loaded_at.elapsed() >= Duration::from_millis(600);
                    let mut became_eof = false;
                    if let Ok(mut s) = status.lock() {
                        became_eof = eof_reached && !s.eof_reached;
                        *s = Status {
                            pos,
                            dur,
                            paused: paused != 0,
                            eof_reached,
                            stream_error,
                            load_seq: current_seq,
                        };
                    }
                    if became_eof {
                        ctx.request_repaint();
                    }
                }
            }

            // Channel waiting wakes immediately for seek/pause/load/shutdown,
            // unlike sleep. Render callbacks remain driven by mpv frame updates.
            let wait_ms = if target_url.is_empty() { 250 }
                else if !playback_ready { 16 }
                else if is_standby || paused_for_poll || audio_only { 100 }
                else { 16 };
            match commands.recv_timeout(Duration::from_millis(wait_ms)) {
                Ok(command) => pending_command = Some(command),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {},
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    sys::mpv_terminate_destroy(handle);
                    return;
                }
            }
        }
    }
}

#[cfg(any(test, target_os = "windows"))]
fn is_recoverable_stream_error(level: &str, prefix: &str, text: &str) -> bool {
    if !level.eq_ignore_ascii_case("error") {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let pref = prefix.to_ascii_lowercase();
    if lower.contains("partial file") {
        return true;
    }
    let is_http_layer = pref.contains("curl") || pref.contains("ffmpeg") || pref.contains("http");
    is_http_layer
        && (lower.contains("http error 401")
            || lower.contains("http error 403")
            || lower.contains("http error 404")
            || lower.contains("http error 410")
            || lower.contains("server returned 401")
            || lower.contains("server returned 403")
            || lower.contains("server returned 404")
            || lower.contains("server returned 410"))
}

#[cfg(any(test, target_os = "windows"))]
fn is_hardware_d3d11_angle_renderer(renderer: &str) -> bool {
    let lower = renderer.to_ascii_lowercase();
    lower.contains("direct3d11")
        && !lower.contains("warp")
        && !lower.contains("swiftshader")
        && !lower.contains("basic render driver")
}

#[cfg(test)]
mod tests {
    use super::{is_hardware_d3d11_angle_renderer, is_recoverable_stream_error};

    #[test]
    fn recoverable_stream_error_matches_404_and_partial_file() {
        assert!(is_recoverable_stream_error("error", "curl", "HTTP error 401"));
        assert!(is_recoverable_stream_error("error", "curl", "HTTP error 404"));
        assert!(is_recoverable_stream_error("error", "curl", "HTTP error 403"));
        assert!(is_recoverable_stream_error("error", "curl", "HTTP error 410"));
        assert!(is_recoverable_stream_error(
            "error",
            "ffmpeg/demuxer",
            "mov,mp4,m4a,3gp,3g2,mj2: stream 1, offset 0x13f00f5: partial file"
        ));
        assert!(is_recoverable_stream_error(
            "error",
            "ffmpeg/http",
            "Server returned 404 Not Found"
        ));
        assert!(is_recoverable_stream_error(
            "error",
            "ffmpeg/http",
            "Server returned 410 Gone"
        ));
        assert!(!is_recoverable_stream_error("warn", "curl", "HTTP error 404"));
        assert!(!is_recoverable_stream_error("error", "vo/gpu", "shader compile warning"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn fast_http_403_sets_stream_error_in_standby_and_active_modes() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let mut buf = [0u8; 512];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(
                            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let mut player = super::Player::spawn_audio_only(eframe::egui::Context::default());
        let url1 = format!("http://{addr}/expired_standby.mp4");
        let seq1 = player.prewarm("live_standby", &url1);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && !player.has_stream_error() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let st1 = player.status();
        assert!(
            st1.stream_error && st1.load_seq == seq1,
            "standby prewarm should report stream_error on fast HTTP 403, got {st1:?}"
        );

        let url2 = format!("http://{addr}/expired_active.mp4");
        let seq2 = player.load_playing("live_active", &url2, true, 50.0, 1.0, true, false, None);
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && !player.has_stream_error() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let st2 = player.status();
        assert!(
            st2.stream_error && st2.load_seq == seq2,
            "active playback should report stream_error on fast HTTP 403, got {st2:?}"
        );

        player.destroy_gl(None);
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();
    }

    #[test]
    fn angle_hardware_d3d11_renderer_detection() {
        assert!(is_hardware_d3d11_angle_renderer(
            "ANGLE (Intel, Intel(R) UHD Graphics (0x00009BC4) Direct3D11 vs_5_0 ps_5_0, D3D11)"
        ));
        assert!(is_hardware_d3d11_angle_renderer(
            "ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 Direct3D11 vs_5_0 ps_5_0, D3D11)"
        ));
        assert!(!is_hardware_d3d11_angle_renderer(
            "ANGLE (Microsoft, Microsoft Basic Render Driver (0x0000008C) Direct3D11 vs_5_0 ps_5_0, D3D11)"
        ));
        assert!(!is_hardware_d3d11_angle_renderer(
            "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)))"
        ));
        assert!(!is_hardware_d3d11_angle_renderer("ANGLE (D3D11 WARP)"));
        assert!(!is_hardware_d3d11_angle_renderer("Intel(R) UHD Graphics"));
    }

    #[test]
    fn global_load_seq_is_strictly_monotonic() {
        let a = super::next_global_load_seq();
        let b = super::next_global_load_seq();
        let c = super::next_global_load_seq();
        assert!(a > 0 && b > a && c > b);
    }
}
