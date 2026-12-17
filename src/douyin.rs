//! Douyin web client: works anonymously with ttwid out of the box, and supports
//! importing browser cookies to unlock full pagination, My Likes, and My Collects.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::sign::Signer;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

const BASE_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=190500&version_name=19.5.0&cookie_enabled=true&screen_width=1920&screen_height=1080&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=130.0.0.0&browser_online=true&engine_name=Blink&engine_version=130.0.0.0&os_name=Windows&os_version=10&cpu_core_num=8&device_memory=8&platform=PC";

const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const TOKEN: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[derive(Clone, Debug)]
pub struct VideoQuality {
    pub name: String,
    pub url: String,
    pub backup_urls: Vec<String>,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoudnessMeta {
    pub lufs: f32,
    pub peak: f32,
}

#[derive(Clone, Debug)]
pub struct DanmakuItem {
    pub offset_ms: u64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct MixInfo {
    pub id: String,
    pub name: String,
    pub episode: u32,
    pub updated: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumPhoto {
    pub url: String,
    pub fallback_url: String,
    pub download_url: String,
    pub width: u32,
    pub height: u32,
    /// Optional short clip for a Douyin 实况 (Live Photo) picture.
    pub live_video_url: String,
    /// Backup CDN mirrors and `/aweme/v1/play` gateway URLs for recovery when
    /// the primary signed CDN URL expires or drops mid-playback.
    pub live_backup_urls: Vec<String>,
    pub live_duration_ms: u64,
}

impl AlbumPhoto {
    pub fn is_live(&self) -> bool {
        !self.live_video_url.is_empty()
    }

    pub fn live_candidate_urls(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if !self.live_video_url.is_empty() {
            out.push(self.live_video_url.as_str());
        }
        for u in &self.live_backup_urls {
            if !u.is_empty() && !out.contains(&u.as_str()) {
                out.push(u.as_str());
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhotoAlbum {
    pub photos: Vec<AlbumPhoto>,
    pub music_url: String,
    pub music_title: String,
}

impl PhotoAlbum {
    pub fn has_live_photo(&self) -> bool {
        self.photos.iter().any(AlbumPhoto::is_live)
    }
}

#[derive(Clone, Debug)]
pub struct FeedItem {
    pub id: String,
    pub desc: String,
    pub author: String,
    pub author_sec_uid: String,
    pub play_url: String,
    pub backup_urls: Vec<String>,
    pub qualities: Vec<VideoQuality>,
    pub cover: String,
    pub avatar: String,
    #[allow(dead_code)]
    pub width: u32,
    #[allow(dead_code)]
    pub height: u32,
    pub duration_ms: u64,
    pub loudness: Option<LoudnessMeta>,
    pub created: i64,
    pub likes: u64,
    pub comments: u64,
    pub collects: u64,
    pub shares: u64,
    pub liked: bool,
    pub saved: bool,
    pub is_top: bool,
    pub mix: Option<MixInfo>,
    pub album: Option<PhotoAlbum>,
}

impl FeedItem {
    pub fn is_album(&self) -> bool {
        self.album.as_ref().is_some_and(|a| !a.photos.is_empty())
    }

    /// Resolves the best playable URL for `pref` ("智能", "4K", "2K", "1080P", "720P", "540P")
    /// and returns `(url, active_label)`.
    pub fn resolve_url(&self, pref: &str) -> (&str, &str) {
        if pref.is_empty() || pref == "智能" || self.qualities.is_empty() {
            return (&self.play_url, "智能");
        }
        if let Some(exact) = self.qualities.iter().find(|q| q.name == pref) {
            return (&exact.url, &exact.name);
        }
        // Fallback to the closest available tier at or below `pref`, or lowest available.
        let want_rank = quality_rank(pref);
        if let Some(best_le) = self
            .qualities
            .iter()
            .find(|q| quality_rank(&q.name) <= want_rank)
        {
            return (&best_le.url, &best_le.name);
        }
        if let Some(last) = self.qualities.last() {
            return (&last.url, &last.name);
        }
        (&self.play_url, "智能")
    }

    /// Returns ordered playable candidate URLs (primary + backup CDN mirrors) for `pref`.
    pub fn resolve_candidate_urls(&self, pref: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut push_unique = |u: &str| {
            if !u.is_empty() && !out.iter().any(|existing: &String| existing == u) {
                out.push(u.to_owned());
            }
        };
        let (primary, resolved_label) = self.resolve_url(pref);
        push_unique(primary);
        if resolved_label != "智能" {
            if let Some(q) = self.qualities.iter().find(|q| q.name == resolved_label) {
                for b in &q.backup_urls {
                    push_unique(b);
                }
            }
        }
        for b in &self.backup_urls {
            push_unique(b);
        }
        push_unique(&self.play_url);
        out
    }
}

fn quality_rank(name: &str) -> u8 {
    match name {
        "4K" => 5,
        "2K" => 4,
        "1080P" => 3,
        "720P" => 2,
        "540P" => 1,
        _ => 0,
    }
}

#[derive(Clone, Debug, Default)]
pub struct AuthorProfile {
    pub sec_uid: String,
    pub uid: String,
    pub nickname: String,
    pub avatar: String,
    pub signature: String,
    pub following: u64,
    pub followers: u64,
    pub liked: u64,
    pub works: u64,
    pub favoriting_count: u64,
    pub show_favorite_list: bool,
    pub public_collects_count: u64,
    pub handle: String,
    pub place: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JumpTarget {
    ShortLink(String),
    VideoId { id: String, from_url: bool },
    AuthorSecUid(String),
    UserQuery(String),
}

#[derive(Clone, Debug)]
pub enum JumpOutcome {
    Video(FeedItem),
    Author(AuthorProfile),
    UserCandidates {
        query: String,
        users: Vec<AuthorProfile>,
    },
}

#[derive(Clone, Debug)]
pub struct AuthorPostsPage {
    pub items: Vec<FeedItem>,
    pub max_cursor: i64,
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentPic {
    pub thumb: String,
    pub origin: String,
    pub is_sticker: bool,
}

impl CommentPic {
    /// Preferred URL to render inline inside the comment list.
    /// Stickers use their animated URL (`origin`) so animated stickers play
    /// directly in the list; regular images also prefer `origin` when it looks
    /// animated (e.g. `.gif` / `awebp`) while `thumb` does not.
    pub fn list_url(&self) -> &str {
        if self.is_sticker && !self.origin.is_empty() {
            &self.origin
        } else if !self.origin.is_empty()
            && looks_animated_url(&self.origin)
            && !looks_animated_url(&self.thumb)
        {
            &self.origin
        } else if !self.thumb.is_empty() {
            &self.thumb
        } else {
            &self.origin
        }
    }

    /// Alternate URL to fall back to if `list_url()` fails to load.
    pub fn fallback_url(&self) -> Option<&str> {
        let primary = self.list_url();
        if !self.thumb.is_empty() && self.thumb != primary {
            Some(&self.thumb)
        } else if !self.origin.is_empty() && self.origin != primary {
            Some(&self.origin)
        } else {
            None
        }
    }
}

fn looks_animated_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let path = lower.split(['?', '#']).next().unwrap_or("");
    path.ends_with(".gif")
        || path.contains(".gif~")
        || lower.contains("awebp")
        || lower.contains("animated")
}

#[derive(Clone, Debug)]
pub struct CommentItem {
    #[allow(dead_code)]
    pub id: String,
    pub author: String,
    pub author_sec_uid: String,
    pub avatar: String,
    pub text: String,
    pub pics: Vec<CommentPic>,
    pub place: String,
    pub likes: u64,
    pub replies: u64,
    pub created: i64,
}

#[derive(Clone, Debug)]
pub struct CommentPage {
    pub items: Vec<CommentItem>,
    pub cursor: i64,
    pub has_more: bool,
    pub total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAccount {
    pub sec_uid: String,
    pub nickname: String,
    pub handle: String,
    pub avatar: String,
    pub token_url: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SessionRestoreResult {
    pub active: Option<AuthorProfile>,
    pub accounts: Vec<SavedAccount>,
    pub expired_nickname: Option<String>,
    pub last_remote_token_url: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct LoginCookies {
    cookie: String,
    uifid: String,
    ms_token: String,
    verify_fp: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct StoredAccount {
    sec_uid: String,
    #[serde(default)]
    nickname: String,
    #[serde(default)]
    handle: String,
    #[serde(default)]
    avatar: String,
    cookie: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_url: Option<String>,
}

impl StoredAccount {
    fn summary(&self) -> SavedAccount {
        SavedAccount {
            sec_uid: self.sec_uid.clone(),
            nickname: self.nickname.clone(),
            handle: self.handle.clone(),
            avatar: self.avatar.clone(),
            token_url: self.token_url.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct StoredSessionStore {
    #[serde(default)]
    active_sec_uid: Option<String>,
    #[serde(default)]
    accounts: Vec<StoredAccount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_remote_token_url: Option<String>,
    /// Legacy single-account field kept for backwards-compatible deserialization.
    #[serde(default, skip_serializing)]
    cookie: String,
}

impl StoredSessionStore {
    fn summaries(&self) -> Vec<SavedAccount> {
        self.accounts.iter().map(StoredAccount::summary).collect()
    }

    fn upsert_and_activate(
        &mut self,
        profile: &AuthorProfile,
        cookie: &str,
        token_url: Option<String>,
    ) {
        let key = if !profile.sec_uid.trim().is_empty() {
            profile.sec_uid.clone()
        } else if !profile.handle.trim().is_empty() {
            profile.handle.clone()
        } else {
            "default".to_owned()
        };
        let entry = StoredAccount {
            sec_uid: key.clone(),
            nickname: profile.nickname.clone(),
            handle: profile.handle.clone(),
            avatar: profile.avatar.clone(),
            cookie: cookie.to_owned(),
            token_url,
        };
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.sec_uid == key) {
            *existing = entry;
        } else {
            self.accounts.push(entry);
        }
        self.active_sec_uid = Some(key);
        self.cookie.clear();
    }

    fn remove(&mut self, sec_uid: &str) -> bool {
        self.accounts.retain(|a| a.sec_uid != sec_uid);
        if self.active_sec_uid.as_deref() == Some(sec_uid) {
            self.active_sec_uid = None;
            true
        } else {
            false
        }
    }
}

#[derive(Deserialize)]
struct JsonCookieEntry {
    name: String,
    value: String,
}

fn session_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("simpleDouyin").join("session.json");
        }
    }
    PathBuf::from(".simpleDouyin-session.json")
}

fn legacy_session_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("douyin-egui").join("session.json");
        }
    }
    PathBuf::from(".douyin-egui-session.json")
}

fn parse_session_store(raw: &str) -> Option<StoredSessionStore> {
    let mut parsed: StoredSessionStore = serde_json::from_str(raw).ok()?;
    parsed.accounts.retain(|a| !a.cookie.trim().is_empty());
    (!parsed.accounts.is_empty() || !parsed.cookie.trim().is_empty()).then_some(parsed)
}

fn read_session_store_file(path: &Path) -> Option<StoredSessionStore> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_session_store(&raw)
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    // Write to a same-directory temp file, fsync, then atomically replace so a
    // crash never truncates the only copy of saved accounts.
    let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), fastrand::u64(..)));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn write_session_store_to(path: &Path, store: &StoredSessionStore) {
    if let Ok(json) = serde_json::to_vec_pretty(store) {
        let _ = atomic_write_bytes(path, &json);
    }
}

fn load_or_migrate_session_store_from(primary: &Path, legacy: &Path) -> StoredSessionStore {
    if primary.exists() {
        return read_session_store_file(primary).unwrap_or_default();
    }
    let Ok(raw) = std::fs::read_to_string(legacy) else {
        return StoredSessionStore::default();
    };
    let Some(store) = parse_session_store(&raw) else {
        return StoredSessionStore::default();
    };
    // Preserve raw legacy content when copying to primary so single-account
    // cookies survive until upgraded with full profile metadata.
    let _ = atomic_write_bytes(primary, raw.as_bytes());
    store
}

fn load_saved_session_store() -> StoredSessionStore {
    load_or_migrate_session_store_from(&session_path(), &legacy_session_path())
}

fn save_session_store(store: &StoredSessionStore) {
    if store.accounts.is_empty() && store.cookie.trim().is_empty() {
        clear_session_cookie();
    } else {
        write_session_store_to(&session_path(), store);
    }
}

fn clear_session_cookie() {
    let _ = std::fs::remove_file(session_path());
    let _ = std::fs::remove_file(legacy_session_path());
}

/// Parses browser cookies from any common copy-paste format:
/// - Raw `Cookie:` header (`Cookie: a=1; b=2` or `a=1; b=2`)
/// - JSON array (`[{"name":"a","value":"1"}, ...]`, e.g. Cookie-Editor / MyDouyin)
/// - DevTools Application->Cookies TSV rows (`name\tvalue\t...`)
/// - Multi-line `name=value` pairs
fn parse_cookie_input(raw: &str) -> Result<LoginCookies, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请先粘贴浏览器 Cookie".into());
    }

    let mut pairs: Vec<(String, String)> = Vec::new();

    if trimmed.starts_with('[') {
        let list: Vec<JsonCookieEntry> = serde_json::from_str(trimmed)
            .map_err(|e| format!("JSON Cookie 格式解析失败：{e}"))?;
        for c in list {
            let k = c.name.trim();
            if !k.is_empty() {
                pairs.push((k.to_owned(), c.value.trim().to_owned()));
            }
        }
    } else {
        // Strip optional leading "Cookie:" / "cookie:" prefix and surrounding quotes.
        let mut s = trimmed;
        if let Some(rest) = s
            .strip_prefix("Cookie:")
            .or_else(|| s.strip_prefix("cookie:"))
            .or_else(|| s.strip_prefix("COOKIE:"))
        {
            s = rest.trim();
        }
        s = s.trim_matches(|c| c == '"' || c == '\'');

        let looks_like_tsv = s.lines().any(|l| l.contains('\t'));
        if looks_like_tsv {
            for line in s.lines() {
                let mut cols = line.split('\t');
                let Some(k) = cols.next().map(str::trim) else {
                    continue;
                };
                let Some(v) = cols.next().map(str::trim) else {
                    continue;
                };
                if !k.is_empty()
                    && !k.eq_ignore_ascii_case("name")
                    && !k.contains(' ')
                {
                    pairs.push((k.to_owned(), v.to_owned()));
                }
            }
        } else {
            // Split by ';' or newlines
            for part in s.split([';', '\n', '\r']) {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                if let Some((k, v)) = part.split_once('=') {
                    let k = k.trim();
                    let v = v.trim();
                    if !k.is_empty() && !k.contains(' ') {
                        pairs.push((k.to_owned(), v.to_owned()));
                    }
                }
            }
        }
    }

    if pairs.is_empty() {
        return Err("未能从粘贴内容中识别出有效的 Cookie（格式应为 key=value; key2=value2 或 JSON 数组）".into());
    }

    let mut out = LoginCookies::default();
    let mut parts = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        match k.as_str() {
            "UIFID" => out.uifid = v.clone(),
            "msToken" => out.ms_token = v.clone(),
            "s_v_web_id" => out.verify_fp = v.clone(),
            _ => {}
        }
        parts.push(format!("{k}={v}"));
    }
    out.cookie = parts.join("; ");
    Ok(out)
}

const MAX_REMOTE_TOKEN_BYTES: u64 = 512 * 1024;

fn normalize_remote_token_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入网络 Token / Cookie 接口地址".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("接口地址包含无效控制字符".into());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "接口地址格式无效，请输入完整的 http:// 或 https:// 地址".to_owned())?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err("仅支持 http:// 或 https:// 开头的接口地址".into()),
    }
    if parsed.host_str().is_none() {
        return Err("接口地址缺少有效主机名".into());
    }
    Ok(parsed.into())
}

