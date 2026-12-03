//! Minimal guest-mode Douyin web client: register a ttwid, sign the query with
//! a_bogus, fetch the tab feed, hand back the playable URLs.

use serde::Deserialize;

use crate::sign::Signer;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

const BASE_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=190500&version_name=19.5.0&cookie_enabled=true&screen_width=1920&screen_height=1080&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=130.0.0.0&browser_online=true&engine_name=Blink&engine_version=130.0.0.0&os_name=Windows&os_version=10&cpu_core_num=8&device_memory=8&platform=PC";

const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const TOKEN: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[derive(Clone, Debug)]
pub struct FeedItem {
    pub id: String,
    pub desc: String,
    pub author: String,
    pub play_url: String,
    pub cover: String,
    pub width: u32,
    pub height: u32,
    pub likes: u64,
    pub comments: u64,
    pub shares: u64,
}

pub struct Client {
    http: reqwest::blocking::Client,
    cookie: String,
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

        let mut cookie = String::new();
        for value in resp.headers().get_all("set-cookie").iter() {
            let s = value.to_str().unwrap_or_default();
            if let Some(rest) = s.strip_prefix("ttwid=") {
                let v = rest.split(';').next().unwrap_or_default();
                if !v.is_empty() {
                    cookie = format!("ttwid={v}");
                    break;
                }
            }
        }
        if cookie.is_empty() {
            return Err("no ttwid in response".into());
        }

        Ok(Self {
            http,
            cookie,
            signer: Signer::new(UA),
            refresh_index: 0,
        })
    }

    /// One page of the recommended feed, in the order Douyin returned it.
    pub fn feed(&mut self) -> Result<Vec<FeedItem>, String> {
        self.refresh_index += 1;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let fp = format!(
            "verify_{}_{}_{}_{}_{}_{}",
            base36(now),
            rand_str(8, ALNUM),
            rand_str(4, ALNUM),
            rand_str(4, ALNUM),
            rand_str(4, ALNUM),
            rand_str(12, ALNUM)
        );

        let mut q = String::from(BASE_QUERY);
        q.push_str(&format!("&verifyFp={fp}&fp={fp}"));
        q.push_str(&format!(
            "&count=10&refresh_index={}&video_type_select=1&aweme_pc_rec_raw_data=%7B%7D&globalwid=&pull_type=0",
            self.refresh_index
        ));
        q.push_str(&format!("&msToken={}", rand_str(107, TOKEN)));
        let a_bogus = self.signer.sign(&q, "");
        q.push_str("&a_bogus=");
        q.push_str(&urlencode(&a_bogus));

        let url = format!("https://www.douyin.com/aweme/v1/web/tab/feed/?{q}");
        let resp = self
            .http
            .get(url)
            .header("Referer", "https://www.douyin.com/")
            .header("Cookie", &self.cookie)
            .send()
            .map_err(|e| format!("feed request: {e}"))?;

        let status = resp.status();
        let text = resp.text().map_err(|e| format!("feed body: {e}"))?;
        if !status.is_success() {
            return Err(format!("feed: HTTP {status}: {}", truncate(&text, 200)));
        }
        if text.trim().is_empty() {
            return Err("feed: empty body (likely verification)".into());
        }

        let parsed: FeedResponse =
            serde_json::from_str(&text).map_err(|e| format!("feed json: {e}: {}", truncate(&text, 200)))?;

        Ok(parsed
            .aweme_list
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.into_item())
            .collect())
    }
}

#[derive(Deserialize)]
struct FeedResponse {
    aweme_list: Option<Vec<Aweme>>,
}

#[derive(Deserialize)]
struct Aweme {
    aweme_id: Option<String>,
    desc: Option<String>,
    author: Option<Author>,
    video: Option<Video>,
    statistics: Option<Statistics>,
}

#[derive(Deserialize)]
struct Statistics {
    #[serde(default)]
    digg_count: u64,
    #[serde(default)]
    comment_count: u64,
    #[serde(default)]
    share_count: u64,
}

#[derive(Deserialize)]
struct Author {
    nickname: Option<String>,
}

#[derive(Deserialize)]
struct Video {
    width: Option<u32>,
    height: Option<u32>,
    play_addr: Option<Addr>,
    cover: Option<Addr>,
}

#[derive(Deserialize)]
struct Addr {
    url_list: Option<Vec<String>>,
}

impl Aweme {
    fn into_item(self) -> Option<FeedItem> {
        let video = self.video?;
        let urls = video.play_addr.as_ref().and_then(|a| a.url_list.clone())?;
        // The feed's play URL is the one Douyin's own web player uses, and it
        // carries audio; the bit_rate gears named adapt_* are video only.
        let play_url = urls
            .iter()
            .find(|u| u.contains("aweme/v1/play"))
            .or_else(|| urls.first())?
            .clone();
        let cover = video
            .cover
            .as_ref()
            .and_then(|c| c.url_list.as_ref())
            .and_then(|l| l.first())
            .cloned()
            .unwrap_or_default();

        let stats = self.statistics.unwrap_or(Statistics {
            digg_count: 0,
            comment_count: 0,
            share_count: 0,
        });

        Some(FeedItem {
            id: self.aweme_id.unwrap_or_default(),
            desc: self.desc.unwrap_or_default(),
            author: self
                .author
                .and_then(|a| a.nickname)
                .unwrap_or_default(),
            play_url,
            cover,
            width: video.width.unwrap_or(0),
            height: video.height.unwrap_or(0),
            likes: stats.digg_count,
            comments: stats.comment_count,
            shares: stats.share_count,
        })
    }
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
