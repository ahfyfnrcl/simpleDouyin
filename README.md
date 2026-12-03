# douyin-egui

用 Rust 写的抖音桌面客户端，只做抖音、游客态（不登录）。界面 egui/eframe，播放内核 libmpv。

界面和播放器都是自己接的：mpv 负责解封装、解码、音视频同步、缓冲、seek，应用只负责把帧画出来和把交互发下去。

## 现在能干什么

- 拉取游客推荐流（`/aweme/v1/web/tab/feed/`），签名 `a_bogus` 在 Rust 里实现
- 一条一屏，上下切换，光标前保持 4 条预取
- 进度条、静音、快进快退、窗口失焦自动暂停
- 作者名、文案、点赞/评论/转发数浮层

| 操作 | 键 |
| --- | --- |
| 下一条 / 上一条 | `↓` `J` / `↑` `K`，或滚轮 |
| 暂停 / 继续 | `空格` |
| 快进 / 快退 5 秒 | `→` / `←` |
| 静音 | `M` |

## 构建

需要：

- Rust（`x86_64-pc-windows-gnu` 或 MSVC 均可，本项目在 GNU 目标下开发）
- mingw-w64（GNU 目标下需要 `dlltool`，且 `.cargo/config.toml` 里指定了 gcc 作 linker）
- libmpv 开发包：把 `libmpv-2.dll` 和 `libmpv.dll.a` 放在一个目录里，用环境变量 `MPV_DEV_DIR` 指过去（默认 `C:/Users/<you>/Desktop/gongsi/.tools/mpv`）

```bash
# 1. 链接 libmpv 的导入库
export MPV_DEV_DIR=/path/to/mpv-dev
export RUSTFLAGS="-L $MPV_DEV_DIR"

# 2. 构建；build.rs 会把 libmpv-2.dll 复制到 exe 旁边
cargo build --release
./target/release/douyin-egui
```

启动后自动拉推荐流并播放第一条。

## 模块

| 文件 | 职责 |
| --- | --- |
| `src/main.rs` | egui 界面、输入、feed 队列与预取 |
| `src/mpv_player.rs` | libmpv 封装：软件渲染出 RGBA 帧，命令通道（load / pause / seek / mute），状态回读 |
| `src/douyin.rs` | 游客 HTTP 客户端：ttwid 注册、查询串拼装、feed 解析 |
| `src/sign.rs` | `a_bogus` 签名，含 SM3 与 SDK 的 RC4 变体 |

## 已知问题

- 单条循环播放，没有"播完自动下一条"
- 进度条只显示，不能拖动
- 1080P 下每帧要 CPU 转一次 RGBA 再上传纹理，约占 0.5–0.8 个核
- 未做登录，点赞/评论/收藏/私信都不支持

## 协议与来源

代码以 Apache-2.0 发布，见 `LICENSE`。

- `a_bogus` 的算法移植自 [MyDouyin](https://github.com/margbug01/MyDouyin)（Apache-2.0），后者又来自 [Evil0ctal/Douyin_TikTok_Download_API](https://github.com/Evil0ctal/Douyin_TikTok_Download_API)。
- 播放依赖 libmpv。发行时请自行确认所用 mpv 构建的许可证（官方构建通常带 GPL 组件）。
- 本项目只用于个人学习，抓取的是抖音公开的游客接口，请遵守抖音的服务条款。
