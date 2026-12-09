# AGENTS.md — simpleDouyin

本文件面向后续接手修改本项目的 AI Agent，记录项目架构、构建运行规范、核心坑点与安全红线。

## 1. 项目概览
- **应用名称**：`simpleDouyin`（仓库目录 `simpleDouyin`，Cargo 二进制名 `simpleDouyin`）
- **定位**：轻量、原生暗色风格的 Windows 抖音桌面客户端（游客开箱即用 + 导入浏览器 Cookie 只读增强）。
- **技术栈**：
  - Rust Edition 2024（`stable-x86_64-pc-windows-gnu` + MinGW-w64）
  - GUI：`eframe` / `egui 0.38`（`glow` 后端，Windows 默认通过同目录 ANGLE `libEGL.dll`/`libGLESv2.dll` 启动 EGL/GLES3 over D3D11，缺失或加载失败自动回退 WGL；可通过 `SIMPLEDOUYIN_BACKEND=wgl` 强制回退）
  - 播放：`libmpv`（`libmpv2-sys`，`MPV_RENDER_API_TYPE_OPENGL` GPU FBO 直出 + `hwdec=auto-safe` + `cache-on-disk=no`，在硬件 D3D11 ANGLE 上默认启用 `gpu-hwdec-interop=d3d11-egl` 实现 `d3d11va` 零回拷硬解，WGL 回退模式下自动使用 `d3d11va-copy`；双实例纯内存预热）
  - 网络：`reqwest 0.12`（`blocking` + `rustls-tls` + `http2`），自实现 SM3 + `a_bogus` 签名
  - 图像：`image 0.25`（`jpeg`, `png`, `webp`, `gif`）
- **参考仓库**：同级目录 `../MyDouyin`（Go 客户端）可用于查阅抖音 Web 接口参数与字段格式。

## 2. 目录与模块地图
- `src/main.rs`：主窗口与全部 UI 状态（无边框合并标题栏、左停靠栏、视频舞台与竖向滑动动画、右侧栏、底部控制栏与各类浮层、评论/合集侧栏、UP 主主页与喜欢/收藏网格、大图灯箱、Cookie 登录弹窗、panic 崩溃日志钩子）。
  - 文件首行启用 `#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]`，debug 与 release 启动均不弹 CMD 黑窗，但 `cargo test` 仍保留控制台输出。
- `src/douyin.rs`：抖音 Web 客户端（只读 API）：
  - 推荐流 `/aweme/v1/web/tab/feed/`（自动过滤直播 `cell_room`/`aweme_type == 101` 与纯图文占位 `aweme_type == 68`）
  - 评论列表 `/aweme/v1/web/comment/list/`（含 `image_list` 配图与 `sticker` 表情包解析）
  - 官方行内小表情表 `/aweme/v1/web/emoji/list`
  - 弹幕窗口 `/aweme/v1/web/danmaku/get_v2/`（32 秒分段）
  - UP 主资料与作品 `/aweme/v1/web/user/profile/other/`、`/aweme/v1/web/aweme/post/`
  - 个人资料、我的喜欢、我的收藏、云端观看历史（Cookie 登录态只读）：`profile/self/`、`aweme/favorite/`、`POST aweme/listcollection/`、`GET /aweme/v1/web/history/read/`
  - 链接直达与用户查找：`v.douyin.com` 短链无页面重定向解析、单条视频详情 `/aweme/v1/web/aweme/detail/`、用户搜索 `/aweme/v1/web/discover/search/`（`search_channel=aweme_user_web`）
  - 合集 `/aweme/v1/web/mix/aweme/`
  - 清晰度提取（`4K / 2K / 1080P / 720P / 540P / 智能`，跳过无音频的 `dash` 与 `adapt*`）与 `video.meta` EBU R128 响度元数据（LUFS / Peak）解析
