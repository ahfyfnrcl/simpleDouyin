# Local patch provenance

Source: crates.io `glutin-winit` 0.5.0 (MIT), from the Cargo registry cache.
Original registry checksum: `85edca7075f8fc728f28cb8fbb111a96c3b89e930574369e3e9c27eb75d3788f`.

Only modifications:
- Added empty `simpledouyin-angle` Cargo feature.
- Added `simpledouyin_prefer_egl(bool)` and an atomic flag under that feature.
- When that flag is set, use `EglThenWgl` rather than eframe's hardcoded
  `WglThenEgl` preference on Windows. No change when disabled.

The application uses this hook on Windows when bundled ANGLE DLLs (or explicit
`SIMPLEDOUYIN_ANGLE_DIR`) are loaded at startup, falling back to WGL if unavailable
or disabled via `SIMPLEDOUYIN_BACKEND=wgl`. No global environment mutation or
Cargo-registry source modification. Upstream license is retained. Revisit/remove
this patch if eframe gains a native EGL preference option.
