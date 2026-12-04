//! libmpv playback engine: software-renders directly into an `egui::ColorImage`
//! at the actual display resolution, strictly gated on `START_FILE` ->
//! `PLAYBACK_RESTART` so switching videos never flashes a stale frame from the
//! previous clip.
//!
//! Designed to run in a dual-instance active/standby pair: the standby player
//! opens the next video paused & muted, buffers ahead in RAM and decodes
//! frame 0, so promoting it to active starts playback virtually instantaneously.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::douyin::LoudnessMeta;

pub const LOUDNESS_TARGET_LUFS: f32 = -16.0;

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

const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);

pub struct VideoFrame {
    pub image: egui::ColorImage,
    pub aspect: f32,
    pub load_seq: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Status {
    pub pos: f64,
    pub dur: f64,
    pub paused: bool,
    pub eof_reached: bool,
    pub load_seq: u64,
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
    SetLoudness {
        enabled: bool,
        meta: Option<LoudnessMeta>,
    },
}

pub struct Player {
    commands: Sender<Command>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    status: Arc<Mutex<Status>>,
    viewport_w: Arc<AtomicU32>,
    viewport_h: Arc<AtomicU32>,
    next_seq: u64,
    current_url: String,
    current_id: String,
}

impl Player {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = channel();
        let latest_frame = Arc::new(Mutex::new(None));
        let status = Arc::new(Mutex::new(Status::default()));
        let viewport_w = Arc::new(AtomicU32::new(1280));
        let viewport_h = Arc::new(AtomicU32::new(720));

        let shared_frame = Arc::clone(&latest_frame);
        let shared_status = Arc::clone(&status);
        let vw = Arc::clone(&viewport_w);
        let vh = Arc::clone(&viewport_h);
        thread::spawn(move || {
            if let Err(e) = run(cmd_rx, shared_frame, shared_status, vw, vh, ctx) {
                eprintln!("mpv: {e}");
            }
        });

