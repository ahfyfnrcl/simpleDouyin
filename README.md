# simpleDouyin

用 Rust 写的原生暗色风格 Windows 抖音桌面客户端。界面基于 `egui` / `eframe`，视频播放内核基于 `libmpv`，支持游客开箱即用、浏览器扫码登录与手动导入 Cookie 只读增强。

> [!IMPORTANT]
> simpleDouyin 是个人开源项目，与抖音（Douyin）及字节跳动没有任何官方关联。应用所有数据仅在本地运行和存储，不收集任何遥测或统计信息。请仅使用个人账号合理浏览，并遵守对应平台的服务条款。

---

## 主要功能

- **无边框桌面体验**：合并 Windows 标题栏与顶部控制区、自定义应用图标（EXE 内嵌多尺寸 Logo，支持桌面快捷方式）、无黑框启动（`windows_subsystem = "windows"`）、平滑竖向滑动切视频、自动过滤直播卡片；竖屏与方屏视频自动配备低开销高斯模糊氛围背板；顶部内置「公告」弹窗（核心只读声明 + 快捷键速查）。
- **原生 GPU 零回传硬解 + 纯内存不写盘双引擎**：双 `libmpv` 实例（主播放 + 后台纯 RAM 预热，`cache-on-disk=no`），Windows 默认通过随包内置的 ANGLE D3D11/EGL 运行库 + `libmpv` `d3d11-egl` 实现 **`d3d11va` 零回传硬解直出**，配合轻量 GPU 渲染管线（`rgba8` + `bilinear`）与 1:1 视频帧重绘调度，10 代核显亦可流畅播放 4K60 HEVC；若缺失或加载异常则自动无感回退 WGL（也支持通过环境变量 `SIMPLEDOUYIN_BACKEND=wgl` 手动切回 WGL，例如在部分 NVIDIA 独显环境下遇到画面异常时使用）。悬停底部清晰度按钮可查看实际解码状态，右键或按 `F8` 打开播放诊断（含约 5s / 30s 丢帧增量）；暂停超过 10 秒、最小化或浏览网格时自动停止下一条预热，恢复后按需重建，配合严格两阶段帧屏障，切视频不闪旧帧、即点即播。
- **清晰度切换**：支持 `4K` / `2K` / `1080P` / `720P` / `540P` / `智能`（自动保留抖音 H.265 混流 MP4 的 4K / 2K 档位并过滤无音频 DASH），播放中切换清晰度自动断点续播，清晰度偏好本地保存并在重启后恢复；视频缺少所选档位时临时回退，不覆盖偏好。
- **只读登录与个人内容（双模式共存）**：支持**浏览器扫码登录**（调用系统自带 Edge / Chrome 打开隔离临时抖音官网窗口，扫码确认后自动获取完整 Cookie 并关闭清理临时目录，不碰日常浏览器数据）以及**手动导入浏览器 Cookie**（Raw Header、JSON 数组、DevTools 表格及剪贴板一键粘贴），解锁 **关注页信息流**、**我的喜欢**、**我的收藏**、完整 UP 主主页翻页以及右侧只读喜欢/收藏状态指示。
- **抖音图集与实况支持**：推荐流、关注流、作者主页、我的喜欢/收藏、合集与分享链接（含 `/note/` 图文及实况链接）均原生支持图集与实况（Live Photo）浏览——实况图片自动循环播放短视频并同步配乐与停留时长，支持自动轮播与空格暂停、左右切图按钮与 `← / →` 翻图、底部分段点击进度条、模糊氛围背板以及一键保存高清无水印原图。
- **评论区与合集侧栏**：
  - 评论区采用清晰加粗排版，支持抖音官方行内小表情图文混排（`[微笑]`、`[捂脸]` 等）、表情包（`sticker`）、静态配图以及 **GIF / 动态 WebP / APNG 动图** 直接播放（仅视口内推进动画，零离屏开销），点击支持全屏大图灯箱预览，点击评论者头像或昵称可直接进入 TA 的主页；
  - 视频所属合集自动显示胶囊入口，支持合集剧集列表与连续播放。
