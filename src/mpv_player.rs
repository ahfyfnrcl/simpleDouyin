//! libmpv as the playback engine, software-rendered into RGBA that egui can
//! upload. mpv owns demux, decode, A/V sync, seeking and network; we only pump
//! frames and forward commands.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// RGBA, 8 bits per channel.
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Status {
    pub pos: f64,
    pub dur: f64,
    pub paused: bool,
}

pub enum Command {
    Load(String),
    TogglePause,
    SeekRelative(f64),
    SetMuted(bool),
}

pub struct Player {
    commands: Sender<Command>,
    frames: Receiver<VideoFrame>,
    status: Arc<Mutex<Status>>,
}

impl Player {
    pub fn spawn() -> Self {
        let (cmd_tx, cmd_rx) = channel();
        let (frame_tx, frame_rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));

        let shared = Arc::clone(&status);
        thread::spawn(move || {
            if let Err(e) = run(cmd_rx, frame_tx, shared) {
                eprintln!("mpv: {e}");
            }
        });

        Self {
            commands: cmd_tx,
            frames: frame_rx,
            status,
        }
    }

    pub fn load(&self, url: &str) {
        let _ = self.commands.send(Command::Load(url.to_string()));
    }
    pub fn toggle_pause(&self) {
        let _ = self.commands.send(Command::TogglePause);
    }
    pub fn seek_relative(&self, secs: f64) {
        let _ = self.commands.send(Command::SeekRelative(secs));
    }
    pub fn set_muted(&self, muted: bool) {
        let _ = self.commands.send(Command::SetMuted(muted));
    }
    pub fn status(&self) -> Status {
        *self.status.lock().expect("status lock")
    }
    pub fn frames(&self) -> &Receiver<VideoFrame> {
        &self.frames
    }
}

#[cfg(target_os = "windows")]
fn run(
    commands: Receiver<Command>,
    frames: Sender<VideoFrame>,
    status: Arc<Mutex<Status>>,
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
        set("idle", "yes");
        set("osc", "no");
        // Douyin's CDN 403s without these, and mpv applies them to every request
        // of the redirect chain, so no local proxy is needed for plain VOD.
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
            sys::mpv_render_param { type_: 0, data: ptr::null_mut() },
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
        let c_pause = prop("pause");
        let c_fmt = CString::new("rgba").unwrap();

        let mut width = 0i64;
        let mut height = 0i64;
        let mut muted = false;
        let mut last_status = Instant::now();
        let mut sent = 0u64;
        let started = Instant::now();

        loop {
            // Commands share this thread with rendering because libmpv handles
            // must not be called concurrently from two threads.
            while let Ok(command) = commands.try_recv() {
                match command {
                    Command::Load(url) => {
                        let mut args = [
                            CString::new("loadfile").unwrap().into_raw(),
                            CString::new(url).unwrap().into_raw(),
                            ptr::null_mut(),
                        ];
                        let rc = sys::mpv_command(handle, args.as_mut_ptr() as *mut *const i8);
                        if rc < 0 {
                            eprintln!("mpv: loadfile failed ({rc})");
                        }
                        for a in args.iter().take(2) {
                            drop(CString::from_raw(*a));
                        }
                        width = 0;
                        height = 0;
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
                    Command::SetMuted(m) => {
                        muted = m;
                        let name = CString::new("mute").unwrap();
                        let value = CString::new(if m { "yes" } else { "no" }).unwrap();
                        let _ = sys::mpv_set_property_string(
                            handle,
                            name.as_ptr(),
                            value.as_ptr(),
                        );
                    }
                }
            }

            if last_status.elapsed() >= Duration::from_millis(100) {
                last_status = Instant::now();
                let mut pos = 0f64;
                let mut dur = 0f64;
                let mut paused = 0i32;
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
                if let Ok(mut s) = status.lock() {
                    *s = Status { pos, dur, paused: paused != 0 };
                }
            }

            let flags = sys::mpv_render_context_update(rctx);
            if flags & sys::mpv_render_update_flag_MPV_RENDER_UPDATE_FRAME as u64 == 0 {
                thread::sleep(Duration::from_millis(4));
                continue;
            }

            if width <= 0 || height <= 0 {
                let rc = sys::mpv_get_property(
                    handle,
                    c_dwidth.as_ptr(),
                    sys::mpv_format_MPV_FORMAT_INT64,
                    &mut width as *mut i64 as *mut c_void,
                );
                let _ = sys::mpv_get_property(
                    handle,
                    c_dheight.as_ptr(),
                    sys::mpv_format_MPV_FORMAT_INT64,
                    &mut height as *mut i64 as *mut c_void,
                );
                if rc < 0 || width <= 0 || height <= 0 {
                    width = 0;
                    height = 0;
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                eprintln!("mpv: {width}x{height}");
            }

            let (w, h) = (width as u32, height as u32);
            let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
            let mut size = [w as i32, h as i32];
            let mut stride = (w as usize) * 4;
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
                    data: buf.as_mut_ptr() as *mut c_void,
                },
                sys::mpv_render_param { type_: 0, data: ptr::null_mut() },
            ];
            let rc = sys::mpv_render_context_render(rctx, render_params.as_mut_ptr());
            if rc < 0 {
                eprintln!("mpv: render failed ({rc})");
                thread::sleep(Duration::from_millis(10));
                continue;
            }

            sent += 1;
            if sent % 120 == 0 {
                let secs = started.elapsed().as_secs_f32();
                eprintln!("mpv: {sent} frames, {:.1} fps, muted={muted}", sent as f32 / secs);
            }

            if frames.send(VideoFrame { width: w, height: h, rgba: buf }).is_err() {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(not(target_os = "windows"))]
fn run(
    _commands: Receiver<Command>,
    _frames: Sender<VideoFrame>,
    _status: Arc<Mutex<Status>>,
) -> Result<(), String> {
    Err("this spike is Windows-only".into())
}