        Self {
            commands: cmd_tx,
            latest_frame,
            status,
            viewport_w,
            viewport_h,
            next_seq: 0,
            current_url: String::new(),
            current_id: String::new(),
        }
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
        self.next_seq += 1;
        let seq = self.next_seq;
        self.current_id = id.to_string();
        self.current_url = url.to_string();
        if let Ok(mut slot) = self.latest_frame.lock() {
            *slot = None;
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
        self.current_id.clear();
        self.current_url.clear();
        if let Ok(mut slot) = self.latest_frame.lock() {
            *slot = None;
        }
        let _ = self.commands.send(Command::Stop);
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
    pub fn set_loudness(&self, enabled: bool, meta: Option<LoudnessMeta>) {
        let _ = self.commands.send(Command::SetLoudness { enabled, meta });
    }
    pub fn status(&self) -> Status {
        *self.status.lock().expect("status lock")
    }
    pub fn take_frame(&self) -> Option<VideoFrame> {
        self.latest_frame.lock().ok()?.take()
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
fn run(
    commands: Receiver<Command>,
    latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    status: Arc<Mutex<Status>>,
    viewport_w: Arc<AtomicU32>,
    viewport_h: Arc<AtomicU32>,
    ctx: egui::Context,
) -> Result<(), String> {
    use libmpv2_sys as sys;
    use std::ffi::{CString, c_void};
    use std::ptr;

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
                eprintln!("mpv: option {name}={value} rejected ({rc})");
            }
        };
        set("terminal", "no");
        set("vo", "libmpv");
        set("hwdec", "auto-safe");
        set("audio-display", "no");
        set("keep-open", "yes");
        set("loop-file", "inf");
        set("idle", "yes");
        set("osc", "no");
        set("cache", "yes");
        set("demuxer-max-bytes", "24MiB");
        set("demuxer-readahead-secs", "12");
        set(
            "http-header-fields",
            "Referer: https://www.douyin.com/,User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        );
        set("volume", "70");

        let rc = sys::mpv_initialize(handle);
        if rc < 0 {
            return Err(format!("mpv_initialize failed: {rc}"));
        }

        let mut rctx: *mut sys::mpv_render_context = ptr::null_mut();
        let mut params = [
            sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
                data: sys::MPV_RENDER_API_TYPE_SW.as_ptr() as *mut c_void,
            },
            sys::mpv_render_param {
                type_: 0,
                data: ptr::null_mut(),
            },
        ];
        let rc = sys::mpv_render_context_create(&mut rctx, handle, params.as_mut_ptr());
        if rc < 0 {
            return Err(format!("mpv_render_context_create failed: {rc}"));
        }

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
        let c_fmt = CString::new("rgba").unwrap();
        let c_yes = prop("yes");
        let c_no = prop("no");
        let c_inf = prop("inf");
        let c_empty = prop("");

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
                let dyn_af = CString::new("lavfi=[dynaudnorm=f=150:g=15:p=0.90:m=5.0:r=0.5]").unwrap();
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
        let mut started_target = false;
        let mut playback_ready = false;
        let mut is_standby = false;
        let mut loaded_at = Instant::now();
        let mut last_status = Instant::now();

        loop {
            while let Ok(command) = commands.try_recv() {
                match command {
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
                        if !start_paused {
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
                        } else {
                            apply_loudness(false, None);
                        }

                        let mut args = [
                            CString::new("loadfile").unwrap().into_raw(),
                            CString::new(url.as_str()).unwrap().into_raw(),
                            CString::new("replace").unwrap().into_raw(),
                            ptr::null_mut(),
                        ];
                        let rc = sys::mpv_command(handle, args.as_mut_ptr() as *mut *const i8);
                        if rc < 0 {
                            eprintln!("mpv: loadfile failed ({rc})");
                        }
                        for a in args.iter().take(3) {
                            drop(CString::from_raw(*a));
                        }

                        src_w = 0;
                        src_h = 0;
                        current_seq = seq;
                        target_url = url;
                        started_target = false;
                        playback_ready = false;
                        is_standby = start_paused;
                        loaded_at = Instant::now();
                        if let Ok(mut slot) = latest_frame.lock() {
                            *slot = None;
                        }
                        if let Ok(mut s) = status.lock() {
                            s.pos = 0.0;
                            s.dur = 0.0;
                            s.paused = start_paused;
                            s.eof_reached = false;
                            s.load_seq = seq;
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
                        is_standby = false;
                        loaded_at = Instant::now();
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
                        if let Ok(mut s) = status.lock() {
                            s.paused = false;
                            s.eof_reached = false;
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
                        started_target = false;
                        playback_ready = false;
                        is_standby = true;
                        src_w = 0;
                        src_h = 0;
                        if let Ok(mut slot) = latest_frame.lock() {
                            *slot = None;
                        }
                    }
                    Command::TogglePause => {
                        let mut paused = 0i32;
                        let _ = sys::mpv_get_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut paused as *mut i32 as *mut c_void,
                        );
                        let mut next = if paused == 0 { 1i32 } else { 0i32 };
                        let _ = sys::mpv_set_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut next as *mut i32 as *mut c_void,
                        );
                    }
                    Command::SetPaused(p) => {
                        let mut flag = if p { 1i32 } else { 0i32 };
                        let _ = sys::mpv_set_property(
                            handle,
                            c_pause.as_ptr(),
                            sys::mpv_format_MPV_FORMAT_FLAG,
                            &mut flag as *mut i32 as *mut c_void,
                        );
                    }
                    Command::SeekRelative(secs) => {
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
                        let _ = sys::mpv_set_property_string(
                            handle,
                            c_loop.as_ptr(),
                            if enabled { c_inf.as_ptr() } else { c_no.as_ptr() },
                        );
                    }
                    Command::SetLoudness { enabled, meta } => {
                        apply_loudness(enabled, meta);
                    }
                }
            }

            // Drain mpv events to advance the strict load barrier.
            loop {
                let ev = sys::mpv_wait_event(handle, 0.0);
                if ev.is_null() {
                    break;
                }
                let id = (*ev).event_id;
                if id == sys::mpv_event_id_MPV_EVENT_NONE {
                    break;
                }
                if id == sys::mpv_event_id_MPV_EVENT_START_FILE {
                    let raw = sys::mpv_get_property_string(handle, c_path.as_ptr());
                    let matched = if !raw.is_null() {
                        let s = std::ffi::CStr::from_ptr(raw).to_string_lossy().into_owned();
                        sys::mpv_free(raw as *mut c_void);
                        s == target_url
                    } else {
                        false
                    };
                    if matched {
                        started_target = true;
                        playback_ready = false;
                        src_w = 0;
                        src_h = 0;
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

            if !is_standby && last_status.elapsed() >= Duration::from_millis(80) {
                last_status = Instant::now();
                if !started_target || !playback_ready {
                    if let Ok(mut s) = status.lock() {
                        *s = Status {
                            pos: 0.0,
                            dur: 0.0,
                            paused: false,
                            eof_reached: false,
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
                    let eof_reached =
                        eof != 0 && dur > 0.0 && loaded_at.elapsed() >= Duration::from_millis(600);
                    if let Ok(mut s) = status.lock() {
                        *s = Status {
                            pos,
                            dur,
                            paused: paused != 0,
                            eof_reached,
                            load_seq: current_seq,
                        };
                    }
                }
            }

            if current_seq == 0 || !started_target || !playback_ready {
                thread::sleep(Duration::from_millis(if is_standby { 12 } else { 4 }));
                continue;
            }

            let flags = sys::mpv_render_context_update(rctx);
            if flags & sys::mpv_render_update_flag_MPV_RENDER_UPDATE_FRAME as u64 == 0 {
                thread::sleep(Duration::from_millis(if is_standby { 16 } else { 4 }));
                continue;
            }

            if src_w <= 0 || src_h <= 0 {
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
                if rc < 0 || src_w <= 0 || src_h <= 0 {
                    src_w = 0;
                    src_h = 0;
                    thread::sleep(Duration::from_millis(6));
                    continue;
                }
            }

            let max_w = viewport_w.load(Ordering::Relaxed);
            let max_h = viewport_h.load(Ordering::Relaxed);
            let (rw, rh) = compute_render_size(src_w as u32, src_h as u32, max_w, max_h);

            let mut pixels = vec![egui::Color32::BLACK; (rw as usize) * (rh as usize)];
            let mut size = [rw as i32, rh as i32];
            let mut stride = (rw as usize) * 4;
            let mut render_params = [
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_SIZE,
                    data: size.as_mut_ptr() as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_FORMAT,
                    data: c_fmt.as_ptr() as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_STRIDE,
                    data: &mut stride as *mut usize as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_SW_POINTER,
                    data: pixels.as_mut_ptr() as *mut c_void,
                },
                sys::mpv_render_param {
                    type_: 0,
                    data: ptr::null_mut(),
                },
            ];
            let rc = sys::mpv_render_context_render(rctx, render_params.as_mut_ptr());
            if rc < 0 {
                eprintln!("mpv: render failed ({rc})");
                thread::sleep(Duration::from_millis(8));
                continue;
            }

            if pixels.first().is_some_and(|p| p.a() != 255) {
                for p in &mut pixels {
                    *p = egui::Color32::from_rgb(p.r(), p.g(), p.b());
                }
            }

            let image = egui::ColorImage::new([rw as usize, rh as usize], pixels);
            let frame = VideoFrame {
                image,
                aspect: src_w as f32 / src_h as f32,
                load_seq: current_seq,
            };

            if let Ok(mut slot) = latest_frame.lock() {
                *slot = Some(frame);
            }
            if !is_standby {
                ctx.request_repaint();
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn run(
    _commands: Receiver<Command>,
    _latest_frame: Arc<Mutex<Option<VideoFrame>>>,
    _status: Arc<Mutex<Status>>,
    _viewport_w: Arc<AtomicU32>,
    _viewport_h: Arc<AtomicU32>,
    _ctx: egui::Context,
) -> Result<(), String> {
    Err("this spike is Windows-only".into())
}