- **用户主页「作品 / 喜欢」标签**：进入任意用户主页可浏览 TA 的作品列表，并在对方公开喜欢时直接切换查看并连播 TA 的「喜欢」列表（查看本人主页额外支持「收藏」标签）。
- **弹幕与个性化设置**：32 秒窗口分段预拉、平滑插值时钟、多轨道防重叠、egui 自动失效的文字排版缓存与刷屏自动合并（`×N`），支持自定义显示区域（1/4 屏 / 半屏 / 3/4 屏 / 全屏）、**弹幕帧率**（`30fps` / `48fps` / `60fps` / `原生`）、不透明度、字号、速度并本地持久化。
- **音量均衡**：优先读取抖音 `video.meta` 自带的 EBU R128 响度元数据（`-16 LUFS` 目标 + `alimiter` 软限幅防破音），无元数据时自动以 `mpv` `dynaudnorm` 兜底，音量弹窗内一键开关。
- **链接直达与用户查找**：顶部入口或 `Ctrl+K` 打开直达弹窗，支持粘贴抖音分享口令、`v.douyin.com` 短链、视频/图文/用户主页链接、视频 ID、`sec_uid`、抖音号或昵称（支持一键「粘贴并直达」、多用户候选列表选择进入主页，并自动持久化保存最近跳转成功的作者与视频记录，支持一键重访、单条删除与清空）。
- **无水印视频与图集下载**：右侧栏一键后台下载当前清晰度无水印视频或图集当前张高清原图到 Windows 系统「下载」文件夹（最多 2 路同时下载，其余排队，实时显示百分比，`.part` 原子落盘防残缺，右键直接打开目录并定位文件）。
- **播放模式齐全**：可拖动进度条与悬停时间预览、倍速（`0.75x–2.0x`）、连播 / 单条循环、清屏模式、听抖音（纯音频）、页面全屏（纯视频无边，鼠标移到顶部或底部自动浮现窗口控制按钮与播放条）与系统全屏。

---

## 快捷键与鼠标操作

| 操作 | 快捷键 / 鼠标 |
| --- | --- |
| 下一条 / 上一条视频 | `↓` / `J`、`↑` / `K`，或鼠标滚轮 |
| 暂停 / 继续 | `空格`，或单击视频画面 |
| 快退 / 快进 5 秒 · 图集切图 | `←` / `→` |
| 静音切换 | `M`，或右键点击底部音量图标 |
| 清屏模式 | `C` |
| 弹幕开关 | `D` |
| 链接直达 / 查找用户 | `Ctrl+K`（或点击顶部 `链接 / 找人`） |
| 页面全屏（纯视频） | `Y`（`Esc` 退出） |
| 系统全屏 | `F` / `F11` |
| 播放诊断（硬解、回拷、编码、帧率、丢帧与警告） | `F8`，或右键底部清晰度按钮 |
| 关闭弹窗 / 侧栏 / 灯箱 / 返回上一层 | `Esc` |
| 下载视频 / 打开下载目录 | 左键点击右侧下载图标 / 右键定位文件 |

---

## 下载与安装（Windows）

