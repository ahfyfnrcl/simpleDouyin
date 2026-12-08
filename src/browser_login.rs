//! Safe browser-assisted QR login for Windows.
//!
//! Launches the user's installed Microsoft Edge (falling back to Google Chrome)
//! in `--app` mode with an isolated temporary `--user-data-dir` and a loopback
//! CDP debugging port. The user scans the QR code on the official douyin.com
//! page in a genuine browser environment; once login cookies appear, this module
//! reads `.douyin.com` cookies via Browser-level `Storage.getCookies`, closes
//! the temporary browser gracefully, deletes the temporary profile directory,
//! and hands the Cookie header back to the existing read-only `douyin::Client`.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

const DOUYIN_LOGIN_URL: &str = "https://www.douyin.com/";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const UIFID_GRACE_WINDOW: Duration = Duration::from_secs(3);
const CDP_POLL_INTERVAL: Duration = Duration::from_millis(750);
const CDP_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const CHILD_EXIT_CDP_GRACE_OK: Duration = Duration::from_secs(4);
const CHILD_EXIT_CDP_GRACE_ERR: Duration = Duration::from_millis(1200);
const NO_PAGE_CLOSE_STREAK: u32 = 4;
const UNREACHABLE_CLOSE_STREAK: u32 = 3;

#[derive(Debug, Clone)]
pub enum BrowserLoginEvent {
    Status(String),
    CookiesReady(String),
    Cancelled,
    Error(String),
}

pub struct BrowserLoginSession {
    cancel: Arc<AtomicBool>,
    rx: Receiver<BrowserLoginEvent>,
    worker: Option<JoinHandle<()>>,
}