fn is_known_douyin_cookie_key(key: &str) -> bool {
    matches!(
        key,
        "sessionid"
            | "sessionid_ss"
            | "sid_tt"
            | "sid_guard"
            | "uid_tt"
            | "uid_tt_ss"
            | "ttwid"
            | "UIFID"
            | "msToken"
            | "passport_csrf_token"
            | "s_v_web_id"
            | "odin_tt"
    )
}

fn extract_cookie_from_json_value(
    val: &serde_json::Value,
    depth: u8,
) -> Option<Result<LoginCookies, String>> {
    if depth > 4 {
        return None;
    }
    match val {
        serde_json::Value::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| parse_cookie_input(s))
        }
        serde_json::Value::Array(_) => Some(parse_cookie_input(&val.to_string())),
        serde_json::Value::Object(map) => {
            const WRAPPER_KEYS: &[&str] = &["cookie", "cookies", "token", "data", "result", "value"];
            for wanted in WRAPPER_KEYS {
                if let Some((_, child)) = map
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(wanted))
                {
                    if let Some(res) = extract_cookie_from_json_value(child, depth + 1) {
                        return Some(res);
                    }
                }
            }

            // Fallback: flat JSON object mapping cookie names to scalar values,
            // only accepted when at least one recognized Douyin cookie key is present.
            if map.keys().any(|k| is_known_douyin_cookie_key(k)) {
                let mut parts = Vec::new();
                for (k, v) in map {
                    let k = k.trim();
                    if k.is_empty() || k.contains(' ') {
                        continue;
                    }
                    let val_str = match v {
                        serde_json::Value::String(s) => s.trim().to_owned(),
                        serde_json::Value::Number(n) => n.to_string(),
                        serde_json::Value::Bool(b) => b.to_string(),
                        _ => continue,
                    };
                    parts.push(format!("{k}={val_str}"));
                }
                if !parts.is_empty() {
                    return Some(parse_cookie_input(&parts.join("; ")));
                }
            }

            // Surface concise server error message if present in an error JSON payload.
            for err_key in ["error", "message", "msg"] {
                if let Some((_, serde_json::Value::String(msg))) = map
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(err_key))
                {
                    let clean: String = msg
                        .trim()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(120)
                        .collect();
                    if !clean.is_empty() {
                        return Some(Err(format!("接口返回错误：{clean}")));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Parses a remote token/cookie endpoint response body:
/// - Plain text `Cookie:` / `k=v; k2=v2` string
/// - JSON string (`"k=v; ..."`)
/// - Cookie-Editor JSON array (`[{"name":"...","value":"..."}]`)
/// - JSON object wrapping `cookie` / `cookies` / `token` / `data` / `result` / `value`
/// - Flat JSON object map containing recognized Douyin cookie keys
fn parse_remote_token_body(body: &str) -> Result<LoginCookies, String> {
    let trimmed = body.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("接口返回内容为空，未获取到 Cookie / Token".into());
    }
    if trimmed.starts_with('{') || trimmed.starts_with('"') {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(res) = extract_cookie_from_json_value(&json, 0) {
                return res;
            }
            return Err("接口返回的 JSON 中未找到有效的 Cookie / Token 字段".into());
        }
    }
    parse_cookie_input(trimmed).map_err(|_| {
        "未能从接口返回内容中识别出有效的 Cookie / Token（支持纯文本 Cookie 或 JSON 格式）".into()
    })
}

pub struct Client {
    http: reqwest::blocking::Client,
    no_redirect: OnceLock<reqwest::blocking::Client>,
    guest_cookie: OnceLock<String>,
    login: Option<LoginCookies>,
    store: StoredSessionStore,
    signer: Signer,
    refresh_index: u32,
}

fn register_guest_ttwid(http: &reqwest::blocking::Client) -> Result<String, String> {
    let body = r#"{"region":"cn","aid":1768,"needFid":false,"service":"www.ixigua.com","migrate_info":{"ticket":"","source":"node"},"cbUrlProtocol":"https","union":true}"#;
    let resp = http
        .post("https://ttwid.bytedance.com/ttwid/union/register/")
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .map_err(|e| format!("ttwid request: {e}"))?;

    for value in resp.headers().get_all("set-cookie").iter() {
        let s = value.to_str().unwrap_or_default();
        if let Some(rest) = s.strip_prefix("ttwid=") {
            let v = rest.split(';').next().unwrap_or_default();
            if !v.is_empty() {
                return Ok(format!("ttwid={v}"));
            }
        }
    }
    Err("no ttwid in response".into())
}