前往 [Releases 页面](https://github.com/qq2291482528/simpleDouyin/releases) 下载：

- **安装版（推荐）**：下载 `simpleDouyin-v*-windows-x86_64-setup.exe`，双击即可自动解压 `simpleDouyin.exe`、`libmpv-2.dll` 与 ANGLE D3D11 运行库到 `%LocalAppData%\Programs\simpleDouyin`（免管理员权限），并自动创建**桌面快捷方式**和**开始菜单快捷方式**，支持系统应用列表干净卸载。
- **便携版**：下载 `simpleDouyin-v*-windows-x86_64.zip`，解压后直接双击 `simpleDouyin.exe` 运行（免安装、无黑框启动）。

> 提示：若在部分独显/驱动环境下遇到画面花屏，可在启动前设置 `SIMPLEDOUYIN_BACKEND=wgl` 或在 Windows「图形设置」中将本程序切换为核显/节能模式。

---

## 从源码构建（Windows）

### 环境要求
- Rust 工具链（`x86_64-pc-windows-gnu`，Edition 2024）
- MinGW-w64（提供 `gcc` / `dlltool`）
- `libmpv` 开发包：将 `libmpv-2.dll`、`libmpv.dll.a` 与 `include/` 放入目录（如项目下的 `mpv-dev/`），并通过环境变量 `MPV_DEV_DIR` 指向该目录
- ANGLE D3D11 运行库（可选，用于启用 `d3d11va` 零回传硬解）：将 `libEGL.dll`、`libGLESv2.dll`、`d3dcompiler_47.dll` 放入项目下的 `angle-dev/`（或通过 `ANGLE_DEV_DIR` 指定）；未提供时仍可正常编译并自动回退 WGL 模式

### 构建命令（PowerShell）

```powershell
$env:MPV_DEV_DIR = "$PWD\mpv-dev"
$env:ANGLE_DEV_DIR = "$PWD\angle-dev" # 可选
cargo test -j 2
cargo build --release -j 2
# build.rs 会自动把 libmpv-2.dll 与 ANGLE DLL 复制到可执行文件旁
.\target\release\simpleDouyin.exe

# 本地一键打包安装版 EXE 与便携版 ZIP（需安装 Inno Setup 6 生成 setup.exe）
.\scripts\package-windows.ps1
```

> 提示：项目根目录下的 [AGENTS.md](AGENTS.md) 记录了更完整的本地开发与调试约定。

---

## 模块结构

| 文件 | 职责 |
| --- | --- |
| `src/main.rs` | `egui` 主界面、无边框窗口、OpenGL 纹理合成、评论/合集侧栏、链接直达与公告弹窗、关注流/UP 主/收藏视图、图集轮播、大图灯箱、崩溃日志钩子 |
| `src/douyin.rs` | 抖音 Web 只读客户端：推荐流、关注页信息流、图集解析、评论与配图/动图贴纸、官方表情表、弹幕、合集、短链与链接解析、用户查找、UP 主主页与公开喜欢、Cookie 鉴权与响度解析 |
| `src/browser_login.rs` | 浏览器扫码登录：拉起本机 Edge/Chrome 隔离临时官网窗口，通过本地环回 CDP 自动同步完整 `.douyin.com` Cookie 并优雅关闭清理 |
| `src/sign.rs` | `a_bogus` 签名实现（SM3 哈希 + RC4 变体） |
| `src/angle_backend.rs` | Windows ANGLE/EGL 引导（自动预加载同目录 ANGLE 运行库并开启 EGL-first，失败无感回退 WGL，支持 `SIMPLEDOUYIN_BACKEND=wgl` 覆盖） |
| `src/mpv_player.rs` | 双实例 `libmpv` 播放器：ANGLE D3D11 `d3d11-egl` 零回传硬解 + 轻量单 pass GPU 管线 + 1:1 帧重绘调度（`cache-on-disk=no`）、两阶段帧屏障、断点续播与音量均衡滤镜 |
| `src/danmaku.rs` | 弹幕 32 秒窗口调度、平滑时钟、独立弹幕位置更新限帧、安全文字缓存、防重叠轨道排布与刷屏合并 |
| `src/download.rs` | 两路并发后台流式下载器、有限排队、Windows 系统「下载」目录识别、文件名清洗与资源管理器定位 |
| `src/playback_diagnostics.rs` | 实时播放诊断窗口、解码后端与 copy-back 区分、近期丢帧增量与操作标记、有限且过滤敏感信息的 mpv 警告日志 |
| `src/playback_idle.rs` | 最小化/网格/长暂停的预热资源策略；不因失焦或最小化暂停当前音频 |
| `src/feed_history.rs` | 推荐流最多保留 300 条、历史淘汰与播放索引修正 |
| `src/settings_store.rs` | 设置加载、后台 400ms 防抖保存、原子替换与退出补存 |
| `src/image_cache.rs` | 4 线程异步图片下载解码与 LRU 纹理缓存（封面、头像、表情、GIF/WebP/APNG 动图零拷贝切帧、竖屏模糊氛围背板） |
| `src/ui_icons.rs` | 矢量控件图标、渐变原语与嵌入的 128×128 平滑抗锯齿 PNG 图标集 |
| `installer/simpleDouyin.iss` | Inno Setup 6 安装包脚本（免管理员安装、自动解压运行库、自动创建桌面与开始菜单快捷方式及卸载项） |
| `scripts/package-windows.ps1` | Windows 一键构建打包脚本（同时产出安装版 `.exe`、便携版 `.zip` 及 `.sha256`） |

---

## 本地数据与安全说明

- **纯只读设计**：本客户端**不会**使用导入的 Cookie 发送点赞、收藏、关注、发评论、发弹幕等写请求（无浏览器风控 SDK 签名的写请求容易导致账号掉登录），右侧喜欢/收藏图标仅用于展示当前状态。
- **本地存储路径**（`%APPDATA%\simpleDouyin\`，首次启动时自动兼容迁移旧 `%APPDATA%\douyin-egui\` 数据）：
  - `session.json`：已导入的浏览器 Cookie
  - `settings.json`：画质偏好、弹幕样式、音量均衡与最近跳转成功记录
  - `crash.log`：发生异常时自动落盘的 panic 堆栈日志

---

## 协议与致谢

代码以 Apache-2.0 协议发布，见 [LICENSE](LICENSE)。

- `a_bogus` 签名算法及部分接口字段参考自 [MyDouyin](https://github.com/margbug01/MyDouyin)（Apache-2.0）与 [Evil0ctal/Douyin_TikTok_Download_API](https://github.com/Evil0ctal/Douyin_TikTok_Download_API)。
- 视频解码与播放依赖 `libmpv`，Windows 默认零回传渲染依赖 [Google ANGLE](https://chromium.googlesource.com/angle/angle)（BSD-3-Clause，Release 打包使用 [mmozeiko/build-angle](https://github.com/mmozeiko/build-angle) 构建）与基于 `glutin-winit`（MIT）的轻量补丁，如二次分发请注意遵守对应开源许可证。
- 本项目仅用于个人学习与桌面浏览体验探索，请遵守抖音平台的服务条款。
