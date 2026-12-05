# mpv / WGL direct-decoding experiment

Branch: `experiment/mpv-direct-interop`. Default playback backend remains unchanged.

## Reproduce

Use Windows, a local video, and the existing `mpv-dev/libmpv-2.dll`. The probe
shares the app's real `mpv_player.rs`, eframe/glow context and FBO render path.
It creates exactly one muted player, with no network client, login, image cache,
danmakus or standby player. The local file argument is not stored in the report.

PowerShell (follow AGENTS.md toolchain setup and BelowNormal priority):

```powershell
cargo build --example interop_probe --features interop-probe -j 2
$env:PATH = "$PWD\mpv-dev;$env:PATH"
$env:SIMPLEDOUYIN_PROBE_HWDEC = "auto-safe"
$env:SIMPLEDOUYIN_PROBE_INTEROP = "auto"
.\target\debug\examples\interop_probe.exe "C:\path\sample.mp4" 12
```

Run sequentially, not concurrently. Try `d3d11va`, `dxva2`, `nvdec` for HWDEC.
For INTEROP try `auto`, `d3d11va`, `dxva2-dxinterop`, `cuda`, `no`.
`no` disables GPU interop probing, **not hardware decoding with copy-back**.
Clear these environment variables after the experiment. Normal builds do not
honor them unless explicitly built with `--features interop-probe`.

`SIMPLEDOUYIN_PROBE_LEGACY_DIRTY=1` restores the old notification-as-frame render
condition for A/B measurement. It is not a production setting.

## Observed results on this machine

Local 1920x1080 H.264, 23.976fps, roughly 960x540 probe window:

| Requested hwdec | Interop | Actual hwdec-current |
| --- | --- | --- |
| auto-safe | auto | d3d11va-copy |
| d3d11va | auto | no (software fallback) |
| dxva2 | auto | no (software fallback) |
| nvdec | auto | no (software fallback) |
| auto-safe | d3d11va | d3d11va-copy |
| auto-safe | no | d3d11va-copy |

GL renderer: Intel UHD Graphics. WGL_NV_DX_interop and WGL_NV_DX_interop2 are
reported; GL_EXT_memory_object_win32 and GL_EXT_semaphore_win32 are not.
Extension presence alone does not supply mpv with the native devices it needs.

With interop=auto, mpv probes CUDA and reports cuGLGetDevices failure on the Intel
GL context. Restricting interop to d3d11va or no avoids this CUDA probe while
retaining copy-back hardware decoding. This is a plausible source of discrete
GPU wake-up; **GPU engine counters/power have not yet been measured**, so it is
not proof of the user's observed discrete GPU load or of an improvement.

In 10-second old/new dirty-condition tests, both produced about 229 actual
renders, and about 466 UI updates. During stable playback, this corresponds to
~24 video renders/s but ~48 UI updates/s. Removing the dirty condition did not
produce a meaningful reduction in this sample. It does not explain the reported
threefold GPU difference. No sustained decoder drops were seen in these short
runs; output drop counters included a few startup drops.

## ANGLE follow-up: direct decoding works

Added `examples/angle_probe.rs` and `examples/support/probe_window.rs`. This
uses an explicit hardware D3D11 ANGLE display, ES3 window surface, libmpv OpenGL
Render API, and an egui_glow overlay in the same context. There is no pixel
readback in the probe. The initial offscreen pbuffer check was followed by a
visible/resizable Win32 window; vertical flip was adjusted for default-buffer
presentation. This is a minimal render proof, not the full app/window runner:
no audio, network, standby, input integration or full-screen support.

```powershell
cargo build --example angle_probe --features interop-probe -j 2
$env:PATH = "$PWD\mpv-dev;$env:PATH"
.\target\debug\examples\angle_probe.exe "C:\path\ANGLE" "C:\path\sample.mp4" auto-safe 16
```

Local-only experiment loaded the existing ANGLE DLLs from OBS's obs-browser
installation by explicit path. They were **not copied into this repo or packaged**.
Production must source, pin, verify, and distribute its own suitable ANGLE build
with licenses. Do not make app startup depend on an installed OBS/browser.

Result with the same local 1080p H.264:

- ANGLE renderer reports Intel UHD Graphics / D3D11 / OpenGL ES 3.0.
- Both requested `d3d11va` and `auto-safe` yield actual **d3d11va**, not copy-back.
- mpv loads `d3d11-egl`; video frames remain `d3d11[nv12]` through its filters.
- EGL stream/D3D texture sharing extensions are available. `EGL_EXT_device_query`
  is absent from the display extension list but can be a client extension; mpv
  checks both, and successfully obtains the ANGLE D3D11 device.
- 16s visible test: decoder drop count stayed 0; output count stayed at 4 after
  startup; ~24 video renders/s with egui overlay drawn at video cadence.

Short per-process `Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine`
samples (not whole-card totals):

| Probe | Adapter LUID | 3D samples | VideoDecode samples |
| --- | --- | --- | --- |
| WGL, auto interop | 0x10C6C (Intel renderer) | 20/20/20% | no nonzero samples |
| WGL, auto interop | 0x10F58 (second adapter) | 2/2/3% | 3/4/4% |
| ANGLE, d3d11-egl | 0x10C6C | 15/18/16% | 3/4/4% |
| WGL, interop=no | 0x10C6C | 27/23% | 4/3% |