impl Client {
    /// Creates an HTTP client; guest `ttwid` is registered lazily on the first
    /// unauthenticated request so logged-in startups skip the extra round-trip.
    pub fn new() -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .user_agent(UA)
            .connect_timeout(std::time::Duration::from_secs(6))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| format!("http client: {e}"))?;

        Ok(Self {
            http,
            no_redirect: OnceLock::new(),
            guest_cookie: OnceLock::new(),
            login: None,
            store: StoredSessionStore::default(),
            signer: Signer::new(UA),
            refresh_index: 0,
        })
    }

    fn ensure_guest_cookie(&self) -> Result<&str, String> {
        if let Some(cookie) = self.guest_cookie.get() {
            return Ok(cookie.as_str());
        }
        let cookie = register_guest_ttwid(&self.http)?;
        let _ = self.guest_cookie.set(cookie);
        Ok(self.guest_cookie.get().map(String::as_str).unwrap_or_default())
    }

    pub fn is_logged_in(&self) -> bool {
        self.login.is_some()
    }

    pub fn saved_accounts(&self) -> Vec<SavedAccount> {
        self.store.summaries()
    }

    /// Tries to restore saved accounts and the last active session on startup.
    pub fn try_restore_session(&mut self) -> SessionRestoreResult {
        self.store = load_saved_session_store();

        // Upgrade legacy single-account `{"cookie": "..."}` store when present.
        if self.store.accounts.is_empty() && !self.store.cookie.trim().is_empty() {
            let legacy_cookie = self.store.cookie.clone();
            if let Ok(parsed) = parse_cookie_input(&legacy_cookie) {
                if let Ok(profile) = self.self_profile_with(Some(&parsed)) {
                    self.store
                        .upsert_and_activate(&profile, &parsed.cookie, None);
                    save_session_store(&self.store);
                    self.login = Some(parsed);
                    return SessionRestoreResult {
                        active: Some(profile),
                        accounts: self.saved_accounts(),
                        expired_nickname: None,
                        last_remote_token_url: self.store.last_remote_token_url.clone(),
                    };
                }
            }
            return SessionRestoreResult {
                last_remote_token_url: self.store.last_remote_token_url.clone(),
                ..SessionRestoreResult::default()
            };
        }

        let Some(active_uid) = self.store.active_sec_uid.clone() else {
            return SessionRestoreResult {
                active: None,
                accounts: self.saved_accounts(),
                expired_nickname: None,
                last_remote_token_url: self.store.last_remote_token_url.clone(),
            };
        };

        let Some(acc) = self
            .store
            .accounts
            .iter()
            .find(|a| a.sec_uid == active_uid)
            .cloned()
        else {
            self.store.active_sec_uid = None;
            save_session_store(&self.store);
            return SessionRestoreResult {
                active: None,
                accounts: self.saved_accounts(),
                expired_nickname: None,
                last_remote_token_url: self.store.last_remote_token_url.clone(),
            };
        };

        let restored = parse_cookie_input(&acc.cookie)
            .ok()
            .and_then(|parsed| {
                self.self_profile_with(Some(&parsed))
                    .ok()
                    .map(|p| (parsed, p, acc.token_url.clone()))
            })
            .or_else(|| {
                // If the saved cookie expired and this account came from a remote token URL,
                // automatically pull a fresh copy from the original endpoint.
                let url = acc.token_url.as_deref()?;
                let (normalized, parsed) = self.fetch_remote_cookie(url).ok()?;
                let profile = self.self_profile_with(Some(&parsed)).ok()?;
                Some((parsed, profile, Some(normalized)))
            });

        match restored {
            Some((parsed, profile, token_url)) => {
                self.store
                    .upsert_and_activate(&profile, &parsed.cookie, token_url);
                save_session_store(&self.store);
                self.login = Some(parsed);
                SessionRestoreResult {
                    active: Some(profile),
                    accounts: self.saved_accounts(),
                    expired_nickname: None,
                    last_remote_token_url: self.store.last_remote_token_url.clone(),
                }
            }
            None => {
                // Keep the expired account in the list so the user can see and re-login.
                self.login = None;
                SessionRestoreResult {
                    active: None,
                    accounts: self.saved_accounts(),
                    expired_nickname: Some(acc.nickname),
                    last_remote_token_url: self.store.last_remote_token_url.clone(),
                }
            }
        }
    }

    fn fetch_remote_cookie(&self, url: &str) -> Result<(String, LoginCookies), String> {
        let normalized = normalize_remote_token_url(url)?;
        let resp = self
            .http
            .get(&normalized)
            .header("Accept", "text/plain, application/json, */*")
            .send()
            .map_err(|e| format!("请求网络接口失败：{e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("拉取失败：服务器返回 HTTP {}", status.as_u16()));
        }
        let mut buf = Vec::new();
        resp.take(MAX_REMOTE_TOKEN_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("读取网络接口响应失败：{e}"))?;
        if buf.len() as u64 > MAX_REMOTE_TOKEN_BYTES {
            return Err("接口返回内容过大（超过 512 KB），请检查地址是否正确".into());
        }
        let body = String::from_utf8(buf)
            .map_err(|_| "接口返回内容不是有效的 UTF-8 文本".to_owned())?;
        let parsed = parse_remote_token_body(&body)?;
        Ok((normalized, parsed))
    }

    /// Validates pasted browser cookies against `/aweme/v1/web/user/profile/self/`,
    /// saves/updates the account in the local multi-account store, and activates it.
    pub fn set_login_cookie(
        &mut self,
        raw: &str,
    ) -> Result<(AuthorProfile, Vec<SavedAccount>), String> {
        let parsed = parse_cookie_input(raw)?;
        let profile = self.self_profile_with(Some(&parsed))?;
        self.store
            .upsert_and_activate(&profile, &parsed.cookie, None);
        save_session_store(&self.store);
        self.login = Some(parsed);
        self.refresh_index = 0;
        Ok((profile, self.saved_accounts()))
    }

    /// Fetches a cookie/token from a user-provided HTTP(S) URL, validates it
    /// against `/aweme/v1/web/user/profile/self/`, saves it locally along with
    /// the source URL for future refresh, and activates the account.
    pub fn login_from_remote_url(
        &mut self,
        url: &str,
    ) -> Result<(AuthorProfile, Vec<SavedAccount>, String), String> {
        let (normalized_url, parsed) = self.fetch_remote_cookie(url)?;
        let profile = self.self_profile_with(Some(&parsed))?;
        self.store.last_remote_token_url = Some(normalized_url.clone());
        self.store.upsert_and_activate(
            &profile,
            &parsed.cookie,
            Some(normalized_url.clone()),
        );
        save_session_store(&self.store);
        self.login = Some(parsed);
        self.refresh_index = 0;
        Ok((profile, self.saved_accounts(), normalized_url))
    }

    /// Re-fetches fresh credentials for a saved account that was logged in via
    /// a remote token URL.
    pub fn refresh_remote_account(
        &mut self,
        sec_uid: &str,
    ) -> Result<(AuthorProfile, Vec<SavedAccount>), String> {
        let url = self
            .store
            .accounts
            .iter()
            .find(|a| a.sec_uid == sec_uid)
            .and_then(|a| a.token_url.clone())
            .ok_or_else(|| "当前账号未绑定网络 Token 地址".to_owned())?;
        let (profile, accounts, _) = self.login_from_remote_url(&url)?;
        Ok((profile, accounts))
    }

    /// Switches active session to a previously saved account by `sec_uid`.
    pub fn switch_account(
        &mut self,
        sec_uid: &str,
    ) -> Result<(AuthorProfile, Vec<SavedAccount>), String> {
        let acc = self
            .store
            .accounts
            .iter()
            .find(|a| a.sec_uid == sec_uid)
            .cloned()
            .ok_or_else(|| "未找到已保存的账号".to_owned())?;
        let (parsed, profile, token_url) = match parse_cookie_input(&acc.cookie)
            .and_then(|parsed| self.self_profile_with(Some(&parsed)).map(|p| (parsed, p)))
        {
            Ok((parsed, profile)) => (parsed, profile, acc.token_url.clone()),
            Err(_) => {
                if let Some(url) = acc.token_url.as_deref() {
                    let (normalized, fresh) = self.fetch_remote_cookie(url).map_err(|e| {
                        let label = if acc.nickname.is_empty() {
                            "该账号"
                        } else {
                            &acc.nickname
                        };
                        format!("「{label}」登录已过期，且从网络重新拉取失败：{e}")
                    })?;
                    let profile = self.self_profile_with(Some(&fresh)).map_err(|e| {
                        let label = if acc.nickname.is_empty() {
                            "该账号"
                        } else {
                            &acc.nickname
                        };
                        format!("「{label}」重新拉取的凭证无效：{e}")
                    })?;
                    (fresh, profile, Some(normalized))
                } else {
                    let label = if acc.nickname.is_empty() {
                        "该账号"
                    } else {
                        &acc.nickname
                    };
                    return Err(format!("「{label}」的登录状态已过期，请重新登录更新"));
                }
            }
        };
        self.store
            .upsert_and_activate(&profile, &parsed.cookie, token_url);
        save_session_store(&self.store);
        self.login = Some(parsed);
        self.refresh_index = 0;
        Ok((profile, self.saved_accounts()))
    }

    /// Switches to guest mode while keeping saved accounts for one-click re-entry.
    pub fn switch_to_guest(&mut self) -> Vec<SavedAccount> {
        self.login = None;
        self.refresh_index = 0;
        self.store.active_sec_uid = None;
        save_session_store(&self.store);
        self.saved_accounts()
    }

    /// Removes a saved account; returns `(was_active, remaining_accounts)`.
    pub fn remove_account(&mut self, sec_uid: &str) -> (bool, Vec<SavedAccount>) {
        let was_active = self.store.remove(sec_uid);
        if was_active {
            self.login = None;
            self.refresh_index = 0;
        }
        save_session_store(&self.store);
        (was_active, self.saved_accounts())
    }

    fn request_signed(
        &self,
        method: &str,
        path: &str,
        extra: &str,
        body: &str,
        label: &str,
    ) -> Result<String, String> {
        self.request_signed_with(self.login.as_ref(), method, path, extra, body, label)
    }

    fn request_signed_with(
        &self,
        login: Option<&LoginCookies>,
        method: &str,
        path: &str,
        extra: &str,
        body: &str,
        label: &str,
    ) -> Result<String, String> {
        let cookie_header = match login {
            Some(l) => l.cookie.as_str(),
            None => self.ensure_guest_cookie()?,
        };

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let fp = login
            .filter(|l| !l.verify_fp.is_empty())
            .map(|l| l.verify_fp.clone())
            .unwrap_or_else(|| {
                format!(
                    "verify_{}_{}_{}_{}_{}_{}",
                    base36(now),
                    rand_str(8, ALNUM),
                    rand_str(4, ALNUM),
                    rand_str(4, ALNUM),
                    rand_str(4, ALNUM),
                    rand_str(12, ALNUM)
                )
            });

        let mut q = String::from(BASE_QUERY);
        q.push_str(&format!(
            "&verifyFp={}&fp={}",
            urlencode_component(&fp),
            urlencode_component(&fp)
        ));
        if !extra.is_empty() {
            q.push('&');
            q.push_str(extra);
        }
        let ms = login
            .filter(|l| !l.ms_token.is_empty())
            .map(|l| l.ms_token.clone())
            .unwrap_or_else(|| rand_str(107, TOKEN));
        q.push_str(&format!("&msToken={}", urlencode_component(&ms)));
        let a_bogus = self.signer.sign(&q, body);
        q.push_str("&a_bogus=");
        q.push_str(&urlencode(&a_bogus));

        let url = format!("https://www.douyin.com{path}?{q}");
        let mut req = if method == "POST" {
            self.http
                .post(url)
                .header(
                    "Content-Type",
                    "application/x-www-form-urlencoded; charset=UTF-8",
                )
                .body(body.to_owned())
        } else {
            self.http.get(url)
        };

        req = req
            .header("Referer", "https://www.douyin.com/")
            .header("Cookie", cookie_header);

        if let Some(uifid) = login.filter(|l| !l.uifid.is_empty()).map(|l| l.uifid.as_str()) {
            req = req.header("uifid", uifid).header("x-tt-argus", "1");
        } else if matches!(
            path,
            "/aweme/v1/web/aweme/post/"
                | "/aweme/v1/web/aweme/favorite/"
                | "/aweme/v1/web/aweme/listcollection/"
                | "/aweme/v1/web/history/read/"
        ) {
            req = req.header("uifid", "1").header("x-tt-argus", "1");
        }

        let resp = req
            .send()
            .map_err(|e| format!("{label} request: {e}"))?;

        let status = resp.status();
        let needs_verify = resp.headers().contains_key("x-vc-bdturing-parameters");
        let text = resp.text().map_err(|e| format!("{label} body: {e}"))?;
        if !status.is_success() {
            return Err(format!("{label}: HTTP {status}: {}", truncate(&text, 200)));
        }
        if needs_verify {
            return Err("抖音触发人机验证，请先在浏览器打开 douyin.com 过一下验证码后重试".into());
        }
        if text.trim().is_empty() {
            return Err(format!("{label}: 抖音返回空内容（Cookie 可能已失效或触发风控）"));
        }
        Ok(text)
    }

    fn get_signed(&self, path: &str, extra: &str, label: &str) -> Result<String, String> {
        self.request_signed("GET", path, extra, "", label)
    }

    fn self_profile_with(&self, login: Option<&LoginCookies>) -> Result<AuthorProfile, String> {
        let text = self.request_signed_with(
            login,
            "GET",
            "/aweme/v1/web/user/profile/self/",
            "",
            "",
            "self_profile",
        )?;
        let parsed: ProfileResponse = serde_json::from_str(&text)
            .map_err(|e| format!("登录校验解析失败：{e}"))?;
        if parsed.status_code == 8 {
            return Err("Cookie 未登录或已过期，请确认已在浏览器登录 douyin.com 并复制完整 Cookie".into());
        }
        if parsed.status_code != 0 {
            return Err(format!("登录校验失败（status_code={}）", parsed.status_code));
        }
        let u = parsed
            .user
            .filter(|u| u.sec_uid.as_deref().is_some_and(|s| !s.is_empty()))
            .ok_or_else(|| {
                "Cookie 未包含有效登录态（缺少 sessionid 等关键字段），请从请求头 Cookie 中完整复制".to_string()
            })?;
        Ok(raw_profile_to_author(u, ""))
    }

    /// One page of the recommended feed, in the order Douyin returned it.
    pub fn feed(&mut self) -> Result<Vec<FeedItem>, String> {
        self.refresh_index += 1;
        let extra = format!(
            "count=10&refresh_index={}&video_type_select=1&aweme_pc_rec_raw_data=%7B%7D&globalwid=&pull_type=0",
            self.refresh_index
        );
        let text = self.get_signed("/aweme/v1/web/tab/feed/", &extra, "feed")?;
        let parsed: FeedResponse = serde_json::from_str(&text)
            .map_err(|e| format!("feed json: {e}: {}", truncate(&text, 200)))?;

        Ok(parsed
            .aweme_list
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.into_item())
            .collect())
    }

    /// One page of guest-mode comments for `aweme_id`, matching MyDouyin's query.
    pub fn comments(&self, aweme_id: &str, cursor: i64) -> Result<CommentPage, String> {
        let extra = format!(
            "aweme_id={aweme_id}&cursor={cursor}&count=20&item_type=0&insert_ids=&whale_cut_token=&cut_version=1&rcFT="
        );
        let text = self.get_signed("/aweme/v1/web/comment/list/", &extra, "comments")?;
        let parsed: CommentListResponse = serde_json::from_str(&text)
            .map_err(|e| format!("comments json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("comments: status_code {}", parsed.status_code));
        }

        let items = parsed
            .comments
            .unwrap_or_default()
            .into_iter()
            .map(RawComment::into_item)
            .collect();

        let next_cursor = parsed.cursor;
        let has_more = parsed.has_more != 0 && next_cursor > cursor;
        Ok(CommentPage {
            items,
            cursor: next_cursor,
            has_more,
            total: parsed.total,
        })
    }

    /// Guest-mode author profile (`/aweme/v1/web/user/profile/other/`).
    pub fn author_profile(&self, sec_uid: &str) -> Result<AuthorProfile, String> {
        let extra = format!(
            "publish_video_strategy_type=2&source=channel_pc_web&personal_center_strategy=1&sec_user_id={}",
            urlencode_component(sec_uid)
        );
        let text = self.get_signed("/aweme/v1/web/user/profile/other/", &extra, "profile")?;
        let parsed: ProfileResponse = serde_json::from_str(&text)
            .map_err(|e| format!("profile json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("profile: status_code {}", parsed.status_code));
        }
        let u = parsed.user.ok_or_else(|| "profile: 未获取到作者信息".to_string())?;
        Ok(raw_profile_to_author(u, sec_uid))
    }

    /// Author works (`/aweme/v1/web/aweme/post/`).
    /// When logged in, use `count=18` matching Douyin web for smooth deep pagination;
    /// when logged out, request `count=50` so the single allowed first page surfaces more works.
    pub fn author_posts(&self, sec_uid: &str, max_cursor: i64) -> Result<AuthorPostsPage, String> {
        let count = if self.is_logged_in() { 18 } else { 50 };
        let extra = format!(
            "sec_user_id={}&max_cursor={max_cursor}&count={count}&locate_query=false&show_live_replay_strategy=1&need_time_list=1&time_list_query=0&whale_cut_token=&cut_version=1&publish_video_strategy_type=2",
            urlencode_component(sec_uid)
        );
        let text = self.get_signed("/aweme/v1/web/aweme/post/", &extra, "posts")?;
        let parsed: AuthorPostsResponse = serde_json::from_str(&text)
            .map_err(|e| format!("posts json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("posts: status_code {}", parsed.status_code));
        }
        let items = parsed
            .aweme_list
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.into_item())
            .collect();
        let has_more = parsed.has_more != 0 && parsed.max_cursor != max_cursor;
        Ok(AuthorPostsPage {
            items,
            max_cursor: parsed.max_cursor,
            has_more,
        })
    }

    /// Logged-in user's (or any public user's) liked videos (`/aweme/v1/web/aweme/favorite/`).
    pub fn liked_posts(&self, sec_uid: &str, max_cursor: i64) -> Result<AuthorPostsPage, String> {
        let extra = format!(
            "sec_user_id={}&max_cursor={max_cursor}&min_cursor=0&whale_cut_token=&cut_version=1&count=18&publish_video_strategy_type=2",
            urlencode_component(sec_uid)
        );
        let text = self.get_signed("/aweme/v1/web/aweme/favorite/", &extra, "liked")?;
        let parsed: AuthorPostsResponse = serde_json::from_str(&text)
            .map_err(|e| format!("liked json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("喜欢列表加载失败（status_code={}）", parsed.status_code));
        }
        let items = parsed
            .aweme_list
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.into_item())
            .collect();
        let has_more = parsed.has_more != 0 && parsed.max_cursor != max_cursor;
        Ok(AuthorPostsPage {
            items,
            max_cursor: parsed.max_cursor,
            has_more,
        })
    }

    /// Logged-in user's following feed (`GET /aweme/v1/web/follow/feed/`).
    pub fn follow_feed(&self, cursor: i64) -> Result<AuthorPostsPage, String> {
        if !self.is_logged_in() {
            return Err("查看「关注」信息流需要先登录账号".into());
        }
        let extra = format!(
            "cursor={cursor}&level=1&count=20&pull_type=0&aweme_ids=&room_ids=&webcast_sdk_version=170400&webcast_version_code=170400"
        );
        let text = self.get_signed("/aweme/v1/web/follow/feed/", &extra, "follow_feed")?;
        parse_follow_feed_json(&text, cursor)
    }

    /// Logged-in user's collected videos (`POST /aweme/v1/web/aweme/listcollection/`).
    pub fn collected_posts(&self, cursor: i64) -> Result<AuthorPostsPage, String> {
        if !self.is_logged_in() {
            return Err("查看「我的收藏」需要先导入登录 Cookie".into());
        }
        let body = format!("count=10&cursor={cursor}");
        let text = self.request_signed(
            "POST",
            "/aweme/v1/web/aweme/listcollection/",
            "publish_video_strategy_type=2",
            &body,
            "collected",
        )?;
        let parsed: AuthorPostsResponse = serde_json::from_str(&text)
            .map_err(|e| format!("collected json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("我的收藏加载失败（status_code={}）", parsed.status_code));
        }
        let items = parsed
            .aweme_list
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.into_item())
            .collect();
        let has_more = parsed.has_more != 0 && parsed.max_cursor != cursor;
        Ok(AuthorPostsPage {
            items,
            max_cursor: parsed.max_cursor,
            has_more,
        })
    }

    /// Logged-in user's read-only cloud watch history (`GET /aweme/v1/web/history/read/`).
    pub fn watch_history(&self, max_cursor: i64) -> Result<AuthorPostsPage, String> {
        if !self.is_logged_in() {
            return Err("查看「抖音云端历史」需要先登录账号".into());
        }
        let extra = format!("max_cursor={max_cursor}&count=20");
        let text = self.get_signed("/aweme/v1/web/history/read/", &extra, "watch_history")?;
        parse_watch_history_json(&text, max_cursor)
    }

    /// Videos in a Douyin Mix / 合集 (`/aweme/v1/web/mix/aweme/`).
    pub fn mix_posts(&self, mix_id: &str, cursor: i64) -> Result<AuthorPostsPage, String> {
        let extra = format!(
            "mix_id={}&cursor={cursor}&count=20",
            urlencode_component(mix_id)
        );
        let text = self.get_signed("/aweme/v1/web/mix/aweme/", &extra, "mix")?;
        let parsed: AuthorPostsResponse = serde_json::from_str(&text)
            .map_err(|e| format!("mix json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("合集加载失败（status_code={}）", parsed.status_code));
        }
        let items = parsed
            .aweme_list
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.into_item())
            .collect();
        let has_more = parsed.has_more != 0 && parsed.max_cursor != cursor;
        Ok(AuthorPostsPage {
            items,
            max_cursor: parsed.max_cursor,
            has_more,
        })
    }

    /// Read-only bullet comments for a time window (`GET /aweme/v1/web/danmaku/get_v2/`).
    /// Douyin's web player requests 32-second windows at a time.
    pub fn danmaku(
        &self,
        aweme_id: &str,
        duration_ms: u64,
        start_ms: u64,
        end_ms: u64,
    ) -> Result<Vec<DanmakuItem>, String> {
        let id = urlencode_component(aweme_id);
        let dur = duration_ms.max(end_ms).max(1_000);
        let extra = format!(
            "app_name=aweme&format=json&group_id={id}&item_id={id}&start_time={start_ms}&end_time={end_ms}&duration={dur}"
        );
        let text = self.get_signed("/aweme/v1/web/danmaku/get_v2/", &extra, "danmaku")?;
        let parsed: DanmakuResponse = serde_json::from_str(&text)
            .map_err(|e| format!("danmaku json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("弹幕加载失败（status_code={}）", parsed.status_code));
        }
        let mut out: Vec<DanmakuItem> = parsed
            .danmaku_list
            .unwrap_or_default()
            .into_iter()
            .filter_map(|d| {
                let offset = d.offset_time.max(0) as u64;
                if offset < start_ms || offset >= end_ms {
                    return None;
                }
                let text = d.text?.trim().replace('\n', " ");
                if text.is_empty() {
                    return None;
                }
                Some(DanmakuItem {
                    offset_ms: offset,
                    text,
                })
            })
            .collect();
        out.sort_by_key(|d| d.offset_ms);
        Ok(out)
    }

    /// Official Douyin inline emoji table (`[微笑]` -> image URL).
    pub fn emojis(&self) -> Result<HashMap<String, String>, String> {
        let text = self.get_signed("/aweme/v1/web/emoji/list", "", "emojis")?;
        let parsed: EmojiListResponse = serde_json::from_str(&text)
            .map_err(|e| format!("emojis json: {e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("emojis: status_code {}", parsed.status_code));
        }
        let mut map = HashMap::new();
        for e in parsed.emoji_list.unwrap_or_default() {
            let Some(name) = e.display_name.filter(|s| !s.is_empty()) else {
                continue;
            };
            let url = best_image_url(e.emoji_url.as_ref());
            if !url.is_empty() {
                map.entry(name).or_insert(url);
            }
        }
        Ok(map)
    }

    /// Resolves a `v.douyin.com` short share link by following HTTP 3xx `Location`
    /// headers without downloading the final destination page.
    pub fn resolve_short_link(&self, raw_url: &str) -> Result<String, String> {
        let no_redirect = match self.no_redirect.get() {
            Some(client) => client,
            None => {
                let built = reqwest::blocking::Client::builder()
                    .user_agent(UA)
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(std::time::Duration::from_secs(8))
                    .build()
                    .map_err(|e| format!("短链客户端初始化失败：{e}"))?;
                self.no_redirect.get_or_init(|| built)
            }
        };

        let mut current = raw_url.trim().to_owned();
        for _ in 0..5 {
            let resp = no_redirect
                .get(&current)
                .send()
                .map_err(|e| format!("短链解析失败：{e}"))?;
            let status = resp.status();
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .unwrap_or("");
            if !status.is_redirection() || loc.is_empty() {
                return Ok(current);
            }
            let next = resolve_relative_url(&current, loc);
            current = next;
            if !is_short_link_url(&current) {
                return Ok(current);
            }
        }
        Ok(current)
    }

    /// Fetches a single video by its `aweme_id` (`GET /aweme/v1/web/aweme/detail/`).
    pub fn video_detail(&self, aweme_id: &str) -> Result<FeedItem, String> {
        let extra = format!("aweme_id={}", urlencode_component(aweme_id));
        let text = self.get_signed("/aweme/v1/web/aweme/detail/", &extra, "video_detail")?;
        let parsed: VideoDetailResponse = serde_json::from_str(&text)
            .map_err(|e| format!("视频详情解析失败：{e}: {}", truncate(&text, 200)))?;
        if parsed.status_code != 0 {
            return Err(format!("视频详情加载失败（status_code={}）", parsed.status_code));
        }
        let aweme = parsed
            .aweme_detail
            .ok_or_else(|| format!("未找到视频 {aweme_id}（可能已删除或设为私密）"))?;
        if aweme.cell_room.is_some() || aweme.aweme_type == 101 {
            return Err("该链接指向直播间，当前暂不支持播放直播".into());
        }
        aweme
            .into_item()
            .ok_or_else(|| format!("视频 {aweme_id} 缺少可播放地址"))
    }

    /// Searches Douyin user accounts by 抖音号 / user ID / nickname
    /// (`GET /aweme/v1/web/discover/search/`).
    pub fn search_users(&self, keyword: &str) -> Result<Vec<AuthorProfile>, String> {
        let extra = format!(
            "search_channel=aweme_user_web&search_source=normal_search&query_correct_type=1&is_filter_search=0&from_group_id=&offset=0&count=10&keyword={}",
            urlencode_component(keyword)
        );
        let text = self.get_signed("/aweme/v1/web/discover/search/", &extra, "search_users")?;
        let parsed: UserSearchResponse = serde_json::from_str(&text)
            .map_err(|e| format!("用户搜索解析失败：{e}: {}", truncate(&text, 200)))?;
        if parsed.status_code == 2483 {
            return Err(
                "按抖音号/昵称查找需要先导入登录 Cookie（或直接粘贴用户主页链接 / sec_uid）"
                    .into(),
            );
        }
        if parsed.status_code != 0 {
            return Err(format!("用户查找失败（status_code={}）", parsed.status_code));
        }
        if parsed
            .search_nil_info
            .as_ref()
            .and_then(|s| s.search_nil_type.as_deref())
            == Some("verify_check")
        {
            return Err("搜索触发人机验证，请先在浏览器打开 douyin.com 过一下验证码后重试".into());
        }
        let mut out = Vec::new();
        for entry in parsed.user_list.unwrap_or_default() {
            if let Some(u) = entry.user_info {
                let p = raw_profile_to_author(u, "");
                if !p.sec_uid.is_empty() {
                    out.push(p);
                }
            }
        }
        Ok(out)
    }

    /// Resolves a pasted share text / link / video ID / `sec_uid` / 抖音号 into a video,
    /// direct author profile, or list of candidate users to pick from.
    pub fn resolve_jump(&self, raw: &str) -> Result<JumpOutcome, String> {
        let mut target = parse_jump_input(raw)?;
        if let JumpTarget::ShortLink(short_url) = target {
            let expanded = self.resolve_short_link(&short_url)?;
            if is_short_link_url(&expanded) {
                return Err("短链接未跳转到有效抖音页面，请确认链接完整有效".into());
            }
            target = parse_jump_input(&expanded)?;
        }

        match target {
            JumpTarget::ShortLink(_) => {
                Err("短链接解析失败，请直接复制浏览器地址栏链接重试".into())
            }
            JumpTarget::VideoId { id, from_url } => match self.video_detail(&id) {
                Ok(item) => Ok(JumpOutcome::Video(item)),
                Err(video_err) if !from_url => {
                    // Bare 18-20 digit input might be a numeric user ID; try user search as fallback.
                    if let Ok(users) = self.search_users(&id) {
                        if let Some(exact) = find_exact_user_match(&users, &id) {
                            return Ok(JumpOutcome::Author(exact));
                        }
                        if !users.is_empty() {
                            return Ok(JumpOutcome::UserCandidates { query: id, users });
                        }
                    }
                    Err(video_err)
                }
                Err(e) => Err(e),
            },
            JumpTarget::AuthorSecUid(sec_uid) => {
                let profile = self.author_profile(&sec_uid)?;
                Ok(JumpOutcome::Author(profile))
            }
            JumpTarget::UserQuery(query) => {
                let users = self.search_users(&query)?;
                if users.is_empty() {
                    return Err(format!("未找到与「{query}」匹配的抖音用户"));
                }
                if let Some(exact) = find_exact_user_match(&users, &query) {
                    return Ok(JumpOutcome::Author(exact));
                }
                if users.len() == 1 {
                    return Ok(JumpOutcome::Author(users.into_iter().next().unwrap()));
                }
                Ok(JumpOutcome::UserCandidates { query, users })
            }
        }
    }
}

fn find_exact_user_match(users: &[AuthorProfile], query: &str) -> Option<AuthorProfile> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    users
        .iter()
        .find(|u| {
            (!u.handle.is_empty() && u.handle.eq_ignore_ascii_case(q))
                || (!u.uid.is_empty() && u.uid == q)
                || (!u.sec_uid.is_empty() && u.sec_uid == q)
        })
        .cloned()
}

/// Extracts and classifies a Douyin share link, share copy text, video ID, `sec_uid`,
/// or user ID / 抖音号 / nickname.
pub fn parse_jump_input(raw: &str) -> Result<JumpTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入抖音分享链接、视频 ID、sec_uid 或抖音号".into());
    }

    if let Some(url) = extract_url_candidate(trimmed) {
        return parse_douyin_url(&url);
    }

    // Strip common prefixes like "@", "抖音号：", "ID:"
    let mut token = trimmed;
    for prefix in ["抖音号：", "抖音号:", "用户ID：", "用户ID:", "uid:", "UID:", "@"] {
        if let Some(rest) = token.strip_prefix(prefix) {
            token = rest.trim();
            break;
        }
    }
    if token.is_empty() {
        return Err("请输入有效的链接、sec_uid 或抖音号".into());
    }

    // Direct sec_uid (e.g. MS4wLjABAAAA...)
    if token.starts_with("MS4wLjABAAAA")
        && token.len() >= 20
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Ok(JumpTarget::AuthorSecUid(token.to_owned()));
    }

    // Pure numeric aweme_id (Douyin video IDs are 18-20 digits)
    if (18..=20).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(JumpTarget::VideoId {
            id: token.to_owned(),
            from_url: false,
        });
    }

    Ok(JumpTarget::UserQuery(token.to_owned()))
}

