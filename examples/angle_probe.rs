//! Windows-only ANGLE/D3D11 window + egui proof. No network or session access.
//! angle_probe.exe <ANGLE DLL directory> <local video> [auto-safe|d3d11va] [seconds]
//! Reuses installed ANGLE DLLs for a local experiment only; does not redistribute them.
#![cfg_attr(not(windows), allow(unused))]

#[cfg(windows)]
#[path = "support/probe_window.rs"]
mod probe_window;

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows required");
}

#[cfg(windows)]
fn main() {
    unsafe {
        windows_probe::run();
    }
}

#[cfg(windows)]
mod windows_probe {
    use libmpv2_sys as mpv;
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::path::PathBuf;
    use std::ptr;
    use std::time::{Duration, Instant};
    type Ptr = *mut c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(path: *const u16, file: Ptr, flags: u32) -> Ptr;
        fn GetProcAddress(module: Ptr, name: *const c_char) -> Ptr;
        fn FreeLibrary(module: Ptr) -> i32;
    }
    type GetProc = unsafe extern "system" fn(*const c_char) -> Ptr;
    type GetPlatform = unsafe extern "system" fn(u32, Ptr, *const i32) -> Ptr;
    type Initialize = unsafe extern "system" fn(Ptr, *mut i32, *mut i32) -> u32;
    type QueryString = unsafe extern "system" fn(Ptr, i32) -> *const c_char;
    type ChooseConfig = unsafe extern "system" fn(Ptr, *const i32, *mut Ptr, i32, *mut i32) -> u32;
    type BindApi = unsafe extern "system" fn(u32) -> u32;
    type CreateContext = unsafe extern "system" fn(Ptr, Ptr, Ptr, *const i32) -> Ptr;
    type MakeCurrent = unsafe extern "system" fn(Ptr, Ptr, Ptr, Ptr) -> u32;
    type Destroy = unsafe extern "system" fn(Ptr, Ptr) -> u32;
    type Terminate = unsafe extern "system" fn(Ptr) -> u32;

    unsafe fn symbol<T: Copy>(module: Ptr, name: &CStr) -> T {
        let address = unsafe { GetProcAddress(module, name.as_ptr()) };
        assert!(!address.is_null(), "missing {}", name.to_string_lossy());
        unsafe { std::mem::transmute_copy(&address) }
    }
    unsafe fn load(path: PathBuf) -> Ptr {
        use std::os::windows::ffi::OsStrExt;
        assert!(path.is_file(), "DLL missing: {}", path.display());
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let module = unsafe { LoadLibraryExW(path.as_ptr(), ptr::null_mut(), 8) };
        assert!(
            !module.is_null(),
            "DLL loading failed: {}",
            std::io::Error::last_os_error()
        );
        module
    }
    struct Resolver {
        gles: Ptr,
        get_proc: GetProc,
    }
    unsafe extern "C" fn resolve(ctx: Ptr, name: *const c_char) -> Ptr {
        let r = unsafe { &*(ctx as *const Resolver) };
        let p = unsafe { (r.get_proc)(name) };
        if !p.is_null() {
            p
        } else {
            unsafe { GetProcAddress(r.gles, name) }
        }
    }
    unsafe fn property(handle: *mut mpv::mpv_handle, name: &CStr) -> Option<String> {
        let raw = unsafe { mpv::mpv_get_property_string(handle, name.as_ptr()) };
        if raw.is_null() {
            return None;
        }
        let value = unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        unsafe {
            mpv::mpv_free(raw.cast());
        }
        Some(value)
    }
    unsafe fn text(raw: *const c_char) -> String {
        if raw.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(raw) }
                .to_string_lossy()
                .into_owned()
        }
    }

    pub unsafe fn run() {
        unsafe {
            let mut args = std::env::args_os().skip(1);
            let angle = PathBuf::from(args.next().expect("ANGLE DLL directory required"));
            let video = PathBuf::from(args.next().expect("local video required"));
            assert!(video.is_file(), "existing local file required");
            let mode = args
                .next()
                .map(|v| v.to_string_lossy().into_owned())
                .unwrap_or("auto-safe".into());
            assert!(matches!(mode.as_str(), "auto-safe" | "d3d11va" | "no"));
            let seconds: u64 = args
                .next()
                .map(|v| v.to_string_lossy().parse().unwrap())
                .unwrap_or(12);
            let window = crate::probe_window::Window::new();
            let egl = load(angle.join("libEGL.dll"));
            let gles = load(angle.join("libGLESv2.dll"));
            let get_proc: GetProc = symbol(egl, c"eglGetProcAddress");
            let platform_address = get_proc(c"eglGetPlatformDisplayEXT".as_ptr());
            assert!(
                !platform_address.is_null(),
                "EGL platform extension missing"
            );
            let platform: GetPlatform = std::mem::transmute(platform_address);
            let initialize: Initialize = symbol(egl, c"eglInitialize");
            let query: QueryString = symbol(egl, c"eglQueryString");
            let choose: ChooseConfig = symbol(egl, c"eglChooseConfig");
            let bind: BindApi = symbol(egl, c"eglBindAPI");
            let create_context: CreateContext = symbol(egl, c"eglCreateContext");
            let create_surface: unsafe extern "system" fn(Ptr, Ptr, Ptr, *const i32) -> Ptr =
                symbol(egl, c"eglCreateWindowSurface");
            let swap: unsafe extern "system" fn(Ptr, Ptr) -> u32 = symbol(egl, c"eglSwapBuffers");
            let swap_interval: unsafe extern "system" fn(Ptr, i32) -> u32 =
                symbol(egl, c"eglSwapInterval");
            let make_current: MakeCurrent = symbol(egl, c"eglMakeCurrent");
            let destroy_context: Destroy = symbol(egl, c"eglDestroyContext");
            let destroy_surface: Destroy = symbol(egl, c"eglDestroySurface");
            let terminate: Terminate = symbol(egl, c"eglTerminate");
            // Explicit hardware D3D11 backend; do not silently select WARP/software.
            let attrs = [0x3203, 0x3208, 0x3209, 0x320A, 0x3038];
            let display = platform(0x3202, ptr::null_mut(), attrs.as_ptr());
            assert!(!display.is_null(), "ANGLE D3D11 display unavailable");
            let (mut major, mut minor) = (0, 0);
            assert_ne!(
                initialize(display, &mut major, &mut minor),
                0,
                "EGL init failed"
            );
            println!("EGL {major}.{minor}: {}", text(query(display, 0x3053)));
            let extensions = text(query(display, 0x3055));
            for name in [
                "EGL_ANGLE_stream_producer_d3d_texture",
                "EGL_ANGLE_d3d_share_handle_client_buffer",
                "EGL_EXT_device_query",
            ] {
                println!(
                    "{name}: {}",
                    extensions.split_whitespace().any(|s| s == name)
                );
            }
            assert_ne!(bind(0x30A0), 0); // EGL_OPENGL_ES_API
            let attributes = [
                0x3033, 4, 0x3040, 0x40, 0x3024, 8, 0x3023, 8, 0x3022, 8, 0x3021, 8, 0x3038,
            ];
            let (mut config, mut count) = (ptr::null_mut(), 0);
            assert_ne!(
                choose(display, attributes.as_ptr(), &mut config, 1, &mut count),
                0
            );
            assert!(count > 0, "ES3 window config missing");
            let context = create_context(
                display,
                config,
                ptr::null_mut(),
                [0x3098, 3, 0x3038].as_ptr(),
            );
            assert!(!context.is_null(), "ES3 context missing");
            let surface = create_surface(display, config, window.hwnd, [0x3038].as_ptr());
            assert!(!surface.is_null(), "window surface creation failed");
            assert_ne!(make_current(display, surface, surface, context), 0);
            swap_interval(display, 1);
            let get_string: unsafe extern "system" fn(u32) -> *const c_char =
                symbol(gles, c"glGetString");
            println!("GL renderer: {}", text(get_string(0x1F01)));
            println!("GL version: {}", text(get_string(0x1F02)));

            let gl = std::sync::Arc::new(eframe::glow::Context::from_loader_function(|name| {
                let name = CString::new(name).unwrap();
                let p = get_proc(name.as_ptr());
                if p.is_null() {
                    GetProcAddress(gles, name.as_ptr()) as *const c_void
                } else {
                    p as *const c_void
                }
            }));
            let mut painter = eframe::egui_glow::Painter::new(gl.clone(), "", None, false).unwrap();
            let egui_ctx = eframe::egui::Context::default();
            let handle = mpv::mpv_create();
            assert!(!handle.is_null());
            for (key, value) in [
                ("terminal", "no"),
                ("vo", "libmpv"),
                ("hwdec", mode.as_str()),
                ("gpu-hwdec-interop", "d3d11-egl"),
                ("audio", "no"),
                ("cache-on-disk", "no"),
                ("loop-file", "inf"),
                ("keep-open", "yes"),
            ] {
                let (key, value) = (CString::new(key).unwrap(), CString::new(value).unwrap());
                assert!(mpv::mpv_set_option_string(handle, key.as_ptr(), value.as_ptr()) >= 0);
            }
            mpv::mpv_request_log_messages(handle, c"v".as_ptr());
            assert!(mpv::mpv_initialize(handle) >= 0);
            let mut resolver = Resolver { gles, get_proc };
            let mut init = mpv::mpv_opengl_init_params {
                get_proc_address: Some(resolve),
                get_proc_address_ctx: (&mut resolver as *mut Resolver).cast(),
            };
            let mut params = [
                mpv::mpv_render_param {
                    type_: 1,
                    data: mpv::MPV_RENDER_API_TYPE_OPENGL.as_ptr() as Ptr,
                },
                mpv::mpv_render_param {
                    type_: 2,
                    data: (&mut init as *mut mpv::mpv_opengl_init_params).cast(),
                },
                mpv::mpv_render_param {
                    type_: 0,
                    data: ptr::null_mut(),
                },
            ];
            let mut rctx = ptr::null_mut();
            let rc = mpv::mpv_render_context_create(&mut rctx, handle, params.as_mut_ptr());
            assert!(rc >= 0 && !rctx.is_null(), "mpv EGL context failed ({rc})");
            let path = CString::new(video.to_string_lossy().as_bytes()).unwrap();
            let load = [
                c"loadfile".as_ptr(),
                path.as_ptr(),
                c"replace".as_ptr(),
                ptr::null(),
            ];
            assert!(mpv::mpv_command(handle, load.as_ptr() as *mut *const c_char) >= 0);
            let start = Instant::now();
            let mut last = Instant::now();
            let mut renders = 0u64;
            let mut ui_frames = 0u64;
            while start.elapsed() < Duration::from_secs(seconds) && window.pump() {
                loop {
                    let event = &*mpv::mpv_wait_event(handle, 0.0);
                    if event.event_id == mpv::mpv_event_id_MPV_EVENT_NONE {
                        break;
                    }
                    if event.event_id == mpv::mpv_event_id_MPV_EVENT_LOG_MESSAGE
                        && !event.data.is_null()
                    {
                        let log = &*(event.data as *const mpv::mpv_event_log_message);
                        let message = text(log.text);
                        let lower = message.to_ascii_lowercase();
                        if !lower.contains("://")
                            && ["hwdec", "hardware", "interop", "d3d", "egl", "angle"]
                                .iter()
                                .any(|s| lower.contains(s))
                        {
                            eprintln!("[{}] {}", text(log.prefix), message.trim());
                        }
                    }
                }
                if mpv::mpv_render_context_update(rctx) & 1 != 0 {
                    let (width, height) = window.size();
                    let mut fbo = mpv::mpv_opengl_fbo {
                        fbo: 0,
                        w: width,
                        h: height,
                        internal_format: 0,
                    };
                    let mut flip = 1i32;
                    let mut block = 0i32;
                    let mut params = [
                        mpv::mpv_render_param {
                            type_: 3,
                            data: (&mut fbo as *mut mpv::mpv_opengl_fbo).cast(),
                        },
                        mpv::mpv_render_param {
                            type_: 4,
                            data: (&mut flip as *mut i32).cast(),
                        },
                        mpv::mpv_render_param {
                            type_: 12,
                            data: (&mut block as *mut i32).cast(),
                        },
                        mpv::mpv_render_param {
                            type_: 0,
                            data: ptr::null_mut(),
                        },
                    ];
                    assert!(mpv::mpv_render_context_render(rctx, params.as_mut_ptr()) >= 0);
                    let mut output = egui_ctx.run_ui(
                        eframe::egui::RawInput {
                            screen_rect: Some(eframe::egui::Rect::from_min_size(
                                eframe::egui::Pos2::ZERO,
                                eframe::egui::vec2(width as f32, height as f32),
                            )),
                            time: Some(start.elapsed().as_secs_f64()),
                            ..Default::default()
                        },
                        |root| {
                            let ctx = root.ctx();
                            eframe::egui::Area::new(eframe::egui::Id::unique("probe-overlay"))
                                .fixed_pos(eframe::egui::pos2(16.0, 16.0))
                                .show(ctx, |ui| {
                                    eframe::egui::Frame::new()
                                        .fill(eframe::egui::Color32::from_black_alpha(180))
                                        .inner_margin(10)
                                        .show(ui, |ui| {
                                            ui.label(
                                                eframe::egui::RichText::new(
                                                    "ANGLE + mpv + egui (GPU)",
                                                )
                                                .color(eframe::egui::Color32::WHITE),
                                            );
                                            ui.label(
                                                eframe::egui::RichText::new(format!(
                                                    "Backend: {} | {:.1}s | Esc closes",
                                                    property(handle, c"hwdec-current")
                                                        .unwrap_or_default(),
                                                    start.elapsed().as_secs_f64()
                                                ))
                                                .color(eframe::egui::Color32::WHITE),
                                            );
                                        });
                                });
                        },
                    );
                    let primitives = egui_ctx.tessellate(output.shapes, output.pixels_per_point);
                    painter.paint_and_update_textures(
                        [width as u32, height as u32],
                        output.pixels_per_point,
                        &primitives,
                        &mut output.textures_delta,
                    );
                    ui_frames += 1;
                    assert_ne!(swap(display, surface), 0);
                    mpv::mpv_render_context_report_swap(rctx);
                    renders += 1;
                }
                if last.elapsed() >= Duration::from_secs(2) {
                    last = Instant::now();
                    println!(
                        "sample {}",
                        serde_json::json!({"seconds": start.elapsed().as_secs_f64(),
                    "hwdec": property(handle, c"hwdec-current"), "codec": property(handle, c"video-format"),
                    "width": property(handle, c"width"), "height": property(handle, c"height"),
                    "decoder_drops": property(handle, c"decoder-frame-drop-count"),
                    "output_drops": property(handle, c"frame-drop-count"), "renders": renders, "ui_frames": ui_frames})
                    );
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            painter.destroy();
            mpv::mpv_render_context_free(rctx);
            mpv::mpv_terminate_destroy(handle);
            make_current(display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            destroy_surface(display, surface);
            destroy_context(display, context);
            terminate(display);
            FreeLibrary(gles);
            FreeLibrary(egl);
        }
    }
}