impl BrowserLoginSession {
    pub fn start(ctx: eframe::egui::Context) -> Result<Self, String> {
        let browsers = find_chromium_browsers();
        if browsers.is_empty() {
            return Err(
                "未检测到 Microsoft Edge 或 Google Chrome，请改用「手动导入 Cookie」登录".to_owned(),
            );
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_login_flow(browsers, cancel_worker, tx, ctx);
        });
        Ok(Self {
            cancel,
            rx,
            worker: Some(worker),
        })
    }

    pub fn try_recv(&self) -> Option<BrowserLoginEvent> {
        self.rx.try_recv().ok()
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn cancel_and_join(mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for BrowserLoginSession {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        // Never block the UI thread waiting for a browser teardown; the worker
        // always cleans up its child process and temp profile before exiting.
        let _ = self.worker.take();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BrowserBinary {
    name: &'static str,
    path: PathBuf,
}

fn find_chromium_browsers() -> Vec<BrowserBinary> {
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let mut candidates: Vec<(&'static str, PathBuf)> = vec![
        (
            "Microsoft Edge",
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        ),
        (
            "Microsoft Edge",
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        ),
    ];
    if let Some(ref lad) = local_app_data {
        candidates.push((
            "Microsoft Edge",
            lad.join(r"Microsoft\Edge\Application\msedge.exe"),
        ));
    }
    candidates.push((
        "Google Chrome",
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
    ));
    candidates.push((
        "Google Chrome",
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
    ));
    if let Some(ref lad) = local_app_data {
        candidates.push((
            "Google Chrome",
            lad.join(r"Google\Chrome\Application\chrome.exe"),
        ));
    }

    let mut found = Vec::new();
    let mut seen_paths = Vec::<String>::new();
    for (name, path) in candidates {
        if path.is_file() {
            let key = path.to_string_lossy().to_ascii_lowercase();
            if !seen_paths.contains(&key) {
                seen_paths.push(key);
                found.push(BrowserBinary { name, path });
            }
        }
    }
    found
}

fn diag_log_path() -> PathBuf {
    std::env::var("APPDATA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|a| PathBuf::from(a).join("simpleDouyin").join("browser-login.log"))
        .unwrap_or_else(|| PathBuf::from("simpleDouyin-browser-login.log"))
}

struct DiagLog {
    file: Option<File>,
    started: Instant,
}

impl DiagLog {
    fn new() -> Self {
        let path = diag_log_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .ok();
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(ref mut f) = file {
            let _ = writeln!(f, "=== simpleDouyin browser-login (unix={unix}) ===");
            let _ = f.flush();
        }
        Self {
            file,
            started: Instant::now(),
        }
    }

    fn line(&mut self, msg: &str) {
        if let Some(ref mut f) = self.file {
            let ms = self.started.elapsed().as_millis();
            let _ = writeln!(f, "[+{ms:>6}ms] {msg}");
            let _ = f.flush();
        }
    }
}

fn sanitize_stderr_tail(raw: &[u8]) -> String {
    const MAX_BYTES: usize = 1500;
    let slice = if raw.len() > MAX_BYTES {
        &raw[raw.len() - MAX_BYTES..]
    } else {
        raw
    };
    let text = String::from_utf8_lossy(slice);
    let mut kept = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("cookie")
            || lower.contains("sessionid")
            || lower.contains("sid_tt")
            || lower.contains("uifid")
        {
            continue;
        }
        let clean: String = trimmed
            .chars()
            .filter(|c| !c.is_control() || *c == '\t')
            .collect();
        if !clean.is_empty() {
            kept.push(clean);
        }
    }
    kept.join(" | ")
}

fn pick_free_loopback_port() -> io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

fn send_event(tx: &Sender<BrowserLoginEvent>, ctx: &eframe::egui::Context, ev: BrowserLoginEvent) {
    let _ = tx.send(ev);
    ctx.request_repaint();
}

struct TempBrowserGuard {
    child: Child,
    profile_dir: PathBuf,
    stderr_path: PathBuf,
    ws: Option<MiniWebSocket>,
    done: bool,
}

impl TempBrowserGuard {
    fn read_stderr_tail(&self) -> String {
        match std::fs::read(&self.stderr_path) {
            Ok(bytes) => sanitize_stderr_tail(&bytes),
            Err(_) => String::new(),
        }
    }

    fn shutdown(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        if let Some(mut ws) = self.ws.take() {
            let _ = ws.send_text(r#"{"id":99999,"method":"Browser.close"}"#);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ => thread::sleep(Duration::from_millis(80)),
            }
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // Retry briefly while Edge/Chrome network sub-processes release profile locks.
        for _ in 0..10 {
            if !self.profile_dir.exists() {
                break;
            }
            if std::fs::remove_dir_all(&self.profile_dir).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
    }
}

impl Drop for TempBrowserGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LaunchPlan {
    browser: BrowserBinary,
    disable_gpu: bool,
}

fn build_fallback_plan(
    browsers: &[BrowserBinary],
    tried_browsers: usize,
    tried_disable_gpu: bool,
    exit_code: Option<i32>,
) -> Option<LaunchPlan> {
    if tried_browsers < browsers.len() {
        return Some(LaunchPlan {
            browser: browsers[tried_browsers].clone(),
            disable_gpu: false,
        });
    }
    if !tried_disable_gpu && exit_code.is_some_and(|code| code != 0) {
        return browsers.first().cloned().map(|browser| LaunchPlan {
            browser,
            disable_gpu: true,
        });
    }
    None
}

enum AttemptOutcome {
    Done,
    Retryable {
        browser_name: &'static str,
        exit_code: Option<i32>,
        user_error: String,
    },
}

fn run_login_flow(
    browsers: Vec<BrowserBinary>,
    cancel: Arc<AtomicBool>,
    tx: Sender<BrowserLoginEvent>,
    ctx: eframe::egui::Context,
) {
    let mut log = DiagLog::new();
    let detected = browsers
        .iter()
        .map(|b| format!("{} ({})", b.name, b.path.display()))
        .collect::<Vec<_>>()
        .join(", ");
    log.line(&format!("detected browsers: {detected}"));

    let http = match reqwest::blocking::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            log.line(&format!("reqwest client build failed: {e}"));
            send_event(
                &tx,
                &ctx,
                BrowserLoginEvent::Error(format!("初始化本地客户端失败：{e}")),
            );
            return;
        }
    };

    let mut plan = LaunchPlan {
        browser: browsers[0].clone(),
        disable_gpu: false,
    };
    let mut tried_browsers = 1usize;
    let mut tried_disable_gpu = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            log.line("cancelled before launch attempt");
            send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
            return;
        }
        if plan.disable_gpu {
            tried_disable_gpu = true;
        }

        match run_single_attempt(&plan, &http, &cancel, &tx, &ctx, &mut log) {
            AttemptOutcome::Done => return,
            AttemptOutcome::Retryable {
                browser_name,
                exit_code,
                user_error,
            } => {
                if cancel.load(Ordering::Relaxed) {
                    send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
                    return;
                }
                if let Some(next_plan) =
                    build_fallback_plan(&browsers, tried_browsers, tried_disable_gpu, exit_code)
                {
                    if !next_plan.disable_gpu {
                        tried_browsers += 1;
                    }
                    let note = if next_plan.disable_gpu {
                        format!(
                            "{browser_name} 异常退出，正在以兼容模式（禁用 GPU 加速）重试…"
                        )
                    } else {
                        format!(
                            "{browser_name} 未能建立登录调试通道，正在改用 {} 打开登录窗口…",
                            next_plan.browser.name
                        )
                    };
                    log.line(&format!(
                        "fallback -> {} (disable_gpu={})",
                        next_plan.browser.name, next_plan.disable_gpu
                    ));
                    send_event(&tx, &ctx, BrowserLoginEvent::Status(note));
                    plan = next_plan;
                    continue;
                }
                log.line(&format!("giving up: {user_error}"));
                send_event(&tx, &ctx, BrowserLoginEvent::Error(user_error));
                return;
            }
        }
    }
}

fn format_early_exit_error(browser_name: &str, status: ExitStatus) -> String {
    match status.code() {
        Some(0) => format!(
            "{browser_name} 启动后被已有进程接管或提前退出（常见原因：启动增强 / 组策略限制远程调试或用户目录），可先结束后台进程重试，或改用「手动导入 Cookie」"
        ),
        Some(code) => format!(
            "{browser_name} 异常退出（退出码 {code}，详见 %APPDATA%\\simpleDouyin\\browser-login.log），请重试或改用「手动导入 Cookie」"
        ),
        None => format!(
            "{browser_name} 启动后异常终止（详见 %APPDATA%\\simpleDouyin\\browser-login.log），请重试或改用「手动导入 Cookie」"
        ),
    }
}

fn run_single_attempt(
    plan: &LaunchPlan,
    http: &reqwest::blocking::Client,
    cancel: &AtomicBool,
    tx: &Sender<BrowserLoginEvent>,
    ctx: &eframe::egui::Context,
    log: &mut DiagLog,
) -> AttemptOutcome {
    let browser = &plan.browser;
    let port = match pick_free_loopback_port() {
        Ok(p) => p,
        Err(e) => {
            log.line(&format!("pick_free_loopback_port failed: {e}"));
            send_event(
                tx,
                ctx,
                BrowserLoginEvent::Error(format!("无法分配本地调试端口：{e}")),
            );
            return AttemptOutcome::Done;
        }
    };

    let profile_dir = std::env::temp_dir().join(format!(
        "simpleDouyin-login-{}-{}",
        std::process::id(),
        fastrand::u64(..)
    ));
    if let Err(e) = std::fs::create_dir_all(&profile_dir) {
        log.line(&format!("create_dir_all failed: {e}"));
        send_event(
            tx,
            ctx,
            BrowserLoginEvent::Error(format!("无法创建临时登录目录：{e}")),
        );
        return AttemptOutcome::Done;
    }

    let stderr_path = profile_dir.join("browser-stderr.log");
    let stderr_stdio = File::create(&stderr_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    send_event(
        tx,
        ctx,
        BrowserLoginEvent::Status(format!("正在打开 {} 登录窗口…", browser.name)),
    );

    log.line(&format!(
        "spawning {} (path={}, port={}, profile_dir={}, disable_gpu={})",
        browser.name,
        browser.path.display(),
        port,
        profile_dir.display(),
        plan.disable_gpu
    ));

    let mut cmd = Command::new(&browser.path);
    cmd.current_dir(&profile_dir)
        .arg(format!("--app={DOUYIN_LOGIN_URL}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--remote-debugging-port={port}"))
        .arg("--remote-allow-origins=*")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-mode")
        .arg("--window-size=980,740");
    if plan.disable_gpu {
        cmd.arg("--disable-gpu");
    }
    let child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log.line(&format!("spawn failed: {e}"));
            let _ = std::fs::remove_dir_all(&profile_dir);
            return AttemptOutcome::Retryable {
                browser_name: browser.name,
                exit_code: None,
                user_error: format!("启动 {} 失败：{e}", browser.name),
            };
        }
    };

    log.line(&format!("spawned pid={}", child.id()));

    let mut guard = TempBrowserGuard {
        child,
        profile_dir,
        stderr_path,
        ws: None,
        done: false,
    };

    let (mut ws_url, child_exited_early) =
        match wait_for_cdp_ws_url(http, port, &mut guard.child, cancel, log) {
            Ok(res) => res,
            Err(WaitErr::Cancelled) => {
                log.line("cancelled while waiting for CDP");
                guard.shutdown();
                send_event(tx, ctx, BrowserLoginEvent::Cancelled);
                return AttemptOutcome::Done;
            }
            Err(WaitErr::ExitedBeforeCdp(status)) => {
                let stderr_tail = guard.read_stderr_tail();
                log.line(&format!(
                    "exited before CDP ready: status={status}, stderr={stderr_tail}"
                ));
                guard.shutdown();
                return AttemptOutcome::Retryable {
                    browser_name: browser.name,
                    exit_code: status.code(),
                    user_error: format_early_exit_error(browser.name, status),
                };
            }
            Err(WaitErr::Timeout) => {
                let stderr_tail = guard.read_stderr_tail();
                log.line(&format!(
                    "CDP /json/version timed out after {}s, stderr={stderr_tail}",
                    CDP_STARTUP_TIMEOUT.as_secs()
                ));
                guard.shutdown();
                return AttemptOutcome::Retryable {
                    browser_name: browser.name,
                    exit_code: None,
                    user_error:
                        "等待浏览器调试接口超时，请关闭冲突窗口后重试，或改用「手动导入 Cookie」"
                            .into(),
                };
            }
        };

    log.line(&format!(
        "CDP ready (child_exited_early={})",
        child_exited_early.is_some()
    ));

    let ws = match MiniWebSocket::connect(&ws_url) {
        Ok(ws) => ws,
        Err(e) => {
            let stderr_tail = guard.read_stderr_tail();
            log.line(&format!(
                "MiniWebSocket::connect failed: {e}, stderr={stderr_tail}"
            ));
            guard.shutdown();
            return AttemptOutcome::Retryable {
                browser_name: browser.name,
                exit_code: None,
                user_error: format!("连接浏览器登录通道失败：{e}"),
            };
        }
    };
    guard.ws = Some(ws);
    log.line("CDP WebSocket connected");

    send_event(
        tx,
        ctx,
        BrowserLoginEvent::Status(format!(
            "已打开 {} 抖音官网窗口，请用手机抖音扫码登录（完成后自动关闭）",
            browser.name
        )),
    );

    let start = Instant::now();
    let mut monitor = SessionMonitor::new(child_exited_early.is_some());
    let mut auth_first_seen: Option<Instant> = None;
    let mut next_id: u64 = 1;
    let mut last_target_summary = String::new();
    let mut ws_timeout_streak: u32 = 0;

    loop {
        if cancel.load(Ordering::Relaxed) {
            log.line("cancelled by user");
            guard.shutdown();
            send_event(tx, ctx, BrowserLoginEvent::Cancelled);
            return AttemptOutcome::Done;
        }
        if start.elapsed() > LOGIN_TIMEOUT {
            log.line("login timed out");
            guard.shutdown();
            send_event(
                tx,
                ctx,
                BrowserLoginEvent::Error("扫码登录超时（5 分钟），请重试".into()),
            );
            return AttemptOutcome::Done;
        }
        if !monitor.child_exited {
            if let Ok(Some(status)) = guard.child.try_wait() {
                // Edge can hand off to a relaunched browser process while keeping CDP alive.
                // Do NOT kill the active CDP session solely because the initial PID exited.
                log.line(&format!(
                    "initial browser child exited during active session: {status} (keeping CDP session alive)"
                ));
                monitor.child_exited = true;
            }
        }

        // Track whether the user closed the login window while Edge kept a helper process alive.
        let (probe, target_summary) = probe_open_pages(http, port);
        if target_summary != last_target_summary {
            log.line(&format!("targets changed: {target_summary}"));
            last_target_summary = target_summary;
        }
        match monitor.on_page_probe(probe, auth_first_seen.is_some()) {
            MonitorAction::Continue => {}
            MonitorAction::UserClosed => {
                log.line("closing session: no open pages for consecutive polls");
                guard.shutdown();
                send_event(tx, ctx, BrowserLoginEvent::Cancelled);
                return AttemptOutcome::Done;
            }
            MonitorAction::CdpLost => {
                let stderr_tail = guard.read_stderr_tail();
                log.line(&format!(
                    "CDP unreachable (saw_page={}, child_exited={}), stderr={stderr_tail}",
                    monitor.saw_page, monitor.child_exited
                ));
                guard.shutdown();
                if monitor.saw_page {
                    send_event(tx, ctx, BrowserLoginEvent::Cancelled);
                } else {
                    send_event(
                        tx,
                        ctx,
                        BrowserLoginEvent::Error(format!(
                            "{} 调试连接中断（详见 %APPDATA%\\simpleDouyin\\browser-login.log），请重试或改用「手动导入 Cookie」",
                            browser.name
                        )),
                    );
                }
                return AttemptOutcome::Done;
            }
        }

        let Some(ws) = guard.ws.as_mut() else {
            break;
        };
        let req_id = next_id;
        next_id += 1;
        match cdp_get_cookies(ws, req_id) {
            Ok(cookies) => {
                ws_timeout_streak = 0;
                let now_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                let state = inspect_douyin_cookies(&cookies, now_unix);
                if state.has_auth {
                    let first = *auth_first_seen.get_or_insert_with(Instant::now);
                    if state.has_uifid || first.elapsed() >= UIFID_GRACE_WINDOW {
                        let header = state.header;
                        log.line(&format!(
                            "cookies ready (has_uifid={}, elapsed={}ms)",
                            state.has_uifid,
                            first.elapsed().as_millis()
                        ));
                        send_event(
                            tx,
                            ctx,
                            BrowserLoginEvent::Status("已检测到登录成功，正在验证账号…".into()),
                        );
                        guard.shutdown();
                        send_event(tx, ctx, BrowserLoginEvent::CookiesReady(header));
                        return AttemptOutcome::Done;
                    }
                    send_event(
                        tx,
                        ctx,
                        BrowserLoginEvent::Status("扫码已确认，正在同步完整登录凭据…".into()),
                    );
                }
            }
            Err(err) => {
                log.line(&format!("cdp_get_cookies error: kind={:?}", err.kind()));
                if matches!(err.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
                    ws_timeout_streak += 1;
                    if ws_timeout_streak < 3 {
                        sleep_cancelable(CDP_POLL_INTERVAL, cancel);
                        continue;
                    }
                }
                // Check whether the browser's CDP endpoint is still alive; if so, reconnect
                // the WebSocket instead of closing a healthy browser window.
                if let Some(fresh_ws_url) = fetch_cdp_ws_url(http, port) {
                    ws_url = fresh_ws_url;
                    match MiniWebSocket::connect(&ws_url) {
                        Ok(new_ws) => {
                            log.line("reconnected CDP WebSocket after transient error");
                            guard.ws = Some(new_ws);
                            ws_timeout_streak = 0;
                        }
                        Err(e) => {
                            log.line(&format!("CDP WebSocket reconnect failed: {e}"));
                        }
                    }
                } else {
                    let stderr_tail = guard.read_stderr_tail();
                    log.line(&format!(
                        "WS dropped and CDP endpoint gone (saw_page={}), stderr={stderr_tail}",
                        monitor.saw_page
                    ));
                    guard.shutdown();
                    if monitor.saw_page {
                        send_event(tx, ctx, BrowserLoginEvent::Cancelled);
                    } else {
                        send_event(
                            tx,
                            ctx,
                            BrowserLoginEvent::Error(format!(
                                "{} 登录窗口意外退出（详见 %APPDATA%\\simpleDouyin\\browser-login.log），请重试或改用「手动导入 Cookie」",
                                browser.name
                            )),
                        );
                    }
                    return AttemptOutcome::Done;
                }
            }
        }

        sleep_cancelable(CDP_POLL_INTERVAL, cancel);
    }

    guard.shutdown();
    send_event(tx, ctx, BrowserLoginEvent::Cancelled);
    AttemptOutcome::Done
}