fn extract_url_candidate(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let (start, needs_scheme) = if let Some(i) = lower.find("https://") {
        (i, false)
    } else if let Some(i) = lower.find("http://") {
        (i, false)
    } else if let Some(i) = lower.find("v.douyin.com/") {
        (i, true)
    } else if let Some(i) = lower.find("www.douyin.com/") {
        (i, true)
    } else if let Some(i) = lower.find("douyin.com/") {
        (i, true)
    } else if let Some(i) = lower.find("www.iesdouyin.com/") {
        (i, true)
    } else {
        return None;
    };

    let slice = &text[start..];
    let end = slice
        .char_indices()
        .find(|(_, c)| {
            c.is_whitespace()
                || !c.is_ascii()
                || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}' | ',' | ';')
        })
        .map(|(idx, _)| idx)
        .unwrap_or(slice.len());
    let raw_url = slice[..end].trim_end_matches('.');
    if raw_url.is_empty() {
        return None;
    }
    if needs_scheme {
        Some(format!("https://{raw_url}"))
    } else {
        Some(raw_url.to_owned())
    }
}

fn split_url_host_and_rest(url: &str) -> Option<(String, &str)> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let host_port = &after_scheme[..host_end];
    let host = host_port.split(':').next()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some((host, &after_scheme[host_end..]))
}

fn is_short_link_url(url: &str) -> bool {
    split_url_host_and_rest(url)
        .map(|(h, _)| h == "v.douyin.com")
        .unwrap_or(false)
}

fn resolve_relative_url(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_owned();
    }
    if location.starts_with("//") {
        return format!("https:{location}");
    }
    if let Some((host, _)) = split_url_host_and_rest(base) {
        let scheme = if base.starts_with("http://") {
            "http"
        } else {
            "https"
        };
        if location.starts_with('/') {
            return format!("{scheme}://{host}{location}");
        }
        return format!("{scheme}://{host}/{location}");
    }
    location.to_owned()
}

fn parse_douyin_url(url: &str) -> Result<JumpTarget, String> {
    let (host, rest) = split_url_host_and_rest(url)
        .ok_or_else(|| "无法解析该链接，请检查链接格式".to_string())?;
    if host == "v.douyin.com" {
        return Ok(JumpTarget::ShortLink(url.to_owned()));
    }
    let is_douyin = host == "douyin.com"
        || host.ends_with(".douyin.com")
        || host == "iesdouyin.com"
        || host.ends_with(".iesdouyin.com");
    if !is_douyin {
        return Err("目前仅支持抖音链接（douyin.com / v.douyin.com / iesdouyin.com）".into());
    }

    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q.split('#').next().unwrap_or("")),
        None => (rest.split('#').next().unwrap_or(""), ""),
    };

    // Check video / note path segments
    for marker in ["/share/video/", "/share/note/", "/video/", "/note/"] {
        if let Some(idx) = path.find(marker) {
            let after = &path[idx + marker.len()..];
            let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 6 {
                return Ok(JumpTarget::VideoId {
                    id: digits,
                    from_url: true,
                });
            }
        }
    }

    // Check modal_id query parameter (e.g. /discover?modal_id=7441...)
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "modal_id" {
                let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
                if digits.len() >= 6 {
                    return Ok(JumpTarget::VideoId {
                        id: digits,
                        from_url: true,
                    });
                }
            }
        }
    }

    // Check user profile path segments
    for marker in ["/share/user/", "/user/"] {
        if let Some(idx) = path.find(marker) {
            let after = &path[idx + marker.len()..];
            let seg: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .collect();
            if !seg.is_empty() && seg != "self" {
                return Ok(JumpTarget::AuthorSecUid(seg));
            }
        }
    }

    Err("暂不支持该抖音链接（请提供视频链接、用户主页链接或 v.douyin.com 分享短链）".into())
}