- `src/sign.rs`：SM3 哈希与抖音 `a_bogus` 签名实现。
- `src/browser_login.rs`：安全浏览器扫码登录（调用本机 Edge/Chrome `--app` 独立临时 `--user-data-dir` 与本地环回 CDP `Storage.getCookies` 获取完整 `.douyin.com` Cookie，完成后发 `Browser.close` 并清理临时目录，与手动导入 Cookie 共存，登录态仍保持纯只读）。
- `src/angle_backend.rs`：Windows ANGLE/EGL 引导（优先从 `SIMPLEDOUYIN_ANGLE_DIR` 或 exe 同目录/`angle/` 预加载 `libGLESv2.dll` / `libEGL.dll` 并通过 `vendor/glutin-winit` 启用 EGL-first，失败无感回退 WGL，支持 `SIMPLEDOUYIN_BACKEND=wgl` 关闭）。
- `src/mpv_player.rs`：双实例 `libmpv` 播放器（`player` + `standby` 纯内存预热 `cache-on-disk=no`、`MPV_RENDER_API_TYPE_OPENGL` FBO 渲染 + GPU `glBlitFramebuffer` 切屏快照、两阶段帧屏障、断点续播 `load_at`、硬件 D3D11 ANGLE 下默认 `d3d11-egl` 零回拷硬解、1:1 单次视频帧重绘调度、实时 `hwdec-current` 状态与基于 `video.meta` LUFS + `alimiter` / `dynaudnorm` 的音量均衡）。
- `src/danmaku.rs`：弹幕 32 秒窗口预拉调度、平滑插值时钟与独立位置更新限帧（30/48/60/原生）、多轨道防重叠排布、6 秒同文刷屏合并（`×N`）、弹幕样式/音量均衡/清晰度偏好设置数据结构（持久化见 `settings_store.rs`）。轨道布局仅缓存文字和尺寸，不要跨帧保存 Galley/文字 mesh：egui 字体图集重建后旧 UV 会失效，可见文字每次 UI pass 从 egui 排版缓存重新获取。
- `src/playback_diagnostics.rs`：F8 / 右键清晰度打开实时播放诊断（主/预热播放器、实际硬解/copy-back、编码、分辨率、帧率、丢帧、OpenGL 渲染器）；mpv 属性播放时每 500ms、暂停/预热时每 2s 采样；约 5s/30s 丢帧增量在加载/跳转/暂停等操作或计数回退时重新采样，近期警告/错误只驻留内存并过滤地址/凭据；load_seq 隔离旧状态。不要将 OpenGL 渲染等同于硬解，也不要将非 `*-copy` 后端视为已验证全链路零拷贝。
- `src/playback_idle.rs`：最小化/网格立即、暂停超过 60s 后停止下一条预热，恢复自动重建；切屏动画使用旧播放器纹理时延后 stop。最小化不自动暂停当前音频，失焦不作为停预热依据。mpv 工作线程用命令通道 recv_timeout 替代 sleep（播放约16ms，暂停/预热100ms，空闲250ms），命令即时唤醒，不要绕过帧屏障。
- `src/settings_store.rs`：设置加载与后台保存（400ms 防抖、同目录临时文件原子替换、失败保留快照重试、退出 flush）。设置变更统一走 `SettingsWriter::schedule`，不要在 UI 线程直接写盘。
- `src/watch_history.rs`：本地观看历史模型与后台防抖原子持久化（`%APPDATA%\simpleDouyin\watch_history.json`，上限 300 条，去重置顶，播放满 2 秒自动记入，点击时通过 `video_detail` 拉取最新流地址，退出 flush）。
- `src/feed_history.rs`：推荐流上限 300 条，超限时保留当前条及最多 100 条前序历史，同步修正索引和去重集合；`feed_offset` 保持显示条数连续。
- `src/download.rs`：固定 2 个工作线程、32 项等待队列的后台流式无水印视频下载器（通过 Win32 `SHGetKnownFolderPath(FOLDERID_Downloads)` 定位系统「下载」文件夹、`.mp4.part` 原子落盘、自动清洗文件名与防重名、右键资源管理器定位文件）。
- `src/image_cache.rs`：2 线程异步图片下载与解码缓存（容量上限 192 条 / 56MB，提供 `paint_cover_image` 裁剪填充与 `paint_contain_image` 等比完整展示；解码线程具备 `catch_unwind` 隔离，失败项 30s 后允许重试，待下载队列 LIFO 并在满 64 项时淘汰最旧项，LRU 查找 O(1)，淘汰全表扫描 192 项）。
- `src/ui_icons.rs`：矢量控件图标、渐变与嵌入的 128×128 平滑抗锯齿 PNG 图标集（`IconSet`）。
- `assets/`：
  - `assets/icon.png`（256×256 应用图标，用于任务栏与左上角 Logo）
  - `assets/icons/{heart,star,comment,share,headphones,download}.png`（1024px 超采样下采样至 128×128 的纯白平滑透明 PNG，绘制时动态着色）
- `mpv-dev/`：本地 `libmpv-2.dll`、`libmpv.dll.a` 与头文件（构建由 `build.rs` 拷贝 DLL 到输出目录，勿提交至远端）。
- `angle-dev/`：本地独立 ANGLE D3D11 运行库（`libEGL.dll`、`libGLESv2.dll`、`d3dcompiler_47.dll`，由 `build.rs` 自动拷贝至 `target/{debug,release}`，勿提交至远端）。
- `vendor/glutin-winit/`：基于 `glutin-winit 0.5.0` 的最小补丁（通过 `[patch.crates-io]` 提供 `simpledouyin_prefer_egl` 开关以在 Windows 上优先选择 ANGLE/EGL）。
- `installer/simpleDouyin.iss`：Inno Setup 6 安装包脚本（免 UAC 安装到 `%LocalAppData%\Programs\simpleDouyin`，自动解压运行库并创建桌面与开始菜单快捷方式）。
- `scripts/package-windows.ps1`：本地一键构建与打包脚本（生成安装版 `.exe`、便携版 `.zip` 及 `.sha256`）。
- `.cargo/config.toml`：本地构建节流与 MinGW 工具链配置（gitignored；同 `mpv-dev/`、`angle-dev/` 一样，在重新克隆或跨机器拷贝仓库时需单独准备）。