ANGLE and WGL `interop=no` had no nonzero second-adapter entries in these
snapshots. This supports that auto probing/selection can involve the other
adapter, not merely a theoretical CUDA initialization concern. It does not
establish the exact cause of the user's complete-app percentages. Both probes
are single-player, short, dev-build tests; UI frame scheduling differs (~48/s
in the WGL example vs ~24/s in this ANGLE example), so these numbers are NOT an
apples-to-apples benchmark isolating only copy-back cost. LUIDs are machine/session
specific; engine percentages must not be summed as a whole-GPU percentage.

## Full app integration (opt-in, not released)

Implemented `angle-experiment`, `src/angle_backend.rs`, and a small vendored
`glutin-winit` 0.5.0 patch. eframe hardcodes WGL-first and exposes no preference
hook; the patch adds a feature-gated atomic EGL-first opt-in. Its default behavior
is unchanged (see `vendor/glutin-winit/SIMPLEDOUYIN-PATCH.md`). No registry source was
modified. ANGLE modules are loaded from explicit absolute paths and kept alive
for process lifetime; dependencies search only the specified DLL directory and
system32. No global PATH, DLL search-directory, environment or graphics setting
is modified by the app.

```powershell
cargo build --features angle-experiment -j 2
$env:SIMPLEDOUYIN_ANGLE_DIR = "C:\path\ANGLE"
.\target\debug\simpleDouyin.exe
# Remove the variable and restart for WGL, even with this feature compiled:
Remove-Item Env:SIMPLEDOUYIN_ANGLE_DIR
```

The normal build does not inspect this environment variable. Explicit missing or
invalid DLL paths return a startup error; remove the variable to recover. glutin
can fall back to WGL if EGL display initialization fails; mpv picks the EGL
resolver / restricted `d3d11-egl` only when an actual EGL context is current.
Normal software/copy-back fallback remains available through mpv `auto-safe`.
This first integration relies on ANGLE's default backend selection (the local
build chooses hardware Intel D3D11); other ANGLE versions/adapters are untested.

Validation:

- Full app F8: ANGLE Intel D3D11, actual `d3d11va` on a portrait 1080×1920 H.264
  feed item, and on a different 1920×1080 item after keyboard switching.
- Minimal same-runner dual-player test (`SIMPLEDOUYIN_PROBE_DUAL=1`): prerendered
  standby activation, GPU snapshot/reload, second activation. Both eventually
  report `d3d11va`, no init error; GL error before teardown = 0, exit 0. The
  paused standby's first diagnostic may be unavailable until its next sample;
  initial/reload barriers correctly report not ready while loading.
- Full app smoke: posted keyboard commands for page fullscreen, F11 enter/exit,
  next/previous; Win32 resize/minimize/restore; process stayed alive and normal
  close exited 0. No crash log. This is not exhaustive visual/DPI/interaction
  validation, nor proof that every transition is artifact-free.
- Default and feature-enabled tests: 32 passed, 1 ignored each; default app and
  feature-enabled app/examples compiled without warnings.

A/B repeated with the **same eframe example**, file and ~960×540 window (single
player; main app was also open, so no claim about total-machine load):

| Backend | Actual hwdec | Intel 3D samples | Other nonzero entries |
| --- | --- | --- | --- |
| WGL / auto | d3d11va-copy | 18/15/15% | Second adapter: 3D 2/2/2%, decode 3/3/3% |
| ANGLE | d3d11va | 17/17/17% | Intel decode 3/3/3%; no second-adapter nonzero entry |

Both reach ~48 UI updates/s and ~24 actual renders/s after startup. This tighter
comparison **does not show a clear Intel 3D reduction**, unlike the different-
runner initial test above. Avoid claiming that direct interop alone solves the
full-app high GPU load. The repeatable gain here is direct decode on the render
adapter and elimination of nonzero second-adapter entries in these snapshots.

Remaining gates: pinned/licensed standalone ANGLE packaging, broader adapter
compatibility and fallback/error UI, controlled full-app same-video benchmark,
DPI/visual transition verification, prewarm cost, UI/danmaku repaint analysis.
Default/released builds remain WGL. No experimental commit/tag/release yet.

## Interpretation and next experiments

- Do not force a direct hwdec in production: these tests fell back to software.
- The existing native WGL render-api path has not demonstrated direct hardware
  decoding. No zero-copy claim or GPU-utilization improvement is warranted.
- Inspect whether update callback + report_swap creates redundant UI wakes.
- Measure per-process GPU engines with auto vs restricted interop before adopting
  a CUDA-probe restriction, including startup and steady-state measurements.
- To remove copy-back, prototype an ANGLE/EGL context or native D3D11 output and
  explicit texture sharing. That requires more than changing the hwdec option.
- Upstream reference (master, not necessarily identical to the bundled DLL):
  `video/out/opengl/hwdec_dxva2gldx.c` expects native `dxinterop_device_HANDLE`
  and `IDirect3DDevice9Ex` resources; `libmpv_gl.c` creates a blank GL ra context.
  The library render API does not inherit mpv's standalone WGL/DX presentation
  context automatically.