fn raw_profile_to_author(u: RawProfile, fallback_sec_uid: &str) -> AuthorProfile {
    let handle = u
        .unique_id
        .filter(|s| !s.is_empty())
        .or(u.short_id.filter(|s| !s.is_empty()))
        .unwrap_or_default();
    AuthorProfile {
        sec_uid: u.sec_uid.unwrap_or_else(|| fallback_sec_uid.to_string()),
        uid: u.uid.unwrap_or_default(),
        nickname: u.nickname.unwrap_or_default(),
        avatar: best_image_url(u.avatar_thumb.as_ref()),
        signature: u.signature.unwrap_or_default(),
        following: u.following_count,
        followers: u.follower_count,
        liked: u.total_favorited,
        works: u.aweme_count,
        favoriting_count: u.favoriting_count,
        show_favorite_list: u.show_favorite_list,
        public_collects_count: u.public_collects_count,
        handle,
        place: u.ip_location.unwrap_or_default(),
    }
}

#[derive(Deserialize)]
struct VideoDetailResponse {
    #[serde(default)]
    status_code: i32,
    aweme_detail: Option<Aweme>,
}

#[derive(Deserialize)]
struct SearchNilInfo {
    search_nil_type: Option<String>,
}

#[derive(Deserialize)]
struct RawSearchUserEntry {
    user_info: Option<RawProfile>,
}

#[derive(Deserialize)]
struct UserSearchResponse {
    #[serde(default)]
    status_code: i32,
    user_list: Option<Vec<RawSearchUserEntry>>,
    search_nil_info: Option<SearchNilInfo>,
}

#[derive(Deserialize)]
struct FeedResponse {
    aweme_list: Option<Vec<Aweme>>,
}

#[derive(Deserialize)]
struct ProfileResponse {
    #[serde(default)]
    status_code: i32,
    user: Option<RawProfile>,
}

#[derive(Deserialize)]
struct RawProfile {
    sec_uid: Option<String>,
    uid: Option<String>,
    nickname: Option<String>,
    avatar_thumb: Option<Addr>,
    signature: Option<String>,
    #[serde(default)]
    following_count: u64,
    #[serde(default)]
    follower_count: u64,
    #[serde(default)]
    total_favorited: u64,
    #[serde(default)]
    aweme_count: u64,
    #[serde(default)]
    favoriting_count: u64,
    #[serde(default)]
    show_favorite_list: bool,
    #[serde(default)]
    public_collects_count: u64,
    unique_id: Option<String>,
    short_id: Option<String>,
    ip_location: Option<String>,
}

#[derive(Deserialize)]
struct AuthorPostsResponse {
    #[serde(default)]
    status_code: i32,
    aweme_list: Option<Vec<Aweme>>,
    #[serde(default, alias = "cursor")]
    max_cursor: i64,
    #[serde(default)]
    has_more: i32,
}

#[derive(Deserialize)]
struct CommentListResponse {
    #[serde(default)]
    status_code: i32,
    comments: Option<Vec<RawComment>>,
    #[serde(default)]
    cursor: i64,
    #[serde(default)]
    has_more: i32,
    #[serde(default)]
    total: u64,
}

#[derive(Deserialize)]
struct EmojiListResponse {
    #[serde(default)]
    status_code: i32,
    emoji_list: Option<Vec<RawEmoji>>,
}

#[derive(Deserialize)]
struct RawEmoji {
    display_name: Option<String>,
    emoji_url: Option<Addr>,
}

#[derive(Deserialize)]
struct RawCommentImage {
    medium_url: Option<Addr>,
    thumb_url: Option<Addr>,
    origin_url: Option<Addr>,
}

#[derive(Deserialize)]
struct RawCommentSticker {
    static_url: Option<Addr>,
    animate_url: Option<Addr>,
}

#[derive(Deserialize)]
struct RawComment {
    cid: Option<String>,
    text: Option<String>,
    user: Option<CommentUser>,
    image_list: Option<Vec<RawCommentImage>>,
    sticker: Option<RawCommentSticker>,
    #[serde(default)]
    digg_count: u64,
    #[serde(default)]
    reply_comment_total: u64,
    #[serde(default)]
    create_time: i64,
    ip_label: Option<String>,
}

impl RawComment {
    fn into_item(self) -> CommentItem {
        let (author, author_sec_uid, avatar) = match self.user {
            Some(u) => (
                u.nickname
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "抖音用户".into()),
                u.sec_uid.unwrap_or_default(),
                best_image_url(u.avatar_thumb.as_ref()),
            ),
            None => ("抖音用户".into(), String::new(), String::new()),
        };

        let mut pics = Vec::new();
        if let Some(images) = self.image_list {
            for img in images {
                let med = best_image_url(img.medium_url.as_ref());
                let th = best_image_url(img.thumb_url.as_ref());
                let orig = best_image_url(img.origin_url.as_ref());
                let thumb = if !med.is_empty() {
                    med
                } else if !th.is_empty() {
                    th
                } else {
                    orig.clone()
                };
                if thumb.is_empty() {
                    continue;
                }
                let origin = if !orig.is_empty() { orig } else { thumb.clone() };
                pics.push(CommentPic {
                    thumb,
                    origin,
                    is_sticker: false,
                });
            }
        }
        if let Some(st) = self.sticker {
            let stat = best_image_url(st.static_url.as_ref());
            let anim = best_image_url(st.animate_url.as_ref());
            let thumb = if !stat.is_empty() { stat } else { anim.clone() };
            if !thumb.is_empty() {
                let origin = if !anim.is_empty() { anim } else { thumb.clone() };
                pics.push(CommentPic {
                    thumb,
                    origin,
                    is_sticker: true,
                });
            }
        }

        CommentItem {
            id: self.cid.unwrap_or_default(),
            author,
            author_sec_uid,
            avatar,
            text: self.text.unwrap_or_default(),
            pics,
            place: self.ip_label.unwrap_or_default(),
            likes: self.digg_count,
            replies: self.reply_comment_total,
            created: self.create_time,
        }
    }
}

#[derive(Deserialize)]
struct CommentUser {
    nickname: Option<String>,
    sec_uid: Option<String>,
    avatar_thumb: Option<Addr>,
}

#[derive(Deserialize)]
struct DanmakuResponse {
    #[serde(default)]
    status_code: i32,
    danmaku_list: Option<Vec<RawDanmaku>>,
}

#[derive(Deserialize)]
struct RawDanmaku {
    #[serde(default)]
    offset_time: i64,
    text: Option<String>,
}

#[derive(Deserialize)]
struct RawMixStatis {
    #[serde(default)]
    current_episode: u32,
    #[serde(default)]
    updated_to_episode: u32,
}

#[derive(Deserialize)]
struct RawMixInfo {
    mix_id: Option<String>,
    mix_name: Option<String>,
    statis: Option<RawMixStatis>,
}

const SILENT_ALBUM_MUSIC: &str = "images_no_sound_volume_audio_file";

#[derive(Deserialize)]
struct FollowFeedEntry {
    aweme: Option<Aweme>,
}

#[derive(Deserialize)]
struct FollowFeedResponse {
    #[serde(default)]
    status_code: i32,
    data: Option<Vec<FollowFeedEntry>>,
    #[serde(default)]
    cursor: i64,
    #[serde(default)]
    has_more: i32,
}

fn parse_follow_feed_json(text: &str, prev_cursor: i64) -> Result<AuthorPostsPage, String> {
    let parsed: FollowFeedResponse = serde_json::from_str(text)
        .map_err(|e| format!("follow_feed json: {e}: {}", truncate(text, 200)))?;
    if parsed.status_code != 0 {
        return Err(format!("关注页加载失败（status_code={}）", parsed.status_code));
    }
    let items = parsed
        .data
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| e.aweme.and_then(Aweme::into_item))
        .collect();
    let has_more = parsed.has_more != 0 && parsed.cursor != prev_cursor;
    Ok(AuthorPostsPage {
        items,
        max_cursor: parsed.cursor,
        has_more,
    })
}

#[derive(Deserialize)]
struct RawLivePhotoGear {
    #[serde(default)]
    is_h265: i32,
    #[serde(default)]
    is_bytevc1: i32,
    play_addr: Option<Addr>,
}

#[derive(Deserialize)]
struct RawLivePhotoVideo {
    play_addr: Option<Addr>,
    #[serde(default)]
    duration: u64,
    bit_rate: Option<Vec<RawLivePhotoGear>>,
}

#[derive(Deserialize)]
struct RawAlbumImage {
    url_list: Option<Vec<String>>,
    watermark_free_download_url_list: Option<Vec<String>>,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    video: Option<RawLivePhotoVideo>,
}

#[derive(Deserialize)]
struct RawMusic {
    title: Option<String>,
    play_url: Option<Addr>,
}

#[derive(Deserialize)]
struct Aweme {
    aweme_id: Option<String>,
    #[serde(default)]
    aweme_type: i32,
    cell_room: Option<serde_json::Value>,
    images: Option<Vec<RawAlbumImage>>,
    music: Option<RawMusic>,
    desc: Option<String>,
    create_time: Option<i64>,
    #[serde(default)]
    user_digged: i32,
    #[serde(default)]
    collect_stat: i32,
    #[serde(default)]
    is_top: i32,
    mix_info: Option<RawMixInfo>,
    author: Option<Author>,
    video: Option<Video>,
    statistics: Option<Statistics>,
}

#[derive(Deserialize, Default)]
struct Statistics {
    #[serde(default)]
    digg_count: u64,
    #[serde(default)]
    comment_count: u64,
    #[serde(default)]
    collect_count: u64,
    #[serde(default)]
    share_count: u64,
}

#[derive(Deserialize)]
struct Author {
    nickname: Option<String>,
    sec_uid: Option<String>,
    avatar_thumb: Option<Addr>,
}

#[derive(Deserialize)]
struct BitRateGear {
    gear_name: Option<String>,
    #[serde(default)]
    is_h265: i32,
    format: Option<String>,
    play_addr: Option<Addr>,
}

#[derive(Deserialize)]
struct Video {
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    duration: u64,
    meta: Option<String>,
    play_addr: Option<Addr>,
    bit_rate: Option<Vec<BitRateGear>>,
    cover: Option<Addr>,
    origin_cover: Option<Addr>,
}

#[derive(Deserialize)]
struct Addr {
    url_list: Option<Vec<String>>,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    data_size: u64,
}

/// Collects non-empty deduplicated video URLs from Douyin's `url_list`, preferring
/// `/aweme/v1/play` first (Douyin's `*-web-prime.douyinvod.com` direct URLs return
/// HTTP 403 without browser-only auth, while `/aweme/v1/play` 302-redirects to a
/// playable `weba.douyinvod.com` CDN stream) and keeping non-prime mirrors as backups.
fn collect_play_urls(addr: &Addr) -> Vec<String> {
    let Some(urls) = addr.url_list.as_ref() else {
        return Vec::new();
    };
    let mut play_gateway = Vec::new();
    let mut direct_other = Vec::new();
    for u in urls {
        if u.is_empty() {
            continue;
        }
        if u.contains("aweme/v1/play") {
            if !play_gateway.contains(u) {
                play_gateway.push(u.clone());
            }
        } else if !u.contains("-web-prime.douyinvod.com") && !direct_other.contains(u) {
            direct_other.push(u.clone());
        }
    }
    play_gateway.extend(direct_other);
    if play_gateway.is_empty() {
        for u in urls {
            if !u.is_empty() && !play_gateway.contains(u) {
                play_gateway.push(u.clone());
            }
        }
    }
    play_gateway
}

/// Collects deduplicated candidate URLs for short 实况 (Live Photo) clips:
/// prefers direct non-prime CDN URLs first (avoiding a 302 RTT while fresh),
/// followed by `/aweme/v1/play` gateway URLs (long-lived fallback that mints a
/// fresh signed CDN redirect after list URLs expire).
fn collect_live_play_urls(addr: &Addr) -> Vec<String> {
    let Some(urls) = addr.url_list.as_ref() else {
        return Vec::new();
    };
    let mut direct = Vec::new();
    let mut play_gateway = Vec::new();
    for u in urls {
        if u.is_empty() {
            continue;
        }
        if u.contains("aweme/v1/play") {
            if !play_gateway.contains(u) {
                play_gateway.push(u.clone());
            }
        } else if !u.contains("-web-prime.douyinvod.com") && !direct.contains(u) {
            direct.push(u.clone());
        }
    }
    direct.extend(play_gateway);
    if direct.is_empty() {
        for u in urls {
            if !u.is_empty() && !direct.contains(u) {
                direct.push(u.clone());
            }
        }
    }
    direct
}

fn match_quality_class(w: u32, h: u32) -> Option<&'static str> {
    let short = w.min(h);
    let long = w.max(h);
    if short >= 2000 || long >= 3840 {
        Some("4K")
    } else if short >= 1400 || long >= 2560 {
        Some("2K")
    } else if short >= 1080 {
        Some("1080P")
    } else if short >= 720 {
        Some("720P")
    } else if short >= 540 {
        Some("540P")
    } else {
        None
    }
}

fn json_f32(v: Option<&serde_json::Value>) -> Option<f32> {
    let v = v?;
    if let Some(f) = v.as_f64() {
        let f = f as f32;
        if f.is_finite() {
            return Some(f);
        }
    }
    if let Some(s) = v.as_str() {
        if let Ok(f) = s.trim().parse::<f32>() {
            if f.is_finite() {
                return Some(f);
            }
        }
    }
    None
}

/// Parses Douyin's `video.meta` JSON string for EBU R128 loudness & peak, e.g.:
/// `{"loudness":"-11.7","peak":"1","volume_info":"{\"Loudness\":-11.7,\"Peak\":1,\"Metrics\":{\"Loudness\":{\"Integrated\":-11.66}}}"}`
fn parse_video_meta_loudness(raw: &str) -> Option<LoudnessMeta> {
    if !raw.contains("oudness") {
        return None;
    }
    let root: serde_json::Value = serde_json::from_str(raw).ok()?;
    let top_lufs = json_f32(root.get("loudness"));
    let top_peak = json_f32(root.get("peak"));

    let mut vi_integrated = None;
    let mut vi_lufs = None;
    let mut vi_peak = None;
    if let Some(vi_str) = root.get("volume_info").and_then(|v| v.as_str()) {
        if let Ok(vi) = serde_json::from_str::<serde_json::Value>(vi_str) {
            vi_integrated = json_f32(
                vi.get("Metrics")
                    .and_then(|m| m.get("Loudness"))
                    .and_then(|l| l.get("Integrated")),
            );
            vi_lufs = json_f32(vi.get("Loudness"));
            vi_peak = json_f32(vi.get("Peak"));
        }
    }

    let lufs = vi_integrated.or(vi_lufs).or(top_lufs)?;
    if !(-60.0..=0.0).contains(&lufs) {
        return None;
    }
    let peak = vi_peak
        .or(top_peak)
        .filter(|p| *p > 0.0 && *p <= 4.0)
        .unwrap_or(0.0);
    Some(LoudnessMeta { lufs, peak })
}