fn sleep_cancelable(dur: Duration, cancel: &AtomicBool) {
    let end = Instant::now() + dur;
    while Instant::now() < end {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let rem = end.saturating_duration_since(Instant::now());
        thread::sleep(rem.min(Duration::from_millis(100)));
    }
}

enum WaitErr {
    Cancelled,
    ExitedBeforeCdp(ExitStatus),
    Timeout,
}

#[derive(Deserialize)]
struct CdpVersion {
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
}

fn fetch_cdp_ws_url(http: &reqwest::blocking::Client, port: u16) -> Option<String> {
    let url = format!("http://127.0.0.1:{port}/json/version");
    let body = http.get(&url).send().ok()?.text().ok()?;
    let ver = serde_json::from_str::<CdpVersion>(&body).ok()?;
    ver.ws_url.filter(|s| !s.trim().is_empty())
}

fn wait_for_cdp_ws_url(
    http: &reqwest::blocking::Client,
    port: u16,
    child: &mut Child,
    cancel: &AtomicBool,
    log: &mut DiagLog,
) -> Result<(String, Option<ExitStatus>), WaitErr> {
    let deadline = Instant::now() + CDP_STARTUP_TIMEOUT;
    let mut exited: Option<(Instant, ExitStatus)> = None;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err(WaitErr::Cancelled);
        }
        if let Some(ws) = fetch_cdp_ws_url(http, port) {
            return Ok((ws, exited.map(|(_, st)| st)));
        }
        if exited.is_none() {
            if let Ok(Some(status)) = child.try_wait() {
                log.line(&format!(
                    "initial child exited while waiting for CDP: {status} (waiting grace period for relaunched process)"
                ));
                exited = Some((Instant::now(), status));
            }
        }
        if let Some((exited_at, status)) = exited {
            let grace = if status.success() {
                CHILD_EXIT_CDP_GRACE_OK
            } else {
                CHILD_EXIT_CDP_GRACE_ERR
            };
            if exited_at.elapsed() >= grace {
                return Err(WaitErr::ExitedBeforeCdp(status));
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    if let Some((_, status)) = exited {
        return Err(WaitErr::ExitedBeforeCdp(status));
    }
    Err(WaitErr::Timeout)
}

#[derive(Deserialize)]
struct CdpTarget {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageProbe {
    HasPage,
    NoPage,
    Unreachable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MonitorAction {
    Continue,
    UserClosed,
    CdpLost,
}

#[derive(Debug, Default)]
struct SessionMonitor {
    saw_page: bool,
    child_exited: bool,
    no_page_streak: u32,
    unreachable_streak: u32,
}

impl SessionMonitor {
    fn new(child_exited: bool) -> Self {
        Self {
            saw_page: false,
            child_exited,
            no_page_streak: 0,
            unreachable_streak: 0,
        }
    }

    fn on_page_probe(&mut self, probe: PageProbe, has_auth_seen: bool) -> MonitorAction {
        match probe {
            PageProbe::HasPage => {
                self.saw_page = true;
                self.no_page_streak = 0;
                self.unreachable_streak = 0;
                MonitorAction::Continue
            }
            PageProbe::NoPage => {
                self.unreachable_streak = 0;
                if self.saw_page && !has_auth_seen {
                    self.no_page_streak += 1;
                    if self.no_page_streak >= NO_PAGE_CLOSE_STREAK {
                        return MonitorAction::UserClosed;
                    }
                } else {
                    self.no_page_streak = 0;
                }
                MonitorAction::Continue
            }
            PageProbe::Unreachable => {
                self.unreachable_streak += 1;
                let threshold = if self.child_exited {
                    2
                } else {
                    UNREACHABLE_CLOSE_STREAK
                };
                if self.unreachable_streak >= threshold {
                    MonitorAction::CdpLost
                } else {
                    MonitorAction::Continue
                }
            }
        }
    }
}

fn is_visible_page_target(kind: &str) -> bool {
    matches!(kind, "page" | "app")
}

fn probe_open_pages(http: &reqwest::blocking::Client, port: u16) -> (PageProbe, String) {
    let url = format!("http://127.0.0.1:{port}/json/list");
    let Ok(resp) = http.get(&url).send() else {
        return (PageProbe::Unreachable, "unreachable".into());
    };
    let Ok(body) = resp.text() else {
        return (PageProbe::Unreachable, "read_err".into());
    };
    let Ok(targets) = serde_json::from_str::<Vec<CdpTarget>>(&body) else {
        return (PageProbe::Unreachable, "parse_err".into());
    };
    let summary = targets
        .iter()
        .map(|t| t.kind.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let has_page = targets.iter().any(|t| is_visible_page_target(&t.kind));
    let probe = if has_page {
        PageProbe::HasPage
    } else {
        PageProbe::NoPage
    };
    (probe, format!("[{summary}]"))
}

#[derive(Debug, Clone, Deserialize)]
struct CdpCookie {
    name: String,
    value: String,
    domain: String,
    #[serde(default)]
    expires: f64,
}

#[derive(Deserialize)]
struct CdpGetCookiesReply {
    id: Option<u64>,
    result: Option<CdpCookiesResult>,
}

#[derive(Deserialize)]
struct CdpCookiesResult {
    cookies: Vec<CdpCookie>,
}

fn cdp_get_cookies(ws: &mut MiniWebSocket, id: u64) -> io::Result<Vec<CdpCookie>> {
    let req = format!(r#"{{"id":{id},"method":"Storage.getCookies"}}"#);
    ws.send_text(&req)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let msg = ws.read_text()?;
        if let Ok(reply) = serde_json::from_str::<CdpGetCookiesReply>(&msg) {
            if reply.id == Some(id) {
                return Ok(reply.result.map(|r| r.cookies).unwrap_or_default());
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "CDP Storage.getCookies timed out",
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct CookieSnapshot {
    header: String,
    has_auth: bool,
    has_uifid: bool,
}

fn is_douyin_domain(domain: &str) -> bool {
    let clean = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    clean == "douyin.com" || clean.ends_with(".douyin.com")
}

fn domain_priority(domain: &str) -> u8 {
    let lower = domain.trim().to_ascii_lowercase();
    match lower.as_str() {
        "www.douyin.com" => 3,
        ".douyin.com" | "douyin.com" => 2,
        _ => 1,
    }
}

fn inspect_douyin_cookies(cookies: &[CdpCookie], now_unix: f64) -> CookieSnapshot {
    // Keep one best entry per cookie name, preserving insertion order.
    let mut order: Vec<String> = Vec::new();
    let mut chosen: HashMap<String, (u8, String)> = HashMap::new();

    for c in cookies {
        if !is_douyin_domain(&c.domain) {
            continue;
        }
        let name = c.name.trim();
        let value = c.value.trim();
        if name.is_empty() || value.is_empty() {
            continue;
        }
        // CDP uses -1 for session cookies; positive values are Unix epoch seconds.
        if c.expires > 0.0 && c.expires < now_unix {
            continue;
        }
        let prio = domain_priority(&c.domain);
        match chosen.get(name) {
            Some((existing_prio, _)) if *existing_prio > prio => {}
            Some(_) => {
                chosen.insert(name.to_owned(), (prio, value.to_owned()));
            }
            None => {
                order.push(name.to_owned());
                chosen.insert(name.to_owned(), (prio, value.to_owned()));
            }
        }
    }

    let has_auth = ["sessionid", "sessionid_ss", "sid_tt"]
        .iter()
        .any(|k| chosen.get(*k).is_some_and(|(_, v)| !v.is_empty()));
    let has_uifid = chosen
        .get("UIFID")
        .is_some_and(|(_, v)| !v.is_empty());

    let header = order
        .into_iter()
        .filter_map(|k| chosen.get(&k).map(|(_, v)| format!("{k}={v}")))
        .collect::<Vec<_>>()
        .join("; ");

    CookieSnapshot {
        header,
        has_auth,
        has_uifid,
    }
}

/// Minimal RFC 6455 loopback client tailored for Chromium CDP (`ws://127.0.0.1:<port>/...`).
struct MiniWebSocket {
    stream: TcpStream,
    read_buf: Vec<u8>,
}

impl MiniWebSocket {
    fn connect(ws_url: &str) -> io::Result<Self> {
        let rest = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unsupported ws scheme"))?;
        let (host_port, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };

        let mut stream = TcpStream::connect(host_port)?;
        stream.set_read_timeout(Some(Duration::from_secs(4)))?;
        stream.set_write_timeout(Some(Duration::from_secs(4)))?;

        let key = random_ws_key();
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let mut raw = Vec::with_capacity(512);
        let mut tmp = [0u8; 512];
        let header_end = loop {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during WebSocket handshake",
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_header_end(&raw) {
                break pos;
            }
            if raw.len() > 16 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "WebSocket handshake header too large",
                ));
            }
        };

        let header_str = std::str::from_utf8(&raw[..header_end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid handshake UTF-8"))?;
        let status_line = header_str.lines().next().unwrap_or_default();
        if !status_line.contains(" 101 ") {
            return Err(io::Error::other(format!(
                "WebSocket upgrade rejected: {status_line}"
            )));
        }

        let leftover = raw[header_end..].to_vec();
        Ok(Self {
            stream,
            read_buf: leftover,
        })
    }

    fn send_text(&mut self, text: &str) -> io::Result<()> {
        let frame = encode_client_frame(0x1, text.as_bytes(), fastrand::u32(..).to_be_bytes());
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    fn send_pong(&mut self, payload: &[u8]) -> io::Result<()> {
        let frame = encode_client_frame(0xA, payload, fastrand::u32(..).to_be_bytes());
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    fn read_exact_buffered(&mut self, out: &mut [u8]) -> io::Result<()> {
        let mut filled = 0;
        if !self.read_buf.is_empty() {
            let take = self.read_buf.len().min(out.len());
            out[..take].copy_from_slice(&self.read_buf[..take]);
            self.read_buf.drain(..take);
            filled = take;
        }
        while filled < out.len() {
            let n = self.stream.read(&mut out[filled..])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "WebSocket closed",
                ));
            }
            filled += n;
        }
        Ok(())
    }

    fn read_text(&mut self) -> io::Result<String> {
        let mut message = Vec::new();
        let mut in_text = false;
        loop {
            let (fin, opcode, payload) = self.read_frame()?;
            match opcode {
                0x1 => {
                    message = payload;
                    in_text = true;
                    if fin {
                        return String::from_utf8(message).map_err(|e| {
                            io::Error::new(io::ErrorKind::InvalidData, format!("UTF-8: {e}"))
                        });
                    }
                }
                0x0 if in_text => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message).map_err(|e| {
                            io::Error::new(io::ErrorKind::InvalidData, format!("UTF-8: {e}"))
                        });
                    }
                }
                0x9 => {
                    let _ = self.send_pong(&payload);
                }
                0x8 => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "WebSocket closed by peer",
                    ));
                }
                _ => {}
            }
        }
    }

    fn read_frame(&mut self) -> io::Result<(bool, u8, Vec<u8>)> {
        let mut head = [0u8; 2];
        self.read_exact_buffered(&mut head)?;
        let fin = (head[0] & 0x80) != 0;
        let opcode = head[0] & 0x0F;
        let masked = (head[1] & 0x80) != 0;
        let len_code = head[1] & 0x7F;

        let len: usize = match len_code {
            0..=125 => len_code as usize,
            126 => {
                let mut ext = [0u8; 2];
                self.read_exact_buffered(&mut ext)?;
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                self.read_exact_buffered(&mut ext)?;
                let raw = u64::from_be_bytes(ext);
                if raw > 16 * 1024 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "WebSocket frame exceeds limit",
                    ));
                }
                raw as usize
            }
            _ => unreachable!(),
        };

        let mask = if masked {
            let mut m = [0u8; 4];
            self.read_exact_buffered(&mut m)?;
            Some(m)
        } else {
            None
        };

        let mut payload = vec![0u8; len];
        if len > 0 {
            self.read_exact_buffered(&mut payload)?;
        }
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
        Ok((fin, opcode, payload))
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn encode_client_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0F));
    let len = payload.len();
    if len <= 125 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

