//! Douyin web client: works anonymously with ttwid out of the box, and supports
//! importing browser cookies to unlock full pagination, My Likes, and My Collects.

use std::collections::HashMap;
use std::path::PathBuf;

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

#[derive(Clone, Debug)]
pub struct FeedItem {
    pub id: String,
    pub desc: String,
    pub author: String,
    pub author_sec_uid: String,
    pub play_url: String,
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
    pub mix: Option<MixInfo>,
}

impl FeedItem {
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
    pub nickname: String,
    pub avatar: String,
    pub signature: String,
    pub following: u64,
    pub followers: u64,
    pub liked: u64,
    pub works: u64,
    pub favoriting_count: u64,
    pub handle: String,
    pub place: String,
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

#[derive(Clone, Debug)]
pub struct CommentItem {
    #[allow(dead_code)]
    pub id: String,
    pub author: String,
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

#[derive(Clone, Debug, Default)]
struct LoginCookies {
    cookie: String,
    uifid: String,
    ms_token: String,
    verify_fp: String,
}

#[derive(Deserialize, Serialize)]
struct StoredSession {
    cookie: String,
}

#[derive(Deserialize)]
struct JsonCookieEntry {
    name: String,
    value: String,
}

fn session_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.trim().is_empty() {
            return PathBuf::from(appdata).join("douyin-egui").join("session.json");
        }
    }
    PathBuf::from(".douyin-egui-session.json")
}

fn load_saved_cookie() -> Option<String> {
    let raw = std::fs::read_to_string(session_path()).ok()?;
    let parsed: StoredSession = serde_json::from_str(&raw).ok()?;
    if parsed.cookie.trim().is_empty() {
        None
    } else {
        Some(parsed.cookie)
    }
}

fn save_session_cookie(cookie: &str) {
    let path = session_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&StoredSession {
        cookie: cookie.to_owned(),
    }) {
        let _ = std::fs::write(path, json);
    }
}