impl Aweme {
    fn into_item(self) -> Option<FeedItem> {
        // Explicitly skip live rooms (cell_room / aweme_type 101).
        if self.cell_room.is_some() || self.aweme_type == 101 {
            return None;
        }

        let stats = self.statistics.unwrap_or_default();
        let (author, author_sec_uid, avatar) = match self.author {
            Some(a) => (
                a.nickname.unwrap_or_default(),
                a.sec_uid.unwrap_or_default(),
                best_image_url(a.avatar_thumb.as_ref()),
            ),
            None => (String::new(), String::new(), String::new()),
        };

        let mix = self.mix_info.and_then(|m| {
            let id = m.mix_id.filter(|s| !s.is_empty())?;
            let name = m.mix_name.unwrap_or_default();
            let (episode, updated) = m
                .statis
                .map(|s| (s.current_episode, s.updated_to_episode))
                .unwrap_or((0, 0));
            Some(MixInfo {
                id,
                name,
                episode,
                updated,
            })
        });

        // Photo album / 图文 post (aweme_type == 68, legacy 2, or any non-empty images list).
        if let Some(raw_images) = self.images.filter(|v| !v.is_empty()) {
            let mut photos = Vec::new();
            for img in raw_images {
                let Some(urls) = img.url_list.as_ref().filter(|u| !u.is_empty()) else {
                    continue;
                };
                let addr = Addr {
                    url_list: Some(urls.clone()),
                    width: img.width,
                    height: img.height,
                    data_size: 0,
                };
                let primary = best_image_url(Some(&addr));
                if primary.is_empty() {
                    continue;
                }
                let jpeg = urls
                    .iter()
                    .find(|u| !u.is_empty() && (u.contains(".jpeg") || u.contains(".jpg")))
                    .cloned();
                let fallback_url = jpeg
                    .clone()
                    .or_else(|| {
                        urls.iter()
                            .rev()
                            .find(|u| !u.is_empty() && u.as_str() != primary)
                            .cloned()
                    })
                    .unwrap_or_else(|| primary.clone());
                let download_url = img
                    .watermark_free_download_url_list
                    .as_ref()
                    .and_then(|list| list.iter().find(|u| !u.is_empty()).cloned())
                    .or(jpeg)
                    .unwrap_or_else(|| primary.clone());
                let (live_video_url, live_backup_urls, live_duration_ms) = match img.video.as_ref() {
                    Some(v) => {
                        let mut live_urls: Vec<String> = Vec::new();
                        let mut push_addr = |addr: &Addr| {
                            for u in collect_live_play_urls(addr) {
                                if !live_urls.contains(&u) {
                                    live_urls.push(u);
                                }
                            }
                        };
                        let live_gear_sort_key = |addr: &Addr| {
                            let too_small =
                                addr.width > 0 && addr.height > 0 && addr.width.min(addr.height) < 720;
                            let size = if addr.data_size > 0 {
                                addr.data_size
                            } else {
                                u64::MAX
                            };
                            (too_small, size)
                        };
                        if let Some(gears) = v.bit_rate.as_ref() {
                            let mut h264_addrs: Vec<&Addr> = gears
                                .iter()
                                .filter(|g| g.is_h265 == 0 && g.is_bytevc1 == 0)
                                .filter_map(|g| g.play_addr.as_ref())
                                .collect();
                            h264_addrs.sort_by_key(|addr| live_gear_sort_key(addr));
                            for addr in h264_addrs {
                                push_addr(addr);
                            }
                        }
                        if let Some(addr) = v.play_addr.as_ref() {
                            push_addr(addr);
                        }
                        if let Some(gears) = v.bit_rate.as_ref() {
                            let mut hevc_addrs: Vec<&Addr> = gears
                                .iter()
                                .filter(|g| g.is_h265 != 0 || g.is_bytevc1 != 0)
                                .filter_map(|g| g.play_addr.as_ref())
                                .collect();
                            hevc_addrs.sort_by_key(|addr| live_gear_sort_key(addr));
                            for addr in hevc_addrs {
                                push_addr(addr);
                            }
                        }
                        let primary = if live_urls.is_empty() {
                            String::new()
                        } else {
                            live_urls.remove(0)
                        };
                        (primary, live_urls, v.duration)
                    }
                    None => (String::new(), Vec::new(), 0),
                };
                photos.push(AlbumPhoto {
                    url: primary,
                    fallback_url,
                    download_url,
                    width: img.width,
                    height: img.height,
                    live_video_url,
                    live_backup_urls,
                    live_duration_ms,
                });
            }
            if photos.is_empty() {
                if self.aweme_type == 68 {
                    return None;
                }
            } else {
                let music_title = self
                    .music
                    .as_ref()
                    .and_then(|m| m.title.clone())
                    .unwrap_or_default();
                let mut music_url = String::new();
                if let Some(m) = self.music.as_ref() {
                    if let Some(urls) = m.play_url.as_ref().and_then(|a| a.url_list.as_ref()) {
                        if let Some(u) = urls
                            .iter()
                            .find(|u| !u.is_empty() && !u.contains(SILENT_ALBUM_MUSIC))
                        {
                            music_url = u.clone();
                        }
                    }
                    if music_url.is_empty() {
                        if let Some(urls) = self
                            .video
                            .as_ref()
                            .and_then(|v| v.play_addr.as_ref())
                            .and_then(|a| a.url_list.as_ref())
                        {
                            if let Some(u) = urls
                                .iter()
                                .find(|u| !u.is_empty() && !u.contains(SILENT_ALBUM_MUSIC))
                            {
                                music_url = u.clone();
                            }
                        }
                    }
                }
                let cover = self
                    .video
                    .as_ref()
                    .map(|v| {
                        let c1 = best_image_url(v.cover.as_ref());
                        if !c1.is_empty() {
                            c1
                        } else {
                            best_image_url(v.origin_cover.as_ref())
                        }
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| photos[0].url.clone());
                let (width, height) = (photos[0].width, photos[0].height);
                let duration_ms = self.video.as_ref().map(|v| v.duration).unwrap_or(0);
                let loudness = self
                    .video
                    .as_ref()
                    .and_then(|v| v.meta.as_deref())
                    .and_then(parse_video_meta_loudness);

                return Some(FeedItem {
                    id: self.aweme_id.unwrap_or_default(),
                    desc: self.desc.unwrap_or_default(),
                    author,
                    author_sec_uid,
                    play_url: music_url.clone(),
                    backup_urls: Vec::new(),
                    qualities: Vec::new(),
                    cover,
                    avatar,
                    width,
                    height,
                    duration_ms,
                    loudness,
                    created: self.create_time.unwrap_or(0),
                    likes: stats.digg_count,
                    comments: stats.comment_count,
                    collects: stats.collect_count,
                    shares: stats.share_count,
                    liked: self.user_digged == 1,
                    saved: self.collect_stat == 1,
                    is_top: self.is_top != 0,
                    mix,
                    album: Some(PhotoAlbum {
                        photos,
                        music_url,
                        music_title,
                    }),
                });
            }
        }

        let video = self.video?;
        let top_urls = video
            .play_addr
            .as_ref()
            .map(collect_play_urls)
            .unwrap_or_default();

        // Extract selectable quality tiers (4K, 2K, 1080P, 720P, 540P) with audio.
        // Skip DASH gears since they are video-only without audio.
        // For H.264, also skip `adapt*` gears (video-only); for H.265 muxed MP4
        // (`format == "mp4"`), keep `adapt*` gears since Douyin serves 4K/2K UHD
        // muxed streams under `adapt_*` names.
        const TIERS: [&str; 5] = ["4K", "2K", "1080P", "720P", "540P"];
        let mut h264_by_tier: [Option<(Vec<String>, u64)>; 5] = Default::default();
        let mut h265_by_tier: [Option<(Vec<String>, u64)>; 5] = Default::default();
        let mut smart_pick: Option<(Vec<String>, u64)> = None;

        if let Some(gears) = video.bit_rate.as_ref() {
            for g in gears {
                let fmt = g.format.as_deref().unwrap_or("");
                let gname = g.gear_name.as_deref().unwrap_or("");
                if fmt.eq_ignore_ascii_case("dash") {
                    continue;
                }
                let Some(addr) = g.play_addr.as_ref() else {
                    continue;
                };
                let urls = collect_play_urls(addr);
                if urls.is_empty() {
                    continue;
                }
                let Some(tier_name) = match_quality_class(addr.width, addr.height) else {
                    continue;
                };
                let Some(ti) = TIERS.iter().position(|&t| t == tier_name) else {
                    continue;
                };
                let size = addr.data_size;
                let better = |prev: &Option<(Vec<String>, u64)>, sz: u64| match prev {
                    None => true,
                    Some((_, old_sz)) => {
                        if *old_sz == 0 {
                            sz > 0
                        } else {
                            sz > 0 && sz < *old_sz
                        }
                    }
                };
                if g.is_h265 == 0 {
                    if gname.starts_with("adapt") {
                        continue;
                    }
                    if better(&smart_pick, size) {
                        smart_pick = Some((urls.clone(), size));
                    }
                    if better(&h264_by_tier[ti], size) {
                        h264_by_tier[ti] = Some((urls, size));
                    }
                } else if fmt.eq_ignore_ascii_case("mp4")
                    || (fmt.is_empty() && !gname.starts_with("adapt"))
                {
                    if better(&h265_by_tier[ti], size) {
                        h265_by_tier[ti] = Some((urls, size));
                    }
                }
            }
        }

        let mut qualities = Vec::new();
        for (i, &name) in TIERS.iter().enumerate() {
            if let Some((mut urls, size)) =
                h264_by_tier[i].take().or_else(|| h265_by_tier[i].take())
            {
                let url = urls.remove(0);
                qualities.push(VideoQuality {
                    name: name.to_owned(),
                    url,
                    backup_urls: urls,
                    size,
                });
            }
        }

        // Default "智能" stream: prefer top play_addr or compact H.264 stream with audio.
        let mut default_urls = if !top_urls.is_empty() {
            top_urls
        } else if let Some((urls, _)) = smart_pick {
            urls
        } else if let Some(q) = qualities.first() {
            let mut v = Vec::with_capacity(1 + q.backup_urls.len());
            v.push(q.url.clone());
            v.extend(q.backup_urls.iter().cloned());
            v
        } else {
            return None;
        };
        let play_url = default_urls.remove(0);
        let backup_urls = default_urls;

        let cover = {
            let c1 = best_image_url(video.cover.as_ref());
            if !c1.is_empty() {
                c1
            } else {
                best_image_url(video.origin_cover.as_ref())
            }
        };

        let loudness = video.meta.as_deref().and_then(parse_video_meta_loudness);

        Some(FeedItem {
            id: self.aweme_id.unwrap_or_default(),
            desc: self.desc.unwrap_or_default(),
            author,
            author_sec_uid,
            play_url,
            backup_urls,
            qualities,
            cover,
            avatar,
            width: video.width.unwrap_or(0),
            height: video.height.unwrap_or(0),
            duration_ms: video.duration,
            loudness,
            created: self.create_time.unwrap_or(0),
            likes: stats.digg_count,
            comments: stats.comment_count,
            collects: stats.collect_count,
            shares: stats.share_count,
            liked: self.user_digged == 1,
            saved: self.collect_stat == 1,
            is_top: self.is_top != 0,
            mix,
            album: None,
        })
    }
}

/// Picks a decodable image URL from Douyin's `url_list`, preferring JPEG/WebP/PNG
/// over HEIC so Windows builds without a system HEIC decoder always render covers.
fn best_image_url(addr: Option<&Addr>) -> String {
    let Some(list) = addr.and_then(|a| a.url_list.as_ref()) else {
        return String::new();
    };
    let is_jpeg = |u: &str| u.contains(".jpeg") || u.contains(".jpg");
    let is_webp_png_gif = |u: &str| u.contains(".webp") || u.contains(".png") || u.contains(".gif");
    let is_heic = |u: &str| u.contains(".heic") || u.contains(".heif");

    list.iter()
        .find(|u| !u.is_empty() && is_webp_png_gif(u))
        .or_else(|| list.iter().find(|u| !u.is_empty() && is_jpeg(u)))
        .or_else(|| list.iter().find(|u| !u.is_empty() && !is_heic(u)))
        .or_else(|| list.iter().find(|u| !u.is_empty()))
        .cloned()
        .unwrap_or_default()
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn rand_str(n: usize, set: &[u8]) -> String {
    (0..n)
        .map(|_| set[fastrand::usize(0..set.len())] as char)
        .collect()
}

fn base36(mut v: u64) -> String {
    const D: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if v == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while v > 0 {
        out.push(D[(v % 36) as usize]);
        v /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

/// a_bogus is base64-ish already; only '=' and '+' '/' need escaping in a query.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        match b {
            b'=' => out.push_str("%3D"),
            b'+' => out.push_str("%2B"),
            b'/' => out.push_str("%2F"),
            _ => out.push(b as char),
        }
    }
    out
}

fn urlencode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_watch_history_json(text: &str, max_cursor: i64) -> Result<AuthorPostsPage, String> {
    let parsed: AuthorPostsResponse = serde_json::from_str(text)
        .map_err(|e| format!("watch_history json: {e}: {}", truncate(text, 200)))?;
    if parsed.status_code != 0 {
        return Err(format!(
            "云端观看历史加载失败（status_code={}）",
            parsed.status_code
        ));
    }
    let items = parsed
        .aweme_list
        .unwrap_or_default()
        .into_iter()
        .filter_map(|a| a.into_item())
        .collect();
    let has_more = parsed.has_more != 0 && parsed.max_cursor != max_cursor;
    Ok(AuthorPostsPage {
        items,
        max_cursor: parsed.max_cursor,
        has_more,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cookies_formats() {
        let a = parse_cookie_input("Cookie: ttwid=abc; sessionid=xyz; UIFID=u1; msToken=m1; s_v_web_id=v1").unwrap();
        assert_eq!(a.uifid, "u1");
        assert_eq!(a.ms_token, "m1");
        assert_eq!(a.verify_fp, "v1");
        assert!(a.cookie.contains("sessionid=xyz"));

        let b = parse_cookie_input(r#"[{"name":"sessionid","value":"s2"},{"name":"UIFID","value":"u2"}]"#).unwrap();
        assert_eq!(b.uifid, "u2");
        assert_eq!(b.cookie, "sessionid=s2; UIFID=u2");

        let c = parse_cookie_input("Name\tValue\tDomain\nsessionid\ts3\t.douyin.com\nmsToken\tm3\t.douyin.com").unwrap();
        assert_eq!(c.ms_token, "m3");
        assert_eq!(c.cookie, "sessionid=s3; msToken=m3");
    }

    #[test]
    fn parse_loudness_meta_and_skip_live() {
        let raw = r#"{"loudness":"-11.7","peak":"1","volume_info":"{\"Loudness\":-11.7,\"Peak\":0.98,\"Metrics\":{\"Loudness\":{\"Integrated\":-11.66}}}"}"#;
        let m = parse_video_meta_loudness(raw).expect("loudness parsed");
        assert!((m.lufs - (-11.66)).abs() < 0.01);
        assert!((m.peak - 0.98).abs() < 0.01);

        let fallback = r#"{"loudness":-21.5,"peak":"0.5"}"#;
        let m2 = parse_video_meta_loudness(fallback).expect("fallback loudness");
        assert!((m2.lufs - (-21.5)).abs() < 0.01);
        assert!((m2.peak - 0.5).abs() < 0.01);

        assert!(parse_video_meta_loudness(r#"{"loudness":"invalid"}"#).is_none());

        let live: Aweme = serde_json::from_str(
            r#"{"aweme_id":"1","aweme_type":101,"cell_room":{"rawdata":"{}"},"video":{"play_addr":{"url_list":["https://example.com/a.mp4"]}}}"#,
        )
        .unwrap();
        assert!(live.into_item().is_none());

        let album: Aweme = serde_json::from_str(
            r#"{"aweme_id":"2","aweme_type":68,"images":[{}],"video":{"play_addr":{"url_list":["https://example.com/silent.mp4"]}}}"#,
        )
        .unwrap();
        assert!(album.into_item().is_none());
    }

    #[test]
    fn extract_4k_and_2k_adapt_h265_mp4_gears() {
        let raw: Aweme = serde_json::from_str(
            r#"{
                "aweme_id": "4k_test",
                "desc": "UHD",
                "video": {
                    "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=top"], "width": 1080, "height": 1920, "data_size": 3000000},
                    "bit_rate": [
                        {"gear_name": "adapt_lowest_4k_1", "is_h265": 1, "format": "mp4", "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=4k_mp4"], "width": 2160, "height": 3840, "data_size": 15000000}},
                        {"gear_name": "adapt_lowest_4k_dash", "is_h265": 1, "format": "dash", "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=4k_dash"], "width": 2160, "height": 3840, "data_size": 9000000}},
                        {"gear_name": "adapt_lowest_2k_1", "is_h265": 1, "format": "mp4", "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=2k_mp4"], "width": 1440, "height": 2560, "data_size": 8000000}},
                        {"gear_name": "adapt_1080_h264", "is_h265": 0, "format": "mp4", "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=adapt_h264"], "width": 1080, "height": 1920, "data_size": 1000000}},
                        {"gear_name": "normal_1080_0", "is_h265": 0, "format": "mp4", "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=1080_h264"], "width": 1080, "height": 1920, "data_size": 3000000}}
                    ]
                }
            }"#,
        )
        .unwrap();
        let item = raw.into_item().unwrap();
        let names: Vec<&str> = item.qualities.iter().map(|q| q.name.as_str()).collect();
        assert_eq!(names, vec!["4K", "2K", "1080P"]);
        assert!(item.qualities[0].url.contains("4k_mp4"));
        assert!(item.qualities[1].url.contains("2k_mp4"));
        assert!(item.qualities[2].url.contains("1080_h264"));
    }

    #[test]
    fn parse_comment_pics_and_sticker() {
        let raw: RawComment = serde_json::from_str(
            r#"{
                "cid": "c1",
                "text": "哈哈[微笑]",
                "user": {"nickname": "测试", "sec_uid": "MS4wLjABAAAA_test_user"},
                "image_list": [
                    {"medium_url": {"url_list": ["https://a/m1.webp"]}, "origin_url": {"url_list": ["https://a/o1.jpg"]}},
                    {"medium_url": {"url_list": []}}
                ],
                "sticker": {
                    "static_url": {"url_list": ["https://a/s1.png"]},
                    "animate_url": {"url_list": ["https://a/a1.webp"]}
                }
            }"#,
        )
        .unwrap();
        let cm = raw.into_item();
        assert_eq!(cm.author_sec_uid, "MS4wLjABAAAA_test_user");
        assert_eq!(cm.pics.len(), 2);
        assert_eq!(
            cm.pics[0],
            CommentPic {
                thumb: "https://a/m1.webp".into(),
                origin: "https://a/o1.jpg".into(),
                is_sticker: false,
            }
        );
        assert_eq!(
            cm.pics[1],
            CommentPic {
                thumb: "https://a/s1.png".into(),
                origin: "https://a/a1.webp".into(),
                is_sticker: true,
            }
        );
        assert_eq!(cm.pics[0].list_url(), "https://a/m1.webp");
        assert_eq!(cm.pics[1].list_url(), "https://a/a1.webp");
        assert_eq!(cm.pics[1].fallback_url(), Some("https://a/s1.png"));

        let gif_pic = CommentPic {
            thumb: "https://a/t1.jpg".into(),
            origin: "https://a/anim.gif?x=1".into(),
            is_sticker: false,
        };
        assert_eq!(gif_pic.list_url(), "https://a/anim.gif?x=1");
        assert_eq!(gif_pic.fallback_url(), Some("https://a/t1.jpg"));
    }

    #[test]
    fn parse_jump_inputs() {
        assert_eq!(
            parse_jump_input("8.92 复制打开抖音，看看【某某的作品】 https://v.douyin.com/iRNBho6M/ 12/34").unwrap(),
            JumpTarget::ShortLink("https://v.douyin.com/iRNBho6M/".into())
        );
        assert_eq!(
            parse_jump_input("https://www.douyin.com/video/7441234567890123456").unwrap(),
            JumpTarget::VideoId {
                id: "7441234567890123456".into(),
                from_url: true
            }
        );
        assert_eq!(
            parse_jump_input("https://www.iesdouyin.com/share/video/7441234567890123456/?region=CN").unwrap(),
            JumpTarget::VideoId {
                id: "7441234567890123456".into(),
                from_url: true
            }
        );
        assert_eq!(
            parse_jump_input("https://www.douyin.com/discover?modal_id=7441234567890123456").unwrap(),
            JumpTarget::VideoId {
                id: "7441234567890123456".into(),
                from_url: true
            }
        );
        assert_eq!(
            parse_jump_input("https://www.douyin.com/user/MS4wLjABAAAAx-y_z.1234567890?from_tab_name=main").unwrap(),
            JumpTarget::AuthorSecUid("MS4wLjABAAAAx-y_z.1234567890".into())
        );
        assert_eq!(
            parse_jump_input("MS4wLjABAAAAx-y_z.1234567890").unwrap(),
            JumpTarget::AuthorSecUid("MS4wLjABAAAAx-y_z.1234567890".into())
        );
        assert_eq!(
            parse_jump_input("7441234567890123456").unwrap(),
            JumpTarget::VideoId {
                id: "7441234567890123456".into(),
                from_url: false
            }
        );
        assert_eq!(
            parse_jump_input("抖音号：douyin_123").unwrap(),
            JumpTarget::UserQuery("douyin_123".into())
        );
        assert!(parse_jump_input("https://example.com/video/123456789").is_err());
    }

    #[test]
    #[ignore]
    fn live_author_api() {
        let mut c = Client::new().expect("client init");
        let feed = c.feed().expect("feed");
        let item = feed.iter().find(|it| !it.author_sec_uid.is_empty()).expect("sec_uid");
        println!("Testing author: {} ({})", item.author, item.author_sec_uid);
        match c.author_profile(&item.author_sec_uid) {
            Ok(p) => println!("PROFILE OK: {:?}", p),
            Err(e) => println!("PROFILE ERR: {e}"),
        }
        let extra50 = format!(
            "sec_user_id={}&max_cursor=0&count=50&locate_query=false&show_live_replay_strategy=1&need_time_list=1&time_list_query=0&whale_cut_token=&cut_version=1&publish_video_strategy_type=2",
            urlencode_component(&item.author_sec_uid)
        );
        if let Ok(raw) = c.get_signed("/aweme/v1/web/aweme/post/", &extra50, "posts_50") {
            if let Ok(p) = serde_json::from_str::<AuthorPostsResponse>(&raw) {
                println!(
                    "POSTS count=50: {} items, has_more={}, next={}",
                    p.aweme_list.as_ref().map(|v| v.len()).unwrap_or(0),
                    p.has_more,
                    p.max_cursor
                );
            }
        }
        match c.author_posts(&item.author_sec_uid, 0) {
            Ok(p1) => {
                println!("POSTS P1 OK: {} items, has_more={}, next={}", p1.items.len(), p1.has_more, p1.max_cursor);
                if p1.has_more {
                    let extra2 = format!(
                        "sec_user_id={}&max_cursor={}&count=18&locate_query=false&show_live_replay_strategy=1&need_time_list=0&time_list_query=0&whale_cut_token=&cut_version=1&publish_video_strategy_type=2",
                        urlencode_component(&item.author_sec_uid), p1.max_cursor
                    );
                    match c.get_signed("/aweme/v1/web/aweme/post/", &extra2, "posts_p2") {
                        Ok(raw) => println!("POSTS P2 (need_time_list=0) RAW: {}", truncate(&raw, 400)),
                        Err(e) => println!("POSTS P2 RAW ERR: {e}"),
                    }
                }
            }
            Err(e) => println!("POSTS ERR: {e}"),
        }
    }

    #[test]
    fn migrates_legacy_session_cookie_when_primary_missing() {
        let base = std::env::temp_dir().join(format!("simpledouyin-session-{}", fastrand::u64(..)));
        let primary = base.join("simpleDouyin").join("session.json");
        let legacy = base.join("douyin-egui").join("session.json");

        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, r#"{"cookie":"sessionid=abc123; ttwid=xyz"}"#).unwrap();

        let loaded = load_or_migrate_session_store_from(&primary, &legacy);
        assert_eq!(loaded.cookie, "sessionid=abc123; ttwid=xyz");
        assert!(loaded.accounts.is_empty());
        assert_eq!(
            read_session_store_file(&primary).map(|s| s.cookie),
            Some("sessionid=abc123; ttwid=xyz".to_owned())
        );

        // Primary takes precedence once present and supports multi-account store.
        let mut store = StoredSessionStore::default();
        let p1 = AuthorProfile {
            sec_uid: "u1".into(),
            uid: String::new(),
            nickname: "账号A".into(),
            avatar: String::new(),
            signature: String::new(),
            following: 0,
            followers: 0,
            liked: 0,
            works: 0,
            favoriting_count: 0,
            show_favorite_list: true,
            public_collects_count: 0,
            handle: "a_handle".into(),
            place: String::new(),
        };
        let p2 = AuthorProfile {
            sec_uid: "u2".into(),
            nickname: "账号B".into(),
            ..p1.clone()
        };
        store.upsert_and_activate(&p1, "sessionid=one", None);
        store.upsert_and_activate(
            &p2,
            "sessionid=two",
            Some("http://127.0.0.1:8080/cookies/2".into()),
        );
        // Updating existing account does not duplicate entries.
        store.upsert_and_activate(&p1, "sessionid=one_new", None);
        store.last_remote_token_url = Some("http://127.0.0.1:8080/cookies/2".into());
        write_session_store_to(&primary, &store);

        let reloaded = load_or_migrate_session_store_from(&primary, &legacy);
        assert_eq!(reloaded.active_sec_uid.as_deref(), Some("u1"));
        assert_eq!(reloaded.accounts.len(), 2);
        assert_eq!(reloaded.accounts[0].cookie, "sessionid=one_new");
        assert_eq!(reloaded.accounts[0].token_url, None);
        assert_eq!(reloaded.accounts[1].sec_uid, "u2");
        assert_eq!(
            reloaded.accounts[1].token_url.as_deref(),
            Some("http://127.0.0.1:8080/cookies/2")
        );
        assert_eq!(
            reloaded.last_remote_token_url.as_deref(),
            Some("http://127.0.0.1:8080/cookies/2")
        );

        // Removing active clears active_sec_uid while keeping the other account.
        let mut updated = reloaded;
        assert!(updated.remove("u1"));
        assert!(updated.active_sec_uid.is_none());
        assert_eq!(updated.accounts.len(), 1);
        assert_eq!(updated.accounts[0].sec_uid, "u2");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_photo_album_and_follow_feed() {
        let json = r#"{
            "status_code": 0,
            "cursor": 1700000100,
            "has_more": 1,
            "data": [
                {"aweme": {"aweme_id": "live1", "aweme_type": 101, "cell_room": {}}},
                {"aweme": {
                    "aweme_id": "alb1",
                    "aweme_type": 68,
                    "desc": "秋日图集",
                    "author": {"nickname": "摄影师"},
                    "images": [
                        {
                            "width": 900,
                            "height": 1200,
                            "url_list": ["https://a/1.webp", "https://a/1.jpeg"],
                            "watermark_free_download_url_list": ["https://a/1_clean.jpeg"],
                            "video": {
                                "duration": 4200,
                                "play_addr": {"url_list": ["https://a/live1_h265.mp4"]},
                                "bit_rate": [
                                    {"is_h265": 1, "play_addr": {"url_list": ["https://a/live1_hevc.mp4"]}},
                                    {"is_h265": 0, "is_bytevc1": 0, "play_addr": {"url_list": ["https://a/live1_h264.mp4"]}}
                                ]
                            }
                        },
                        {"width": 900, "height": 1200, "url_list": ["https://a/2.webp"]}
                    ],
                    "music": {"title": "配乐A", "play_url": {"url_list": ["https://a/bgm.mp3"]}}
                }},
                {"aweme": {
                    "aweme_id": "vid1",
                    "aweme_type": 0,
                    "desc": "普通视频",
                    "video": {"play_addr": {"url_list": ["https://a/v.mp4"]}}
                }}
            ]
        }"#;
        let page = parse_follow_feed_json(json, 0).expect("follow feed parsed");
        assert!(page.has_more);
        assert_eq!(page.max_cursor, 1700000100);
        assert_eq!(page.items.len(), 2);

        let alb = &page.items[0];
        assert!(alb.is_album());
        assert_eq!(alb.id, "alb1");
        assert_eq!(alb.cover, "https://a/1.webp");
        let meta = alb.album.as_ref().unwrap();
        assert_eq!(meta.photos.len(), 2);
        assert!(meta.has_live_photo());
        assert_eq!(meta.photos[0].download_url, "https://a/1_clean.jpeg");
        assert!(meta.photos[0].is_live());
        assert_eq!(meta.photos[0].live_video_url, "https://a/live1_h264.mp4");
        assert_eq!(
            meta.photos[0].live_candidate_urls(),
            vec![
                "https://a/live1_h264.mp4",
                "https://a/live1_h265.mp4",
                "https://a/live1_hevc.mp4",
            ]
        );
        assert_eq!(meta.photos[0].live_duration_ms, 4200);
        assert!(!meta.photos[1].is_live());
        assert_eq!(meta.music_url, "https://a/bgm.mp3");
        assert_eq!(meta.music_title, "配乐A");

        assert!(!page.items[1].is_album());
        assert_eq!(page.items[1].id, "vid1");
    }

    #[test]
    fn live_photo_keeps_gateway_and_mirror_backups_and_skips_web_prime() {
        let raw: Aweme = serde_json::from_str(
            r#"{
                "aweme_id": "alb_live_backup",
                "aweme_type": 68,
                "desc": "实况备用节点测试",
                "images": [
                    {
                        "width": 1080,
                        "height": 1440,
                        "url_list": ["https://a/1.jpeg"],
                        "video": {
                            "duration": 2600,
                            "play_addr": {
                                "url_list": [
                                    "https://v26-web-prime.douyinvod.com/prime.mp4",
                                    "https://v11-weba.douyinvod.com/fallback_cdn.mp4",
                                    "https://www.douyin.com/aweme/v1/play/?video_id=live_top"
                                ]
                            },
                            "bit_rate": [
                                {
                                    "is_h265": 0,
                                    "is_bytevc1": 0,
                                    "play_addr": {
                                        "url_list": [
                                            "https://v26-web-prime.douyinvod.com/h264_prime.mp4",
                                            "https://v11-weba.douyinvod.com/h264_direct.mp4",
                                            "https://www.douyin.com/aweme/v1/play/?video_id=live_h264"
                                        ]
                                    }
                                }
                            ]
                        }
                    }
                ]
            }"#,
        )
        .unwrap();
        let item = raw.into_item().unwrap();
        let ph = &item.album.as_ref().unwrap().photos[0];
        assert_eq!(ph.live_video_url, "https://v11-weba.douyinvod.com/h264_direct.mp4");
        assert_eq!(
            ph.live_candidate_urls(),
            vec![
                "https://v11-weba.douyinvod.com/h264_direct.mp4",
                "https://www.douyin.com/aweme/v1/play/?video_id=live_h264",
                "https://v11-weba.douyinvod.com/fallback_cdn.mp4",
                "https://www.douyin.com/aweme/v1/play/?video_id=live_top",
            ]
        );
    }

    #[test]
    fn live_photo_prefers_compact_hd_h264_gear() {
        let raw: Aweme = serde_json::from_str(
            r#"{
                "aweme_id": "alb_live_compact",
                "aweme_type": 68,
                "desc": "实况紧凑档位测试",
                "images": [
                    {
                        "width": 1080,
                        "height": 1440,
                        "url_list": ["https://a/1.jpeg"],
                        "video": {
                            "duration": 2400,
                            "bit_rate": [
                                {
                                    "is_h265": 0,
                                    "is_bytevc1": 0,
                                    "play_addr": {
                                        "width": 1080,
                                        "height": 1440,
                                        "data_size": 3200000,
                                        "url_list": ["https://a/live_1080_big.mp4"]
                                    }
                                },
                                {
                                    "is_h265": 0,
                                    "is_bytevc1": 0,
                                    "play_addr": {
                                        "width": 540,
                                        "height": 720,
                                        "data_size": 700000,
                                        "url_list": ["https://a/live_540_small.mp4"]
                                    }
                                },
                                {
                                    "is_h265": 0,
                                    "is_bytevc1": 0,
                                    "play_addr": {
                                        "width": 720,
                                        "height": 960,
                                        "data_size": 1400000,
                                        "url_list": ["https://a/live_720_compact.mp4"]
                                    }
                                }
                            ]
                        }
                    }
                ]
            }"#,
        )
        .unwrap();
        let item = raw.into_item().unwrap();
        let ph = &item.album.as_ref().unwrap().photos[0];
        assert_eq!(ph.live_video_url, "https://a/live_720_compact.mp4");
        assert_eq!(
            ph.live_candidate_urls(),
            vec![
                "https://a/live_720_compact.mp4",
                "https://a/live_1080_big.mp4",
                "https://a/live_540_small.mp4",
            ]
        );
    }

    #[test]
    fn play_urls_prefer_aweme_play_and_skip_web_prime_403() {
        let raw: Aweme = serde_json::from_str(
            r#"{
                "aweme_id": "v_cdn",
                "desc": "长视频",
                "video": {
                    "play_addr": {
                        "url_list": [
                            "https://v26-web-prime.douyinvod.com/a.mp4",
                            "https://v11-weba.douyinvod.com/b.mp4",
                            "https://www.douyin.com/aweme/v1/play/?video_id=abc"
                        ]
                    },
                    "bit_rate": [
                        {
                            "gear_name": "normal_1080_0",
                            "is_h265": 0,
                            "format": "mp4",
                            "play_addr": {
                                "width": 1080,
                                "height": 1920,
                                "data_size": 3000000,
                                "url_list": [
                                    "https://v26-web-prime.douyinvod.com/1080_a.mp4",
                                    "https://v11-weba.douyinvod.com/1080_b.mp4",
                                    "https://www.douyin.com/aweme/v1/play/?video_id=1080"
                                ]
                            }
                        }
                    ]
                }
            }"#,
        )
        .unwrap();
        let item = raw.into_item().unwrap();
        assert_eq!(
            item.play_url,
            "https://www.douyin.com/aweme/v1/play/?video_id=abc"
        );
        assert_eq!(
            item.resolve_candidate_urls("智能"),
            vec![
                "https://www.douyin.com/aweme/v1/play/?video_id=abc",
                "https://v11-weba.douyinvod.com/b.mp4",
            ]
        );
        assert_eq!(
            item.resolve_candidate_urls("1080P")[..2],
            [
                "https://www.douyin.com/aweme/v1/play/?video_id=1080",
                "https://v11-weba.douyinvod.com/1080_b.mp4",
            ]
        );
    }

    #[test]
    fn client_new_defers_guest_ttwid_registration() {
        let client = Client::new().expect("offline client construction");
        assert!(client.guest_cookie.get().is_none());
    }

    #[test]
    fn parse_watch_history_page() {
        let raw = r#"{
            "status_code": 0,
            "has_more": 1,
            "max_cursor": 1733700000,
            "aweme_list": [
                {
                    "aweme_id": "71001",
                    "aweme_type": 0,
                    "desc": "云端历史视频",
                    "create_time": 1733600000,
                    "author": {"nickname": "作者A", "sec_uid": "MS4wLjAB_A"},
                    "video": {
                        "duration": 15000,
                        "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=71001"]}
                    }
                },
                {
                    "aweme_id": "71002",
                    "aweme_type": 101,
                    "desc": "直播占位应过滤"
                }
            ]
        }"#;
        let page = parse_watch_history_json(raw, 0).expect("parse history");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, "71001");
        assert_eq!(page.max_cursor, 1733700000);
        assert!(page.has_more);

        // Unchanged cursor stops pagination.
        let same_cursor = parse_watch_history_json(raw, 1733700000).expect("parse history");
        assert!(!same_cursor.has_more);
    }

    #[test]
    fn parse_author_post_is_top_flag() {
        let raw = r#"{
            "aweme_id": "72001",
            "aweme_type": 0,
            "is_top": 1,
            "desc": "置顶作品",
            "author": {"nickname": "作者B", "sec_uid": "MS4wLjAB_B"},
            "video": {
                "duration": 10000,
                "play_addr": {"url_list": ["https://www.douyin.com/aweme/v1/play/?video_id=72001"]}
            }
        }"#;
        let item = serde_json::from_str::<Aweme>(raw)
            .expect("parse aweme")
            .into_item()
            .expect("convert item");
        assert!(item.is_top);
    }

    #[test]
    fn normalize_remote_token_url_validation() {
        assert_eq!(
            normalize_remote_token_url("  http://127.0.0.1:8080/cookies/1 \n").unwrap(),
            "http://127.0.0.1:8080/cookies/1"
        );
        assert_eq!(
            normalize_remote_token_url("https://example.com/api/token?id=1").unwrap(),
            "https://example.com/api/token?id=1"
        );
        assert!(normalize_remote_token_url("   ").is_err());
        assert!(normalize_remote_token_url("ftp://example.com/cookies/1").is_err());
        assert!(normalize_remote_token_url("file:///C:/cookies.txt").is_err());
        assert!(normalize_remote_token_url("not-a-url").is_err());
        assert!(normalize_remote_token_url("http://example.com/a\nb").is_err());
    }

    #[test]
    fn parse_remote_token_body_formats() {
        // Plain text Cookie string with UTF-8 BOM
        let plain = parse_remote_token_body(
            "\u{feff}enter_pc_once=1; UIFID=u_plain; sessionid=s_plain; msToken=m_plain",
        )
        .unwrap();
        assert_eq!(plain.uifid, "u_plain");
        assert_eq!(plain.ms_token, "m_plain");
        assert!(plain.cookie.contains("sessionid=s_plain"));

        // JSON quoted string
        let quoted =
            parse_remote_token_body(r#""ttwid=t1; sessionid=s_quoted; UIFID=u_quoted""#).unwrap();
        assert_eq!(quoted.uifid, "u_quoted");
        assert!(quoted.cookie.contains("sessionid=s_quoted"));

        // Cookie-Editor JSON array
        let arr = parse_remote_token_body(
            r#"[{"name":"sessionid","value":"s_arr"},{"name":"UIFID","value":"u_arr"}]"#,
        )
        .unwrap();
        assert_eq!(arr.uifid, "u_arr");
        assert_eq!(arr.cookie, "sessionid=s_arr; UIFID=u_arr");

        // Nested JSON wrapper object
        let nested = parse_remote_token_body(
            r#"{"code":0,"data":{"cookie":"ttwid=t2; sessionid=s_nested; UIFID=u_nested"}}"#,
        )
        .unwrap();
        assert_eq!(nested.uifid, "u_nested");
        assert!(nested.cookie.contains("sessionid=s_nested"));

        // JSON object wrapping Cookie-Editor array under `cookies`
        let wrapped_arr = parse_remote_token_body(
            r#"{"cookies":[{"name":"sessionid","value":"s_wa"},{"name":"msToken","value":"m_wa"}]}"#,
        )
        .unwrap();
        assert_eq!(wrapped_arr.ms_token, "m_wa");
        assert!(wrapped_arr.cookie.contains("sessionid=s_wa"));

        // Flat JSON cookie map with known Douyin cookie keys
        let flat = parse_remote_token_body(
            r#"{"sessionid":"s_flat","UIFID":"u_flat","ttwid":"t_flat"}"#,
        )
        .unwrap();
        assert_eq!(flat.uifid, "u_flat");
        assert!(flat.cookie.contains("sessionid=s_flat"));

        // JSON error payload must NOT be misparsed as cookies
        let err = parse_remote_token_body(r#"{"code":404,"msg":"cookie slot empty"}"#).unwrap_err();
        assert!(err.contains("cookie slot empty"), "unexpected err: {err}");

        assert!(parse_remote_token_body("   ").is_err());
    }

    #[test]
    fn fetch_remote_cookie_over_local_http() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                // Drain headers
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    if line.trim().is_empty() {
                        break;
                    }
                    line.clear();
                }
                let (status, ctype, body) = if req_line.contains("/cookies/1 ") {
                    (
                        "200 OK",
                        "text/plain; charset=utf-8",
                        "enter_pc_once=1; sessionid=s_http1; UIFID=u_http1",
                    )
                } else if req_line.contains("/cookies/json ") {
                    (
                        "200 OK",
                        "application/json",
                        r#"{"data":{"token":"sessionid=s_http2; msToken=m_http2"}}"#,
                    )
                } else {
                    ("404 Not Found", "text/plain", "not found")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = Client::new().expect("client");
        let (url1, c1) = client
            .fetch_remote_cookie(&format!("http://{addr}/cookies/1"))
            .expect("plain fetch");
        assert_eq!(url1, format!("http://{addr}/cookies/1"));
        assert_eq!(c1.uifid, "u_http1");
        assert!(c1.cookie.contains("sessionid=s_http1"));

        let (_, c2) = client
            .fetch_remote_cookie(&format!("http://{addr}/cookies/json"))
            .expect("json fetch");
        assert_eq!(c2.ms_token, "m_http2");
        assert!(c2.cookie.contains("sessionid=s_http2"));

        let err = client
            .fetch_remote_cookie(&format!("http://{addr}/cookies/missing"))
            .unwrap_err();
        assert!(err.contains("404"), "unexpected err: {err}");

        server.join().unwrap();
    }
}