## 3. 构建、测试与启动规范（重要）
### 硬件节流红线
本机为 i7-10875H / 16 GB RAM，**务必始终限制并发并降低优先级**，防止编译卡死 Windows：
- 使用 `cargo build -j 2` / `cargo test -j 2`
- 保持 `.cargo/config.toml` 中 `jobs = 2` 与 `Cargo.toml` 中 `[profile.dev] debug = 0`
- PowerShell 构建前将当前进程优先级设为 `BelowNormal`

### 标准测试 / 构建命令（PowerShell 7）
Windows 下重新编译前**必须先杀掉正在运行的 `simpleDouyin` 进程**（否则链接时报 `os error 5`）：
```powershell
Get-Process simpleDouyin -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
[System.Diagnostics.Process]::GetCurrentProcess().PriorityClass = 'BelowNormal'
$mingw = "C:\Users\lin\AppData\Local\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.MSVCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$mingw;$env:PATH"
Set-Location C:\Users\lin\Desktop\test\simpleDouyin

cargo test -j 2
cargo build -j 2
```
- **不要由 Agent 主动弹出 GUI 窗口**：CLI 终端环境拉起的 GUI 窗口容易被会话/沙箱回收或无法前台弹出。完成 `cargo test -j 2` 与 `cargo build -j 2` 后，直接告知用户构建完成即可，**由用户自行双击运行 `target\debug\simpleDouyin.exe` 验证**（除非用户明确要求启动）。

## 4. 安全与风控红线（绝不可违反）
1. **严禁发送任何写请求**：切勿使用导入的浏览器 Cookie 发起点赞、收藏、关注、发评论、发弹幕等写操作 POST。缺少浏览器风控 SDK 生成的 `bd-ticket-guard-*` 和 `x-tt-session-dtrait` 会直接被抖音拒收并**立即踢掉用户全端登录态**。右侧栏的喜欢/收藏图标必须保持**纯只读状态展示**。
2. **Argus / 签名头**：所有签名请求必须走 `Client::request_signed` / `get_signed`（自动附加 `a_bogus`、`uifid`、`x-tt-argus: 1` 及 `Referer: https://www.douyin.com/`），否则会触发 `403 ArgusSecurityPlugin Uifid Not Found`。
3. **敏感信息**：严禁把用户的 Cookie、Token 写入仓库文件或 `.git/config`。本地持久化均放在 `%APPDATA%\simpleDouyin\`。

## 5. 本地数据与排错路径
运行时数据统一保存在 `%APPDATA%\simpleDouyin\`（首次启动时若不存在则自动兼容迁移旧 `%APPDATA%\douyin-egui\` 中的 `session.json` 与 `settings.json`）：
- `session.json`：已导入的登录 Cookie（启动自动恢复登录态）
- `settings.json`：音量均衡开关、清晰度偏好 `quality_pref`（重启恢复，视频缺少该档位时仅临时回退，不覆盖偏好）与弹幕设置（开关、合并刷屏、区域占比、不透明度、字号、速度、帧率）
- `watch_history.json`：本地观看历史（最多 300 条作品元数据与观看时间）
- `crash.log`：panic 崩溃堆栈日志（由 `src/main.rs` 的 `install_crash_logger` 自动追加写入）

## 6. 开发约定与常见坑点
- **防 `clamp` panic**：侧栏/窗口动画展开与缩放时宽度可能很窄，任何 `f32::clamp(lo, hi)` 在 `hi` 为动态值时必须保证 `hi >= lo`，避免触发 `min > max` panic。
- **防切视频闪旧帧**：不要绕过 `mpv_player.rs` 的 `START_FILE`（校验 `path == target_url`）-> `PLAYBACK_RESTART` 两阶段屏障与 `load_seq` 校验。
- **egui 0.38 API**：
  - 使用 `ui.make_persistent_id(...)` 替代废弃的 `egui::Id::new(...)`（保持 0 warnings）。
  - 弹窗使用 `Order::Foreground`（不要用 `Order::Tooltip`，否则输入框无法接收键盘/粘贴事件）。
- **新增图标风格统一**：右侧栏大图标统一使用 1024px 超采样绘制再 Lanczos 缩放到 128×128 的纯白平滑透明 PNG 放在 `assets/icons/` 并通过 `include_bytes!` 纳入 `ui_icons::IconSet`，不要手写锯齿多边形。
- **防 `d3d11va` 硬解绿边与拉伸**：`mpv_player.rs` 必须显式设置 `gpu-dumb-mode=no`（仅删除该项会回退到 `auto`，在 `bilinear` + 无抖动下仍会自动进入 dumb mode），否则 `d3d11-egl` 零回拷硬解在竖屏 2K/HEVC 等存在硬件对齐 padding 的视频上会跳过裁剪，导致右侧出现绿边且画面横向挤压；保留 `bilinear` + `fbo-format=rgba8` + `dither-depth=no` + `deband=no` 即可兼顾低 GPU 负载与正确裁剪。
- **验证要求**：每次改完代码后至少执行 `cargo test -j 2` 与 `cargo build -j 2`（保持 0 warnings），编译完成后交由用户自行打开 `target\debug\simpleDouyin.exe` 验收，不要自动拉起应用窗口。
