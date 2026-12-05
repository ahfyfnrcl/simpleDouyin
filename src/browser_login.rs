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
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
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
        let browser = find_chromium_browser().ok_or_else(|| {
            "未检测到 Microsoft Edge 或 Google Chrome，请改用「手动导入 Cookie」登录".to_owned()
        })?;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_login_flow(browser, cancel_worker, tx, ctx);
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

#[derive(Debug, Clone)]
struct BrowserBinary {
    name: &'static str,
    path: PathBuf,
}

fn find_chromium_browser() -> Option<BrowserBinary> {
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

    for (name, path) in candidates {
        if path.is_file() {
            return Some(BrowserBinary { name, path });
        }
    }
    None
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
    ws: Option<MiniWebSocket>,
}

impl TempBrowserGuard {
    fn shutdown(mut self) {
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

fn run_login_flow(
    browser: BrowserBinary,
    cancel: Arc<AtomicBool>,
    tx: Sender<BrowserLoginEvent>,
    ctx: eframe::egui::Context,
) {
    let port = match pick_free_loopback_port() {
        Ok(p) => p,
        Err(e) => {
            send_event(
                &tx,
                &ctx,
                BrowserLoginEvent::Error(format!("无法分配本地调试端口：{e}")),
            );
            return;
        }
    };

    let profile_dir = std::env::temp_dir().join(format!(
        "simpleDouyin-login-{}-{}",
        std::process::id(),
        fastrand::u64(..)
    ));
    if let Err(e) = std::fs::create_dir_all(&profile_dir) {
        send_event(
            &tx,
            &ctx,
            BrowserLoginEvent::Error(format!("无法创建临时登录目录：{e}")),
        );
        return;
    }

    send_event(
        &tx,
        &ctx,
        BrowserLoginEvent::Status(format!("正在打开 {} 登录窗口…", browser.name)),
    );

    let child = match Command::new(&browser.path)
        .arg(format!("--app={DOUYIN_LOGIN_URL}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--remote-debugging-port={port}"))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-mode")
        .arg("--window-size=980,740")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&profile_dir);
            send_event(
                &tx,
                &ctx,
                BrowserLoginEvent::Error(format!("启动 {} 失败：{e}", browser.name)),
            );
            return;
        }
    };

    let mut guard = TempBrowserGuard {
        child,
        profile_dir,
        ws: None,
    };

    let http = match reqwest::blocking::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            guard.shutdown();
            send_event(
                &tx,
                &ctx,
                BrowserLoginEvent::Error(format!("初始化本地客户端失败：{e}")),
            );
            return;
        }
    };

    let ws_url = match wait_for_cdp_ws_url(&http, port, &mut guard.child, &cancel) {
        Ok(url) => url,
        Err(WaitErr::Cancelled) => {
            guard.shutdown();
            send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
            return;
        }
        Err(WaitErr::BrowserClosed) => {
            guard.shutdown();
            send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
            return;
        }
        Err(WaitErr::Failed(msg)) => {
            guard.shutdown();
            send_event(&tx, &ctx, BrowserLoginEvent::Error(msg));
            return;
        }
    };

    let ws = match MiniWebSocket::connect(&ws_url) {
        Ok(ws) => ws,
        Err(e) => {
            guard.shutdown();
            send_event(
                &tx,
                &ctx,
                BrowserLoginEvent::Error(format!("连接浏览器登录通道失败：{e}")),
            );
            return;
        }
    };
    guard.ws = Some(ws);

    send_event(
        &tx,
        &ctx,
        BrowserLoginEvent::Status(format!(
            "已打开 {} 抖音官网窗口，请用手机抖音扫码登录（完成后自动关闭）",
            browser.name
        )),
    );

    let start = Instant::now();
    let mut saw_page = false;
    let mut auth_first_seen: Option<Instant> = None;
    let mut next_id: u64 = 1;

    loop {
        if cancel.load(Ordering::Relaxed) {
            guard.shutdown();
            send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
            return;
        }
        if start.elapsed() > LOGIN_TIMEOUT {
            guard.shutdown();
            send_event(
                &tx,
                &ctx,
                BrowserLoginEvent::Error("扫码登录超时（5 分钟），请重试".into()),
            );
            return;
        }
        if matches!(guard.child.try_wait(), Ok(Some(_))) {
            guard.shutdown();
            send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
            return;
        }

        // Track whether the user closed the login window while Edge kept a helper process alive.
        if let Some(has_page) = browser_has_open_page(&http, port) {
            if has_page {
                saw_page = true;
            } else if saw_page && auth_first_seen.is_none() {
                guard.shutdown();
                send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
                return;
            }
        }

        let Some(ws) = guard.ws.as_mut() else {
            break;
        };
        let req_id = next_id;
        next_id += 1;
        match cdp_get_cookies(ws, req_id) {
            Ok(cookies) => {
                let now_unix = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0);
                let state = inspect_douyin_cookies(&cookies, now_unix);
                if state.has_auth {
                    let first = *auth_first_seen.get_or_insert_with(Instant::now);
                    if state.has_uifid || first.elapsed() >= UIFID_GRACE_WINDOW {
                        let header = state.header;
                        send_event(
                            &tx,
                            &ctx,
                            BrowserLoginEvent::Status("已检测到登录成功，正在验证账号…".into()),
                        );
                        guard.shutdown();
                        send_event(&tx, &ctx, BrowserLoginEvent::CookiesReady(header));
                        return;
                    }
                    send_event(
                        &tx,
                        &ctx,
                        BrowserLoginEvent::Status("扫码已确认，正在同步完整登录凭据…".into()),
                    );
                }
            }
            Err(_) => {
                // If the WebSocket closed because the user closed the browser window, exit cleanly.
                if matches!(guard.child.try_wait(), Ok(Some(_)))
                    || browser_has_open_page(&http, port) == Some(false)
                {
                    guard.shutdown();
                    send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
                    return;
                }
            }
        }

        sleep_cancelable(CDP_POLL_INTERVAL, &cancel);
    }

    guard.shutdown();
    send_event(&tx, &ctx, BrowserLoginEvent::Cancelled);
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
    BrowserClosed,
    Failed(String),
}

#[derive(Deserialize)]
struct CdpVersion {
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
}

fn wait_for_cdp_ws_url(
    http: &reqwest::blocking::Client,
    port: u16,
    child: &mut Child,
    cancel: &AtomicBool,
) -> Result<String, WaitErr> {
    let url = format!("http://127.0.0.1:{port}/json/version");
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err(WaitErr::Cancelled);
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            return Err(WaitErr::BrowserClosed);
        }
        if let Ok(resp) = http.get(&url).send() {
            if let Ok(body) = resp.text() {
                if let Ok(ver) = serde_json::from_str::<CdpVersion>(&body) {
                    if let Some(ws) = ver.ws_url.filter(|s| !s.trim().is_empty()) {
                        return Ok(ws);
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    Err(WaitErr::Failed(
        "等待浏览器调试接口超时，请关闭冲突窗口后重试，或改用「手动导入 Cookie」".into(),
    ))
}

#[derive(Deserialize)]
struct CdpTarget {
    #[serde(rename = "type")]
    kind: String,
}

fn browser_has_open_page(http: &reqwest::blocking::Client, port: u16) -> Option<bool> {
    let url = format!("http://127.0.0.1:{port}/json/list");
    let body = http.get(&url).send().ok()?.text().ok()?;
    let targets: Vec<CdpTarget> = serde_json::from_str(&body).ok()?;
    Some(targets.iter().any(|t| t.kind == "page"))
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
}