fn clear_session_cookie() {
    let _ = std::fs::remove_file(session_path());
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

pub struct Client {
    http: reqwest::blocking::Client,
    guest_cookie: String,
    login: Option<LoginCookies>,
    signer: Signer,
    refresh_index: u32,
}

impl Client {
    /// Registers a device cookie (ttwid), which is all a logged-out feed needs.
    pub fn new() -> Result<Self, String> {
        let http = reqwest::blocking::Client::builder()
            .user_agent(UA)
            .build()
            .map_err(|e| format!("http client: {e}"))?;

        let body = r#"{"region":"cn","aid":1768,"needFid":false,"service":"www.ixigua.com","migrate_info":{"ticket":"","source":"node"},"cbUrlProtocol":"https","union":true}"#;
        let resp = http
            .post("https://ttwid.bytedance.com/ttwid/union/register/")
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .map_err(|e| format!("ttwid request: {e}"))?;

        let mut guest_cookie = String::new();
        for value in resp.headers().get_all("set-cookie").iter() {
            let s = value.to_str().unwrap_or_default();
            if let Some(rest) = s.strip_prefix("ttwid=") {
                let v = rest.split(';').next().unwrap_or_default();
                if !v.is_empty() {
                    guest_cookie = format!("ttwid={v}");
                    break;
                }
            }
        }
        if guest_cookie.is_empty() {
            return Err("no ttwid in response".into());
        }

        Ok(Self {
            http,
            guest_cookie,
            login: None,
            signer: Signer::new(UA),
            refresh_index: 0,
        })
    }

    pub fn is_logged_in(&self) -> bool {
        self.login.is_some()
    }

    /// Tries to restore a previously saved Cookie session on startup.
    pub fn try_restore_session(&mut self) -> Option<AuthorProfile> {
        let saved = load_saved_cookie()?;
        let parsed = parse_cookie_input(&saved).ok()?;
        match self.self_profile_with(Some(&parsed)) {
            Ok(profile) => {
                self.login = Some(parsed);
                Some(profile)
            }
            Err(_) => None,
        }
    }

    /// Validates pasted browser cookies against `/aweme/v1/web/user/profile/self/`,
    /// activates them on success, and persists them locally.
    pub fn set_login_cookie(&mut self, raw: &str) -> Result<AuthorProfile, String> {
        let parsed = parse_cookie_input(raw)?;
        let profile = self.self_profile_with(Some(&parsed))?;
        save_session_cookie(&parsed.cookie);
        self.login = Some(parsed);
        self.refresh_index = 0;
        Ok(profile)
    }

    /// Clears login cookies and reverts to guest mode.
    pub fn logout(&mut self) {
        self.login = None;
        self.refresh_index = 0;
        clear_session_cookie();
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

        let cookie_header = login
            .map(|l| l.cookie.as_str())
            .unwrap_or(self.guest_cookie.as_str());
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
            return Err(format!("我的喜欢加载失败（status_code={}）", parsed.status_code));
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
}

fn raw_profile_to_author(u: RawProfile, fallback_sec_uid: &str) -> AuthorProfile {
    let handle = u
        .unique_id
        .filter(|s| !s.is_empty())
        .or(u.short_id.filter(|s| !s.is_empty()))
        .unwrap_or_default();
    AuthorProfile {
        sec_uid: u.sec_uid.unwrap_or_else(|| fallback_sec_uid.to_string()),
        nickname: u.nickname.unwrap_or_default(),
        avatar: best_image_url(u.avatar_thumb.as_ref()),
        signature: u.signature.unwrap_or_default(),
        following: u.following_count,
        followers: u.follower_count,
        liked: u.total_favorited,
        works: u.aweme_count,
        favoriting_count: u.favoriting_count,
        handle,
        place: u.ip_location.unwrap_or_default(),
    }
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
        let (author, avatar) = match self.user {
            Some(u) => (
                u.nickname
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "抖音用户".into()),
                best_image_url(u.avatar_thumb.as_ref()),
            ),
            None => ("抖音用户".into(), String::new()),
        };

        let mut pics = Vec::new();
        if let Some(images) = self.image_list {
            for img in images {
                let med = best_image_url(img.medium_url.as_ref());
                let orig = best_image_url(img.origin_url.as_ref());
                let thumb = if !med.is_empty() { med } else { orig.clone() };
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

#[derive(Deserialize)]
struct Aweme {
    aweme_id: Option<String>,
    #[serde(default)]
    aweme_type: i32,
    cell_room: Option<serde_json::Value>,
    images: Option<Vec<serde_json::Value>>,
    desc: Option<String>,
    create_time: Option<i64>,
    #[serde(default)]
    user_digged: i32,
    #[serde(default)]
    collect_stat: i32,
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

fn pick_play_url(addr: &Addr) -> Option<String> {
    let urls = addr.url_list.as_ref()?;
    urls.iter()
        .find(|u| u.contains("aweme/v1/play"))
        .or_else(|| urls.first())
        .filter(|u| !u.is_empty())
        .cloned()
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
        // Explicitly skip live rooms (cell_room / aweme_type 101) and photo-only album posts.
        if self.cell_room.is_some() || self.aweme_type == 101 {
            return None;
        }
        if self.aweme_type == 68 && self.images.as_ref().is_some_and(|v| !v.is_empty()) {
            return None;
        }
        let video = self.video?;
        let top_url = video.play_addr.as_ref().and_then(pick_play_url);

        // Extract selectable quality tiers (4K, 2K, 1080P, 720P, 540P) with audio.
        // Skip DASH and `adapt*` gears since they are video-only without audio.
        // Prefer H.264 per tier; allow muxed MP4 H.265 fallback (libmpv decodes HEVC natively).
        const TIERS: [&str; 5] = ["4K", "2K", "1080P", "720P", "540P"];
        let mut h264_by_tier: [Option<(String, u64)>; 5] = Default::default();
        let mut h265_by_tier: [Option<(String, u64)>; 5] = Default::default();
        let mut smart_pick: Option<(String, u64)> = None;

        if let Some(gears) = video.bit_rate.as_ref() {
            for g in gears {
                let fmt = g.format.as_deref().unwrap_or("");
                let gname = g.gear_name.as_deref().unwrap_or("");
                if fmt.eq_ignore_ascii_case("dash") || gname.starts_with("adapt") {
                    continue;
                }
                let Some(addr) = g.play_addr.as_ref() else {
                    continue;
                };
                let Some(url) = pick_play_url(addr) else {
                    continue;
                };
                let Some(tier_name) = match_quality_class(addr.width, addr.height) else {
                    continue;
                };
                let Some(ti) = TIERS.iter().position(|&t| t == tier_name) else {
                    continue;
                };
                let size = addr.data_size;
                let better = |prev: &Option<(String, u64)>, sz: u64| match prev {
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
                    if better(&smart_pick, size) {
                        smart_pick = Some((url.clone(), size));
                    }
                    if better(&h264_by_tier[ti], size) {
                        h264_by_tier[ti] = Some((url, size));
                    }
                } else if fmt.is_empty() || fmt.eq_ignore_ascii_case("mp4") {
                    if better(&h265_by_tier[ti], size) {
                        h265_by_tier[ti] = Some((url, size));
                    }
                }
            }
        }

        let mut qualities = Vec::new();
        for (i, &name) in TIERS.iter().enumerate() {
            if let Some((url, size)) = h264_by_tier[i].take().or_else(|| h265_by_tier[i].take()) {
                qualities.push(VideoQuality {
                    name: name.to_owned(),
                    url,
                    size,
                });
            }
        }

        // Default "智能" stream: prefer top play_addr or compact H.264 stream with audio.
        let play_url = top_url
            .or_else(|| smart_pick.map(|(u, _)| u))
            .or_else(|| qualities.first().map(|q| q.url.clone()))?;

        let cover = {
            let c1 = best_image_url(video.cover.as_ref());
            if !c1.is_empty() {
                c1
            } else {
                best_image_url(video.origin_cover.as_ref())
            }
        };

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

        let loudness = video.meta.as_deref().and_then(parse_video_meta_loudness);

        Some(FeedItem {
            id: self.aweme_id.unwrap_or_default(),
            desc: self.desc.unwrap_or_default(),
            author,
            author_sec_uid,
            play_url,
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
            mix,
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
    fn parse_comment_pics_and_sticker() {
        let raw: RawComment = serde_json::from_str(
            r#"{
                "cid": "c1",
                "text": "哈哈[微笑]",
                "user": {"nickname": "测试"},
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
}