fn random_ws_key() -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut raw = [0u8; 16];
    for chunk in raw.chunks_mut(4) {
        chunk.copy_from_slice(&fastrand::u32(..).to_le_bytes());
    }
    let mut out = String::with_capacity(24);
    let mut i = 0;
    while i < raw.len() {
        let b0 = raw[i];
        let b1 = if i + 1 < raw.len() { raw[i + 1] } else { 0 };
        let b2 = if i + 2 < raw.len() { raw[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < raw.len() {
            out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < raw.len() {
            out.push(TABLE[(b2 & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_cookie(name: &str, value: &str, domain: &str, expires: f64) -> CdpCookie {
        CdpCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            expires,
        }
    }

    #[test]
    fn filters_douyin_domains_expires_and_prefers_www_domain() {
        let cookies = vec![
            mk_cookie("ttwid", "guest_ttwid", ".douyin.com", -1.0),
            mk_cookie("other", "ignore", ".example.com", -1.0),
            mk_cookie("expired", "old", ".douyin.com", 100.0),
            mk_cookie("sessionid", "old_sub", "sso.douyin.com", 9999.0),
            mk_cookie("sessionid", "main_sess", ".douyin.com", 9999.0),
            mk_cookie("UIFID", "uif_sub", ".douyin.com", 9999.0),
            mk_cookie("UIFID", "uif_www", "www.douyin.com", 9999.0),
        ];

        let snap = inspect_douyin_cookies(&cookies, 500.0);
        assert!(snap.has_auth);
        assert!(snap.has_uifid);
        assert!(!snap.header.contains("other="));
        assert!(!snap.header.contains("expired="));
        assert!(snap.header.contains("ttwid=guest_ttwid"));
        assert!(snap.header.contains("sessionid=main_sess"));
        assert!(snap.header.contains("UIFID=uif_www"));
    }

    #[test]
    fn detects_logged_out_vs_partial_vs_ready_cookies() {
        let guest = vec![mk_cookie("ttwid", "abc", ".douyin.com", -1.0)];
        let g = inspect_douyin_cookies(&guest, 100.0);
        assert!(!g.has_auth);
        assert!(!g.has_uifid);

        let partial = vec![
            mk_cookie("ttwid", "abc", ".douyin.com", -1.0),
            mk_cookie("sid_tt", "sid123", ".douyin.com", -1.0),
        ];
        let p = inspect_douyin_cookies(&partial, 100.0);
        assert!(p.has_auth);
        assert!(!p.has_uifid);
    }

    #[test]
    fn encodes_masked_websocket_frames_for_short_and_medium_payloads() {
        let mask = [0x12, 0x34, 0x56, 0x78];
        let short = encode_client_frame(0x1, b"hi", mask);
        assert_eq!(short[0], 0x81);
        assert_eq!(short[1], 0x82);
        assert_eq!(&short[2..6], &mask);
        assert_eq!(short[6], b'h' ^ 0x12);
        assert_eq!(short[7], b'i' ^ 0x34);

        let payload = vec![b'a'; 300];
        let med = encode_client_frame(0x1, &payload, mask);
        assert_eq!(med[0], 0x81);
        assert_eq!(med[1], 0x80 | 126);
        assert_eq!(u16::from_be_bytes([med[2], med[3]]), 300);
        assert_eq!(med.len(), 2 + 2 + 4 + 300);
    }

    #[test]
    fn random_ws_key_is_valid_24_char_base64() {
        let key = random_ws_key();
        assert_eq!(key.len(), 24);
        assert!(key.ends_with("=="));
    }

    #[test]
    fn session_monitor_debounces_transient_empty_pages_and_handles_relaunch() {
        let mut mon = SessionMonitor::new(true);
        // Before any page appears, empty polls must not prematurely close the browser.
        for _ in 0..6 {
            assert_eq!(mon.on_page_probe(PageProbe::NoPage, false), MonitorAction::Continue);
        }
        assert!(!mon.saw_page);

        // Once a page appears, a brief empty-page dip (navigation/redirect) must not kill it.
        assert_eq!(mon.on_page_probe(PageProbe::HasPage, false), MonitorAction::Continue);
        assert!(mon.saw_page);
        for _ in 0..(NO_PAGE_CLOSE_STREAK - 1) {
            assert_eq!(mon.on_page_probe(PageProbe::NoPage, false), MonitorAction::Continue);
        }
        // Page comes back -> streak resets.
        assert_eq!(mon.on_page_probe(PageProbe::HasPage, false), MonitorAction::Continue);
        for _ in 0..(NO_PAGE_CLOSE_STREAK - 1) {
            assert_eq!(mon.on_page_probe(PageProbe::NoPage, false), MonitorAction::Continue);
        }
        // Only after NO_PAGE_CLOSE_STREAK consecutive empty polls do we treat it as user-closed.
        assert_eq!(mon.on_page_probe(PageProbe::NoPage, false), MonitorAction::UserClosed);
    }

    #[test]
    fn session_monitor_detects_cdp_loss_faster_when_child_exited() {
        let mut mon = SessionMonitor::new(true);
        assert_eq!(mon.on_page_probe(PageProbe::Unreachable, false), MonitorAction::Continue);
        assert_eq!(mon.on_page_probe(PageProbe::Unreachable, false), MonitorAction::CdpLost);

        let mut alive_child = SessionMonitor::new(false);
        assert_eq!(
            alive_child.on_page_probe(PageProbe::Unreachable, false),
            MonitorAction::Continue
        );
        assert_eq!(
            alive_child.on_page_probe(PageProbe::Unreachable, false),
            MonitorAction::Continue
        );
        assert_eq!(
            alive_child.on_page_probe(PageProbe::Unreachable, false),
            MonitorAction::CdpLost
        );
    }

    #[test]
    fn fallback_plan_tries_chrome_then_disable_gpu_on_crash() {
        let edge = BrowserBinary {
            name: "Microsoft Edge",
            path: PathBuf::from("msedge.exe"),
        };
        let chrome = BrowserBinary {
            name: "Google Chrome",
            path: PathBuf::from("chrome.exe"),
        };

        let both = vec![edge.clone(), chrome.clone()];
        assert_eq!(
            build_fallback_plan(&both, 1, false, Some(0)),
            Some(LaunchPlan {
                browser: chrome.clone(),
                disable_gpu: false,
            })
        );
        assert_eq!(build_fallback_plan(&both, 2, false, Some(0)), None);
        assert_eq!(
            build_fallback_plan(&both, 2, false, Some(-1073741819)),
            Some(LaunchPlan {
                browser: edge.clone(),
                disable_gpu: true,
            })
        );
        assert_eq!(build_fallback_plan(&both, 2, true, Some(-1073741819)), None);

        let edge_only = vec![edge.clone()];
        assert_eq!(build_fallback_plan(&edge_only, 1, false, Some(0)), None);
        assert_eq!(
            build_fallback_plan(&edge_only, 1, false, Some(21)),
            Some(LaunchPlan {
                browser: edge,
                disable_gpu: true,
            })
        );
    }

    #[test]
    fn visible_page_target_accepts_page_and_app_only() {
        assert!(is_visible_page_target("page"));
        assert!(is_visible_page_target("app"));
        assert!(!is_visible_page_target("service_worker"));
        assert!(!is_visible_page_target("background_page"));
    }

    #[test]
    fn sanitize_stderr_tail_strips_sensitive_lines_and_control_chars() {
        let raw = b"normal warning\r\ncookie: sessionid=secret\r\n[ERROR] gpu\x07crash\r\n";
        let clean = sanitize_stderr_tail(raw);
        assert!(clean.contains("normal warning"));
        assert!(clean.contains("[ERROR] gpucrash"));
        assert!(!clean.contains("secret"));
        assert!(!clean.contains("sessionid"));
    }
}
