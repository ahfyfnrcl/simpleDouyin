#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
mod angle_backend;
mod browser_login;
mod danmaku;
mod douyin;
mod download;
mod feed_history;
mod image_cache;
mod local_media;
mod mpv_player;
mod playback_diagnostics;
mod playback_idle;
mod sign;
mod settings_store;
mod ui_icons;
mod watch_history;

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use std::time::{Duration, Instant};

use danmaku::{RichToken, split_emoji_tokens};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2,
};

const TOP_BAR_H: f32 = 52.0;
const DOCK_W: f32 = 50.0;
const SLIDE_DURATION: f32 = 0.32;
const WHEEL_COOLDOWN: Duration = Duration::from_millis(260);
const SPEEDS: &[f64] = &[2.0, 1.5, 1.25, 1.0, 0.75];
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MixFetchMode {
    Append,
    Prepend { start_cursor: i64 },
}

enum FetchReq {
    Feed,
    Comments { aweme_id: String, cursor: i64 },
    AuthorProfile { sec_uid: String },
    AuthorPosts { sec_uid: String, max_cursor: i64 },
    AuthorLikes { sec_uid: String, max_cursor: i64 },
    AuthorCollects { sec_uid: String, cursor: i64 },
    LoginCookie { raw: String },
    LoginRemoteToken { url: String },
    RefreshRemoteAccount { sec_uid: String },
    SwitchAccount { sec_uid: String },
    RemoveAccount { sec_uid: String },
    Logout,
    LikedPosts { sec_uid: String, max_cursor: i64 },
    CollectedPosts { cursor: i64 },
    WatchHistory { max_cursor: i64 },
    OpenHistoryVideo { seq: u64, aweme_id: String },
    MixPosts {
        mix_id: String,
        cursor: i64,
        seq: u64,
        mode: MixFetchMode,
    },
    Danmaku {
        aweme_id: String,
        duration_ms: u64,
        start_ms: u64,
        end_ms: u64,
    },
    Emojis,
    Jump { seq: u64, raw: String },
    RefreshVideoUrl { aweme_id: String },
    FollowFeed { cursor: i64 },
}

enum FetchMsg {
    SessionRestored(douyin::SessionRestoreResult),
    LoginOk {
        profile: douyin::AuthorProfile,
        accounts: Vec<douyin::SavedAccount>,
        remote_token_url: Option<String>,
    },
    LoginErr(String),
    AccountSwitched {
        profile: douyin::AuthorProfile,
        accounts: Vec<douyin::SavedAccount>,
    },
    AccountRefreshed {
        profile: douyin::AuthorProfile,
        accounts: Vec<douyin::SavedAccount>,
    },
    AccountSwitchErr {
        err: String,
    },
    AccountRemoved {
        was_active: bool,
        accounts: Vec<douyin::SavedAccount>,
    },
    LoggedOut {
        accounts: Vec<douyin::SavedAccount>,
    },
    FeedPage(Vec<douyin::FeedItem>),
    FeedErr(String),
    CommentsPage {
        aweme_id: String,
        page: douyin::CommentPage,
    },
    CommentsErr {
        aweme_id: String,
        err: String,
    },
    AuthorProfile {
        sec_uid: String,
        profile: douyin::AuthorProfile,
    },
    AuthorProfileErr {
        sec_uid: String,
        err: String,
    },
    AuthorPosts {
        sec_uid: String,
        page: douyin::AuthorPostsPage,
    },
    AuthorPostsErr {
        sec_uid: String,
        err: String,
    },
    AuthorLikes {
        sec_uid: String,
        page: douyin::AuthorPostsPage,
    },
    AuthorLikesErr {
        sec_uid: String,
        err: String,
    },
    AuthorCollects {
        sec_uid: String,
        page: douyin::AuthorPostsPage,
    },
    AuthorCollectsErr {
        sec_uid: String,
        err: String,
    },
    LikedPosts {
        sec_uid: String,
        page: douyin::AuthorPostsPage,
    },
    LikedPostsErr {
        sec_uid: String,
        err: String,
    },
    CollectedPosts {
        page: douyin::AuthorPostsPage,
    },
    CollectedPostsErr(String),
    WatchHistory {
        page: douyin::AuthorPostsPage,
    },
    WatchHistoryErr(String),
    OpenHistoryVideoOk {
        seq: u64,
        item: douyin::FeedItem,
    },
    OpenHistoryVideoErr {
        seq: u64,
        aweme_id: String,
        err: String,
    },
    FollowFeed {
        page: douyin::AuthorPostsPage,
    },
    FollowFeedErr(String),
    MixPosts {
        mix_id: String,
        seq: u64,
        mode: MixFetchMode,
        page: douyin::AuthorPostsPage,
    },
    MixPostsErr {
        mix_id: String,
        seq: u64,
        mode: MixFetchMode,
        err: String,
    },
    DanmakuWindow {
        aweme_id: String,
        start_ms: u64,
        items: Vec<douyin::DanmakuItem>,
    },
    DanmakuErr {
        aweme_id: String,
        start_ms: u64,
        err: String,
    },
    Emojis(HashMap<String, String>),
    EmojisErr(String),
    JumpOk {
        seq: u64,
        outcome: douyin::JumpOutcome,
    },
    JumpErr {
        seq: u64,
        err: String,
    },
    RefreshVideoUrlOk {
        item: douyin::FeedItem,
    },
    RefreshVideoUrlErr {
        aweme_id: String,
        err: String,
    },
}

type RequestKind = std::mem::Discriminant<FetchReq>;
type RequestToken = (RequestKind, u64);

#[derive(Default)]
struct RequestVersions {
    next: u64,
    current: HashMap<RequestKind, (String, u64)>,
}

impl RequestVersions {
    fn register(&mut self, req: &FetchReq) -> Option<RequestToken> {
        if matches!(
            req,
            FetchReq::LoginCookie { .. }
                | FetchReq::LoginRemoteToken { .. }
                | FetchReq::RefreshRemoteAccount { .. }
                | FetchReq::SwitchAccount { .. }
                | FetchReq::RemoveAccount { .. }
                | FetchReq::Logout
        ) {
            // Session changes stay FIFO and are never coalesced. Since the worker
            // is serial, older authenticated results arrive before login/logout.
            return None;
        }
        let kind = std::mem::discriminant(req);
        if let FetchReq::Danmaku { aweme_id, .. } = req {
            // All windows for the same video belong to one generation.
            if let Some((id, version)) = self.current.get(&kind) {
                if id == aweme_id {
                    return Some((kind, *version));
                }
            }
        }
        self.next += 1;
        let scope = match req {
            FetchReq::Danmaku { aweme_id, .. } => aweme_id.clone(),
            _ => String::new(),
        };
        self.current.insert(kind, (scope, self.next));
        Some((kind, self.next))
    }

    fn is_current(&self, token: Option<RequestToken>) -> bool {
        token.is_none_or(|(kind, version)| {
            self.current.get(&kind).is_some_and(|(_, v)| *v == version)
        })
    }
}

struct QueuedRequest {
    token: Option<RequestToken>,
    req: FetchReq,
}

struct FetchResponse {
    token: Option<RequestToken>,
    msg: FetchMsg,
}

struct Fetcher {
    tx: Sender<QueuedRequest>,
    versions: Arc<std::sync::Mutex<RequestVersions>>,
}

impl Fetcher {
    fn send(&self, req: FetchReq) -> Result<(), std::sync::mpsc::SendError<QueuedRequest>> {
        let token = self.versions.lock().unwrap().register(&req);
        self.tx.send(QueuedRequest { token, req })
    }

    fn is_current(&self, token: Option<RequestToken>) -> bool {
        self.versions.lock().unwrap().is_current(token)
    }
}

fn error_msg_for_req(req: FetchReq, err: String) -> FetchMsg {
    match req {
        FetchReq::Feed => FetchMsg::FeedErr(err),
        FetchReq::Comments { aweme_id, .. } => FetchMsg::CommentsErr { aweme_id, err },
        FetchReq::AuthorProfile { sec_uid } => FetchMsg::AuthorProfileErr { sec_uid, err },
        FetchReq::AuthorPosts { sec_uid, .. } => FetchMsg::AuthorPostsErr { sec_uid, err },
        FetchReq::AuthorLikes { sec_uid, .. } => FetchMsg::AuthorLikesErr { sec_uid, err },
        FetchReq::AuthorCollects { sec_uid, .. } => FetchMsg::AuthorCollectsErr { sec_uid, err },
        FetchReq::LoginCookie { .. } | FetchReq::LoginRemoteToken { .. } => FetchMsg::LoginErr(err),
        FetchReq::RefreshRemoteAccount { .. }
        | FetchReq::SwitchAccount { .. }
        | FetchReq::RemoveAccount { .. }
        | FetchReq::Logout => {
            FetchMsg::AccountSwitchErr { err }
        }
        FetchReq::LikedPosts { sec_uid, .. } => FetchMsg::LikedPostsErr { sec_uid, err },
        FetchReq::CollectedPosts { .. } => FetchMsg::CollectedPostsErr(err),
        FetchReq::WatchHistory { .. } => FetchMsg::WatchHistoryErr(err),
        FetchReq::OpenHistoryVideo { seq, aweme_id } => {
            FetchMsg::OpenHistoryVideoErr { seq, aweme_id, err }
        }
        FetchReq::MixPosts {
            mix_id, seq, mode, ..
        } => FetchMsg::MixPostsErr {
            mix_id,
            seq,
            mode,
            err,
        },
        FetchReq::Danmaku {
            aweme_id, start_ms, ..
        } => FetchMsg::DanmakuErr {
            aweme_id,
            start_ms,
            err,
        },
        FetchReq::Emojis => FetchMsg::EmojisErr(err),
        FetchReq::Jump { seq, .. } => FetchMsg::JumpErr { seq, err },
        FetchReq::RefreshVideoUrl { aweme_id } => FetchMsg::RefreshVideoUrlErr { aweme_id, err },
        FetchReq::FollowFeed { .. } => FetchMsg::FollowFeedErr(err),
    }
}

fn try_init_client(
    msg_tx: &Sender<FetchResponse>,
    ctx: &egui::Context,
) -> Result<douyin::Client, String> {
    let mut c = douyin::Client::new()?;
    let restored = c.try_restore_session();
    if restored.active.is_some()
        || !restored.accounts.is_empty()
        || restored.expired_nickname.is_some()
    {
        let _ = msg_tx.send(FetchResponse {
            token: None,
            msg: FetchMsg::SessionRestored(restored),
        });
        ctx.request_repaint();
    }
    Ok(c)
}

/// Own the client on a worker; discard superseded queued work and responses.
/// Keep authenticated requests serial so login/logout ordering stays deterministic.
fn spawn_fetcher(ctx: egui::Context) -> (Fetcher, Receiver<FetchResponse>) {
    let (req_tx, req_rx) = channel::<QueuedRequest>();
    let (msg_tx, msg_rx) = channel();
    let versions = Arc::new(std::sync::Mutex::new(RequestVersions::default()));
    let worker_versions = Arc::clone(&versions);

    std::thread::spawn(move || {
        const INIT_RETRY_COOLDOWN: Duration = Duration::from_secs(2);
        let mut last_init_err: Option<(Instant, String)> = None;
        let mut client = match try_init_client(&msg_tx, &ctx) {
            Ok(c) => Some(c),
            Err(e) => {
                let _ = msg_tx.send(FetchResponse {
                    token: None,
                    msg: FetchMsg::FeedErr(e.clone()),
                });
                ctx.request_repaint();
                last_init_err = Some((Instant::now(), e));
                None
            }
        };
        while let Ok(QueuedRequest { token, req }) = req_rx.recv() {
            if !worker_versions.lock().unwrap().is_current(token) {
                continue;
            }
            if client.is_none() {
                let cooldown_err = last_init_err
                    .as_ref()
                    .filter(|(t, _)| t.elapsed() < INIT_RETRY_COOLDOWN)
                    .map(|(_, e)| e.clone());
                let init_err = match cooldown_err {
                    Some(e) => Some(e),
                    None => match try_init_client(&msg_tx, &ctx) {
                        Ok(c) => {
                            last_init_err = None;
                            client = Some(c);
                            None
                        }
                        Err(e) => {
                            last_init_err = Some((Instant::now(), e.clone()));
                            Some(e)
                        }
                    },
                };
                if let Some(err) = init_err {
                    if msg_tx
                        .send(FetchResponse {
                            token,
                            msg: error_msg_for_req(req, err),
                        })
                        .is_err()
                    {
                        break;
                    }
                    ctx.request_repaint();
                    continue;
                }
            }
            let Some(c) = client.as_mut() else { continue };
            let msg = match req {
                FetchReq::Feed => match c.feed() {
                    Ok(items) => FetchMsg::FeedPage(items),
                    Err(e) => FetchMsg::FeedErr(e),
                },
                FetchReq::Comments { aweme_id, cursor } => match c.comments(&aweme_id, cursor) {
                    Ok(page) => FetchMsg::CommentsPage { aweme_id, page },
                    Err(err) => FetchMsg::CommentsErr { aweme_id, err },
                },
                FetchReq::AuthorProfile { sec_uid } => match c.author_profile(&sec_uid) {
                    Ok(profile) => FetchMsg::AuthorProfile { sec_uid, profile },
                    Err(err) => FetchMsg::AuthorProfileErr { sec_uid, err },
                },
                FetchReq::AuthorPosts {
                    sec_uid,
                    max_cursor,
                } => match c.author_posts(&sec_uid, max_cursor) {
                    Ok(page) => FetchMsg::AuthorPosts { sec_uid, page },
                    Err(err) => FetchMsg::AuthorPostsErr { sec_uid, err },
                },
                FetchReq::AuthorLikes {
                    sec_uid,
                    max_cursor,
                } => match c.liked_posts(&sec_uid, max_cursor) {
                    Ok(page) => FetchMsg::AuthorLikes { sec_uid, page },
                    Err(err) => FetchMsg::AuthorLikesErr { sec_uid, err },
                },
                FetchReq::AuthorCollects { sec_uid, cursor } => match c.collected_posts(cursor) {
                    Ok(page) => FetchMsg::AuthorCollects { sec_uid, page },
                    Err(err) => FetchMsg::AuthorCollectsErr { sec_uid, err },
                },
                FetchReq::LoginCookie { raw } => match c.set_login_cookie(&raw) {
                    Ok((profile, accounts)) => FetchMsg::LoginOk {
                        profile,
                        accounts,
                        remote_token_url: None,
                    },
                    Err(err) => FetchMsg::LoginErr(err),
                },
                FetchReq::LoginRemoteToken { url } => match c.login_from_remote_url(&url) {
                    Ok((profile, accounts, normalized_url)) => FetchMsg::LoginOk {
                        profile,
                        accounts,
                        remote_token_url: Some(normalized_url),
                    },
                    Err(err) => FetchMsg::LoginErr(err),
                },
                FetchReq::RefreshRemoteAccount { sec_uid } => {
                    match c.refresh_remote_account(&sec_uid) {
                        Ok((profile, accounts)) => FetchMsg::AccountRefreshed { profile, accounts },
                        Err(err) => FetchMsg::AccountSwitchErr { err },
                    }
                }
                FetchReq::SwitchAccount { sec_uid } => match c.switch_account(&sec_uid) {
                    Ok((profile, accounts)) => FetchMsg::AccountSwitched { profile, accounts },
                    Err(err) => FetchMsg::AccountSwitchErr { err },
                },
                FetchReq::RemoveAccount { sec_uid } => {
                    let (was_active, accounts) = c.remove_account(&sec_uid);
                    FetchMsg::AccountRemoved {
                        was_active,
                        accounts,
                    }
                }
                FetchReq::Logout => {
                    let accounts = c.switch_to_guest();
                    FetchMsg::LoggedOut { accounts }
                }
                FetchReq::LikedPosts {
                    sec_uid,
                    max_cursor,
                } => match c.liked_posts(&sec_uid, max_cursor) {
                    Ok(page) => FetchMsg::LikedPosts { sec_uid, page },
                    Err(err) => FetchMsg::LikedPostsErr { sec_uid, err },
                },
                FetchReq::CollectedPosts { cursor } => match c.collected_posts(cursor) {
                    Ok(page) => FetchMsg::CollectedPosts { page },
                    Err(err) => FetchMsg::CollectedPostsErr(err),
                },
                FetchReq::WatchHistory { max_cursor } => match c.watch_history(max_cursor) {
                    Ok(page) => FetchMsg::WatchHistory { page },
                    Err(err) => FetchMsg::WatchHistoryErr(err),
                },
                FetchReq::OpenHistoryVideo { seq, aweme_id } => match c.video_detail(&aweme_id) {
                    Ok(item) => FetchMsg::OpenHistoryVideoOk { seq, item },
                    Err(err) => FetchMsg::OpenHistoryVideoErr { seq, aweme_id, err },
                },
                FetchReq::MixPosts {
                    mix_id,
                    cursor,
                    seq,
                    mode,
                } => match c.mix_posts(&mix_id, cursor) {
                    Ok(page) => FetchMsg::MixPosts {
                        mix_id,
                        seq,
                        mode,
                        page,
                    },
                    Err(err) => FetchMsg::MixPostsErr {
                        mix_id,
                        seq,
                        mode,
                        err,
                    },
                },
                FetchReq::Danmaku {
                    aweme_id,
                    duration_ms,
                    start_ms,
                    end_ms,
                } => match c.danmaku(&aweme_id, duration_ms, start_ms, end_ms) {
                    Ok(items) => FetchMsg::DanmakuWindow {
                        aweme_id,
                        start_ms,
                        items,
                    },
                    Err(err) => FetchMsg::DanmakuErr {
                        aweme_id,
                        start_ms,
                        err,
                    },
                },
                FetchReq::Emojis => match c.emojis() {
                    Ok(map) => FetchMsg::Emojis(map),
                    Err(err) => FetchMsg::EmojisErr(err),
                },
                FetchReq::Jump { seq, raw } => match c.resolve_jump(&raw) {
                    Ok(outcome) => FetchMsg::JumpOk { seq, outcome },
                    Err(err) => FetchMsg::JumpErr { seq, err },
                },
                FetchReq::RefreshVideoUrl { aweme_id } => match c.video_detail(&aweme_id) {
                    Ok(item) => FetchMsg::RefreshVideoUrlOk { item },
                    Err(err) => FetchMsg::RefreshVideoUrlErr { aweme_id, err },
                },
                FetchReq::FollowFeed { cursor } => match c.follow_feed(cursor) {
                    Ok(page) => FetchMsg::FollowFeed { page },
                    Err(err) => FetchMsg::FollowFeedErr(err),
                },
            };
            if msg_tx.send(FetchResponse { token, msg }).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });

    (Fetcher { tx: req_tx, versions }, msg_rx)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CollectionKind {
    Liked,
    Collected,
}

impl CollectionKind {
    fn title(self) -> &'static str {
        match self {
            Self::Liked => "我的喜欢",
            Self::Collected => "我的收藏",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryTab {
    Local,
    Cloud,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Feed,
    Following,
    AuthorGrid,
    AuthorPlayer,
    AuthorDrawerPlayer,
    CollectionGrid(CollectionKind),
    CollectionPlayer(CollectionKind),
    HistoryGrid,
    HistoryPlayer,
    MixPlayer,
    DirectPlayer,
    LocalPlayer,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum DrawerTab {
    AuthorWorks,
    #[default]
    Comments,
    Mix,
}

const AUTHOR_LOCATE_MAX_PAGES: u8 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthorLocateStep {
    Idle,
    Found,
    FetchNext,
    NotFoundGuest,
    NotFoundCapped,
    NotFoundEnd,
}

#[derive(Default)]
struct AuthorDrawerState {
    sec_uid: String,
    fallback_name: String,
    fallback_avatar: String,
    profile: Option<douyin::AuthorProfile>,
    profile_loading: bool,
    profile_error: Option<String>,
    posts: Vec<douyin::FeedItem>,
    seen_post_ids: HashSet<String>,
    max_cursor: i64,
    has_more: bool,
    posts_loading: bool,
    posts_error: Option<String>,
    index: usize,
    pending_advance: bool,
    return_mode: Option<ViewMode>,
    scroll_to_current: bool,
    locate_target_id: Option<String>,
    locate_pages_left: u8,
}

impl AuthorDrawerState {
    fn display_name(&self) -> &str {
        self.profile
            .as_ref()
            .map(|p| p.nickname.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.fallback_name.as_str())
    }

    fn display_avatar(&self) -> &str {
        self.profile
            .as_ref()
            .map(|p| p.avatar.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.fallback_avatar.as_str())
    }

    fn position_of_id(&self, aweme_id: &str) -> Option<usize> {
        if aweme_id.is_empty() {
            return None;
        }
        self.posts.iter().position(|it| it.id == aweme_id)
    }

    fn clear_locate(&mut self) {
        self.locate_target_id = None;
        self.locate_pages_left = 0;
    }

    fn advance_locate(&mut self, added: usize, logged_in: bool) -> AuthorLocateStep {
        let Some(target) = self.locate_target_id.clone() else {
            return AuthorLocateStep::Idle;
        };
        if self.position_of_id(&target).is_some() {
            self.clear_locate();
            self.scroll_to_current = true;
            return AuthorLocateStep::Found;
        }
        if self.has_more && self.locate_pages_left > 0 && added > 0 {
            self.locate_pages_left -= 1;
            return AuthorLocateStep::FetchNext;
        }
        self.clear_locate();
        self.scroll_to_current = false;
        if !logged_in && !self.has_more {
            AuthorLocateStep::NotFoundGuest
        } else if self.has_more {
            AuthorLocateStep::NotFoundCapped
        } else {
            AuthorLocateStep::NotFoundEnd
        }
    }

    fn apply_page(&mut self, page: douyin::AuthorPostsPage) -> usize {
        self.posts_loading = false;
        self.posts_error = None;
        let mut added = 0usize;
        for item in page.items {
            if item.id.is_empty() || self.seen_post_ids.insert(item.id.clone()) {
                self.posts.push(item);
                added += 1;
            }
        }
        self.max_cursor = page.max_cursor;
        self.has_more = page.has_more;
        added
    }
}

#[derive(Default)]
struct MixState {
    mix_id: String,
    name: String,
    updated: u32,
    items: Vec<douyin::FeedItem>,
    seen_ids: HashSet<String>,
    /// Number of episodes skipped before `items[0]` (0 when loaded from episode 1).
    start_cursor: i64,
    cursor: i64,
    has_more: bool,
    loading: bool,
    loading_earlier: bool,
    error: Option<String>,
    index: usize,
    /// Snapshot of the currently playing mix item so `current()` stays intact even if
    /// the episode list is reloaded around a different window (e.g. jumping to episode 1).
    playing_item: Option<douyin::FeedItem>,
    pending_advance: bool,
    pending_prev: bool,
    return_mode: Option<ViewMode>,
    request_seq: u64,
    scroll_to_current: bool,
    locate_target_id: Option<String>,
    locate_target_ep: u32,
    locate_fallback_steps: u8,
}

const MIX_PAGE_SIZE: i64 = 20;

/// Computes the initial API cursor to start a mix near `episode` (skipping earlier episodes
/// when opening at a late episode so the active episode appears in the first page).
fn mix_initial_cursor(episode: u32) -> i64 {
    if episode > 4 {
        i64::from(episode - 4)
    } else {
        0
    }
}

impl MixState {
    fn episode_number_at(&self, idx: usize) -> u32 {
        self.items
            .get(idx)
            .and_then(|ep| ep.mix.as_ref())
            .map(|m| m.episode)
            .filter(|&e| e > 0)
            .unwrap_or((self.start_cursor.max(0) as usize + idx + 1) as u32)
    }

    fn position_of_id(&self, aweme_id: &str) -> Option<usize> {
        if aweme_id.is_empty() {
            return None;
        }
        self.items.iter().position(|it| it.id == aweme_id)
    }

    fn is_busy(&self) -> bool {
        self.loading || self.loading_earlier
    }

    /// Merges a fetched mix page (either appended at tail or prepended at head) while
    /// preserving deduplication and adjusting `index` when `in_mix_player` is active.
    /// Returns the number of newly inserted items.
    fn apply_page(
        &mut self,
        mode: MixFetchMode,
        page: douyin::AuthorPostsPage,
        in_mix_player: bool,
    ) -> usize {
        self.error = None;
        for item in &page.items {
            if let Some(m) = &item.mix {
                if m.updated > self.updated {
                    self.updated = m.updated;
                }
            }
        }
        let added = match mode {
            MixFetchMode::Append => {
                self.loading = false;
                let mut count = 0usize;
                for item in page.items {
                    if item.id.is_empty() || self.seen_ids.insert(item.id.clone()) {
                        self.items.push(item);
                        count += 1;
                    }
                }
                self.cursor = page.max_cursor;
                self.has_more = page.has_more;
                count
            }
            MixFetchMode::Prepend { start_cursor } => {
                self.loading_earlier = false;
                let mut prefix = Vec::with_capacity(page.items.len());
                for item in page.items {
                    if item.id.is_empty() || self.seen_ids.insert(item.id.clone()) {
                        prefix.push(item);
                    }
                }
                let count = prefix.len();
                if count > 0 {
                    prefix.append(&mut self.items);
                    self.items = prefix;
                    if in_mix_player {
                        self.index += count;
                    }
                }
                self.start_cursor = start_cursor;
                count
            }
        };
        if in_mix_player {
            if let Some(pos) = self
                .playing_item
                .as_ref()
                .and_then(|p| self.position_of_id(&p.id))
            {
                self.index = pos;
            }
        }
        added
    }

    /// Returns true if we started at `start_cursor > 0` to locate `locate_target_id`, didn't
    /// find it yet, and stepping back to earlier episodes can reasonably uncover it (e.g.
    /// deleted episodes earlier in the mix shifted offsets left).
    fn should_step_back_for_locate(&self) -> bool {
        if self.start_cursor <= 0 || self.locate_fallback_steps == 0 {
            return false;
        }
        let Some(target_id) = self.locate_target_id.as_deref() else {
            return false;
        };
        if self.position_of_id(target_id).is_some() {
            return false;
        }
        if self.items.is_empty() {
            return true;
        }
        let first_ep = self.episode_number_at(0);
        self.locate_target_ep == 0 || first_ep > self.locate_target_ep
    }
}

impl ViewMode {
    fn is_grid(self) -> bool {
        matches!(
            self,
            Self::AuthorGrid | Self::CollectionGrid(_) | Self::HistoryGrid
        )
    }

    fn to_saved_tab(self) -> Option<danmaku::SavedTab> {
        match self {
            Self::Feed => Some(danmaku::SavedTab::Feed),
            Self::Following => Some(danmaku::SavedTab::Following),
            Self::CollectionGrid(CollectionKind::Liked)
            | Self::CollectionPlayer(CollectionKind::Liked) => Some(danmaku::SavedTab::Liked),
            Self::CollectionGrid(CollectionKind::Collected)
            | Self::CollectionPlayer(CollectionKind::Collected) => {
                Some(danmaku::SavedTab::Collected)
            }
            Self::HistoryGrid | Self::HistoryPlayer => Some(danmaku::SavedTab::History),
            Self::LocalPlayer => Some(danmaku::SavedTab::Local),
            Self::AuthorGrid
            | Self::AuthorPlayer
            | Self::AuthorDrawerPlayer
            | Self::MixPlayer
            | Self::DirectPlayer => None,
        }
    }
}

#[derive(Default)]
struct VideoListState {
    items: Vec<douyin::FeedItem>,
    seen_ids: HashSet<String>,
    cursor: i64,
    has_more: bool,
    loaded_once: bool,
    loading: bool,
    error: Option<String>,
    index: usize,
    pending_advance: bool,
}

impl VideoListState {
    fn clear(&mut self) {
        self.items.clear();
        self.items.shrink_to_fit();
        self.seen_ids.clear();
        self.seen_ids.shrink_to_fit();
        self.cursor = 0;
        self.has_more = false;
        self.loaded_once = false;
        self.loading = false;
        self.error = None;
        self.index = 0;
        self.pending_advance = false;
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum LoginTab {
    #[default]
    BrowserQr,
    PasteCookie,
    RemoteToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingLoginAction {
    Collection(CollectionKind),
    Following,
    CloudHistory,
}

const ALBUM_SLIDE_INTERVAL: Duration = Duration::from_millis(3500);
const ALBUM_LIVE_MAX_INTERVAL: Duration = Duration::from_millis(10_000);
const ALBUM_LIVE_LOAD_GRACE: Duration = Duration::from_secs(4);
const ALBUM_PHOTO_LOAD_GRACE: Duration = Duration::from_secs(4);

fn album_photo_dwell(photo: &douyin::AlbumPhoto) -> Duration {
    if photo.is_live() && photo.live_duration_ms > 0 {
        Duration::from_millis(photo.live_duration_ms)
            .clamp(ALBUM_SLIDE_INTERVAL, ALBUM_LIVE_MAX_INTERVAL)
    } else {
        ALBUM_SLIDE_INTERVAL
    }
}

/// Picks the next upcoming Live Photo index inside the currently open album
/// (`+1`, or `+2` when `+1` is static) so `standby` can pre-warm it before the
/// user or slideshow advances. Returns `None` at the end of the album so
/// `standby` falls back to pre-warming the next feed item.
fn next_album_live_photo_index(album: &douyin::PhotoAlbum, cur_idx: usize) -> Option<usize> {
    let total = album.photos.len();
    if total <= 1 {
        return None;
    }
    let cur = cur_idx.min(total - 1);
    for offset in [1usize, 2] {
        let idx = cur + offset;
        if idx >= total {
            break;
        }
        if album.photos[idx].is_live() {
            return Some(idx);
        }
    }
    None
}

/// Ordered neighbor indices to prefetch around `cur_idx` in an album:
/// `+1`, `+2`, then `-1` (deduplicated, excluding `cur_idx`), so rapid forward
/// stepping and backward stepping both hit the texture cache without loading.
fn album_prefetch_indices(total: usize, cur_idx: usize) -> Vec<usize> {
    if total <= 1 {
        return Vec::new();
    }
    let cur = cur_idx.min(total - 1);
    let mut out = Vec::with_capacity(3);
    for offset in [1isize, 2, -1] {
        let idx = ((cur as isize + offset).rem_euclid(total as isize)) as usize;
        if idx != cur && !out.contains(&idx) {
            out.push(idx);
        }
    }
    out
}

struct AlbumPlayState {
    aweme_id: String,
    index: usize,
    paused: bool,
    last_advance: Instant,
    /// When the current slide became active, bounding how long static photo
    /// loading may hold back the slideshow timer.
    photo_shown_at: Instant,
    /// Non-zero while `self.player` is playing the current 实况 (Live Photo) clip.
    live_seq: u64,
    /// Canonical primary `photo.live_video_url` that `live_url` was synced from
    /// (stays stable when stream recovery switches `live_url` to a backup mirror).
    live_source_url: String,
    /// Actual URL currently loaded in `self.player` for the active Live Photo.
    live_url: String,
    live_loaded_at: Instant,
    live_failed: bool,
    live_eof_retries: u8,
    live_paused: bool,
    live_muted: bool,
    /// Non-empty while `self.album_audio` is playing the active album's background music.
    music_url: String,
}

impl AlbumPlayState {
    fn for_album(aweme_id: String) -> Self {
        let now = Instant::now();
        Self {
            aweme_id,
            index: 0,
            paused: false,
            last_advance: now,
            photo_shown_at: now,
            live_seq: 0,
            live_source_url: String::new(),
            live_url: String::new(),
            live_loaded_at: now,
            live_failed: false,
            live_eof_retries: 0,
            live_paused: false,
            live_muted: true,
            music_url: String::new(),
        }
    }
}

impl Default for AlbumPlayState {
    fn default() -> Self {
        Self::for_album(String::new())
    }
}

#[derive(Default)]
struct LoginModalState {
    open: bool,
    tab: LoginTab,
    cookie_input: String,
    remote_url: String,
    remote_url_focus_next: bool,
    submitting: bool,
    error: Option<String>,
    browser_status: Option<String>,
    browser_session: Option<browser_login::BrowserLoginSession>,
    browser_cancel_requested: bool,
    pending_after_login: Option<PendingLoginAction>,
}

#[derive(Default)]
struct JumpModalState {
    open: bool,
    focus_next: bool,
    input: String,
    submitting: bool,
    req_seq: u64,
    error: Option<String>,
    candidates_query: String,
    candidates: Vec<douyin::AuthorProfile>,
}

struct Toast {
    text: String,
    until: Instant,
}

struct SlideAnim {
    /// +1.0 = switching to next (slides up); -1.0 = switching to prev (slides down).
    dir: f32,
    started: Instant,
    outgoing_tex_id: Option<egui::TextureId>,
    outgoing_aspect: f32,
}

#[derive(Default)]
struct CommentsState {
    open: bool,
    open_anim: f32,
    aweme_id: String,
    items: Vec<douyin::CommentItem>,
    cursor: i64,
    has_more: bool,
    total: u64,
    loading: bool,
    error: Option<String>,
    item_heights: Vec<f32>,
    heights_width_px: i32,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum AuthorTab {
    #[default]
    Posts,
    Likes,
    Collects,
}

impl AuthorTab {
    fn label(self) -> &'static str {
        match self {
            Self::Posts => "作品",
            Self::Likes => "喜欢",
            Self::Collects => "收藏",
        }
    }
}

#[derive(Default)]
struct AuthorPageState {
    sec_uid: String,
    fallback_name: String,
    fallback_avatar: String,
    profile: Option<douyin::AuthorProfile>,
    profile_loading: bool,
    profile_error: Option<String>,
    active_tab: AuthorTab,
    posts: Vec<douyin::FeedItem>,
    seen_post_ids: HashSet<String>,
    max_cursor: i64,
    has_more: bool,
    posts_loading: bool,
    posts_error: Option<String>,
    index: usize,
    pending_advance: bool,
    likes: VideoListState,
    collects: VideoListState,
}

impl AuthorPageState {
    fn display_name(&self) -> &str {
        self.profile
            .as_ref()
            .map(|p| p.nickname.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.fallback_name.as_str())
    }

    fn display_avatar(&self) -> &str {
        self.profile
            .as_ref()
            .map(|p| p.avatar.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.fallback_avatar.as_str())
    }

    fn active_items(&self) -> &[douyin::FeedItem] {
        match self.active_tab {
            AuthorTab::Posts => &self.posts,
            AuthorTab::Likes => &self.likes.items,
            AuthorTab::Collects => &self.collects.items,
        }
    }

    fn active_index(&self) -> usize {
        match self.active_tab {
            AuthorTab::Posts => self.index,
            AuthorTab::Likes => self.likes.index,
            AuthorTab::Collects => self.collects.index,
        }
    }

    fn set_active_index(&mut self, idx: usize) {
        match self.active_tab {
            AuthorTab::Posts => self.index = idx,
            AuthorTab::Likes => self.likes.index = idx,
            AuthorTab::Collects => self.collects.index = idx,
        }
    }

    fn active_has_more(&self) -> bool {
        match self.active_tab {
            AuthorTab::Posts => self.has_more,
            AuthorTab::Likes => self.likes.has_more,
            AuthorTab::Collects => self.collects.has_more,
        }
    }

    fn active_loading(&self) -> bool {
        match self.active_tab {
            AuthorTab::Posts => self.posts_loading,
            AuthorTab::Likes => self.likes.loading,
            AuthorTab::Collects => self.collects.loading,
        }
    }

    fn set_active_pending_advance(&mut self, v: bool) {
        match self.active_tab {
            AuthorTab::Posts => self.pending_advance = v,
            AuthorTab::Likes => self.likes.pending_advance = v,
            AuthorTab::Collects => self.collects.pending_advance = v,
        }
    }
}

#[derive(Default)]
struct StreamRecoveryState {
    aweme_id: String,
    tried_urls: HashSet<String>,
    gateway_reloads: u8,
    refresh_count: u8,
    last_refresh_at: Option<Instant>,
    fetching_detail: bool,
    handled_seq: u64,
    resume_pos: f64,
    resume_paused: bool,
}

impl StreamRecoveryState {
    fn reset_for(&mut self, aweme_id: &str) {
        self.aweme_id = aweme_id.to_owned();
        self.tried_urls.clear();
        self.gateway_reloads = 0;
        self.refresh_count = 0;
        self.last_refresh_at = None;
        self.fetching_detail = false;
        self.handled_seq = 0;
        self.resume_pos = 0.0;
        self.resume_paused = false;
    }

    fn can_refresh_detail(&self) -> bool {
        !self.fetching_detail
            && self.refresh_count < 3
            && self
                .last_refresh_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
    }
}

#[derive(Default)]
struct WatchHistoryTracker {
    aweme_id: String,
    started_at: Option<Instant>,
    recorded: bool,
}

enum LocalDialogResult {
    Files(Vec<std::path::PathBuf>),
    Folder(Option<std::path::PathBuf>),
}

struct LocalPlayerState {
    items: Vec<local_media::LocalMediaItem>,
    index: usize,
    source_label: String,
    source_dir: Option<std::path::PathBuf>,
    sort_mode: local_media::LocalSortMode,
    return_mode: Option<ViewMode>,
    scroll_to_current: bool,
    load_error: Option<String>,
    dialog_open: bool,
    dialog_tx: Sender<LocalDialogResult>,
    dialog_rx: Receiver<LocalDialogResult>,
}

impl Default for LocalPlayerState {
    fn default() -> Self {
        let (dialog_tx, dialog_rx) = channel();
        Self {
            items: Vec::new(),
            index: 0,
            source_label: String::new(),
            source_dir: None,
            sort_mode: local_media::LocalSortMode::NameAsc,
            return_mode: None,
            scroll_to_current: false,
            load_error: None,
            dialog_open: false,
            dialog_tx,
            dialog_rx,
        }
    }
}

impl LocalPlayerState {
    fn current(&self) -> Option<&local_media::LocalMediaItem> {
        self.items.get(self.index)
    }
}

struct PlayerApp {
    egui_ctx: egui::Context,
    player: mpv_player::Player,
    standby: mpv_player::Player,
    album_audio: Option<mpv_player::Player>,
    images: image_cache::ImageCache,
    fetcher: Fetcher,
    responses: Receiver<FetchResponse>,

    mode: ViewMode,
    items: Vec<douyin::FeedItem>,
    index: usize,
    feed_offset: usize,
    author_page: AuthorPageState,
    liked_list: VideoListState,
    collected_list: VideoListState,
    following_list: VideoListState,
    history_tab: HistoryTab,
    cloud_history_list: VideoListState,
    watch_history: watch_history::WatchHistory,
    watch_history_writer: watch_history::WatchHistoryWriter,
    watch_tracker: WatchHistoryTracker,
    history_open_seq: u64,
    history_opening_id: Option<String>,
    history_confirm_clear: bool,
    album_play: AlbumPlayState,
    feed_paused_by_subview: bool,
    prewarm_policy: playback_idle::PrewarmPolicy,

    // Login / account state (Cookie mode)
    me: Option<douyin::AuthorProfile>,
    saved_accounts: Vec<douyin::SavedAccount>,
    switching_account: Option<String>,
    login_modal: LoginModalState,
    jump_modal: JumpModalState,
    account_menu_open: bool,
    direct_video: Option<douyin::FeedItem>,
    direct_return_mode: Option<ViewMode>,
    local_player: LocalPlayerState,
    feed_fetch_started: bool,
    pending_restore_tab: Option<danmaku::SavedTab>,

    current_load_seq: u64,
    eof_handled_seq: u64,
    stream_recovery: StreamRecoveryState,

    brand_icon: Option<egui::TextureHandle>,
    icons: ui_icons::IconSet,
    aspect: f32,
    slide: Option<SlideAnim>,

    // Playback state
    muted: bool,
    volume: f64,
    speed: f64,
    quality_pref: String,
    auto_next: bool,
    clear_mode: bool,
    listen_mode: bool,
    page_fullscreen: bool,
    fullscreen: bool,
    settings: danmaku::AppSettings,
    settings_writer: settings_store::SettingsWriter,
    danmaku_overlay: danmaku::DanmakuOverlay,

    // Interactive state
    dragging_progress: bool,
    drag_ratio: f32,
    speed_open: bool,
    quality_open: bool,
    diagnostics_open: bool,
    notice_modal_open: bool,
    volume_open: bool,
    danmaku_open: bool,
    scroll: f32,
    last_wheel_switch: Option<Instant>,
    last_frame: Instant,

    // Comments, AuthorWorks & Mix side drawer
    drawer_tab: DrawerTab,
    comments: CommentsState,
    author_drawer: AuthorDrawerState,
    mix_state: MixState,
    emojis: HashMap<String, String>,
    lightbox_url: Option<String>,
    downloads: download::DownloadManager,

    // Infinite feed
    seen_ids: HashSet<String>,
    pending_advance_on_fetch: bool,
    last_fetch_err_at: Option<Instant>,

    // Status / notifications
    last_error: Option<String>,
    toast: Option<Toast>,
    fetching: bool,
}

impl PlayerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::BLACK;
        visuals.window_fill = ui_icons::POPOVER_BG;
        visuals.selection.bg_fill = ui_icons::ACCENT.linear_multiply(0.35);
        cc.egui_ctx.set_visuals(visuals);
        install_chinese_font(&cc.egui_ctx);

        let (fetcher, responses) = spawn_fetcher(cc.egui_ctx.clone());
        let settings = settings_store::load_settings();
        let startup_local_paths = local_media::collect_startup_media_paths();
        let startup_local = if startup_local_paths.is_empty() {
            None
        } else {
            Some(local_media::build_playlist_from_paths(
                &startup_local_paths,
                local_media::LocalSortMode::NameAsc,
            ))
        };
        let launched_cli_local = matches!(startup_local, Some(Ok(_)));
        let saved_startup_tab = if launched_cli_local {
            danmaku::SavedTab::Local
        } else {
            settings.last_tab
        };
        let start_in_feed = !launched_cli_local && saved_startup_tab == danmaku::SavedTab::Feed;
        let pending_restore_tab = if !launched_cli_local
            && matches!(
                saved_startup_tab,
                danmaku::SavedTab::Following
                    | danmaku::SavedTab::Liked
                    | danmaku::SavedTab::Collected
            ) {
            Some(saved_startup_tab)
        } else {
            None
        };
        if start_in_feed {
            let _ = fetcher.send(FetchReq::Feed);
        }
        let _ = fetcher.send(FetchReq::Emojis);

        let watch_history = watch_history::load_history();
        let player = mpv_player::Player::spawn(cc.egui_ctx.clone(), cc.gl.clone());
        player.set_loop(!settings.auto_next);
        player.set_volume(settings.volume);
        player.set_muted(settings.muted);
        let standby = mpv_player::Player::spawn(cc.egui_ctx.clone(), cc.gl.clone());
        let images = image_cache::ImageCache::spawn(cc.egui_ctx.clone());
        let brand_icon = load_brand_texture(&cc.egui_ctx);
        let icons = ui_icons::IconSet::load(&cc.egui_ctx);

        let initial_mode = if launched_cli_local || saved_startup_tab == danmaku::SavedTab::Local {
            ViewMode::LocalPlayer
        } else if saved_startup_tab == danmaku::SavedTab::History {
            ViewMode::HistoryGrid
        } else {
            ViewMode::Feed
        };

        let mut app = Self {
            egui_ctx: cc.egui_ctx.clone(),
            player,
            standby,
            album_audio: None,
            images,
            fetcher,
            responses,
            mode: initial_mode,
            items: Vec::new(),
            index: 0,
            feed_offset: 0,
            author_page: AuthorPageState::default(),
            liked_list: VideoListState::default(),
            collected_list: VideoListState::default(),
            following_list: VideoListState::default(),
            history_tab: HistoryTab::Local,
            cloud_history_list: VideoListState::default(),
            watch_history,
            watch_history_writer: watch_history::WatchHistoryWriter::spawn(),
            watch_tracker: WatchHistoryTracker::default(),
            history_open_seq: 0,
            history_opening_id: None,
            history_confirm_clear: false,
            album_play: AlbumPlayState::default(),
            feed_paused_by_subview: false,
            prewarm_policy: playback_idle::PrewarmPolicy::default(),
            me: None,
            saved_accounts: Vec::new(),
            switching_account: None,
            login_modal: LoginModalState::default(),
            jump_modal: JumpModalState::default(),
            account_menu_open: false,
            direct_video: None,
            direct_return_mode: None,
            local_player: LocalPlayerState::default(),
            feed_fetch_started: start_in_feed,
            pending_restore_tab,
            current_load_seq: 0,
            eof_handled_seq: 0,
            stream_recovery: StreamRecoveryState::default(),
            brand_icon,
            icons,
            aspect: 16.0 / 9.0,
            slide: None,
            muted: settings.muted,
            volume: settings.volume,
            speed: 1.0,
            quality_pref: settings.quality_pref.clone(),
            auto_next: settings.auto_next,
            clear_mode: false,
            listen_mode: false,
            page_fullscreen: false,
            fullscreen: false,
            settings,
            settings_writer: settings_store::SettingsWriter::spawn(),
            danmaku_overlay: danmaku::DanmakuOverlay::default(),
            dragging_progress: false,
            drag_ratio: 0.0,
            speed_open: false,
            quality_open: false,
            diagnostics_open: false,
            notice_modal_open: false,
            volume_open: false,
            danmaku_open: false,
            scroll: 0.0,
            last_wheel_switch: None,
            last_frame: Instant::now(),
            drawer_tab: DrawerTab::Comments,
            comments: CommentsState::default(),
            author_drawer: AuthorDrawerState::default(),
            mix_state: MixState::default(),
            emojis: HashMap::new(),
            lightbox_url: None,
            downloads: download::DownloadManager::default(),
            seen_ids: HashSet::new(),
            pending_advance_on_fetch: false,
            last_fetch_err_at: None,
            last_error: None,
            toast: None,
            fetching: start_in_feed,
        };
        if let Some(res) = startup_local {
            match res {
                Ok(playlist) => {
                    app.apply_local_playlist(playlist, false);
                }
                Err(err) => {
                    app.show_toast(err);
                }
            }
        } else if saved_startup_tab == danmaku::SavedTab::Local {
            let sort = local_media::LocalSortMode::from_str_lossy(&app.settings.local_session.sort_mode);
            if let Some(playlist) = local_media::restore_saved_playlist(
                &app.settings.local_session.source_path,
                &app.settings.local_session.last_file_path,
                sort,
            ) {
                app.apply_local_playlist(playlist, false);
            }
        }
        app
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some(Toast {
            text: msg.into(),
            until: Instant::now() + Duration::from_secs(2),
        });
    }

    fn collection(&self, kind: CollectionKind) -> &VideoListState {
        match kind {
            CollectionKind::Liked => &self.liked_list,
            CollectionKind::Collected => &self.collected_list,
        }
    }

    fn collection_mut(&mut self, kind: CollectionKind) -> &mut VideoListState {
        match kind {
            CollectionKind::Liked => &mut self.liked_list,
            CollectionKind::Collected => &mut self.collected_list,
        }
    }

    fn current(&self) -> Option<&douyin::FeedItem> {
        match self.mode {
            ViewMode::Feed => self.items.get(self.index),
            ViewMode::Following => self.following_list.items.get(self.following_list.index),
            ViewMode::AuthorPlayer => self
                .author_page
                .active_items()
                .get(self.author_page.active_index()),
            ViewMode::AuthorDrawerPlayer => self.author_drawer.posts.get(self.author_drawer.index),
            ViewMode::CollectionPlayer(kind) => {
                let list = self.collection(kind);
                list.items.get(list.index)
            }
            ViewMode::HistoryPlayer => self
                .cloud_history_list
                .items
                .get(self.cloud_history_list.index),
            ViewMode::MixPlayer => self
                .mix_state
                .playing_item
                .as_ref()
                .or_else(|| self.mix_state.items.get(self.mix_state.index)),
            ViewMode::DirectPlayer => self.direct_video.as_ref(),
            ViewMode::LocalPlayer
            | ViewMode::AuthorGrid
            | ViewMode::CollectionGrid(_)
            | ViewMode::HistoryGrid => None,
        }
    }

    fn current_local(&self) -> Option<&local_media::LocalMediaItem> {
        if self.mode == ViewMode::LocalPlayer {
            self.local_player.current()
        } else {
            None
        }
    }

    fn has_active_media(&self) -> bool {
        self.current().is_some() || self.current_local().is_some()
    }

    fn is_live_photo_active(&self) -> bool {
        if self.mode.is_grid() || self.listen_mode {
            return false;
        }
        let Some(album) = self.current().and_then(|it| it.album.as_ref()) else {
            return false;
        };
        album
            .photos
            .get(self.album_play.index.min(album.photos.len().saturating_sub(1)))
            .is_some_and(douyin::AlbumPhoto::is_live)
    }

    fn ensure_album_audio(&mut self) -> &mut mpv_player::Player {
        let ctx = self.egui_ctx.clone();
        self.album_audio
            .get_or_insert_with(|| mpv_player::Player::spawn_audio_only(ctx))
    }

    fn stop_album_audio(&mut self) {
        self.album_play.music_url.clear();
        if let Some(audio) = self.album_audio.as_mut() {
            if !audio.current_url().is_empty() {
                audio.stop();
            }
        }
    }

    fn stop_prewarmed_album_audio(&mut self) {
        if self.album_play.music_url.is_empty() {
            if let Some(audio) = self.album_audio.as_mut() {
                if !audio.current_url().is_empty() {
                    audio.stop();
                }
            }
        }
    }

    fn is_active_playback_playing(&self) -> bool {
        if self.current().is_some_and(douyin::FeedItem::is_album) {
            !self.album_play.paused
        } else {
            !self.player.status().paused
        }
    }

    fn pause_active_playback(&mut self) {
        if self.current().is_some_and(douyin::FeedItem::is_album) {
            self.album_play.paused = true;
            if self.album_play.live_seq != 0 {
                self.album_play.live_paused = true;
            }
            self.album_play.last_advance = Instant::now();
            if !self.album_play.music_url.is_empty() {
                if let Some(audio) = self.album_audio.as_mut() {
                    audio.set_paused(true);
                }
            }
        }
        self.player.set_paused(true);
    }

    /// Keeps `self.player` synced to the active 实况 (Live Photo) clip while an
    /// album is showing a live photo, keeping `self.standby` dedicated to
    /// pre-warming the next upcoming item.
    fn sync_album_live_clip(&mut self) {
        let desired = if self.mode.is_grid() || self.listen_mode {
            None
        } else {
            self.current().and_then(|it| {
                let alb = it.album.as_ref()?;
                let ph = alb
                    .photos
                    .get(self.album_play.index.min(alb.photos.len().saturating_sub(1)))?;
                ph.is_live().then(|| {
                    (
                        it.id.clone(),
                        ph.live_video_url.clone(),
                        ph.live_candidate_urls()
                            .into_iter()
                            .map(str::to_owned)
                            .collect::<Vec<_>>(),
                        !alb.music_url.is_empty(),
                    )
                })
            })
        };

        if let Some((item_id, source_url, candidates, has_music)) = desired {
            let clip_muted = self.muted || has_music;
            let source_changed = self.album_play.live_source_url != source_url;
            let player_detached = !self.album_play.live_failed
                && (self.album_play.live_url.is_empty()
                    || self.player.current_url() != self.album_play.live_url);
            if source_changed || player_detached {
                let target_url = if self.stream_recovery.aweme_id == item_id {
                    candidates
                        .into_iter()
                        .find(|u| !self.stream_recovery.tried_urls.contains(u))
                        .unwrap_or_else(|| source_url.clone())
                } else {
                    source_url.clone()
                };
                let mut swapped_standby = false;
                // If `self.standby` already pre-warmed this exact Live Photo clip,
                // promote it into `self.player` so `self.standby` stays free for the next item.
                let seq = if self.standby.current_url() == target_url
                    && !self.standby.has_stream_error()
                {
                    std::mem::swap(&mut self.player, &mut self.standby);
                    self.standby.stop();
                    swapped_standby = true;
                    let s = self.player.activate(
                        clip_muted,
                        self.volume,
                        1.0,
                        true,
                        false,
                        None,
                    );
                    if self.album_play.paused {
                        self.player.set_paused(true);
                    }
                    s
                } else {
                    // Never attach dynaudnorm (`loudness_norm=true, meta=None`) to short
                    // Live Photo clips: its 15-frame Gaussian lookahead stalls start by ~2s.
                    self.player.load_at(
                        &item_id,
                        &target_url,
                        0.0,
                        self.album_play.paused,
                        clip_muted,
                        self.volume,
                        1.0,
                        true,
                        false,
                        None,
                    )
                };
                self.current_load_seq = seq;
                self.album_play.live_seq = seq;
                self.album_play.live_source_url = source_url;
                self.album_play.live_url = target_url;
                self.album_play.live_loaded_at = Instant::now();
                self.album_play.live_failed = false;
                self.album_play.live_eof_retries = 0;
                self.album_play.live_paused = self.album_play.paused;
                self.album_play.live_muted = clip_muted;
                if swapped_standby {
                    self.prewarm_next();
                }
            } else if !self.album_play.live_failed {
                if self.album_play.live_paused != self.album_play.paused {
                    self.player.set_paused(self.album_play.paused);
                    self.album_play.live_paused = self.album_play.paused;
                }
                if self.album_play.live_muted != clip_muted {
                    self.player.set_muted(clip_muted);
                    self.album_play.live_muted = clip_muted;
                }
            }
        } else if !self.album_play.live_url.is_empty() || !self.album_play.live_source_url.is_empty()
        {
            if !self.album_play.live_url.is_empty()
                && self.player.current_url() == self.album_play.live_url
            {
                self.player.stop();
                self.current_load_seq = 0;
            }
            self.album_play.live_seq = 0;
            self.album_play.live_source_url.clear();
            self.album_play.live_url.clear();
            self.album_play.live_failed = false;
            self.album_play.live_eof_retries = 0;
            self.album_play.live_paused = false;
            self.album_play.live_muted = true;
        }
    }

    fn toggle_playback(&mut self) {
        if let Some(item) = self.current().cloned() {
            if item.is_album() {
                self.album_play.paused = !self.album_play.paused;
                self.album_play.last_advance = Instant::now();
                if !self.album_play.music_url.is_empty() {
                    if let Some(audio) = self.album_audio.as_mut() {
                        audio.set_paused(self.album_play.paused);
                    }
                }
                self.sync_album_live_clip();
                return;
            }
        }
        self.player.toggle_pause();
    }

    fn album_photo_display_url<'a>(&self, photo: &'a douyin::AlbumPhoto) -> &'a str {
        if !photo.fallback_url.is_empty()
            && photo.fallback_url != photo.url
            && self.images.is_failed(&photo.url, 1280)
        {
            photo.fallback_url.as_str()
        } else {
            photo.url.as_str()
        }
    }

    fn prefetch_album_window(
        &mut self,
        album: &douyin::PhotoAlbum,
        cur_idx: usize,
        include_current: bool,
    ) {
        let total = album.photos.len();
        if total == 0 {
            return;
        }
        let cur = cur_idx.min(total - 1);
        if include_current {
            if let Some(photo) = album.photos.get(cur) {
                let url = self.album_photo_display_url(photo).to_owned();
                self.images
                    .prefetch_with_blur(&url, 1280, image_cache::FetchPriority::Immediate);
            }
        }
        for idx in album_prefetch_indices(total, cur) {
            if let Some(photo) = album.photos.get(idx) {
                let url = self.album_photo_display_url(photo).to_owned();
                self.images
                    .prefetch_with_blur(&url, 1280, image_cache::FetchPriority::Prefetch);
            }
        }
    }

    fn select_album_photo(&mut self, next: usize) {
        let now = Instant::now();
        self.album_play.index = next;
        self.album_play.last_advance = now;
        self.album_play.photo_shown_at = now;
        if let Some(alb) = self.current().and_then(|it| it.album.clone()) {
            self.prefetch_album_window(&alb, next, true);
        }
        self.sync_album_live_clip();
        self.prewarm_next();
    }

    fn step_album_photo(&mut self, delta: isize) {
        let Some(len) = self
            .current()
            .and_then(|it| it.album.as_ref())
            .map(|a| a.photos.len())
            .filter(|&n| n > 1)
        else {
            return;
        };
        let cur = self.album_play.index.min(len - 1);
        let next = if delta >= 0 {
            (cur + delta as usize) % len
        } else {
            let back = (-delta) as usize % len;
            (cur + len - back) % len
        };
        self.select_album_photo(next);
    }

    fn load_video_item(&mut self, item: &douyin::FeedItem, slide_dir: f32) {
        self.eof_handled_seq = 0;
        if self.stream_recovery.aweme_id != item.id {
            self.stream_recovery = StreamRecoveryState::default();
        }
        self.watch_tracker = WatchHistoryTracker {
            aweme_id: item.id.clone(),
            started_at: Some(Instant::now()),
            recorded: false,
        };
        let prev_music_url = std::mem::take(&mut self.album_play.music_url);
        self.album_play = AlbumPlayState::for_album(item.id.clone());

        if let Some(album) = &item.album {
            self.slide = None;
            self.player.release_snapshot();
            self.standby.release_snapshot();
            if let Some(first) = album.photos.first() {
                if first.width > 0 && first.height > 0 {
                    self.aspect = first.width as f32 / first.height as f32;
                }
            }
            self.prefetch_album_window(album, 0, true);
            if !album.music_url.is_empty() {
                let hit_prewarmed_audio = prev_music_url.is_empty()
                    && self.album_audio.as_ref().is_some_and(|a| {
                        a.current_url() == album.music_url && !a.has_stream_error()
                    });
                let loudness_enabled = item.loudness.is_some();
                let muted = self.muted;
                let volume = self.volume;
                let loudness = item.loudness;
                let audio = self.ensure_album_audio();
                if hit_prewarmed_audio {
                    audio.activate(muted, volume, 1.0, true, loudness_enabled, loudness);
                } else {
                    audio.load_playing(
                        &item.id,
                        &album.music_url,
                        muted,
                        volume,
                        1.0,
                        true,
                        loudness_enabled,
                        loudness,
                    );
                }
                self.album_play.music_url = album.music_url.clone();
            } else if let Some(audio) = self.album_audio.as_mut() {
                if !audio.current_url().is_empty() {
                    audio.stop();
                }
            }
            self.prewarm_policy.on_playback_started(self.mode.is_grid());
            if self.is_live_photo_active() {
                self.sync_album_live_clip();
            } else if !self.player.current_url().is_empty() {
                self.player.stop();
                self.current_load_seq = 0;
            }
            self.danmaku_overlay.reset_for_video(&item.id, 0);
            self.sync_drawer_on_item_change(item);
            self.prewarm_next();
            self.dragging_progress = false;
            self.scroll = 0.0;
            return;
        }

        if !prev_music_url.is_empty() {
            if let Some(audio) = self.album_audio.as_mut() {
                if !audio.current_url().is_empty() {
                    audio.stop();
                }
            }
        }

        let (target_url, _) = item.resolve_url(&self.quality_pref);
        let hit_standby =
            self.standby.current_url() == target_url && !self.standby.has_stream_error();

        if slide_dir.abs() > 0.01 {
            let had_frame = self.player.ready_aspect(self.current_load_seq).is_some();
            let outgoing_tex_id = if had_frame {
                if hit_standby {
                    // After swap, the outgoing frame stays frozen in `self.standby`'s GPU FBO
                    // for the duration of the slide animation.
                    self.player.texture_id()
                } else {
                    // Cache-miss reload: GPU-blit the outgoing frame to `snap_fbo` before rendering.
                    self.player.request_snapshot();
                    self.player.snapshot_texture_id()
                }
            } else {
                self.slide.as_ref().and_then(|s| s.outgoing_tex_id)
            };
            self.slide = Some(SlideAnim {
                dir: slide_dir,
                started: Instant::now(),
                outgoing_tex_id,
                outgoing_aspect: self.aspect,
            });
        } else {
            self.slide = None;
            self.player.release_snapshot();
            self.standby.release_snapshot();
        }

        if hit_standby {
            std::mem::swap(&mut self.player, &mut self.standby);
            self.current_load_seq = self.player.activate(
                self.muted,
                self.volume,
                self.speed,
                !self.auto_next,
                true,
                item.loudness,
            );
        } else {
            self.current_load_seq = self.player.load_playing(
                &item.id,
                target_url,
                self.muted,
                self.volume,
                self.speed,
                !self.auto_next,
                true,
                item.loudness,
            );
        }
        self.danmaku_overlay.reset_for_video(&item.id, item.duration_ms);
        self.sync_drawer_on_item_change(item);
        self.prewarm_policy.on_playback_started(self.mode.is_grid());
        self.prewarm_next();
        self.dragging_progress = false;
        self.scroll = 0.0;
    }

    fn apply_refreshed_video_urls(&mut self, fresh: &douyin::FeedItem) {
        if fresh.id.is_empty() || (fresh.play_url.is_empty() && fresh.album.is_none()) {
            return;
        }
        let patch = |slot: &mut douyin::FeedItem| {
            if slot.id == fresh.id {
                if !fresh.play_url.is_empty() {
                    slot.play_url = fresh.play_url.clone();
                    slot.backup_urls = fresh.backup_urls.clone();
                }
                if !fresh.qualities.is_empty() {
                    slot.qualities = fresh.qualities.clone();
                }
                if let Some(alb) = &fresh.album {
                    slot.album = Some(alb.clone());
                }
                if !fresh.cover.is_empty() {
                    slot.cover = fresh.cover.clone();
                }
            }
        };
        for it in &mut self.items {
            patch(it);
        }
        for it in &mut self.following_list.items {
            patch(it);
        }
        for it in &mut self.author_page.posts {
            patch(it);
        }
        for it in &mut self.author_page.likes.items {
            patch(it);
        }
        for it in &mut self.author_page.collects.items {
            patch(it);
        }
        for it in &mut self.author_drawer.posts {
            patch(it);
        }
        for it in &mut self.liked_list.items {
            patch(it);
        }
        for it in &mut self.collected_list.items {
            patch(it);
        }
        for it in &mut self.cloud_history_list.items {
            patch(it);
        }
        for it in &mut self.mix_state.items {
            patch(it);
        }
        if let Some(it) = self.mix_state.playing_item.as_mut() {
            patch(it);
        }
        if let Some(it) = self.direct_video.as_mut() {
            patch(it);
        }
    }

    fn handle_stream_error(&mut self, status: mpv_player::Status) {
        self.stream_recovery.handled_seq = self.current_load_seq;
        if self.mode == ViewMode::LocalPlayer {
            let msg = if let Some(item) = self.local_player.current() {
                if !item.path.exists() {
                    format!("文件不存在或已被移动：{}", item.file_name)
                } else {
                    format!("无法打开或解码本地文件：{}", item.file_name)
                }
            } else {
                "无法打开或解码该本地文件".to_owned()
            };
            self.local_player.load_error = Some(msg.clone());
            self.show_toast(msg);
            return;
        }
        let Some(cur) = self.current().cloned() else {
            return;
        };
        if cur.id.is_empty() || cur.is_album() {
            return;
        }
        if self.stream_recovery.aweme_id != cur.id {
            self.stream_recovery.reset_for(&cur.id);
            self.stream_recovery.handled_seq = self.current_load_seq;
        }
        let failed_url = self.player.current_url().to_owned();
        let resume_pos = if status.pos > 0.3 {
            status.pos
        } else {
            self.stream_recovery.resume_pos
        };
        self.stream_recovery.resume_pos = resume_pos;
        self.stream_recovery.resume_paused = status.paused;

        // 0) Fast path for `/aweme/v1/play`: re-opening the gateway mints a fresh 302-redirected
        // signed `weba.douyinvod.com` CDN URL so mid-stream 404/partial-file resumes immediately.
        if failed_url.contains("aweme/v1/play")
            && resume_pos > 0.3
            && self.stream_recovery.gateway_reloads < 2
        {
            self.stream_recovery.gateway_reloads += 1;
            self.slide = None;
            self.current_load_seq = self.player.load_at(
                &cur.id,
                &failed_url,
                resume_pos,
                status.paused,
                self.muted,
                self.volume,
                self.speed,
                !self.auto_next,
                true,
                cur.loudness,
            );
            self.show_toast("视频流中断，正在自动断点续播…");
            return;
        }

        if !failed_url.is_empty() {
            self.stream_recovery.tried_urls.insert(failed_url);
        }

        // 1) Try any untried backup CDN mirror at the same timestamp.
        let candidates = cur.resolve_candidate_urls(&self.quality_pref);
        if let Some(next_url) = candidates
            .into_iter()
            .find(|u| !self.stream_recovery.tried_urls.contains(u))
        {
            self.stream_recovery.tried_urls.insert(next_url.clone());
            self.slide = None;
            self.current_load_seq = self.player.load_at(
                &cur.id,
                &next_url,
                resume_pos,
                status.paused,
                self.muted,
                self.volume,
                self.speed,
                !self.auto_next,
                true,
                cur.loudness,
            );
            self.show_toast("视频流中断，正在切换备用节点续播…");
            return;
        }

        // 2) Refresh fresh signed CDN URLs via read-only aweme/detail and resume at `resume_pos`.
        if self.stream_recovery.can_refresh_detail() {
            self.stream_recovery.fetching_detail = true;
            self.stream_recovery.refresh_count = self.stream_recovery.refresh_count.saturating_add(1);
            self.stream_recovery.last_refresh_at = Some(Instant::now());
            let _ = self.fetcher.send(FetchReq::RefreshVideoUrl {
                aweme_id: cur.id,
            });
            self.show_toast("视频链接已失效，正在自动刷新续播…");
        }
    }

    fn handle_live_photo_stream_error(&mut self) {
        self.stream_recovery.handled_seq = self.album_play.live_seq;
        let Some(cur) = self.current().cloned() else {
            return;
        };
        let Some(alb) = cur.album.as_ref() else {
            return;
        };
        if cur.id.is_empty() || alb.photos.is_empty() {
            return;
        }
        let cur_idx = self.album_play.index.min(alb.photos.len() - 1);
        let Some(photo) = alb.photos.get(cur_idx) else {
            return;
        };
        if !photo.is_live() {
            return;
        }
        if self.stream_recovery.aweme_id != cur.id {
            self.stream_recovery.reset_for(&cur.id);
            self.stream_recovery.handled_seq = self.album_play.live_seq;
        }
        let failed_url = if !self.player.current_url().is_empty() {
            self.player.current_url().to_owned()
        } else {
            self.album_play.live_url.clone()
        };
        let clip_muted = self.muted || !alb.music_url.is_empty();

        // 0) Re-opening `/aweme/v1/play` mints a fresh 302-redirected signed CDN URL.
        if failed_url.contains("aweme/v1/play") && self.stream_recovery.gateway_reloads < 2 {
            self.stream_recovery.gateway_reloads += 1;
            let seq = self.player.load_at(
                &cur.id,
                &failed_url,
                0.0,
                self.album_play.paused,
                clip_muted,
                self.volume,
                1.0,
                true,
                false,
                None,
            );
            self.current_load_seq = seq;
            self.album_play.live_seq = seq;
            self.album_play.live_source_url = photo.live_video_url.clone();
            self.album_play.live_url = failed_url;
            self.album_play.live_loaded_at = Instant::now();
            self.album_play.live_failed = false;
            self.album_play.live_eof_retries = 0;
            self.album_play.live_paused = self.album_play.paused;
            self.album_play.live_muted = clip_muted;
            return;
        }

        if !failed_url.is_empty() {
            self.stream_recovery.tried_urls.insert(failed_url);
        }

        // 1) Try any untried backup mirror or `/aweme/v1/play` gateway for this Live Photo.
        if let Some(next_url) = photo
            .live_candidate_urls()
            .into_iter()
            .find(|u| !self.stream_recovery.tried_urls.contains(*u))
            .map(str::to_owned)
        {
            let seq = self.player.load_at(
                &cur.id,
                &next_url,
                0.0,
                self.album_play.paused,
                clip_muted,
                self.volume,
                1.0,
                true,
                false,
                None,
            );
            self.current_load_seq = seq;
            self.album_play.live_seq = seq;
            self.album_play.live_source_url = photo.live_video_url.clone();
            self.album_play.live_url = next_url;
            self.album_play.live_loaded_at = Instant::now();
            self.album_play.live_failed = false;
            self.album_play.live_eof_retries = 0;
            self.album_play.live_paused = self.album_play.paused;
            self.album_play.live_muted = clip_muted;
            return;
        }

        // 2) Refresh fresh signed CDN URLs for the whole album via read-only aweme/detail.
        if self.stream_recovery.can_refresh_detail() {
            self.stream_recovery.fetching_detail = true;
            self.stream_recovery.refresh_count = self.stream_recovery.refresh_count.saturating_add(1);
            self.stream_recovery.last_refresh_at = Some(Instant::now());
            let _ = self.fetcher.send(FetchReq::RefreshVideoUrl {
                aweme_id: cur.id,
            });
            return;
        }

        // 3) Recovery exhausted: fall back cleanly to the static photo without freezing slideshow.
        if !self.stream_recovery.fetching_detail {
            self.album_play.live_failed = true;
            if !self.album_play.live_url.is_empty()
                && self.player.current_url() == self.album_play.live_url
            {
                self.player.stop();
                self.current_load_seq = 0;
            }
            self.album_play.live_seq = 0;
        }
    }

    fn handle_album_audio_stream_error(&mut self) {
        let Some(cur) = self.current().cloned() else {
            return;
        };
        if cur.id.is_empty() || !cur.is_album() {
            return;
        }
        if self.stream_recovery.aweme_id != cur.id {
            self.stream_recovery.reset_for(&cur.id);
        }
        if self.stream_recovery.can_refresh_detail() {
            self.stream_recovery.fetching_detail = true;
            self.stream_recovery.refresh_count = self.stream_recovery.refresh_count.saturating_add(1);
            self.stream_recovery.last_refresh_at = Some(Instant::now());
            let _ = self.fetcher.send(FetchReq::RefreshVideoUrl {
                aweme_id: cur.id,
            });
        }
    }

    fn play_feed_index(&mut self, index: usize, slide_dir: f32) {
        if self.items.is_empty() {
            return;
        }
        let target = index.min(self.items.len() - 1);
        let dir = if target != self.index { slide_dir } else { 0.0 };
        self.index = target;
        if let Some(item) = self.items.get(self.index).cloned() {
            self.load_video_item(&item, dir);
        }
    }

    fn trim_feed_history(&mut self) {
        self.feed_offset += feed_history::trim(
            &mut self.items,
            &mut self.index,
            &mut self.seen_ids,
            |item| item.id.as_str(),
        );
    }

    fn play_author_index(&mut self, index: usize, slide_dir: f32) {
        let len = self.author_page.active_items().len();
        if len == 0 {
            return;
        }
        let target = index.min(len - 1);
        let dir = if self.mode == ViewMode::AuthorPlayer
            && target != self.author_page.active_index()
        {
            slide_dir
        } else {
            0.0
        };
        self.mode = ViewMode::AuthorPlayer;
        self.author_page.set_active_index(target);
        if let Some(item) = self.author_page.active_items().get(target).cloned() {
            self.load_video_item(&item, dir);
        }
        if slide_dir.abs() > 0.01
            && self.comments.open
            && self.drawer_tab == DrawerTab::AuthorWorks
            && self.author_page.active_tab == AuthorTab::Posts
            && self.author_drawer.sec_uid == self.author_page.sec_uid
        {
            self.author_drawer.scroll_to_current = true;
        }
        // Keep the active author tab's next page prefetched when nearing the end.
        if self.author_page.active_has_more()
            && !self.author_page.active_loading()
            && self.author_page.active_items().len() < self.author_page.active_index() + 4
        {
            self.request_more_author_active_tab();
        }
    }

    fn sync_drawer_on_item_change(&mut self, item: &douyin::FeedItem) {
        if self.author_drawer.locate_target_id.as_deref() != Some(item.id.as_str()) {
            self.author_drawer.clear_locate();
        }
        if !self.comments.open {
            return;
        }
        match self.drawer_tab {
            DrawerTab::Comments => {
                self.load_comments_for(item, true);
            }
            DrawerTab::Mix => {
                if self.mode != ViewMode::MixPlayer {
                    if let Some(m) = &item.mix {
                        self.sync_mix_drawer_to_item(&item.id, m.clone());
                    } else {
                        self.drawer_tab = DrawerTab::Comments;
                        self.load_comments_for(item, true);
                    }
                }
            }
            DrawerTab::AuthorWorks => {
                if self.mode != ViewMode::AuthorDrawerPlayer {
                    if !item.author_sec_uid.is_empty() {
                        let same_author = self.author_drawer.sec_uid == item.author_sec_uid;
                        self.load_author_drawer(
                            item.author_sec_uid.clone(),
                            item.author.clone(),
                            item.avatar.clone(),
                            !same_author,
                        );
                    } else {
                        self.drawer_tab = DrawerTab::Comments;
                        self.load_comments_for(item, true);
                    }
                }
            }
        }
    }

    fn toggle_author_drawer(
        &mut self,
        sec_uid: String,
        name: String,
        avatar: String,
        allow_drawer: bool,
    ) {
        if sec_uid.is_empty() {
            self.show_toast("该视频未提供 UP 主主页信息");
            return;
        }
        if !allow_drawer {
            self.open_author_page(sec_uid, name, avatar);
            return;
        }
        if self.comments.open
            && self.drawer_tab == DrawerTab::AuthorWorks
            && self.author_drawer.sec_uid == sec_uid
        {
            self.comments.open = false;
            return;
        }
        self.drawer_tab = DrawerTab::AuthorWorks;
        self.comments.open = true;
        self.load_author_drawer(sec_uid, name, avatar, true);
    }

    fn load_author_drawer(
        &mut self,
        sec_uid: String,
        name: String,
        avatar: String,
        scroll_to_current: bool,
    ) {
        if sec_uid.is_empty() {
            return;
        }
        if self.author_drawer.sec_uid == sec_uid {
            if !name.is_empty() {
                self.author_drawer.fallback_name = name;
            }
            if !avatar.is_empty() {
                self.author_drawer.fallback_avatar = avatar;
            }
            if scroll_to_current {
                self.author_drawer.scroll_to_current = true;
            }
            if self.author_drawer.profile.is_none() && !self.author_drawer.profile_loading {
                self.author_drawer.profile_loading = true;
                self.author_drawer.profile_error = None;
                let _ = self.fetcher.send(FetchReq::AuthorProfile {
                    sec_uid: sec_uid.clone(),
                });
            }
            if self.author_drawer.posts.is_empty() && !self.author_drawer.posts_loading {
                self.author_drawer.posts_loading = true;
                self.author_drawer.posts_error = None;
                let _ = self.fetcher.send(FetchReq::AuthorPosts {
                    sec_uid,
                    max_cursor: self.author_drawer.max_cursor,
                });
            }
            return;
        }

        let keep_return = if self.mode == ViewMode::AuthorDrawerPlayer {
            self.author_drawer.return_mode
        } else {
            None
        };

        if self.author_page.sec_uid == sec_uid {
            let need_profile = self.author_page.profile.is_none();
            let need_posts = self.author_page.posts.is_empty();
            self.author_drawer = AuthorDrawerState {
                sec_uid: sec_uid.clone(),
                fallback_name: if !name.is_empty() {
                    name
                } else {
                    self.author_page.fallback_name.clone()
                },
                fallback_avatar: if !avatar.is_empty() {
                    avatar
                } else {
                    self.author_page.fallback_avatar.clone()
                },
                profile: self.author_page.profile.clone(),
                profile_loading: need_profile,
                profile_error: None,
                posts: self.author_page.posts.clone(),
                seen_post_ids: self.author_page.seen_post_ids.clone(),
                max_cursor: self.author_page.max_cursor,
                has_more: self.author_page.has_more,
                posts_loading: need_posts,
                posts_error: None,
                index: 0,
                pending_advance: false,
                return_mode: keep_return,
                scroll_to_current,
                locate_target_id: None,
                locate_pages_left: 0,
            };
            if need_profile {
                let _ = self.fetcher.send(FetchReq::AuthorProfile {
                    sec_uid: sec_uid.clone(),
                });
            }
            if need_posts {
                let _ = self.fetcher.send(FetchReq::AuthorPosts {
                    sec_uid,
                    max_cursor: 0,
                });
            }
            return;
        }

        self.author_drawer = AuthorDrawerState {
            sec_uid: sec_uid.clone(),
            fallback_name: name,
            fallback_avatar: avatar,
            profile: None,
            profile_loading: true,
            profile_error: None,
            posts: Vec::new(),
            seen_post_ids: HashSet::new(),
            max_cursor: 0,
            has_more: false,
            posts_loading: true,
            posts_error: None,
            index: 0,
            pending_advance: false,
            return_mode: keep_return,
            scroll_to_current,
            locate_target_id: None,
            locate_pages_left: 0,
        };
        let _ = self.fetcher.send(FetchReq::AuthorProfile {
            sec_uid: sec_uid.clone(),
        });
        let _ = self.fetcher.send(FetchReq::AuthorPosts {
            sec_uid,
            max_cursor: 0,
        });
    }

    fn request_more_author_drawer_posts(&mut self) {
        if self.author_drawer.posts_loading || self.author_drawer.sec_uid.is_empty() {
            return;
        }
        self.author_drawer.posts_loading = true;
        self.author_drawer.posts_error = None;
        let _ = self.fetcher.send(FetchReq::AuthorPosts {
            sec_uid: self.author_drawer.sec_uid.clone(),
            max_cursor: self.author_drawer.max_cursor,
        });
    }

    fn locate_current_author_work(&mut self) {
        if self.author_drawer.locate_target_id.is_some() {
            self.author_drawer.clear_locate();
            self.author_drawer.scroll_to_current = false;
            self.show_toast("已取消定位");
            return;
        }
        let Some(cur) = self.current().cloned() else {
            return;
        };
        if cur.id.is_empty() {
            return;
        }
        if self.author_drawer.position_of_id(&cur.id).is_some() {
            self.author_drawer.scroll_to_current = true;
            return;
        }
        if self.author_drawer.has_more
            || (self.author_drawer.posts.is_empty() && self.author_drawer.posts_loading)
        {
            self.author_drawer.locate_target_id = Some(cur.id);
            self.author_drawer.locate_pages_left = AUTHOR_LOCATE_MAX_PAGES;
            self.author_drawer.scroll_to_current = true;
            if !self.author_drawer.posts_loading {
                self.request_more_author_drawer_posts();
            }
            self.show_toast("正在翻页定位当前视频…");
        } else {
            let works_total = self
                .author_drawer
                .profile
                .as_ref()
                .map(|p| p.works)
                .unwrap_or(0);
            if self.me.is_none() && works_total > self.author_drawer.posts.len() as u64 {
                self.show_toast("当前视频较早，游客仅加载近期作品，登录后可继续翻页定位");
            } else {
                self.show_toast("未在 TA 的公开作品中找到当前视频");
            }
        }
    }

    fn handle_author_drawer_locate_after_page(&mut self, added: usize) {
        match self.author_drawer.advance_locate(added, self.me.is_some()) {
            AuthorLocateStep::Idle => {}
            AuthorLocateStep::Found => {
                self.show_toast("已定位到当前视频");
            }
            AuthorLocateStep::FetchNext => {
                self.request_more_author_drawer_posts();
            }
            AuthorLocateStep::NotFoundGuest => {
                self.show_toast("游客仅展示近期作品，登录后可继续翻页定位");
            }
            AuthorLocateStep::NotFoundCapped => {
                self.show_toast("已自动翻找多页仍未找到，可继续下拉加载后再点定位");
            }
            AuthorLocateStep::NotFoundEnd => {
                self.show_toast("未在 TA 的公开作品中找到当前视频");
            }
        }
    }

    fn play_author_drawer_index(&mut self, index: usize, slide_dir: f32) {
        self.author_drawer.clear_locate();
        if self.author_drawer.posts.is_empty() {
            return;
        }
        let target = index.min(self.author_drawer.posts.len() - 1);

        // If already playing this author's Posts from the full AuthorGrid, keep that queue in sync.
        if self.mode == ViewMode::AuthorPlayer
            && self.author_page.active_tab == AuthorTab::Posts
            && self.author_page.sec_uid == self.author_drawer.sec_uid
        {
            let target_id = self.author_drawer.posts[target].id.clone();
            if let Some(pos) = self.author_page.posts.iter().position(|it| it.id == target_id) {
                if pos == self.author_page.index && slide_dir.abs() <= 0.01 {
                    return;
                }
                self.play_author_index(pos, slide_dir);
                return;
            }
        }

        let current_id = self.current().map(|it| it.id.clone()).unwrap_or_default();
        let target_item = self.author_drawer.posts[target].clone();
        let same_item = !current_id.is_empty() && current_id == target_item.id;
        let dir = if self.mode == ViewMode::AuthorDrawerPlayer && target != self.author_drawer.index
        {
            slide_dir
        } else {
            0.0
        };
        if self.mode != ViewMode::AuthorDrawerPlayer {
            self.author_drawer.return_mode = Some(self.mode);
        }
        self.mode = ViewMode::AuthorDrawerPlayer;
        self.author_drawer.index = target;
        if !(same_item && slide_dir.abs() <= 0.01) {
            self.load_video_item(&target_item, dir);
        } else {
            self.prewarm_next();
        }
        if slide_dir.abs() > 0.01
            && self.comments.open
            && self.drawer_tab == DrawerTab::AuthorWorks
        {
            self.author_drawer.scroll_to_current = true;
        }
        if self.author_drawer.has_more
            && !self.author_drawer.posts_loading
            && self.author_drawer.posts.len() < self.author_drawer.index + 4
        {
            self.request_more_author_drawer_posts();
        }
    }

    fn return_from_author_drawer(&mut self) {
        let prev = self.author_drawer.return_mode.take().unwrap_or(ViewMode::Feed);
        match prev {
            ViewMode::Following => {
                if !self.following_list.items.is_empty() {
                    let idx = self.following_list.index;
                    self.play_following_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::AuthorPlayer => {
                let idx = self.author_page.active_index();
                self.play_author_index(idx, 0.0);
            }
            ViewMode::CollectionPlayer(kind) => {
                let idx = self.collection(kind).index;
                self.play_collection_index(kind, idx, 0.0);
            }
            ViewMode::HistoryPlayer => {
                let idx = self.cloud_history_list.index;
                self.play_cloud_history_index(idx, 0.0);
            }
            ViewMode::MixPlayer => {
                if let Some(playing) = self.mix_state.playing_item.clone() {
                    if let Some(pos) = self.mix_state.position_of_id(&playing.id) {
                        self.play_mix_index(pos, 0.0);
                    } else {
                        self.mode = ViewMode::MixPlayer;
                        self.load_video_item(&playing, 0.0);
                    }
                } else if !self.mix_state.items.is_empty() {
                    let idx = self.mix_state.index;
                    self.play_mix_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::DirectPlayer => {
                if let Some(item) = self.direct_video.clone() {
                    self.mode = ViewMode::DirectPlayer;
                    self.load_video_item(&item, 0.0);
                    self.standby.stop();
                    self.stop_prewarmed_album_audio();
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::AuthorGrid => self.return_to_author_grid(),
            ViewMode::CollectionGrid(kind) => self.return_to_collection_grid(kind),
            ViewMode::HistoryGrid => self.return_to_history_grid(),
            ViewMode::LocalPlayer => self.open_local_mode(),
            _ => self.return_to_feed(),
        }
    }

    fn play_collection_index(&mut self, kind: CollectionKind, index: usize, slide_dir: f32) {
        let len = self.collection(kind).items.len();
        if len == 0 {
            return;
        }
        let target = index.min(len - 1);
        let dir = if self.mode == ViewMode::CollectionPlayer(kind)
            && target != self.collection(kind).index
        {
            slide_dir
        } else {
            0.0
        };
        self.mode = ViewMode::CollectionPlayer(kind);
        self.collection_mut(kind).index = target;
        if let Some(item) = self.collection(kind).items.get(target).cloned() {
            self.load_video_item(&item, dir);
        }
        let list = self.collection(kind);
        if list.has_more && !list.loading && list.items.len() < list.index + 4 {
            self.request_more_collection(kind, false);
        }
    }

    fn play_mix_index(&mut self, index: usize, slide_dir: f32) {
        if self.mix_state.items.is_empty() {
            return;
        }
        let target = index.min(self.mix_state.items.len() - 1);
        let dir = if self.mode == ViewMode::MixPlayer && target != self.mix_state.index {
            slide_dir
        } else {
            0.0
        };
        if self.mode != ViewMode::MixPlayer {
            self.mix_state.return_mode = Some(self.mode);
        }
        self.mode = ViewMode::MixPlayer;
        self.mix_state.index = target;
        if let Some(item) = self.mix_state.items.get(target).cloned() {
            self.mix_state.playing_item = Some(item.clone());
            self.load_video_item(&item, dir);
        }
        if slide_dir.abs() > 0.01 && self.comments.open && self.drawer_tab == DrawerTab::Mix {
            self.mix_state.scroll_to_current = true;
        }
        if self.mix_state.has_more
            && !self.mix_state.is_busy()
            && self.mix_state.items.len() < self.mix_state.index + 4
        {
            self.request_more_mix();
        } else if slide_dir < -0.01
            && self.mix_state.start_cursor > 0
            && !self.mix_state.is_busy()
            && self.mix_state.index < 2
        {
            self.request_earlier_mix();
        }
    }

    fn open_mix(&mut self, mix: douyin::MixInfo) {
        self.drawer_tab = DrawerTab::Mix;
        self.comments.open = true;
        self.ensure_mix_for_current(mix);
    }

    fn sync_mix_drawer_to_item(&mut self, aweme_id: &str, mix: douyin::MixInfo) {
        let ep = mix.episode;
        if self.mix_state.mix_id != mix.id || self.mix_state.items.is_empty() {
            let start = mix_initial_cursor(ep);
            self.load_mix_from(mix, start, Some((aweme_id.to_owned(), ep)));
        } else if self.mix_state.position_of_id(aweme_id).is_some() {
            self.mix_state.scroll_to_current = true;
        } else if !self.mix_state.is_busy() {
            let start = mix_initial_cursor(ep);
            self.load_mix_from(mix, start, Some((aweme_id.to_owned(), ep)));
        }
    }

    fn ensure_mix_for_current(&mut self, mix: douyin::MixInfo) {
        let cur_id = self.current().map(|it| it.id.clone()).unwrap_or_default();
        self.sync_mix_drawer_to_item(&cur_id, mix);
    }

    fn locate_current_mix(&mut self) {
        let Some(cur) = self.current().cloned() else {
            return;
        };
        if self.mix_state.position_of_id(&cur.id).is_some() {
            self.mix_state.scroll_to_current = true;
            return;
        }
        let Some(mix) = cur.mix.clone() else {
            return;
        };
        if !self.mix_state.mix_id.is_empty() && mix.id != self.mix_state.mix_id {
            return;
        }
        let ep = mix.episode;
        let start = mix_initial_cursor(ep);
        self.load_mix_from(mix, start, Some((cur.id, ep)));
    }

    fn load_mix_from_beginning(&mut self) {
        if self.mix_state.mix_id.is_empty() {
            return;
        }
        let mix = douyin::MixInfo {
            id: self.mix_state.mix_id.clone(),
            name: self.mix_state.name.clone(),
            episode: 1,
            updated: self.mix_state.updated,
        };
        self.load_mix_from(mix, 0, None);
    }

    fn load_mix_from(
        &mut self,
        mix: douyin::MixInfo,
        start_cursor: i64,
        locate_target: Option<(String, u32)>,
    ) {
        let start = start_cursor.max(0);
        let same_mix = self.mix_state.mix_id == mix.id;
        self.mix_state.mix_id = mix.id;
        if !mix.name.is_empty() || !same_mix {
            self.mix_state.name = mix.name;
        }
        if mix.updated > 0 || !same_mix {
            self.mix_state.updated = mix.updated;
        }
        self.mix_state.items.clear();
        self.mix_state.items.shrink_to_fit();
        self.mix_state.seen_ids.clear();
        self.mix_state.seen_ids.shrink_to_fit();
        self.mix_state.start_cursor = start;
        self.mix_state.cursor = start;
        self.mix_state.has_more = false;
        self.mix_state.loading = false;
        self.mix_state.loading_earlier = false;
        self.mix_state.error = None;
        self.mix_state.index = 0;
        self.mix_state.pending_advance = false;
        self.mix_state.pending_prev = false;
        if let Some((target_id, target_ep)) = locate_target.filter(|(id, _)| !id.is_empty()) {
            self.mix_state.locate_target_id = Some(target_id);
            self.mix_state.locate_target_ep = target_ep;
            self.mix_state.locate_fallback_steps = 3;
            self.mix_state.scroll_to_current = true;
        } else {
            self.mix_state.locate_target_id = None;
            self.mix_state.locate_target_ep = 0;
            self.mix_state.locate_fallback_steps = 0;
            self.mix_state.scroll_to_current = false;
        }
        self.request_more_mix();
    }

    fn request_more_mix(&mut self) {
        if self.mix_state.is_busy() || self.mix_state.mix_id.is_empty() {
            return;
        }
        self.mix_state.loading = true;
        self.mix_state.error = None;
        self.mix_state.request_seq = self.mix_state.request_seq.wrapping_add(1);
        let _ = self.fetcher.send(FetchReq::MixPosts {
            mix_id: self.mix_state.mix_id.clone(),
            cursor: self.mix_state.cursor,
            seq: self.mix_state.request_seq,
            mode: MixFetchMode::Append,
        });
    }

    fn request_earlier_mix(&mut self) {
        if self.mix_state.is_busy()
            || self.mix_state.mix_id.is_empty()
            || self.mix_state.start_cursor <= 0
        {
            return;
        }
        let prev_cursor = (self.mix_state.start_cursor - MIX_PAGE_SIZE).max(0);
        self.mix_state.loading_earlier = true;
        self.mix_state.error = None;
        self.mix_state.request_seq = self.mix_state.request_seq.wrapping_add(1);
        let _ = self.fetcher.send(FetchReq::MixPosts {
            mix_id: self.mix_state.mix_id.clone(),
            cursor: prev_cursor,
            seq: self.mix_state.request_seq,
            mode: MixFetchMode::Prepend {
                start_cursor: prev_cursor,
            },
        });
    }

    fn return_from_mix(&mut self) {
        self.mix_state.playing_item = None;
        let prev = self.mix_state.return_mode.take().unwrap_or(ViewMode::Feed);
        match prev {
            ViewMode::Following => {
                if !self.following_list.items.is_empty() {
                    let idx = self.following_list.index;
                    self.play_following_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::AuthorPlayer => {
                let idx = self.author_page.active_index();
                self.play_author_index(idx, 0.0);
            }
            ViewMode::AuthorDrawerPlayer => {
                if !self.author_drawer.posts.is_empty() {
                    let idx = self.author_drawer.index;
                    self.play_author_drawer_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::CollectionPlayer(kind) => {
                let idx = self.collection(kind).index;
                self.play_collection_index(kind, idx, 0.0);
            }
            ViewMode::HistoryPlayer => {
                let idx = self.cloud_history_list.index;
                self.play_cloud_history_index(idx, 0.0);
            }
            ViewMode::AuthorGrid => self.return_to_author_grid(),
            ViewMode::CollectionGrid(kind) => self.return_to_collection_grid(kind),
            ViewMode::HistoryGrid => self.return_to_history_grid(),
            ViewMode::DirectPlayer => {
                if let Some(item) = self.direct_video.clone() {
                    self.mode = ViewMode::DirectPlayer;
                    self.load_video_item(&item, 0.0);
                    self.standby.stop();
                    self.stop_prewarmed_album_audio();
                } else {
                    self.return_to_feed();
                }
            }
            _ => self.return_to_feed(),
        }
    }

    fn open_direct_video(&mut self, item: douyin::FeedItem) {
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;
        if self.mode == ViewMode::Feed {
            self.feed_paused_by_subview = self.is_active_playback_playing();
        }
        if self.mode != ViewMode::DirectPlayer {
            self.direct_return_mode = Some(self.mode);
        }
        self.direct_video = Some(item.clone());
        self.mode = ViewMode::DirectPlayer;
        self.load_video_item(&item, 0.0);
        self.standby.stop();
        self.stop_prewarmed_album_audio();
    }

    fn return_from_direct(&mut self) {
        let prev = self.direct_return_mode.take().unwrap_or(ViewMode::Feed);
        match prev {
            ViewMode::Following => {
                if !self.following_list.items.is_empty() {
                    let idx = self.following_list.index;
                    self.play_following_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::AuthorPlayer => {
                let idx = self.author_page.active_index();
                self.play_author_index(idx, 0.0);
            }
            ViewMode::AuthorDrawerPlayer => {
                if !self.author_drawer.posts.is_empty() {
                    let idx = self.author_drawer.index;
                    self.play_author_drawer_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::CollectionPlayer(kind) => {
                let idx = self.collection(kind).index;
                self.play_collection_index(kind, idx, 0.0);
            }
            ViewMode::HistoryPlayer => {
                let idx = self.cloud_history_list.index;
                self.play_cloud_history_index(idx, 0.0);
            }
            ViewMode::MixPlayer => {
                if let Some(playing) = self.mix_state.playing_item.clone() {
                    if let Some(pos) = self.mix_state.position_of_id(&playing.id) {
                        self.play_mix_index(pos, 0.0);
                    } else {
                        self.mode = ViewMode::MixPlayer;
                        self.load_video_item(&playing, 0.0);
                    }
                } else if !self.mix_state.items.is_empty() {
                    let idx = self.mix_state.index;
                    self.play_mix_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::AuthorGrid => self.return_to_author_grid(),
            ViewMode::CollectionGrid(kind) => self.return_to_collection_grid(kind),
            ViewMode::HistoryGrid => self.return_to_history_grid(),
            ViewMode::LocalPlayer => self.open_local_mode(),
            _ => self.return_to_feed(),
        }
    }

    fn open_local_mode(&mut self) {
        self.account_menu_open = false;
        self.close_control_popovers();
        self.page_fullscreen = false;
        if self.mode != ViewMode::LocalPlayer {
            self.comments.open = false;
            if self.mode == ViewMode::Feed {
                self.feed_paused_by_subview = self.is_active_playback_playing();
            }
            self.local_player.return_mode = Some(self.mode);
        }
        self.mode = ViewMode::LocalPlayer;
        self.stop_album_audio();
        self.danmaku_overlay.clear();

        if self.local_player.items.is_empty() {
            let sort = local_media::LocalSortMode::from_str_lossy(&self.settings.local_session.sort_mode);
            if let Some(playlist) = local_media::restore_saved_playlist(
                &self.settings.local_session.source_path,
                &self.settings.local_session.last_file_path,
                sort,
            ) {
                self.local_player.items = playlist.items;
                self.local_player.index = playlist.index;
                self.local_player.source_label = playlist.source_label;
                self.local_player.source_dir = playlist.source_dir;
                self.local_player.sort_mode = playlist.sort_mode;
                self.local_player.load_error = None;
                self.local_player.scroll_to_current = true;
            }
        }

        if let Some(cur) = self.local_player.current().cloned() {
            let same_file = self.player.current_url() == cur.path_str
                && !self.player.has_stream_error()
                && self.local_player.load_error.is_none();
            if same_file {
                self.player.set_paused(false);
                self.prewarm_policy.on_playback_started(false);
                self.prewarm_next();
            } else {
                let idx = self.local_player.index;
                self.play_local_index(idx, 0.0);
            }
        } else {
            self.pause_active_playback();
            self.standby.stop();
            self.stop_prewarmed_album_audio();
        }
    }

    fn open_local_paths(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        preferred_sort: local_media::LocalSortMode,
    ) {
        match local_media::build_playlist_from_paths(&paths, preferred_sort) {
            Ok(playlist) => {
                self.apply_local_playlist(playlist, true);
            }
            Err(err) => {
                self.show_toast(err);
            }
        }
    }

    fn open_downloads_folder(&mut self) {
        let dir = download::downloads_dir();
        if !dir.exists() {
            self.show_toast("系统「下载」目录不存在");
            return;
        }
        self.open_local_paths(vec![dir], local_media::LocalSortMode::ModifiedDesc);
    }

    fn apply_local_playlist(&mut self, playlist: local_media::LocalPlaylist, show_banner: bool) {
        self.account_menu_open = false;
        self.notice_modal_open = false;
        self.jump_modal.open = false;
        self.lightbox_url = None;
        self.close_control_popovers();
        if self.mode != ViewMode::LocalPlayer {
            self.comments.open = false;
            if self.mode == ViewMode::Feed {
                self.feed_paused_by_subview = self.is_active_playback_playing();
            }
            self.local_player.return_mode = Some(self.mode);
        }
        let count = playlist.items.len();
        let source = playlist.source_label.clone();
        let target_idx = playlist.index;
        self.local_player.items = playlist.items;
        self.local_player.index = target_idx;
        self.local_player.source_label = playlist.source_label;
        self.local_player.source_dir = playlist.source_dir;
        self.local_player.sort_mode = playlist.sort_mode;
        self.local_player.load_error = None;
        self.local_player.scroll_to_current = true;
        self.mode = ViewMode::LocalPlayer;
        self.play_local_index(target_idx, 0.0);
        if show_banner {
            self.show_toast(format!("已打开「{source}」· 共 {count} 个本地文件"));
        }
    }

    fn play_local_index(&mut self, index: usize, slide_dir: f32) {
        let len = self.local_player.items.len();
        if len == 0 {
            return;
        }
        let target = index.min(len - 1);
        let dir = if self.mode == ViewMode::LocalPlayer && target != self.local_player.index {
            slide_dir
        } else {
            0.0
        };
        self.mode = ViewMode::LocalPlayer;
        self.local_player.index = target;
        self.local_player.load_error = None;
        self.local_player.scroll_to_current = true;
        let Some(item) = self.local_player.items.get(target).cloned() else {
            return;
        };

        self.eof_handled_seq = 0;
        self.stream_recovery = StreamRecoveryState::default();
        self.watch_tracker = WatchHistoryTracker::default();
        self.stop_album_audio();
        self.album_play = AlbumPlayState::default();
        self.danmaku_overlay.clear();

        let hit_standby =
            self.standby.current_url() == item.path_str && !self.standby.has_stream_error();

        if dir.abs() > 0.01 && !item.is_audio {
            let had_frame = self.player.ready_aspect(self.current_load_seq).is_some();
            let outgoing_tex_id = if had_frame {
                if hit_standby {
                    self.player.texture_id()
                } else {
                    self.player.request_snapshot();
                    self.player.snapshot_texture_id()
                }
            } else {
                self.slide.as_ref().and_then(|s| s.outgoing_tex_id)
            };
            self.slide = Some(SlideAnim {
                dir,
                started: Instant::now(),
                outgoing_tex_id,
                outgoing_aspect: self.aspect,
            });
        } else {
            self.slide = None;
            self.player.release_snapshot();
            self.standby.release_snapshot();
        }

        if hit_standby {
            std::mem::swap(&mut self.player, &mut self.standby);
            self.current_load_seq = self.player.activate(
                self.muted,
                self.volume,
                self.speed,
                !self.auto_next,
                true,
                None,
            );
        } else {
            self.current_load_seq = self.player.load_playing(
                &item.id_key,
                &item.path_str,
                self.muted,
                self.volume,
                self.speed,
                !self.auto_next,
                true,
                None,
            );
        }
        self.prewarm_policy.on_playback_started(false);
        self.prewarm_next();
        self.dragging_progress = false;
        self.scroll = 0.0;
    }

    fn cycle_local_sort(&mut self) {
        if self.local_player.items.len() <= 1 {
            return;
        }
        let cur_key = self.local_player.current().map(|it| it.id_key.clone());
        let next_mode = self.local_player.sort_mode.next();
        self.local_player.sort_mode = next_mode;
        local_media::sort_items(&mut self.local_player.items, next_mode);
        if let Some(key) = cur_key {
            if let Some(pos) = self.local_player.items.iter().position(|it| it.id_key == key) {
                self.local_player.index = pos;
            }
        }
        self.local_player.scroll_to_current = true;
        self.prewarm_next();
        self.show_toast(format!("本地列表：按「{}」排序", next_mode.label()));
    }

    fn return_from_local(&mut self) {
        let prev = self.local_player.return_mode.take().unwrap_or(ViewMode::Feed);
        self.comments.open = false;
        match prev {
            ViewMode::Following => {
                if !self.following_list.items.is_empty() {
                    let idx = self.following_list.index;
                    self.play_following_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::AuthorPlayer => {
                let idx = self.author_page.active_index();
                self.play_author_index(idx, 0.0);
            }
            ViewMode::AuthorDrawerPlayer => {
                if !self.author_drawer.posts.is_empty() {
                    let idx = self.author_drawer.index;
                    self.play_author_drawer_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::CollectionPlayer(kind) => {
                let idx = self.collection(kind).index;
                self.play_collection_index(kind, idx, 0.0);
            }
            ViewMode::HistoryPlayer => {
                let idx = self.cloud_history_list.index;
                self.play_cloud_history_index(idx, 0.0);
            }
            ViewMode::MixPlayer => {
                if let Some(playing) = self.mix_state.playing_item.clone() {
                    if let Some(pos) = self.mix_state.position_of_id(&playing.id) {
                        self.play_mix_index(pos, 0.0);
                    } else {
                        self.mode = ViewMode::MixPlayer;
                        self.load_video_item(&playing, 0.0);
                    }
                } else if !self.mix_state.items.is_empty() {
                    let idx = self.mix_state.index;
                    self.play_mix_index(idx, 0.0);
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::DirectPlayer => {
                if let Some(item) = self.direct_video.clone() {
                    self.mode = ViewMode::DirectPlayer;
                    self.load_video_item(&item, 0.0);
                    self.standby.stop();
                    self.stop_prewarmed_album_audio();
                } else {
                    self.return_to_feed();
                }
            }
            ViewMode::AuthorGrid => self.return_to_author_grid(),
            ViewMode::CollectionGrid(kind) => self.return_to_collection_grid(kind),
            ViewMode::HistoryGrid => self.return_to_history_grid(),
            _ => self.return_to_feed(),
        }
    }

    fn spawn_pick_local_files(&mut self) {
        if self.local_player.dialog_open {
            return;
        }
        self.local_player.dialog_open = true;
        let tx = self.local_player.dialog_tx.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            let files = local_media::pick_local_files_dialog();
            let _ = tx.send(LocalDialogResult::Files(files));
            ctx.request_repaint();
        });
    }

    fn spawn_pick_local_folder(&mut self) {
        if self.local_player.dialog_open {
            return;
        }
        self.local_player.dialog_open = true;
        let tx = self.local_player.dialog_tx.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            let folder = local_media::pick_local_folder_dialog();
            let _ = tx.send(LocalDialogResult::Folder(folder));
            ctx.request_repaint();
        });
    }

    fn poll_local_dialog(&mut self) {
        while let Ok(res) = self.local_player.dialog_rx.try_recv() {
            self.local_player.dialog_open = false;
            match res {
                LocalDialogResult::Files(files) => {
                    if !files.is_empty() {
                        self.open_local_paths(files, local_media::LocalSortMode::NameAsc);
                    }
                }
                LocalDialogResult::Folder(Some(dir)) => {
                    self.open_local_paths(vec![dir], local_media::LocalSortMode::NameAsc);
                }
                LocalDialogResult::Folder(None) => {}
            }
        }
    }

    fn record_video_jump(&mut self, item: &douyin::FeedItem) {
        let clean_desc: String = item
            .desc
            .replace(['\r', '\n'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let title = if !clean_desc.is_empty() {
            if clean_desc.chars().count() > 32 {
                format!("{}…", clean_desc.chars().take(32).collect::<String>())
            } else {
                clean_desc
            }
        } else if !item.author.is_empty() {
            format!("@{} 的视频", item.author)
        } else {
            "分享视频".to_owned()
        };
        let subtitle = if !item.author.is_empty() {
            format!("@{}  ·  ID {}", item.author, item.id)
        } else {
            format!("视频 ID {}", item.id)
        };
        if self.settings.record_jump_history(danmaku::JumpHistoryEntry {
            kind: danmaku::JumpHistoryKind::Video,
            target_id: item.id.clone(),
            title,
            subtitle,
            image_url: item.cover.clone(),
        }) {
            self.settings_writer.schedule(&self.settings);
        }
    }

    fn record_author_jump(&mut self, sec_uid: &str, name: &str, handle: &str, avatar: &str) {
        let title = if name.trim().is_empty() {
            "抖音用户".to_owned()
        } else {
            name.to_owned()
        };
        let subtitle = if !handle.trim().is_empty() {
            format!("抖音号 {}", handle.trim())
        } else {
            "作者主页".to_owned()
        };
        if self.settings.record_jump_history(danmaku::JumpHistoryEntry {
            kind: danmaku::JumpHistoryKind::Author,
            target_id: sec_uid.to_owned(),
            title,
            subtitle,
            image_url: avatar.to_owned(),
        }) {
            self.settings_writer.schedule(&self.settings);
        }
    }

    fn open_jump_modal(&mut self) {
        self.account_menu_open = false;
        self.close_control_popovers();
        self.jump_modal.open = true;
        self.jump_modal.focus_next = true;
        self.jump_modal.error = None;
    }

    fn submit_jump(&mut self) {
        let raw = self.jump_modal.input.trim().to_owned();
        if raw.is_empty() {
            self.jump_modal.error = Some("请输入抖音分享链接、视频 ID、sec_uid 或抖音号".into());
            return;
        }
        self.jump_modal.req_seq = self.jump_modal.req_seq.wrapping_add(1);
        let seq = self.jump_modal.req_seq;
        self.jump_modal.submitting = true;
        self.jump_modal.error = None;
        self.jump_modal.candidates.clear();
        self.jump_modal.candidates_query.clear();
        let _ = self.fetcher.send(FetchReq::Jump { seq, raw });
    }

    /// Pre-warms the next upcoming video on the standby mpv instance (paused at
    /// frame 0, muted, buffered in RAM) so scrolling down starts instantly.
    fn prewarm_next(&mut self) {
        if self.prewarm_policy.suspended || self.mode.is_grid() {
            return;
        }

        // When viewing an album with an upcoming Live Photo (+1, or +2 across a static slide),
        // dedicate `self.standby` to pre-warming that Live Photo so intra-album stepping and
        // slideshow advances start instantly without spinning up a third OpenGL/mpv instance.
        let mut standby_reserved_for_album_live = false;
        if !self.listen_mode {
            if let Some((cur_id, next_live_url)) = self.current().and_then(|it| {
                let album = it.album.as_ref()?;
                let next_idx = next_album_live_photo_index(album, self.album_play.index)?;
                let ph = album.photos.get(next_idx)?;
                let target = if self.stream_recovery.aweme_id == it.id {
                    ph.live_candidate_urls()
                        .into_iter()
                        .find(|u| !self.stream_recovery.tried_urls.contains(*u))
                        .unwrap_or(ph.live_video_url.as_str())
                } else {
                    ph.live_video_url.as_str()
                };
                (!target.is_empty() && target != self.player.current_url())
                    .then(|| (it.id.clone(), target.to_owned()))
            }) {
                if self.standby.current_url() != next_live_url || self.standby.has_stream_error() {
                    self.standby.prewarm(&cur_id, &next_live_url);
                }
                standby_reserved_for_album_live = true;
            }
        }

        if self.mode == ViewMode::LocalPlayer {
            self.stop_prewarmed_album_audio();
            if let Some(next) = self.local_player.items.get(self.local_player.index + 1) {
                if !next.is_audio {
                    if self.standby.current_url() != next.path_str || self.standby.has_stream_error() {
                        self.standby.prewarm(&next.id_key, &next.path_str);
                    }
                } else if !self.standby.current_url().is_empty() {
                    self.standby.stop();
                }
            } else if !self.standby.current_url().is_empty() {
                self.standby.stop();
            }
            return;
        }

        let next_item = match self.mode {
            ViewMode::Feed => self.items.get(self.index + 1).cloned(),
            ViewMode::Following => self
                .following_list
                .items
                .get(self.following_list.index + 1)
                .cloned(),
            ViewMode::AuthorPlayer => self
                .author_page
                .active_items()
                .get(self.author_page.active_index() + 1)
                .cloned(),
            ViewMode::AuthorDrawerPlayer => self
                .author_drawer
                .posts
                .get(self.author_drawer.index + 1)
                .cloned(),
            ViewMode::CollectionPlayer(kind) => {
                let list = self.collection(kind);
                list.items.get(list.index + 1).cloned()
            }
            ViewMode::HistoryPlayer => self
                .cloud_history_list
                .items
                .get(self.cloud_history_list.index + 1)
                .cloned(),
            ViewMode::MixPlayer => {
                let cur_in_list = self.mix_state.playing_item.as_ref().is_none_or(|p| {
                    self.mix_state
                        .items
                        .get(self.mix_state.index)
                        .is_some_and(|it| it.id == p.id)
                });
                if cur_in_list {
                    self.mix_state.items.get(self.mix_state.index + 1).cloned()
                } else {
                    None
                }
            }
            ViewMode::DirectPlayer
            | ViewMode::LocalPlayer
            | ViewMode::AuthorGrid
            | ViewMode::CollectionGrid(_)
            | ViewMode::HistoryGrid => None,
        };

        match next_item {
            Some(next) => {
                if next.is_album() {
                    if let Some(album) = next.album.as_ref() {
                        if let Some(first) = album.photos.first() {
                            let first_url = self.album_photo_display_url(first).to_owned();
                            self.images.prefetch_with_blur(
                                &first_url,
                                1280,
                                image_cache::FetchPriority::Normal,
                            );
                            if !standby_reserved_for_album_live {
                                if first.is_live() {
                                    if self.standby.current_url() != first.live_video_url {
                                        self.standby.prewarm(&next.id, &first.live_video_url);
                                    }
                                } else if !self.standby.current_url().is_empty() {
                                    self.standby.stop();
                                }
                            }
                        } else if !standby_reserved_for_album_live
                            && !self.standby.current_url().is_empty()
                        {
                            self.standby.stop();
                        }
                        if self.album_play.music_url.is_empty() {
                            if !album.music_url.is_empty() {
                                let audio = self.ensure_album_audio();
                                if audio.current_url() != album.music_url {
                                    audio.prewarm(&next.id, &album.music_url);
                                }
                            } else {
                                self.stop_prewarmed_album_audio();
                            }
                        }
                    } else {
                        if !standby_reserved_for_album_live
                            && !self.standby.current_url().is_empty()
                        {
                            self.standby.stop();
                        }
                        self.stop_prewarmed_album_audio();
                    }
                } else {
                    if !standby_reserved_for_album_live {
                        let (next_url, _) = next.resolve_url(&self.quality_pref);
                        if self.standby.current_url() != next_url {
                            self.standby.prewarm(&next.id, next_url);
                        }
                    }
                    if !next.cover.is_empty()
                        && (next.height == 0 || (next.width as f32 / next.height as f32) < 1.35)
                    {
                        let _ = self.images.get_blurred(&next.cover);
                    }
                    self.stop_prewarmed_album_audio();
                }
            }
            None => {
                if !standby_reserved_for_album_live && !self.standby.current_url().is_empty() {
                    self.standby.stop();
                }
                self.stop_prewarmed_album_audio();
            }
        }
    }

    fn sync_prewarm_policy(&mut self, ctx: &egui::Context, status: mpv_player::Status) {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let effectively_paused = if self.current().is_some_and(douyin::FeedItem::is_album) {
            self.album_play.paused
        } else {
            status.paused
        };
        let resume = self.prewarm_policy.update(
            Instant::now(), effectively_paused, minimized, self.mode.is_grid(),
        );
        if self.prewarm_policy.suspended {
            // The old player may still own the outgoing slide frame. Do not
            // stop/reuse its texture until that animation has finished.
            if self.slide.is_none() && !self.standby.current_url().is_empty() {
                self.standby.stop();
            }
            self.stop_prewarmed_album_audio();
        } else if resume {
            self.prewarm_next();
        }
    }

    fn open_author_page(&mut self, sec_uid: String, name: String, avatar: String) {
        if sec_uid.is_empty() {
            self.show_toast("该视频未提供 UP 主主页信息");
            return;
        }
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;

        // Pause the currently playing video while browsing the author's profile grid.
        if self.mode == ViewMode::Feed {
            self.feed_paused_by_subview = self.is_active_playback_playing();
        }
        self.pause_active_playback();
        self.standby.stop();
        self.stop_prewarmed_album_audio();
        self.mode = ViewMode::AuthorGrid;

        if self.author_page.sec_uid == sec_uid {
            return;
        }

        if self.author_drawer.sec_uid == sec_uid {
            let need_profile = self.author_drawer.profile.is_none();
            let need_posts = self.author_drawer.posts.is_empty();
            self.author_page = AuthorPageState {
                sec_uid: sec_uid.clone(),
                fallback_name: if !name.is_empty() {
                    name
                } else {
                    self.author_drawer.fallback_name.clone()
                },
                fallback_avatar: if !avatar.is_empty() {
                    avatar
                } else {
                    self.author_drawer.fallback_avatar.clone()
                },
                profile: self.author_drawer.profile.clone(),
                profile_loading: need_profile,
                profile_error: None,
                active_tab: AuthorTab::Posts,
                posts: self.author_drawer.posts.clone(),
                seen_post_ids: self.author_drawer.seen_post_ids.clone(),
                max_cursor: self.author_drawer.max_cursor,
                has_more: self.author_drawer.has_more,
                posts_loading: need_posts,
                posts_error: None,
                index: 0,
                pending_advance: false,
                likes: VideoListState::default(),
                collects: VideoListState::default(),
            };
            if need_profile {
                let _ = self.fetcher.send(FetchReq::AuthorProfile {
                    sec_uid: sec_uid.clone(),
                });
            }
            if need_posts {
                let _ = self.fetcher.send(FetchReq::AuthorPosts {
                    sec_uid,
                    max_cursor: 0,
                });
            }
            return;
        }

        self.author_page = AuthorPageState {
            sec_uid: sec_uid.clone(),
            fallback_name: name,
            fallback_avatar: avatar,
            profile: None,
            profile_loading: true,
            profile_error: None,
            active_tab: AuthorTab::Posts,
            posts: Vec::new(),
            seen_post_ids: HashSet::new(),
            max_cursor: 0,
            has_more: false,
            posts_loading: true,
            posts_error: None,
            index: 0,
            pending_advance: false,
            likes: VideoListState::default(),
            collects: VideoListState::default(),
        };
        let _ = self.fetcher.send(FetchReq::AuthorProfile {
            sec_uid: sec_uid.clone(),
        });
        let _ = self.fetcher.send(FetchReq::AuthorPosts {
            sec_uid,
            max_cursor: 0,
        });
    }

    fn is_viewing_own_author_page(&self) -> bool {
        !self.author_page.sec_uid.is_empty()
            && self
                .me
                .as_ref()
                .is_some_and(|m| m.sec_uid == self.author_page.sec_uid)
    }

    fn author_likes_public(&self) -> bool {
        if self.is_viewing_own_author_page() {
            return true;
        }
        self.author_page
            .profile
            .as_ref()
            .map(|p| p.show_favorite_list)
            .unwrap_or(false)
    }

    fn request_more_author_posts(&mut self) {
        if self.author_page.posts_loading || self.author_page.sec_uid.is_empty() {
            return;
        }
        self.author_page.posts_loading = true;
        self.author_page.posts_error = None;
        let _ = self.fetcher.send(FetchReq::AuthorPosts {
            sec_uid: self.author_page.sec_uid.clone(),
            max_cursor: self.author_page.max_cursor,
        });
    }

    fn request_more_author_likes(&mut self) {
        if self.author_page.likes.loading || self.author_page.sec_uid.is_empty() {
            return;
        }
        if !self.author_likes_public() {
            return;
        }
        self.author_page.likes.loading = true;
        self.author_page.likes.error = None;
        let _ = self.fetcher.send(FetchReq::AuthorLikes {
            sec_uid: self.author_page.sec_uid.clone(),
            max_cursor: self.author_page.likes.cursor,
        });
    }

    fn request_more_author_collects(&mut self) {
        if self.author_page.collects.loading || !self.is_viewing_own_author_page() {
            return;
        }
        self.author_page.collects.loading = true;
        self.author_page.collects.error = None;
        let _ = self.fetcher.send(FetchReq::AuthorCollects {
            sec_uid: self.author_page.sec_uid.clone(),
            cursor: self.author_page.collects.cursor,
        });
    }

    fn request_more_author_active_tab(&mut self) {
        match self.author_page.active_tab {
            AuthorTab::Posts => self.request_more_author_posts(),
            AuthorTab::Likes => self.request_more_author_likes(),
            AuthorTab::Collects => self.request_more_author_collects(),
        }
    }

    fn switch_author_tab(&mut self, tab: AuthorTab) {
        if self.author_page.active_tab == tab {
            return;
        }
        self.author_page.active_tab = tab;
        match tab {
            AuthorTab::Posts => {
                if self.author_page.posts.is_empty() && !self.author_page.posts_loading {
                    self.request_more_author_posts();
                }
            }
            AuthorTab::Likes => {
                if self.author_likes_public()
                    && !self.author_page.likes.loaded_once
                    && !self.author_page.likes.loading
                {
                    self.request_more_author_likes();
                }
            }
            AuthorTab::Collects => {
                if self.is_viewing_own_author_page()
                    && !self.author_page.collects.loaded_once
                    && !self.author_page.collects.loading
                {
                    self.request_more_author_collects();
                }
            }
        }
    }

    fn open_following(&mut self) {
        self.account_menu_open = false;
        if self.me.is_none() {
            self.login_modal.pending_after_login = Some(PendingLoginAction::Following);
            self.open_login_modal();
            self.show_toast("请先登录账号以查看关注页信息流");
            return;
        }
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;

        if self.mode == ViewMode::Feed {
            self.feed_paused_by_subview = self.is_active_playback_playing();
        }
        self.mode = ViewMode::Following;
        if !self.following_list.items.is_empty() {
            let idx = self.following_list.index.min(self.following_list.items.len() - 1);
            self.play_following_index(idx, 0.0);
        } else {
            self.player.stop();
            self.stop_album_audio();
            self.standby.stop();
            if !self.following_list.loading {
                self.request_more_following(true);
            }
        }
    }

    fn request_more_following(&mut self, reset: bool) {
        if self.me.is_none() {
            return;
        }
        if reset {
            self.following_list.clear();
        }
        if self.following_list.loading {
            return;
        }
        let cursor = self.following_list.cursor;
        self.following_list.loading = true;
        self.following_list.error = None;
        let _ = self.fetcher.send(FetchReq::FollowFeed { cursor });
    }

    fn play_following_index(&mut self, index: usize, slide_dir: f32) {
        if self.following_list.items.is_empty() {
            return;
        }
        let target = index.min(self.following_list.items.len() - 1);
        let dir = if self.mode == ViewMode::Following && target != self.following_list.index {
            slide_dir
        } else {
            0.0
        };
        self.mode = ViewMode::Following;
        self.following_list.index = target;
        if let Some(item) = self.following_list.items.get(target).cloned() {
            self.load_video_item(&item, dir);
        }
        if self.following_list.has_more
            && !self.following_list.loading
            && self.following_list.items.len() < self.following_list.index + 5
        {
            self.request_more_following(false);
        }
    }

    fn apply_following_page(&mut self, page: douyin::AuthorPostsPage) {
        let was_empty = self.following_list.items.is_empty();
        let old_len = self.following_list.items.len();
        self.following_list.loading = false;
        self.following_list.loaded_once = true;
        self.following_list.error = None;
        self.following_list.cursor = page.max_cursor;
        self.following_list.has_more = page.has_more;
        for item in page.items {
            if item.id.is_empty() || self.following_list.seen_ids.insert(item.id.clone()) {
                self.following_list.items.push(item);
            }
        }
        let added = self.following_list.items.len() > old_len;
        let pending_adv = self.following_list.pending_advance;
        self.following_list.pending_advance = false;

        if self.mode == ViewMode::Following {
            if was_empty && !self.following_list.items.is_empty() {
                self.play_following_index(0, 0.0);
            } else if pending_adv && added {
                let next = (self.following_list.index + 1).min(self.following_list.items.len() - 1);
                self.play_following_index(next, 1.0);
            } else if !added && self.following_list.has_more && self.following_list.items.is_empty() {
                // Current page contained only live rooms; transparently fetch the next cursor.
                self.request_more_following(false);
            } else {
                self.prewarm_next();
            }
        }
    }

    fn open_collection(&mut self, kind: CollectionKind) {
        self.account_menu_open = false;
        if self.me.is_none() {
            self.login_modal.pending_after_login = Some(PendingLoginAction::Collection(kind));
            self.open_login_modal();
            self.show_toast(format!("请先登录账号以查看{}", kind.title()));
            return;
        }
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;

        if self.mode == ViewMode::Feed {
            self.feed_paused_by_subview = self.is_active_playback_playing();
        }
        self.pause_active_playback();
        self.standby.stop();
        self.stop_prewarmed_album_audio();
        self.mode = ViewMode::CollectionGrid(kind);

        if !self.collection(kind).loaded_once && !self.collection(kind).loading {
            self.request_more_collection(kind, true);
        }
    }

    fn request_more_collection(&mut self, kind: CollectionKind, reset: bool) {
        let Some(sec_uid) = self.me.as_ref().map(|m| m.sec_uid.clone()) else {
            return;
        };
        if reset {
            self.collection_mut(kind).clear();
        }
        if self.collection(kind).loading {
            return;
        }
        let cursor = self.collection(kind).cursor;
        {
            let list = self.collection_mut(kind);
            list.loading = true;
            list.error = None;
        }
        match kind {
            CollectionKind::Liked => {
                let _ = self.fetcher.send(FetchReq::LikedPosts {
                    sec_uid,
                    max_cursor: cursor,
                });
            }
            CollectionKind::Collected => {
                let _ = self.fetcher.send(FetchReq::CollectedPosts { cursor });
            }
        }
    }

    fn return_to_collection_grid(&mut self, kind: CollectionKind) {
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;
        self.pause_active_playback();
        self.standby.stop();
        self.stop_prewarmed_album_audio();
        self.mode = ViewMode::CollectionGrid(kind);
    }

    fn maybe_record_watch_history(&mut self, status: mpv_player::Status) {
        if self.mode.is_grid()
            || self.watch_tracker.recorded
            || self.watch_tracker.aweme_id.is_empty()
        {
            return;
        }
        let Some(started_at) = self.watch_tracker.started_at else {
            return;
        };
        let Some(item) = self.current() else {
            return;
        };
        if item.id != self.watch_tracker.aweme_id {
            return;
        }
        let elapsed_ok = started_at.elapsed() >= Duration::from_secs(2);
        let ready = if item.is_album() {
            !self.album_play.paused && elapsed_ok
        } else {
            status.load_seq == self.current_load_seq
                && !status.stream_error
                && (status.pos >= 2.0
                    || status.eof_reached
                    || (!status.paused && elapsed_ok))
        };
        if !ready {
            return;
        }
        let entry = watch_history::WatchHistoryEntry::from_feed_item(item);
        self.watch_tracker.recorded = true;
        if self.watch_history.record(entry) {
            self.watch_history_writer.schedule(&self.watch_history);
        }
    }

    fn open_history(&mut self, tab: Option<HistoryTab>) {
        self.account_menu_open = false;
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;
        self.history_confirm_clear = false;

        if self.mode == ViewMode::Feed {
            self.feed_paused_by_subview = self.is_active_playback_playing();
        }
        self.pause_active_playback();
        self.standby.stop();
        self.stop_prewarmed_album_audio();

        if let Some(t) = tab {
            self.history_tab = t;
        }
        self.mode = ViewMode::HistoryGrid;

        if self.history_tab == HistoryTab::Cloud
            && self.me.is_some()
            && !self.cloud_history_list.loaded_once
            && !self.cloud_history_list.loading
        {
            self.request_more_cloud_history(true);
        }
    }

    fn request_more_cloud_history(&mut self, reset: bool) {
        if self.me.is_none() {
            return;
        }
        if reset {
            self.cloud_history_list.clear();
        }
        if self.cloud_history_list.loading {
            return;
        }
        let max_cursor = self.cloud_history_list.cursor;
        self.cloud_history_list.loading = true;
        self.cloud_history_list.error = None;
        let _ = self.fetcher.send(FetchReq::WatchHistory { max_cursor });
    }

    fn return_to_history_grid(&mut self) {
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;
        self.history_confirm_clear = false;
        self.pause_active_playback();
        self.standby.stop();
        self.stop_prewarmed_album_audio();
        self.mode = ViewMode::HistoryGrid;
    }

    fn play_cloud_history_index(&mut self, index: usize, slide_dir: f32) {
        let len = self.cloud_history_list.items.len();
        if len == 0 {
            return;
        }
        let target = index.min(len - 1);
        let dir = if self.mode == ViewMode::HistoryPlayer && target != self.cloud_history_list.index
        {
            slide_dir
        } else {
            0.0
        };
        self.mode = ViewMode::HistoryPlayer;
        self.cloud_history_list.index = target;
        if let Some(item) = self.cloud_history_list.items.get(target).cloned() {
            self.load_video_item(&item, dir);
        }
        if self.cloud_history_list.has_more
            && !self.cloud_history_list.loading
            && self.cloud_history_list.items.len() < target + 5
        {
            self.request_more_cloud_history(false);
        }
    }

    fn open_local_history_entry(&mut self, aweme_id: String) {
        if aweme_id.is_empty() {
            return;
        }
        self.history_open_seq = self.history_open_seq.wrapping_add(1).max(1);
        let seq = self.history_open_seq;
        self.history_opening_id = Some(aweme_id.clone());
        let _ = self
            .fetcher
            .send(FetchReq::OpenHistoryVideo { seq, aweme_id });
        self.show_toast("正在获取最新播放地址…");
    }

    fn apply_cloud_history_page(&mut self, page: douyin::AuthorPostsPage) {
        let old_len = self.cloud_history_list.items.len();
        self.cloud_history_list.loading = false;
        self.cloud_history_list.loaded_once = true;
        self.cloud_history_list.error = None;
        for item in page.items {
            if item.id.is_empty() || self.cloud_history_list.seen_ids.insert(item.id.clone()) {
                self.cloud_history_list.items.push(item);
            }
        }
        self.cloud_history_list.cursor = page.max_cursor;
        self.cloud_history_list.has_more = page.has_more;
        let new_len = self.cloud_history_list.items.len();
        let pending_advance = self.cloud_history_list.pending_advance;
        if self.mode == ViewMode::HistoryPlayer {
            if pending_advance && new_len > old_len {
                self.cloud_history_list.pending_advance = false;
                self.play_cloud_history_index(old_len, 1.0);
            } else {
                self.prewarm_next();
            }
        }
    }

    fn open_login_modal(&mut self) {
        self.account_menu_open = false;
        self.close_control_popovers();
        self.login_modal.open = true;
        self.login_modal.error = None;
        self.login_modal.remote_url_focus_next = self.login_modal.tab == LoginTab::RemoteToken;
    }

    fn close_login_modal(&mut self) {
        self.cancel_browser_login(true);
        self.login_modal.open = false;
        self.login_modal.error = None;
        self.login_modal.browser_status = None;
        self.login_modal.pending_after_login = None;
    }

    fn start_browser_login(&mut self, ctx: egui::Context) {
        if self.login_modal.submitting || self.login_modal.browser_session.is_some() {
            return;
        }
        self.login_modal.error = None;
        self.login_modal.browser_cancel_requested = false;
        match browser_login::BrowserLoginSession::start(ctx) {
            Ok(session) => {
                self.login_modal.browser_status = Some("正在启动独立浏览器登录窗口…".into());
                self.login_modal.browser_session = Some(session);
            }
            Err(err) => {
                self.login_modal.browser_status = None;
                self.login_modal.error = Some(err);
            }
        }
    }

    fn cancel_browser_login(&mut self, silent: bool) {
        if let Some(session) = self.login_modal.browser_session.take() {
            self.login_modal.browser_cancel_requested = silent;
            session.cancel();
            drop(session);
        }
        self.login_modal.browser_status = None;
    }

    fn pump_browser_login(&mut self) {
        let mut events = Vec::new();
        if let Some(session) = &self.login_modal.browser_session {
            while let Some(ev) = session.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                browser_login::BrowserLoginEvent::Status(msg) => {
                    self.login_modal.browser_status = Some(msg);
                    self.login_modal.error = None;
                }
                browser_login::BrowserLoginEvent::CookiesReady(raw) => {
                    self.login_modal.browser_session = None;
                    self.login_modal.browser_status = Some("已获取登录凭据，正在验证账号…".into());
                    self.login_modal.submitting = true;
                    self.login_modal.error = None;
                    let _ = self.fetcher.send(FetchReq::LoginCookie { raw });
                }
                browser_login::BrowserLoginEvent::Cancelled => {
                    self.login_modal.browser_session = None;
                    self.login_modal.browser_status = None;
                    if !self.login_modal.browser_cancel_requested && self.login_modal.open {
                        self.login_modal.error =
                            Some("登录窗口已关闭，可重新点击打开或切换「手动导入 Cookie」".into());
                    }
                    self.login_modal.browser_cancel_requested = false;
                }
                browser_login::BrowserLoginEvent::Error(err) => {
                    self.login_modal.browser_session = None;
                    self.login_modal.browser_status = None;
                    self.login_modal.browser_cancel_requested = false;
                    self.login_modal.error = Some(err);
                }
            }
        }
    }

    fn submit_login_cookie(&mut self) {
        if self.login_modal.submitting {
            return;
        }
        let raw = self.login_modal.cookie_input.trim().to_owned();
        if raw.is_empty() {
            self.login_modal.error = Some("请先粘贴浏览器 Cookie".into());
            return;
        }
        self.cancel_browser_login(true);
        self.login_modal.submitting = true;
        self.login_modal.error = None;
        let _ = self.fetcher.send(FetchReq::LoginCookie { raw });
    }

    fn submit_login_remote_token(&mut self) {
        if self.login_modal.submitting {
            return;
        }
        let url = self.login_modal.remote_url.trim().to_owned();
        if url.is_empty() {
            self.login_modal.error = Some("请输入网络 Token / Cookie 接口地址".into());
            return;
        }
        self.cancel_browser_login(true);
        self.login_modal.submitting = true;
        self.login_modal.error = None;
        let _ = self.fetcher.send(FetchReq::LoginRemoteToken { url });
    }

    fn refresh_remote_account(&mut self, sec_uid: String, label: &str) {
        if self.switching_account.is_some() {
            return;
        }
        self.account_menu_open = false;
        self.switching_account = Some(sec_uid.clone());
        let name = if label.trim().is_empty() {
            "当前账号"
        } else {
            label
        };
        self.show_toast(format!("正在从网络重新拉取 {} 的登录凭证…", name));
        let _ = self.fetcher.send(FetchReq::RefreshRemoteAccount { sec_uid });
    }

    fn logout(&mut self) {
        self.account_menu_open = false;
        self.switching_account = None;
        let _ = self.fetcher.send(FetchReq::Logout);
    }

    fn switch_account(&mut self, sec_uid: String, label: &str) {
        if self.me.as_ref().is_some_and(|m| m.sec_uid == sec_uid) {
            self.account_menu_open = false;
            return;
        }
        if self.switching_account.is_some() {
            return;
        }
        self.account_menu_open = false;
        self.switching_account = Some(sec_uid.clone());
        let name = if label.trim().is_empty() { "目标账号" } else { label };
        self.show_toast(format!("正在切换到 {}…", name));
        let _ = self.fetcher.send(FetchReq::SwitchAccount { sec_uid });
    }

    fn remove_saved_account(&mut self, sec_uid: String) {
        if self.switching_account.as_deref() == Some(sec_uid.as_str()) {
            self.switching_account = None;
        }
        let _ = self.fetcher.send(FetchReq::RemoveAccount { sec_uid });
    }

    fn apply_logged_in_account(
        &mut self,
        profile: douyin::AuthorProfile,
        accounts: Vec<douyin::SavedAccount>,
        toast: String,
    ) {
        self.me = Some(profile);
        self.saved_accounts = accounts;
        self.switching_account = None;
        self.liked_list.clear();
        self.collected_list.clear();
        self.following_list.clear();
        self.cloud_history_list.clear();

        match self.mode {
            ViewMode::CollectionGrid(kind) => {
                self.request_more_collection(kind, true);
            }
            ViewMode::CollectionPlayer(kind) => {
                self.pause_active_playback();
                self.standby.stop();
                self.stop_prewarmed_album_audio();
                self.mode = ViewMode::CollectionGrid(kind);
                self.request_more_collection(kind, true);
            }
            ViewMode::HistoryGrid if self.history_tab == HistoryTab::Cloud => {
                self.request_more_cloud_history(true);
            }
            ViewMode::HistoryPlayer => {
                self.pause_active_playback();
                self.standby.stop();
                self.stop_prewarmed_album_audio();
                self.history_tab = HistoryTab::Cloud;
                self.mode = ViewMode::HistoryGrid;
                self.request_more_cloud_history(true);
            }
            ViewMode::Following => {
                self.request_more_following(true);
            }
            ViewMode::AuthorGrid if !self.author_page.sec_uid.is_empty() => {
                let sec_uid = self.author_page.sec_uid.clone();
                self.author_page.posts.clear();
                self.author_page.seen_post_ids.clear();
                self.author_page.max_cursor = 0;
                self.author_page.has_more = false;
                self.author_page.posts_loading = true;
                self.author_page.posts_error = None;
                let _ = self.fetcher.send(FetchReq::AuthorPosts {
                    sec_uid,
                    max_cursor: 0,
                });
            }
            _ => {
                if (self.mode == ViewMode::AuthorDrawerPlayer
                    || (self.comments.open && self.drawer_tab == DrawerTab::AuthorWorks))
                    && !self.author_drawer.sec_uid.is_empty()
                {
                    let sec_uid = self.author_drawer.sec_uid.clone();
                    self.author_drawer.posts.clear();
                    self.author_drawer.seen_post_ids.clear();
                    self.author_drawer.max_cursor = 0;
                    self.author_drawer.has_more = false;
                    self.author_drawer.posts_loading = true;
                    self.author_drawer.posts_error = None;
                    let _ = self.fetcher.send(FetchReq::AuthorPosts {
                        sec_uid,
                        max_cursor: 0,
                    });
                }
            }
        }

        if let Some(action) = self.login_modal.pending_after_login.take() {
            match action {
                PendingLoginAction::Collection(kind) => self.open_collection(kind),
                PendingLoginAction::Following => self.open_following(),
                PendingLoginAction::CloudHistory => self.open_history(Some(HistoryTab::Cloud)),
            }
        }
        self.show_toast(toast);
    }

    fn clear_active_account_state(&mut self) {
        self.me = None;
        self.switching_account = None;
        self.liked_list.clear();
        self.collected_list.clear();
        self.following_list.clear();
        self.cloud_history_list.clear();
        if self.mode == ViewMode::HistoryPlayer {
            self.history_tab = HistoryTab::Local;
            self.return_to_history_grid();
        } else if matches!(
            self.mode,
            ViewMode::CollectionGrid(_) | ViewMode::CollectionPlayer(_) | ViewMode::Following
        ) {
            self.return_to_feed();
        }
    }

    fn return_to_author_grid(&mut self) {
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;
        self.pause_active_playback();
        self.standby.stop();
        self.stop_prewarmed_album_audio();
        self.mode = ViewMode::AuthorGrid;
    }

    fn return_to_feed(&mut self) {
        if self.mode == ViewMode::Feed {
            return;
        }
        self.close_control_popovers();
        self.page_fullscreen = false;
        self.comments.open = false;
        self.mode = ViewMode::Feed;
        if !self.feed_fetch_started {
            self.feed_fetch_started = true;
            if self.items.is_empty() && !self.fetching {
                self.fetching = true;
                let _ = self.fetcher.send(FetchReq::Feed);
            }
        }

        // If the player still has the current feed item loaded, just resume it;
        // otherwise reload the feed item cleanly.
        if let Some(item) = self.items.get(self.index).cloned() {
            if item.is_album() {
                let same_album = !item.id.is_empty() && self.album_play.aweme_id == item.id;
                if same_album {
                    if self.feed_paused_by_subview {
                        self.album_play.paused = false;
                        self.album_play.last_advance = Instant::now();
                        if !self.album_play.music_url.is_empty() {
                            if let Some(audio) = self.album_audio.as_mut() {
                                audio.set_paused(false);
                            }
                        }
                    }
                    self.sync_album_live_clip();
                    self.prewarm_policy.on_playback_started(false);
                    self.prewarm_next();
                } else {
                    self.load_video_item(&item, 0.0);
                }
            } else {
                let same_video = (!item.id.is_empty() && self.player.current_id() == item.id)
                    || self.player.current_url() == item.play_url;
                if same_video {
                    if self.feed_paused_by_subview {
                        self.player.set_paused(false);
                    }
                    self.prewarm_policy.on_playback_started(false);
                    self.prewarm_next();
                } else {
                    self.load_video_item(&item, 0.0);
                }
            }
        }
        self.feed_paused_by_subview = false;
    }

    fn toggle_comments(&mut self) {
        if self.comments.open && self.drawer_tab == DrawerTab::Comments {
            self.comments.open = false;
        } else {
            self.drawer_tab = DrawerTab::Comments;
            self.comments.open = true;
            if let Some(item) = self.current().cloned() {
                if self.comments.aweme_id != item.id {
                    self.load_comments_for(&item, true);
                }
            }
        }
    }

    fn load_comments_for(&mut self, item: &douyin::FeedItem, reset: bool) {
        if item.id.is_empty() {
            self.comments.error = Some("当前视频缺少 ID，无法加载评论".into());
            self.comments.loading = false;
            return;
        }
        if reset {
            self.comments.aweme_id = item.id.clone();
            self.comments.items.clear();
            self.comments.item_heights.clear();
            self.comments.heights_width_px = 0;
            if self.comments.items.capacity() > 64 {
                self.comments.items.shrink_to_fit();
                self.comments.item_heights.shrink_to_fit();
            }
            self.comments.cursor = 0;
            self.comments.has_more = false;
            self.comments.total = item.comments;
            self.comments.error = None;
        }
        if self.comments.loading {
            return;
        }
        self.comments.loading = true;
        self.comments.error = None;
        let _ = self.fetcher.send(FetchReq::Comments {
            aweme_id: item.id.clone(),
            cursor: self.comments.cursor,
        });
    }

    fn next(&mut self) {
        match self.mode {
            ViewMode::Feed => {
                if self.items.is_empty() {
                    self.request_more_feed(true);
                    return;
                }
                if self.index + 1 < self.items.len() {
                    self.pending_advance_on_fetch = false;
                    self.play_feed_index(self.index + 1, 1.0);
                } else {
                    self.pending_advance_on_fetch = true;
                    self.request_more_feed(true);
                    self.show_toast("正在加载更多推荐…");
                }
                self.maybe_fetch_more();
            }
            ViewMode::Following => {
                if self.following_list.items.is_empty() {
                    self.request_more_following(true);
                    return;
                }
                if self.following_list.index + 1 < self.following_list.items.len() {
                    self.following_list.pending_advance = false;
                    self.play_following_index(self.following_list.index + 1, 1.0);
                } else if self.following_list.has_more {
                    self.following_list.pending_advance = true;
                    self.request_more_following(false);
                    self.show_toast("正在加载更多关注动态…");
                } else {
                    self.show_toast("已经是最后一条关注动态了");
                }
            }
            ViewMode::AuthorPlayer => {
                let idx = self.author_page.active_index();
                let len = self.author_page.active_items().len();
                let tab_lbl = self.author_page.active_tab.label();
                if idx + 1 < len {
                    self.author_page.set_active_pending_advance(false);
                    self.play_author_index(idx + 1, 1.0);
                } else if self.author_page.active_has_more() {
                    self.author_page.set_active_pending_advance(true);
                    self.request_more_author_active_tab();
                    self.show_toast(format!("正在加载更多{tab_lbl}…"));
                } else {
                    self.show_toast(format!("已经是最后一条{tab_lbl}了"));
                }
            }
            ViewMode::AuthorDrawerPlayer => {
                let idx = self.author_drawer.index;
                let len = self.author_drawer.posts.len();
                if idx + 1 < len {
                    self.author_drawer.pending_advance = false;
                    self.play_author_drawer_index(idx + 1, 1.0);
                } else if self.author_drawer.has_more {
                    self.author_drawer.pending_advance = true;
                    self.request_more_author_drawer_posts();
                    self.show_toast("正在加载更多 TA 的作品…");
                } else {
                    self.show_toast("已经是 TA 的最后一条作品了");
                }
            }
            ViewMode::CollectionPlayer(kind) => {
                let (idx, len, has_more) = {
                    let list = self.collection(kind);
                    (list.index, list.items.len(), list.has_more)
                };
                if idx + 1 < len {
                    self.collection_mut(kind).pending_advance = false;
                    self.play_collection_index(kind, idx + 1, 1.0);
                } else if has_more {
                    self.collection_mut(kind).pending_advance = true;
                    self.request_more_collection(kind, false);
                    self.show_toast(format!("正在加载更多{}…", kind.title()));
                } else {
                    self.show_toast("已经是最后一条了");
                }
            }
            ViewMode::HistoryPlayer => {
                let (idx, len, has_more) = (
                    self.cloud_history_list.index,
                    self.cloud_history_list.items.len(),
                    self.cloud_history_list.has_more,
                );
                if idx + 1 < len {
                    self.cloud_history_list.pending_advance = false;
                    self.play_cloud_history_index(idx + 1, 1.0);
                } else if has_more {
                    self.cloud_history_list.pending_advance = true;
                    self.request_more_cloud_history(false);
                    self.show_toast("正在加载更多云端历史…");
                } else {
                    self.show_toast("已经是最后一条历史记录了");
                }
            }
            ViewMode::MixPlayer => {
                let cur_pos = self
                    .mix_state
                    .playing_item
                    .as_ref()
                    .and_then(|p| self.mix_state.position_of_id(&p.id))
                    .or_else(|| {
                        (self.mix_state.playing_item.is_none()
                            && self.mix_state.index < self.mix_state.items.len())
                        .then_some(self.mix_state.index)
                    });
                if let Some(pos) = cur_pos {
                    if pos + 1 < self.mix_state.items.len() {
                        self.mix_state.pending_advance = false;
                        self.play_mix_index(pos + 1, 1.0);
                    } else if self.mix_state.has_more {
                        self.mix_state.pending_advance = true;
                        self.request_more_mix();
                        self.show_toast("正在加载合集后续分集…");
                    } else {
                        self.show_toast("已经是合集最后一集了");
                    }
                } else {
                    self.locate_current_mix();
                    self.mix_state.pending_advance = true;
                    self.show_toast("正在定位合集后续分集…");
                }
            }
            ViewMode::DirectPlayer => {
                self.show_toast("当前为链接直达视频 · 点击右侧头像看 TA 的主页，或按 Esc 返回");
            }
            ViewMode::LocalPlayer => {
                if self.local_player.items.is_empty() {
                    self.show_toast("请先选择或拖入本地视频文件 / 文件夹");
                } else if self.local_player.index + 1 < self.local_player.items.len() {
                    let next_idx = self.local_player.index + 1;
                    self.play_local_index(next_idx, 1.0);
                } else {
                    self.show_toast("已经是最后一个本地文件了");
                }
            }
            ViewMode::AuthorGrid | ViewMode::CollectionGrid(_) | ViewMode::HistoryGrid => {}
        }
    }

    fn prev(&mut self) {
        match self.mode {
            ViewMode::Feed => {
                if self.index == 0 {
                    self.show_toast("已经是第一条了");
                    return;
                }
                self.play_feed_index(self.index - 1, -1.0);
            }
            ViewMode::Following => {
                if self.following_list.index == 0 {
                    self.show_toast("已经是第一条关注动态了");
                    return;
                }
                self.play_following_index(self.following_list.index - 1, -1.0);
            }
            ViewMode::AuthorPlayer => {
                let idx = self.author_page.active_index();
                if idx == 0 {
                    let tab_lbl = self.author_page.active_tab.label();
                    self.show_toast(format!("已经是第一条{tab_lbl}了"));
                    return;
                }
                self.play_author_index(idx - 1, -1.0);
            }
            ViewMode::AuthorDrawerPlayer => {
                let idx = self.author_drawer.index;
                if idx == 0 {
                    self.show_toast("已经是 TA 的第一条作品了");
                    return;
                }
                self.play_author_drawer_index(idx - 1, -1.0);
            }
            ViewMode::CollectionPlayer(kind) => {
                let idx = self.collection(kind).index;
                if idx == 0 {
                    self.show_toast("已经是第一条了");
                    return;
                }
                self.play_collection_index(kind, idx - 1, -1.0);
            }
            ViewMode::HistoryPlayer => {
                let idx = self.cloud_history_list.index;
                if idx == 0 {
                    self.show_toast("已经是第一条历史记录了");
                    return;
                }
                self.play_cloud_history_index(idx - 1, -1.0);
            }
            ViewMode::MixPlayer => {
                let cur_pos = self
                    .mix_state
                    .playing_item
                    .as_ref()
                    .and_then(|p| self.mix_state.position_of_id(&p.id))
                    .or_else(|| {
                        (self.mix_state.playing_item.is_none()
                            && self.mix_state.index < self.mix_state.items.len())
                        .then_some(self.mix_state.index)
                    });
                if let Some(pos) = cur_pos {
                    if pos > 0 {
                        self.mix_state.pending_prev = false;
                        self.play_mix_index(pos - 1, -1.0);
                    } else if self.mix_state.start_cursor > 0 {
                        self.mix_state.pending_prev = true;
                        self.request_earlier_mix();
                        self.show_toast("正在加载合集更早分集…");
                    } else {
                        self.show_toast("已经是合集第一集了");
                    }
                } else {
                    self.locate_current_mix();
                    self.mix_state.pending_prev = true;
                    self.show_toast("正在定位合集更早分集…");
                }
            }
            ViewMode::DirectPlayer => {
                self.show_toast("当前为链接直达视频 · 按 Esc 返回上一页");
            }
            ViewMode::LocalPlayer => {
                if self.local_player.items.is_empty() {
                    self.show_toast("请先选择或拖入本地视频文件 / 文件夹");
                } else if self.local_player.index == 0 {
                    self.show_toast("已经是第一个本地文件了");
                } else {
                    let prev_idx = self.local_player.index - 1;
                    self.play_local_index(prev_idx, -1.0);
                }
            }
            ViewMode::AuthorGrid | ViewMode::CollectionGrid(_) | ViewMode::HistoryGrid => {}
        }
    }

    fn request_more_feed(&mut self, force: bool) {
        if self.fetching {
            return;
        }
        if !force {
            if let Some(t) = self.last_fetch_err_at {
                if t.elapsed() < Duration::from_secs(2) {
                    return;
                }
            }
        }
        self.fetching = true;
        let _ = self.fetcher.send(FetchReq::Feed);
    }

    fn sync_saved_tab_and_local_session(&mut self) {
        if self.pending_restore_tab.is_some() {
            return;
        }
        let mut dirty = false;
        if let Some(tab) = self.mode.to_saved_tab() {
            if self.settings.last_tab != tab {
                self.settings.last_tab = tab;
                dirty = true;
            }
        }
        if self.mode == ViewMode::LocalPlayer && !self.local_player.items.is_empty() {
            let source_path = self
                .local_player
                .source_dir
                .as_deref()
                .map(local_media::clean_path_string)
                .or_else(|| self.local_player.current().map(|it| it.path_str.clone()))
                .unwrap_or_default();
            let last_file_path = self
                .local_player
                .current()
                .map(|it| it.path_str.clone())
                .unwrap_or_default();
            let sort_mode = self.local_player.sort_mode.as_str().to_owned();
            let next_session = danmaku::LocalSessionSettings {
                source_path,
                last_file_path,
                sort_mode,
            };
            if self.settings.local_session != next_session {
                self.settings.local_session = next_session;
                dirty = true;
            }
        }
        if dirty {
            self.settings_writer.schedule(&self.settings);
        }
    }

    fn maybe_fetch_more(&mut self) {
        if self.pending_restore_tab.is_none()
            && self.mode == ViewMode::Feed
            && self.items.len() < self.index + 6
        {
            self.request_more_feed(false);
        }
    }

    fn pump_network(&mut self) {
        self.pump_browser_login();
        while let Ok(FetchResponse { token, msg }) = self.responses.try_recv() {
            if !self.fetcher.is_current(token) {
                continue;
            }
            match msg {
                FetchMsg::SessionRestored(restored) => {
                    self.saved_accounts = restored.accounts;
                    if self.login_modal.remote_url.is_empty() {
                        if let Some(url) = restored.last_remote_token_url {
                            self.login_modal.remote_url = url;
                        }
                    }
                    if let Some(profile) = restored.active {
                        let name = profile.nickname.clone();
                        self.me = Some(profile);
                        if !name.is_empty() {
                            self.show_toast(format!("已自动恢复登录：{}", name));
                        }
                    } else if let Some(expired_name) = restored.expired_nickname {
                        let label = if expired_name.trim().is_empty() {
                            "上次登录账号"
                        } else {
                            &expired_name
                        };
                        self.show_toast(format!("「{}」登录已过期，请重新登录", label));
                    }
                    if let Some(restore_tab) = self.pending_restore_tab.take() {
                        if self.mode == ViewMode::Feed && !self.feed_fetch_started {
                            if self.me.is_some() {
                                match restore_tab {
                                    danmaku::SavedTab::Following => self.open_following(),
                                    danmaku::SavedTab::Liked => {
                                        self.open_collection(CollectionKind::Liked);
                                    }
                                    danmaku::SavedTab::Collected => {
                                        self.open_collection(CollectionKind::Collected);
                                    }
                                    _ => {}
                                }
                            } else if self.items.is_empty() {
                                self.feed_fetch_started = true;
                                self.fetching = true;
                                let _ = self.fetcher.send(FetchReq::Feed);
                            }
                        }
                    }
                }
                FetchMsg::LoginOk {
                    profile,
                    accounts,
                    remote_token_url,
                } => {
                    let name = profile.nickname.clone();
                    self.login_modal.submitting = false;
                    self.login_modal.browser_session = None;
                    self.login_modal.browser_status = None;
                    self.login_modal.browser_cancel_requested = false;
                    self.login_modal.open = false;
                    self.login_modal.error = None;
                    self.login_modal.cookie_input.clear();
                    if let Some(url) = remote_token_url {
                        self.login_modal.remote_url = url;
                    }
                    self.apply_logged_in_account(profile, accounts, format!("登录成功：{}", name));
                }
                FetchMsg::LoginErr(err) => {
                    self.login_modal.submitting = false;
                    self.login_modal.browser_status = None;
                    self.login_modal.error = Some(err);
                }
                FetchMsg::AccountSwitched { profile, accounts } => {
                    let name = profile.nickname.clone();
                    self.apply_logged_in_account(
                        profile,
                        accounts,
                        format!("已切换到账号：{}", name),
                    );
                }
                FetchMsg::AccountRefreshed { profile, accounts } => {
                    let name = profile.nickname.clone();
                    self.apply_logged_in_account(
                        profile,
                        accounts,
                        format!("已从网络刷新登录凭证：{}", name),
                    );
                }
                FetchMsg::AccountSwitchErr { err } => {
                    self.switching_account = None;
                    self.show_toast(err);
                }
                FetchMsg::AccountRemoved {
                    was_active,
                    accounts,
                } => {
                    self.saved_accounts = accounts;
                    if was_active {
                        self.clear_active_account_state();
                        self.show_toast("已移除当前账号并切回游客模式");
                    } else {
                        self.show_toast("已移除该已保存账号");
                    }
                }
                FetchMsg::LoggedOut { accounts } => {
                    self.saved_accounts = accounts;
                    self.clear_active_account_state();
                    if self.saved_accounts.is_empty() {
                        self.show_toast("已退出登录，切回游客模式");
                    } else {
                        self.show_toast("已切回游客模式，可随时从右上角一键切回账号");
                    }
                }
                FetchMsg::FeedPage(items) => {
                    self.fetching = false;
                    self.last_fetch_err_at = None;
                    let was_empty = self.items.is_empty();
                    let old_len = self.items.len();
                    for item in items {
                        if item.id.is_empty() || self.seen_ids.insert(item.id.clone()) {
                            self.items.push(item);
                        }
                    }
                    self.last_error = None;
                    if self.mode == ViewMode::Feed {
                        if was_empty && !self.items.is_empty() {
                            self.play_feed_index(0, 0.0);
                        } else if self.pending_advance_on_fetch && self.items.len() > old_len {
                            self.pending_advance_on_fetch = false;
                            self.play_feed_index(old_len, 1.0);
                        } else if self.items.len() == old_len && self.pending_advance_on_fetch {
                            self.request_more_feed(true);
                        } else {
                            self.prewarm_next();
                        }
                    }
                    // Trim only after pending-advance uses old_len. The active
                    // video, next URL and slide snapshot remain unchanged.
                    self.trim_feed_history();
                }
                FetchMsg::FeedErr(e) => {
                    self.fetching = false;
                    self.last_fetch_err_at = Some(Instant::now());
                    eprintln!("feed: {e}");
                    self.pending_advance_on_fetch = false;
                    self.last_error = Some(e);
                }
                FetchMsg::CommentsPage { aweme_id, page } => {
                    if aweme_id == self.comments.aweme_id {
                        self.comments.loading = false;
                        self.comments.error = None;
                        self.comments.cursor = page.cursor;
                        self.comments.has_more = page.has_more;
                        if page.total > 0 {
                            self.comments.total = page.total;
                        }
                        let prev_len = self.comments.items.len();
                        let appended = !page.items.is_empty();
                        self.comments.items.extend(page.items);
                        if appended && prev_len > 0 && prev_len <= self.comments.item_heights.len()
                        {
                            // Previous last item now gets a trailing divider & spacing.
                            self.comments.item_heights[prev_len - 1] = 0.0;
                        }
                    }
                }
                FetchMsg::CommentsErr { aweme_id, err } => {
                    if aweme_id == self.comments.aweme_id {
                        self.comments.loading = false;
                        eprintln!("comments: {err}");
                        self.comments.error = Some(err);
                    }
                }
                FetchMsg::AuthorProfile { sec_uid, profile } => {
                    if sec_uid == self.author_drawer.sec_uid {
                        self.author_drawer.profile_loading = false;
                        self.author_drawer.profile_error = None;
                        self.author_drawer.profile = Some(profile.clone());
                    }
                    if sec_uid == self.author_page.sec_uid {
                        self.author_page.profile_loading = false;
                        self.author_page.profile_error = None;
                        self.author_page.profile = Some(profile);
                        if self.author_page.active_tab == AuthorTab::Likes
                            && self.author_likes_public()
                            && !self.author_page.likes.loaded_once
                            && !self.author_page.likes.loading
                        {
                            self.request_more_author_likes();
                        }
                    }
                }
                FetchMsg::AuthorProfileErr { sec_uid, err } => {
                    if sec_uid == self.author_drawer.sec_uid {
                        self.author_drawer.profile_loading = false;
                        self.author_drawer.profile_error = Some(err.clone());
                    }
                    if sec_uid == self.author_page.sec_uid {
                        self.author_page.profile_loading = false;
                        eprintln!("author profile: {err}");
                        self.author_page.profile_error = Some(err);
                    }
                }
                FetchMsg::AuthorPosts { sec_uid, page } => {
                    let matches_page = sec_uid == self.author_page.sec_uid;
                    let matches_drawer = sec_uid == self.author_drawer.sec_uid;
                    if matches_drawer && matches_page {
                        let old_drawer_len = self.author_drawer.posts.len();
                        let drawer_page = douyin::AuthorPostsPage {
                            items: page.items.clone(),
                            max_cursor: page.max_cursor,
                            has_more: page.has_more,
                        };
                        let applied = self.author_drawer.apply_page(drawer_page);
                        self.handle_author_drawer_locate_after_page(applied);
                        if self.mode == ViewMode::AuthorDrawerPlayer {
                            if self.author_drawer.pending_advance && applied > 0 {
                                self.author_drawer.pending_advance = false;
                                self.play_author_drawer_index(old_drawer_len, 1.0);
                            } else {
                                self.prewarm_next();
                            }
                        }
                    } else if matches_drawer {
                        let old_drawer_len = self.author_drawer.posts.len();
                        let applied = self.author_drawer.apply_page(page);
                        self.handle_author_drawer_locate_after_page(applied);
                        if self.mode == ViewMode::AuthorDrawerPlayer {
                            if self.author_drawer.pending_advance && applied > 0 {
                                self.author_drawer.pending_advance = false;
                                self.play_author_drawer_index(old_drawer_len, 1.0);
                            } else {
                                self.prewarm_next();
                            }
                        }
                        continue;
                    }
                    if matches_page {
                        self.author_page.posts_loading = false;
                        self.author_page.posts_error = None;
                        let old_len = self.author_page.posts.len();
                        for item in page.items {
                            if item.id.is_empty()
                                || self.author_page.seen_post_ids.insert(item.id.clone())
                            {
                                self.author_page.posts.push(item);
                            }
                        }
                        self.author_page.max_cursor = page.max_cursor;
                        self.author_page.has_more = page.has_more;
                        if self.mode == ViewMode::AuthorPlayer
                            && self.author_page.active_tab == AuthorTab::Posts
                        {
                            if self.author_page.pending_advance
                                && self.author_page.posts.len() > old_len
                            {
                                self.author_page.pending_advance = false;
                                self.play_author_index(old_len, 1.0);
                            } else {
                                self.prewarm_next();
                            }
                        }
                    }
                }
                FetchMsg::AuthorPostsErr { sec_uid, err } => {
                    if sec_uid == self.author_drawer.sec_uid {
                        self.author_drawer.posts_loading = false;
                        self.author_drawer.pending_advance = false;
                        self.author_drawer.clear_locate();
                        self.author_drawer.posts_error = Some(err.clone());
                    }
                    if sec_uid == self.author_page.sec_uid {
                        self.author_page.posts_loading = false;
                        self.author_page.pending_advance = false;
                        eprintln!("author posts: {err}");
                        self.author_page.posts_error = Some(err);
                    }
                }
                FetchMsg::AuthorLikes { sec_uid, page } => {
                    if sec_uid == self.author_page.sec_uid {
                        let old_len = self.author_page.likes.items.len();
                        self.author_page.likes.loading = false;
                        self.author_page.likes.loaded_once = true;
                        self.author_page.likes.error = None;
                        for item in page.items {
                            if item.id.is_empty()
                                || self.author_page.likes.seen_ids.insert(item.id.clone())
                            {
                                self.author_page.likes.items.push(item);
                            }
                        }
                        self.author_page.likes.cursor = page.max_cursor;
                        self.author_page.likes.has_more = page.has_more;
                        if self.mode == ViewMode::AuthorPlayer
                            && self.author_page.active_tab == AuthorTab::Likes
                        {
                            if self.author_page.likes.pending_advance
                                && self.author_page.likes.items.len() > old_len
                            {
                                self.author_page.likes.pending_advance = false;
                                self.play_author_index(old_len, 1.0);
                            } else {
                                self.prewarm_next();
                            }
                        }
                    }
                }
                FetchMsg::AuthorLikesErr { sec_uid, err } => {
                    if sec_uid == self.author_page.sec_uid {
                        self.author_page.likes.loading = false;
                        self.author_page.likes.pending_advance = false;
                        eprintln!("author likes: {err}");
                        self.author_page.likes.error = Some(err);
                    }
                }
                FetchMsg::AuthorCollects { sec_uid, page } => {
                    if sec_uid == self.author_page.sec_uid {
                        let old_len = self.author_page.collects.items.len();
                        self.author_page.collects.loading = false;
                        self.author_page.collects.loaded_once = true;
                        self.author_page.collects.error = None;
                        for item in page.items {
                            if item.id.is_empty()
                                || self.author_page.collects.seen_ids.insert(item.id.clone())
                            {
                                self.author_page.collects.items.push(item);
                            }
                        }
                        self.author_page.collects.cursor = page.max_cursor;
                        self.author_page.collects.has_more = page.has_more;
                        if self.mode == ViewMode::AuthorPlayer
                            && self.author_page.active_tab == AuthorTab::Collects
                        {
                            if self.author_page.collects.pending_advance
                                && self.author_page.collects.items.len() > old_len
                            {
                                self.author_page.collects.pending_advance = false;
                                self.play_author_index(old_len, 1.0);
                            } else {
                                self.prewarm_next();
                            }
                        }
                    }
                }
                FetchMsg::AuthorCollectsErr { sec_uid, err } => {
                    if sec_uid == self.author_page.sec_uid {
                        self.author_page.collects.loading = false;
                        self.author_page.collects.pending_advance = false;
                        eprintln!("author collects: {err}");
                        self.author_page.collects.error = Some(err);
                    }
                }
                FetchMsg::LikedPosts { sec_uid, page } => {
                    if self.me.as_ref().is_some_and(|m| m.sec_uid == sec_uid) {
                        self.apply_collection_page(CollectionKind::Liked, page);
                    }
                }
                FetchMsg::LikedPostsErr { sec_uid, err } => {
                    if self.me.as_ref().is_some_and(|m| m.sec_uid == sec_uid) {
                        self.liked_list.loading = false;
                        self.liked_list.pending_advance = false;
                        eprintln!("liked posts: {err}");
                        self.liked_list.error = Some(err);
                    }
                }
                FetchMsg::CollectedPosts { page } => {
                    self.apply_collection_page(CollectionKind::Collected, page);
                }
                FetchMsg::CollectedPostsErr(err) => {
                    self.collected_list.loading = false;
                    self.collected_list.pending_advance = false;
                    eprintln!("collected posts: {err}");
                    self.collected_list.error = Some(err);
                }
                FetchMsg::WatchHistory { page } => {
                    self.apply_cloud_history_page(page);
                }
                FetchMsg::WatchHistoryErr(err) => {
                    self.cloud_history_list.loading = false;
                    self.cloud_history_list.pending_advance = false;
                    eprintln!("watch history: {err}");
                    self.cloud_history_list.error = Some(err);
                }
                FetchMsg::OpenHistoryVideoOk { seq, item } => {
                    if seq != self.history_open_seq {
                        continue;
                    }
                    self.history_opening_id = None;
                    let entry = watch_history::WatchHistoryEntry::from_feed_item(&item);
                    if self.watch_history.record(entry) {
                        self.watch_history_writer.schedule(&self.watch_history);
                    }
                    self.open_direct_video(item);
                }
                FetchMsg::OpenHistoryVideoErr { seq, aweme_id, err } => {
                    if seq != self.history_open_seq {
                        continue;
                    }
                    self.history_opening_id = None;
                    eprintln!("open history video ({aweme_id}): {err}");
                    self.show_toast("无法打开该历史视频（可能已被作者删除或设为私密）");
                }
                FetchMsg::FollowFeed { page } => {
                    self.apply_following_page(page);
                }
                FetchMsg::FollowFeedErr(err) => {
                    self.following_list.loading = false;
                    self.following_list.pending_advance = false;
                    eprintln!("follow feed: {err}");
                    self.following_list.error = Some(err);
                }
                FetchMsg::MixPosts {
                    mix_id,
                    seq,
                    mode,
                    page,
                } => {
                    if mix_id == self.mix_state.mix_id && seq == self.mix_state.request_seq {
                        let in_mix_player = self.mode == ViewMode::MixPlayer;
                        let old_len = self.mix_state.items.len();
                        let added = self.mix_state.apply_page(mode, page, in_mix_player);

                        let target_found = self
                            .mix_state
                            .locate_target_id
                            .as_deref()
                            .is_some_and(|id| self.mix_state.position_of_id(id).is_some());
                        if target_found {
                            self.mix_state.locate_target_id = None;
                            self.mix_state.locate_fallback_steps = 0;
                            self.mix_state.scroll_to_current = true;
                        } else if self.mix_state.should_step_back_for_locate() {
                            self.mix_state.locate_fallback_steps -= 1;
                            self.request_earlier_mix();
                        } else if self.mix_state.locate_target_id.is_some() {
                            self.mix_state.locate_target_id = None;
                            self.mix_state.locate_fallback_steps = 0;
                        }

                        if in_mix_player {
                            let cur_pos = self
                                .mix_state
                                .playing_item
                                .as_ref()
                                .and_then(|p| self.mix_state.position_of_id(&p.id));
                            if self.mix_state.pending_advance {
                                if let Some(pos) = cur_pos {
                                    if pos + 1 < self.mix_state.items.len() {
                                        self.mix_state.pending_advance = false;
                                        self.play_mix_index(pos + 1, 1.0);
                                    } else if !self.mix_state.has_more && !self.mix_state.is_busy()
                                    {
                                        self.mix_state.pending_advance = false;
                                        self.show_toast("已经是合集最后一集了");
                                    }
                                } else if matches!(mode, MixFetchMode::Append)
                                    && self.mix_state.items.len() > old_len
                                {
                                    self.mix_state.pending_advance = false;
                                    self.play_mix_index(old_len, 1.0);
                                }
                            } else if self.mix_state.pending_prev {
                                if let Some(pos) = cur_pos {
                                    if pos > 0 {
                                        self.mix_state.pending_prev = false;
                                        self.play_mix_index(pos - 1, -1.0);
                                    } else if self.mix_state.start_cursor == 0
                                        && !self.mix_state.is_busy()
                                    {
                                        self.mix_state.pending_prev = false;
                                        self.show_toast("已经是合集第一集了");
                                    }
                                } else if added > 0 && self.mix_state.index > 0 {
                                    self.mix_state.pending_prev = false;
                                    self.play_mix_index(self.mix_state.index - 1, -1.0);
                                } else if self.mix_state.start_cursor == 0
                                    && !self.mix_state.is_busy()
                                {
                                    self.mix_state.pending_prev = false;
                                    self.show_toast("已经是合集第一集了");
                                }
                            } else {
                                self.prewarm_next();
                            }
                        }
                    }
                }
                FetchMsg::MixPostsErr {
                    mix_id,
                    seq,
                    mode,
                    err,
                } => {
                    if mix_id == self.mix_state.mix_id && seq == self.mix_state.request_seq {
                        match mode {
                            MixFetchMode::Append => self.mix_state.loading = false,
                            MixFetchMode::Prepend { .. } => self.mix_state.loading_earlier = false,
                        }
                        self.mix_state.pending_advance = false;
                        self.mix_state.pending_prev = false;
                        self.mix_state.locate_target_id = None;
                        self.mix_state.locate_fallback_steps = 0;
                        eprintln!("mix posts: {err}");
                        self.mix_state.error = Some(err);
                    }
                }
                FetchMsg::DanmakuWindow {
                    aweme_id,
                    start_ms,
                    items,
                } => {
                    self.danmaku_overlay.ingest_window(&aweme_id, start_ms, items);
                }
                FetchMsg::DanmakuErr {
                    aweme_id,
                    start_ms,
                    err,
                } => {
                    eprintln!("danmaku ({aweme_id} @{start_ms}ms): {err}");
                    self.danmaku_overlay.mark_window_failed(&aweme_id, start_ms);
                }
                FetchMsg::Emojis(map) => {
                    self.emojis = map;
                }
                FetchMsg::EmojisErr(err) => {
                    eprintln!("emojis: {err}");
                }
                FetchMsg::JumpOk { seq, outcome } => {
                    if seq != self.jump_modal.req_seq {
                        continue;
                    }
                    self.jump_modal.submitting = false;
                    self.jump_modal.error = None;
                    match outcome {
                        douyin::JumpOutcome::Video(item) => {
                            let label = if item.author.is_empty() {
                                "已打开分享视频".to_owned()
                            } else {
                                format!("已直达 @{} 的视频", item.author)
                            };
                            self.record_video_jump(&item);
                            self.jump_modal.open = false;
                            self.jump_modal.candidates.clear();
                            self.open_direct_video(item);
                            self.show_toast(label);
                        }
                        douyin::JumpOutcome::Author(profile) => {
                            let name = if profile.nickname.is_empty() {
                                "抖音用户".to_owned()
                            } else {
                                profile.nickname.clone()
                            };
                            self.record_author_jump(
                                &profile.sec_uid,
                                &name,
                                &profile.handle,
                                &profile.avatar,
                            );
                            self.jump_modal.open = false;
                            self.jump_modal.candidates.clear();
                            self.open_author_page(
                                profile.sec_uid.clone(),
                                name.clone(),
                                profile.avatar.clone(),
                            );
                            self.show_toast(format!("已进入 @{name} 的主页"));
                        }
                        douyin::JumpOutcome::UserCandidates { query, users } => {
                            self.jump_modal.candidates_query = query;
                            self.jump_modal.candidates = users;
                        }
                    }
                }
                FetchMsg::JumpErr { seq, err } => {
                    if seq != self.jump_modal.req_seq {
                        continue;
                    }
                    self.jump_modal.submitting = false;
                    self.jump_modal.error = Some(err);
                }
                FetchMsg::RefreshVideoUrlOk { item: fresh } => {
                    self.stream_recovery.fetching_detail = false;
                    self.apply_refreshed_video_urls(&fresh);
                    if self.current().is_some_and(|c| c.id == fresh.id) {
                        if let Some(alb) = &fresh.album {
                            if !alb.music_url.is_empty()
                                && (self.album_play.music_url != alb.music_url
                                    || self
                                        .album_audio
                                        .as_ref()
                                        .is_some_and(mpv_player::Player::has_stream_error))
                            {
                                let loudness_enabled = fresh.loudness.is_some();
                                let paused = self.album_play.paused;
                                let muted = self.muted;
                                let volume = self.volume;
                                let loudness = fresh.loudness;
                                let audio = self.ensure_album_audio();
                                audio.load_at(
                                    &fresh.id,
                                    &alb.music_url,
                                    0.0,
                                    paused,
                                    muted,
                                    volume,
                                    1.0,
                                    true,
                                    loudness_enabled,
                                    loudness,
                                );
                                self.album_play.music_url = alb.music_url.clone();
                            }
                            if !self.mode.is_grid() && !self.listen_mode && !alb.photos.is_empty() {
                                let cur_idx = self.album_play.index.min(alb.photos.len() - 1);
                                if let Some(ph) = alb.photos.get(cur_idx) {
                                    if ph.is_live() {
                                        let candidates = ph.live_candidate_urls();
                                        let chosen = candidates
                                            .iter()
                                            .find(|u| !self.stream_recovery.tried_urls.contains(**u))
                                            .or_else(|| candidates.first())
                                            .copied()
                                            .unwrap_or(ph.live_video_url.as_str())
                                            .to_owned();
                                        if !chosen.is_empty() {
                                            let clip_muted = self.muted || !alb.music_url.is_empty();
                                            let seq = self.player.load_at(
                                                &fresh.id,
                                                &chosen,
                                                0.0,
                                                self.album_play.paused,
                                                clip_muted,
                                                self.volume,
                                                1.0,
                                                true,
                                                false,
                                                None,
                                            );
                                            self.current_load_seq = seq;
                                            self.album_play.live_seq = seq;
                                            self.album_play.live_source_url =
                                                ph.live_video_url.clone();
                                            self.album_play.live_url = chosen;
                                            self.album_play.live_loaded_at = Instant::now();
                                            self.album_play.live_failed = false;
                                            self.album_play.live_eof_retries = 0;
                                            self.album_play.live_paused = self.album_play.paused;
                                            self.album_play.live_muted = clip_muted;
                                        }
                                    }
                                }
                            }
                        } else {
                            let candidates = fresh.resolve_candidate_urls(&self.quality_pref);
                            let chosen = candidates
                                .iter()
                                .find(|u| !self.stream_recovery.tried_urls.contains(u.as_str()))
                                .or_else(|| candidates.first())
                                .cloned()
                                .unwrap_or_else(|| fresh.resolve_url(&self.quality_pref).0.to_owned());
                            if !chosen.is_empty() {
                                self.stream_recovery.tried_urls.insert(chosen.clone());
                                self.slide = None;
                                self.current_load_seq = self.player.load_at(
                                    &fresh.id,
                                    &chosen,
                                    self.stream_recovery.resume_pos,
                                    self.stream_recovery.resume_paused,
                                    self.muted,
                                    self.volume,
                                    self.speed,
                                    !self.auto_next,
                                    true,
                                    fresh.loudness,
                                );
                            }
                        }
                    }
                }
                FetchMsg::RefreshVideoUrlErr { aweme_id, err } => {
                    self.stream_recovery.fetching_detail = false;
                    eprintln!("refresh video url ({aweme_id}): {err}");
                    if let Some(cur) = self.current() {
                        if cur.id == aweme_id {
                            if cur.is_album() {
                                if self.album_play.live_seq != 0 && self.player.has_stream_error() {
                                    self.album_play.live_failed = true;
                                    self.player.stop();
                                    self.current_load_seq = 0;
                                    self.album_play.live_seq = 0;
                                }
                            } else {
                                self.show_toast("视频流中断，刷新链接失败");
                            }
                        }
                    }
                }
            }
        }
    }

    fn apply_collection_page(&mut self, kind: CollectionKind, page: douyin::AuthorPostsPage) {
        let (old_len, new_len, pending_advance) = {
            let list = self.collection_mut(kind);
            list.loading = false;
            list.loaded_once = true;
            list.error = None;
            let old_len = list.items.len();
            for item in page.items {
                if item.id.is_empty() || list.seen_ids.insert(item.id.clone()) {
                    list.items.push(item);
                }
            }
            list.cursor = page.max_cursor;
            list.has_more = page.has_more;
            (old_len, list.items.len(), list.pending_advance)
        };
        if self.mode == ViewMode::CollectionPlayer(kind) {
            if pending_advance && new_len > old_len {
                self.collection_mut(kind).pending_advance = false;
                self.play_collection_index(kind, old_len, 1.0);
            } else {
                self.prewarm_next();
            }
        }
    }

    fn close_control_popovers(&mut self) {
        self.speed_open = false;
        self.quality_open = false;
        self.volume_open = false;
        self.danmaku_open = false;
    }

    fn any_control_popover_open(&self) -> bool {
        self.speed_open || self.quality_open || self.volume_open || self.danmaku_open
    }

    fn toggle_danmaku(&mut self) {
        self.settings.danmaku.enabled = !self.settings.danmaku.enabled;
        self.settings_writer.schedule(&self.settings);
        self.show_toast(if self.settings.danmaku.enabled {
            "弹幕：已开启 (D)"
        } else {
            "弹幕：已关闭 (D)"
        });
    }

    fn sync_danmaku_fetches(&mut self, status: mpv_player::Status) {
        let Some(item) = self.current() else {
            self.danmaku_overlay.clear();
            return;
        };
        let aweme_id = item.id.clone();
        let duration_ms = item.duration_ms;
        self.danmaku_overlay.reset_for_video(&aweme_id, duration_ms);
        let windows = self.danmaku_overlay.next_windows_to_fetch(
            status.pos,
            status.dur,
            self.settings.danmaku.enabled,
        );
        let effective_dur_ms = if status.dur > 0.5 {
            (status.dur * 1000.0).round() as u64
        } else {
            duration_ms
        };
        for (start_ms, end_ms) in windows {
            let _ = self.fetcher.send(FetchReq::Danmaku {
                aweme_id: aweme_id.clone(),
                duration_ms: effective_dur_ms,
                start_ms,
                end_ms,
            });
        }
    }

    fn poll_downloads(&mut self) {
        for ev in self.downloads.poll() {
            match ev {
                download::DownloadEvent::Done { path, quality, .. } => {
                    let fname = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("视频.mp4");
                    let short: String = fname.chars().take(28).collect();
                    let suffix = if fname.chars().count() > 28 { "…" } else { "" };
                    self.show_toast(format!(
                        "已下载（{quality}）：{short}{suffix}（右键图标打开目录）"
                    ));
                }
                download::DownloadEvent::Err { err, .. } => {
                    self.show_toast(format!("下载失败：{err}"));
                }
            }
        }
    }

    fn toggle_page_fullscreen(&mut self) {
        if self.mode.is_grid() {
            return;
        }
        self.page_fullscreen = !self.page_fullscreen;
        if self.page_fullscreen {
            self.comments.open = false;
            self.close_control_popovers();
            self.show_toast("页面全屏 · 按 Esc / Y 或移至底部退出");
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn persist_audio_settings(&mut self) {
        self.settings.volume = self.volume;
        self.settings.muted = self.muted;
        self.settings_writer.schedule(&self.settings);
    }

    fn set_volume(&mut self, volume: f64) {
        let next_vol = volume.clamp(0.0, 100.0);
        let next_muted = next_vol <= 0.5;
        let changed = (self.volume - next_vol).abs() > 0.01 || self.muted != next_muted;
        self.volume = next_vol;
        self.muted = next_muted;
        let has_album_music = !self.album_play.music_url.is_empty();
        if self.album_play.live_seq != 0 {
            let clip_muted = self.muted || has_album_music;
            self.player.set_muted(clip_muted);
            self.player.set_volume(self.volume);
            self.album_play.live_muted = clip_muted;
        } else {
            self.player.set_muted(self.muted);
            self.player.set_volume(self.volume);
        }
        if has_album_music {
            if let Some(audio) = self.album_audio.as_mut() {
                audio.set_muted(self.muted);
                audio.set_volume(self.volume);
            }
        }
        if changed {
            self.persist_audio_settings();
        }
    }

    fn toggle_muted(&mut self, show_toast: bool) {
        let has_album_music = !self.album_play.music_url.is_empty();
        if self.muted && self.volume < 1.0 {
            self.volume = 50.0;
            self.player.set_volume(self.volume);
            if has_album_music {
                if let Some(audio) = self.album_audio.as_mut() {
                    audio.set_volume(self.volume);
                }
            }
        }
        self.muted = !self.muted;
        if self.album_play.live_seq != 0 {
            let clip_muted = self.muted || has_album_music;
            self.player.set_muted(clip_muted);
            self.album_play.live_muted = clip_muted;
        } else {
            self.player.set_muted(self.muted);
        }
        if has_album_music {
            if let Some(audio) = self.album_audio.as_mut() {
                audio.set_muted(self.muted);
            }
        }
        self.persist_audio_settings();
        if show_toast {
            self.show_toast(if self.muted { "已静音" } else { "已取消静音" });
        }
    }

    fn toggle_auto_next(&mut self) {
        self.auto_next = !self.auto_next;
        self.settings.auto_next = self.auto_next;
        self.settings_writer.schedule(&self.settings);
        let is_album = self.current().is_some_and(douyin::FeedItem::is_album);
        self.player.set_loop(is_album || !self.auto_next);
        self.show_toast(if self.auto_next {
            "连播：已开启"
        } else {
            "连播：已关闭（单条循环）"
        });
    }

    fn set_speed(&mut self, sp: f64) {
        self.speed = sp;
        if !self.current().is_some_and(douyin::FeedItem::is_album) {
            self.player.set_speed(sp);
        }
        self.show_toast(format!("倍速：{}x", format_speed(sp)));
    }

    fn set_quality(&mut self, pref: &str) {
        self.quality_pref = pref.to_owned();
        self.settings.quality_pref = self.quality_pref.clone();
        self.settings_writer.schedule(&self.settings);
        if let Some(item) = self.current().cloned() {
            if item.is_album() {
                self.prewarm_next();
                self.show_toast(format!("默认清晰度：{pref}"));
                return;
            }
            let (url, label) = item.resolve_url(&self.quality_pref);
            let url = url.to_owned();
            let label = label.to_owned();
            if self.player.current_url() != url {
                let st = self.player.status();
                let start_pos = if st.pos > 0.2 { st.pos } else { 0.0 };
                self.slide = None;
                self.current_load_seq = self.player.load_at(
                    &item.id,
                    &url,
                    start_pos,
                    st.paused,
                    self.muted,
                    self.volume,
                    self.speed,
                    !self.auto_next,
                    true,
                    item.loudness,
                );
            }
            self.prewarm_next();
            self.show_toast(format!("清晰度：{label}"));
        } else {
            self.show_toast(format!("默认清晰度：{pref}"));
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context, pointer_in_comments: bool) {
        let text_focused = ctx.egui_wants_keyboard_input();
        if ctx.input(|i| i.key_pressed(egui::Key::F8)) {
            self.diagnostics_open = !self.diagnostics_open;
        }
        if self.diagnostics_open {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.diagnostics_open = false;
            }
            // Scrolling/selecting diagnostic logs must not switch videos.
            return;
        }

        let (
            down,
            up,
            space,
            left,
            right,
            mute,
            page_full_key,
            full_key,
            clean_key,
            danmaku_key,
            jump_key,
            open_local_key,
            esc,
            wheel_line,
            wheel_px,
        ) = ctx.input(|i| {
            let mut line_y = 0.0f32;
            let mut px_y = 0.0f32;
            for ev in &i.events {
                if let egui::Event::MouseWheel { unit, delta, .. } = ev {
                    match unit {
                        egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => {
                            line_y += delta.y;
                        }
                        egui::MouseWheelUnit::Point => {
                            px_y += delta.y;
                        }
                    }
                }
            }
            if line_y == 0.0 && px_y == 0.0 && i.smooth_scroll_delta.y != 0.0 {
                px_y = i.smooth_scroll_delta.y;
            }
            (
                i.key_pressed(egui::Key::ArrowDown) || i.key_pressed(egui::Key::J),
                i.key_pressed(egui::Key::ArrowUp) || i.key_pressed(egui::Key::K),
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::M),
                i.key_pressed(egui::Key::Y),
                i.key_pressed(egui::Key::F) || i.key_pressed(egui::Key::F11),
                i.key_pressed(egui::Key::C),
                i.key_pressed(egui::Key::D),
                i.modifiers.command && i.key_pressed(egui::Key::K),
                i.modifiers.command && i.key_pressed(egui::Key::O),
                i.key_pressed(egui::Key::Escape),
                line_y,
                px_y,
            )
        });

        if open_local_key && !self.login_modal.open && self.lightbox_url.is_none() {
            self.notice_modal_open = false;
            self.jump_modal.open = false;
            self.spawn_pick_local_files();
            return;
        }

        if jump_key && !self.login_modal.open && self.lightbox_url.is_none() {
            self.notice_modal_open = false;
            if self.jump_modal.open {
                self.jump_modal.open = false;
            } else {
                self.open_jump_modal();
            }
            return;
        }

        if esc {
            if self.lightbox_url.is_some() {
                self.lightbox_url = None;
            } else if self.notice_modal_open {
                self.notice_modal_open = false;
            } else if self.jump_modal.open {
                self.jump_modal.open = false;
            } else if self.login_modal.open {
                if !self.login_modal.submitting {
                    self.close_login_modal();
                }
            } else if self.account_menu_open {
                self.account_menu_open = false;
            } else if self.any_control_popover_open() {
                self.close_control_popovers();
            } else if self.page_fullscreen {
                self.page_fullscreen = false;
            } else if self.comments.open {
                self.comments.open = false;
            } else if self.mode == ViewMode::Following {
                self.return_to_feed();
            } else if self.mode == ViewMode::AuthorPlayer {
                self.return_to_author_grid();
            } else if self.mode == ViewMode::AuthorDrawerPlayer {
                self.return_from_author_drawer();
            } else if let ViewMode::CollectionPlayer(kind) = self.mode {
                self.return_to_collection_grid(kind);
            } else if self.mode == ViewMode::HistoryPlayer {
                self.return_to_history_grid();
            } else if self.mode == ViewMode::MixPlayer {
                self.return_from_mix();
            } else if self.mode == ViewMode::DirectPlayer {
                self.return_from_direct();
            } else if self.mode == ViewMode::LocalPlayer {
                self.return_from_local();
            } else if self.mode.is_grid() {
                self.return_to_feed();
            } else if self.fullscreen {
                self.toggle_fullscreen(ctx);
            }
        }

        // Suppress player hotkeys/wheel while modal, lightbox, or grid views are active.
        if self.lightbox_url.is_some()
            || self.notice_modal_open
            || self.jump_modal.open
            || self.login_modal.open
            || self.account_menu_open
            || self.mode.is_grid()
        {
            return;
        }

        if !text_focused {
            if down {
                self.next();
            }
            if up {
                self.prev();
            }
            if space {
                self.toggle_playback();
            }
            if left {
                if self.current().is_some_and(douyin::FeedItem::is_album) {
                    self.step_album_photo(-1);
                } else {
                    self.player.seek_relative(-5.0);
                }
            }
            if right {
                if self.current().is_some_and(douyin::FeedItem::is_album) {
                    self.step_album_photo(1);
                } else {
                    self.player.seek_relative(5.0);
                }
            }
            if mute {
                self.toggle_muted(true);
            }
            if page_full_key {
                self.toggle_page_fullscreen();
            }
            if full_key {
                self.toggle_fullscreen(ctx);
            }
            if clean_key {
                self.clear_mode = !self.clear_mode;
                self.show_toast(if self.clear_mode { "已开启清屏" } else { "已退出清屏" });
            }
            if danmaku_key && self.mode != ViewMode::LocalPlayer {
                self.toggle_danmaku();
            }
        }

        if !self.any_control_popover_open() && !pointer_in_comments {
            let cooling = self
                .last_wheel_switch
                .is_some_and(|t| t.elapsed() < WHEEL_COOLDOWN);
            if !cooling {
                if wheel_line < -0.05 {
                    self.last_wheel_switch = Some(Instant::now());
                    self.scroll = 0.0;
                    self.next();
                } else if wheel_line > 0.05 {
                    self.last_wheel_switch = Some(Instant::now());
                    self.scroll = 0.0;
                    self.prev();
                } else if wheel_px != 0.0 {
                    self.scroll += wheel_px;
                    if self.scroll <= -40.0 {
                        self.last_wheel_switch = Some(Instant::now());
                        self.scroll = 0.0;
                        self.next();
                    } else if self.scroll >= 40.0 {
                        self.last_wheel_switch = Some(Instant::now());
                        self.scroll = 0.0;
                        self.prev();
                    }
                }
            } else {
                self.scroll = 0.0;
            }
        }
    }

    fn draw_top_bar(&mut self, ui: &mut egui::Ui, bar_rect: Rect) {
        let painter = ui.painter().clone();
        painter.rect_filled(bar_rect, 0.0, Color32::BLACK);

        // Merged borderless title bar: dragging empty space moves window,
        // double-clicking toggles maximize. Placed first so child controls win hit-testing.
        let drag_rect = Rect::from_min_max(
            Pos2::new(bar_rect.left() + 6.0, bar_rect.top() + 4.0),
            Pos2::new(bar_rect.right() - 122.0, bar_rect.bottom()),
        );
        let title_resp = ui.interact(
            drag_rect,
            ui.make_persistent_id("merged_title_drag"),
            Sense::click_and_drag(),
        );
        if title_resp.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if title_resp.double_clicked() {
            let maximized = ui
                .ctx()
                .input(|i| i.viewport().maximized.unwrap_or(false));
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        }

        // Left: either back button + author title, or brand mark + title + feed counter
        if self.mode != ViewMode::Feed {
            let back_rect = Rect::from_min_size(
                Pos2::new(bar_rect.left() + 16.0, bar_rect.center().y - 15.0),
                Vec2::new(82.0, 30.0),
            );
            let back_resp =
                ui.interact(back_rect, ui.make_persistent_id("top_back_btn"), Sense::click());
            if back_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            painter.rect_filled(
                back_rect,
                CornerRadius::same(15),
                if back_resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 14)
                },
            );
            ui_icons::draw_back(
                &painter,
                Pos2::new(back_rect.left() + 18.0, back_rect.center().y),
                14.0,
                Color32::WHITE,
            );
            let back_label = match self.mode {
                ViewMode::AuthorPlayer => "TA的主页",
                ViewMode::AuthorDrawerPlayer => {
                    if self.author_drawer.return_mode == Some(ViewMode::Feed)
                        || self.author_drawer.return_mode.is_none()
                    {
                        "返回推荐"
                    } else {
                        "返回上页"
                    }
                }
                ViewMode::CollectionPlayer(CollectionKind::Liked) => "我的喜欢",
                ViewMode::CollectionPlayer(CollectionKind::Collected) => "我的收藏",
                ViewMode::HistoryPlayer => "观看历史",
                ViewMode::DirectPlayer
                    if self.direct_return_mode == Some(ViewMode::HistoryGrid) =>
                {
                    "观看历史"
                }
                ViewMode::MixPlayer | ViewMode::DirectPlayer => "返回上页",
                ViewMode::LocalPlayer => {
                    if self.local_player.return_mode == Some(ViewMode::Feed)
                        || self.local_player.return_mode.is_none()
                    {
                        "返回推荐"
                    } else {
                        "返回上页"
                    }
                }
                ViewMode::Following
                | ViewMode::AuthorGrid
                | ViewMode::CollectionGrid(_)
                | ViewMode::HistoryGrid
                | ViewMode::Feed => "返回推荐",
            };
            painter.text(
                Pos2::new(back_rect.left() + 30.0, back_rect.center().y),
                Align2::LEFT_CENTER,
                back_label,
                FontId::proportional(12.0),
                Color32::from_rgba_unmultiplied(255, 255, 255, 230),
            );
            if back_resp.clicked() {
                match self.mode {
                    ViewMode::AuthorPlayer => self.return_to_author_grid(),
                    ViewMode::AuthorDrawerPlayer => self.return_from_author_drawer(),
                    ViewMode::CollectionPlayer(kind) => self.return_to_collection_grid(kind),
                    ViewMode::HistoryPlayer => self.return_to_history_grid(),
                    ViewMode::MixPlayer => self.return_from_mix(),
                    ViewMode::DirectPlayer => self.return_from_direct(),
                    ViewMode::LocalPlayer => self.return_from_local(),
                    _ => self.return_to_feed(),
                }
            }

            let author_heading = match self.mode {
                ViewMode::Following => {
                    if self.following_list.items.is_empty() {
                        "关注页信息流".to_owned()
                    } else {
                        format!("关注 · 第 {} 条", self.following_list.index + 1)
                    }
                }
                ViewMode::AuthorGrid => format!("@{} 的主页", self.author_page.display_name()),
                ViewMode::AuthorPlayer => format!(
                    "@{} · {} · 第 {} 条",
                    self.author_page.display_name(),
                    self.author_page.active_tab.label(),
                    self.author_page.active_index() + 1
                ),
                ViewMode::AuthorDrawerPlayer => format!(
                    "@{} · TA的作品 · 第 {} 条",
                    self.author_drawer.display_name(),
                    self.author_drawer.index + 1
                ),
                ViewMode::CollectionGrid(kind) => kind.title().to_owned(),
                ViewMode::CollectionPlayer(kind) => format!(
                    "{} · 第 {} 条",
                    kind.title(),
                    self.collection(kind).index + 1
                ),
                ViewMode::HistoryGrid => "观看历史".to_owned(),
                ViewMode::HistoryPlayer => {
                    format!("云端历史 · 第 {} 条", self.cloud_history_list.index + 1)
                }
                ViewMode::MixPlayer => {
                    let ep = self
                        .current()
                        .and_then(|it| it.mix.as_ref())
                        .map(|m| m.episode)
                        .filter(|&e| e > 0)
                        .unwrap_or_else(|| self.mix_state.episode_number_at(self.mix_state.index));
                    format!("合集 · {} · 第 {} 集", self.mix_state.name, ep)
                }
                ViewMode::DirectPlayer => {
                    let who = self
                        .direct_video
                        .as_ref()
                        .map(|v| v.author.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("抖音用户");
                    format!("链接直达 · @{who}")
                }
                ViewMode::LocalPlayer => {
                    if self.local_player.items.is_empty() {
                        "本地播放".to_owned()
                    } else {
                        let short_src = if self.local_player.source_label.chars().count() > 14 {
                            format!(
                                "{}…",
                                self.local_player
                                    .source_label
                                    .chars()
                                    .take(14)
                                    .collect::<String>()
                            )
                        } else {
                            self.local_player.source_label.clone()
                        };
                        format!(
                            "本地 · {short_src} · {} / {}",
                            self.local_player.index + 1,
                            self.local_player.items.len()
                        )
                    }
                }
                ViewMode::Feed => String::new(),
            };
            let heading_galley = painter.layout_no_wrap(
                author_heading,
                FontId::proportional(14.5),
                Color32::from_rgba_unmultiplied(255, 255, 255, 235),
            );
            let heading_w = heading_galley.size().x;
            painter.galley(
                Pos2::new(
                    back_rect.right() + 14.0,
                    bar_rect.center().y - heading_galley.size().y * 0.5,
                ),
                heading_galley,
                Color32::WHITE,
            );
            if self.mode == ViewMode::LocalPlayer && bar_rect.width() >= 760.0 {
                let mut px = back_rect.right() + 14.0 + heading_w + 12.0;
                let max_x = bar_rect.right() - 400.0;
                let actions = [
                    ("top_local_open_files", "选文件", 54.0_f32, "选择本地视频/音频文件 (Ctrl+O)", 0u8),
                    ("top_local_open_folder", "选文件夹", 64.0_f32, "选择文件夹扫描视频", 1u8),
                    ("top_local_open_dl", "下载目录", 64.0_f32, "打开系统「下载」目录（按最新排序）", 2u8),
                ];
                for (id_s, label, w, tip, act) in actions {
                    if px + w > max_x {
                        break;
                    }
                    let btn_r = Rect::from_min_size(
                        Pos2::new(px, bar_rect.center().y - 12.0),
                        Vec2::new(w, 24.0),
                    );
                    let resp = ui
                        .interact(btn_r, ui.make_persistent_id(id_s), Sense::click())
                        .on_hover_text(tip);
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    painter.rect_filled(
                        btn_r,
                        CornerRadius::same(12),
                        if resp.hovered() {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 14)
                        },
                    );
                    painter.text(
                        btn_r.center(),
                        Align2::CENTER_CENTER,
                        label,
                        FontId::proportional(11.2),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 224),
                    );
                    if resp.clicked() {
                        match act {
                            0 => self.spawn_pick_local_files(),
                            1 => self.spawn_pick_local_folder(),
                            _ => self.open_downloads_folder(),
                        }
                    }
                    px += w + 6.0;
                }
            }
            if self.mode == ViewMode::Following {
                let ref_rect = Rect::from_min_size(
                    Pos2::new(back_rect.right() + 14.0 + heading_w + 12.0, bar_rect.center().y - 12.0),
                    Vec2::new(50.0, 24.0),
                );
                let ref_resp = ui
                    .interact(ref_rect, ui.make_persistent_id("top_follow_refresh"), Sense::click())
                    .on_hover_text("刷新最新关注动态");
                if ref_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                painter.rect_filled(
                    ref_rect,
                    CornerRadius::same(12),
                    if ref_resp.hovered() {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 14)
                    },
                );
                painter.text(
                    ref_rect.center(),
                    Align2::CENTER_CENTER,
                    if self.following_list.loading { "…" } else { "刷新" },
                    FontId::proportional(11.2),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                );
                if ref_resp.clicked() && !self.following_list.loading {
                    self.request_more_following(true);
                    self.show_toast("正在刷新关注动态…");
                }
            }
        } else {
            let mark_rect = Rect::from_min_size(
                Pos2::new(bar_rect.left() + 18.0, bar_rect.center().y - 14.0),
                Vec2::splat(28.0),
            );
            if let Some(icon_tex) = &self.brand_icon {
                painter.image(
                    icon_tex.id(),
                    mark_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                ui_icons::draw_brand_mark(&painter, mark_rect);
            }

            let title_pos = Pos2::new(mark_rect.right() + 9.0, bar_rect.center().y);
            let title_galley = painter.layout_no_wrap(
                "simpleDouyin".to_owned(),
                FontId::proportional(15.5),
                Color32::from_rgba_unmultiplied(255, 255, 255, 240),
            );
            let title_w = title_galley.size().x;
            painter.galley(
                Pos2::new(title_pos.x, title_pos.y - title_galley.size().y * 0.5),
                title_galley,
                Color32::WHITE,
            );

            let count_text = if self.items.is_empty() {
                if self.fetching {
                    "加载中…".to_owned()
                } else {
                    "推荐流".to_owned()
                }
            } else {
                format!("第 {} 条", self.feed_offset + self.index + 1)
            };
            let badge_galley = painter.layout_no_wrap(
                count_text,
                FontId::proportional(11.5),
                Color32::from_rgba_unmultiplied(255, 255, 255, 160),
            );
            let badge_rect = Rect::from_min_size(
                Pos2::new(title_pos.x + title_w + 10.0, bar_rect.center().y - 10.5),
                Vec2::new(badge_galley.size().x + 14.0, 21.0),
            );
            painter.rect_filled(
                badge_rect,
                CornerRadius::same(10),
                Color32::from_rgba_unmultiplied(255, 255, 255, 16),
            );
            painter.galley(
                Pos2::new(
                    badge_rect.center().x - badge_galley.size().x * 0.5,
                    badge_rect.center().y - badge_galley.size().y * 0.5,
                ),
                badge_galley,
                Color32::WHITE,
            );
        }

        // Far right: Native-style window controls (Minimize / Maximize / Close)
        let cy = bar_rect.center().y;
        let (min_rect, max_rect, close_rect) = window_control_rects(bar_rect.right(), cy);
        draw_window_controls(ui, &painter, min_rect, max_rect, close_rect, "win_btn", 195);

        // Hairline separator between account pill and window controls
        let div_x = min_rect.left() - 10.0;
        painter.line_segment(
            [Pos2::new(div_x, cy - 8.0), Pos2::new(div_x, cy + 8.0)],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 26)),
        );

        // Right: Account pill (logged-in avatar + nickname, or Cookie Login button)
        let right_edge = div_x - 10.0;
        let account_left = if let Some(me) = self.me.as_ref() {
            let display_name: String = if me.nickname.chars().count() > 10 {
                format!("{}…", me.nickname.chars().take(10).collect::<String>())
            } else if me.nickname.is_empty() {
                "已登录".to_owned()
            } else {
                me.nickname.clone()
            };
            let name_galley = painter.layout_no_wrap(
                display_name,
                FontId::proportional(12.0),
                Color32::from_rgba_unmultiplied(255, 255, 255, 235),
            );
            let pill_w = (32.0 + name_galley.size().x + 14.0).clamp(84.0, 180.0);
            let pill_rect = Rect::from_min_size(
                Pos2::new(right_edge - pill_w, bar_rect.center().y - 15.0),
                Vec2::new(pill_w, 30.0),
            );
            let resp = ui
                .interact(pill_rect, ui.make_persistent_id("top_account_btn"), Sense::click())
                .on_hover_text("账号与 Cookie 设置");
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            painter.rect_filled(
                pill_rect,
                CornerRadius::same(15),
                if self.account_menu_open || resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 26)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 14)
                },
            );
            painter.rect_stroke(
                pill_rect,
                CornerRadius::same(15),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 30)),
                egui::StrokeKind::Inside,
            );
            let av_rect = Rect::from_center_size(
                Pos2::new(pill_rect.left() + 15.0, pill_rect.center().y),
                Vec2::splat(22.0),
            );
            if let Some(tex) = self.images.get(&me.avatar, 128) {
                image_cache::paint_cover_image(
                    &painter,
                    av_rect,
                    CornerRadius::same(11),
                    tex,
                    Color32::WHITE,
                );
            } else {
                painter.circle_filled(av_rect.center(), 11.0, author_color(&me.nickname));
                let ch = me
                    .nickname
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_else(|| "我".into());
                painter.text(
                    av_rect.center(),
                    Align2::CENTER_CENTER,
                    ch,
                    FontId::proportional(11.0),
                    Color32::WHITE,
                );
            }
            painter.galley(
                Pos2::new(
                    av_rect.right() + 7.0,
                    pill_rect.center().y - name_galley.size().y * 0.5,
                ),
                name_galley,
                Color32::WHITE,
            );
            if resp.clicked() {
                self.account_menu_open = !self.account_menu_open;
            }
            pill_rect.left()
        } else {
            let has_saved = !self.saved_accounts.is_empty();
            let is_switching = self.switching_account.is_some();
            let btn_w = if has_saved { 96.0 } else { 92.0 };
            let login_rect = Rect::from_min_size(
                Pos2::new(right_edge - btn_w, bar_rect.center().y - 14.0),
                Vec2::new(btn_w, 28.0),
            );
            let tip = if has_saved {
                "点击快速切换已保存账号，或扫码/导入添加新账号"
            } else {
                "扫码或导入浏览器 Cookie 登录，解锁全部作品翻页、我的喜欢与收藏"
            };
            let resp = ui
                .interact(login_rect, ui.make_persistent_id("top_login_btn"), Sense::click())
                .on_hover_text(tip);
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            painter.rect_filled(
                login_rect,
                CornerRadius::same(14),
                if (has_saved && self.account_menu_open) || resp.hovered() {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 58)
                } else {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 34)
                },
            );
            painter.rect_stroke(
                login_rect,
                CornerRadius::same(14),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 130)),
                egui::StrokeKind::Inside,
            );
            let label = if is_switching {
                "切换中…"
            } else if has_saved {
                "游客 · 切号"
            } else {
                "登录 · Cookie"
            };
            painter.text(
                login_rect.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(12.0),
                Color32::from_rgba_unmultiplied(255, 255, 255, 238),
            );
            if resp.clicked() {
                if has_saved {
                    self.account_menu_open = !self.account_menu_open;
                } else {
                    self.login_modal.pending_after_login = None;
                    self.open_login_modal();
                }
            }
            login_rect.left()
        };

        // Jump / User Lookup pill button immediately to the left of the account pill
        let compact_jump = bar_rect.width() < 560.0;
        let jump_w = if compact_jump { 30.0 } else { 96.0 };
        let jump_rect = Rect::from_min_size(
            Pos2::new(account_left - 8.0 - jump_w, cy - 14.0),
            Vec2::new(jump_w, 28.0),
        );
        let jump_resp = ui
            .interact(jump_rect, ui.make_persistent_id("top_jump_btn"), Sense::click())
            .on_hover_text("粘贴抖音分享链接、视频ID、sec_uid 或输入抖音号查找用户 (Ctrl+K)");
        if jump_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        painter.rect_filled(
            jump_rect,
            CornerRadius::same(14),
            if self.jump_modal.open || jump_resp.hovered() {
                Color32::from_rgba_unmultiplied(255, 255, 255, 28)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 14)
            },
        );
        painter.rect_stroke(
            jump_rect,
            CornerRadius::same(14),
            Stroke::new(
                1.0,
                if self.jump_modal.open {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 150)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                },
            ),
            egui::StrokeKind::Inside,
        );
        let icon_center = if compact_jump {
            jump_rect.center()
        } else {
            Pos2::new(jump_rect.left() + 15.0, jump_rect.center().y)
        };
        ui_icons::draw_search(
            &painter,
            icon_center,
            13.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, 225),
        );
        if !compact_jump {
            painter.text(
                Pos2::new(jump_rect.left() + 26.0, jump_rect.center().y),
                Align2::LEFT_CENTER,
                "链接 / 找人",
                FontId::proportional(11.8),
                Color32::from_rgba_unmultiplied(255, 255, 255, 228),
            );
        }
        if jump_resp.clicked() {
            self.notice_modal_open = false;
            if self.jump_modal.open {
                self.jump_modal.open = false;
            } else {
                self.open_jump_modal();
            }
        }

        // Notice / Help pill button immediately to the left of the jump button
        let compact_notice = bar_rect.width() < 640.0;
        let notice_w = if compact_notice { 30.0 } else { 64.0 };
        let notice_rect = Rect::from_min_size(
            Pos2::new(jump_rect.left() - 8.0 - notice_w, cy - 14.0),
            Vec2::new(notice_w, 28.0),
        );
        let notice_resp = ui
            .interact(
                notice_rect,
                ui.make_persistent_id("top_notice_btn"),
                Sense::click(),
            )
            .on_hover_text("公告、应用说明与快捷键");
        if notice_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        painter.rect_filled(
            notice_rect,
            CornerRadius::same(14),
            if self.notice_modal_open || notice_resp.hovered() {
                Color32::from_rgba_unmultiplied(255, 255, 255, 28)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 14)
            },
        );
        painter.rect_stroke(
            notice_rect,
            CornerRadius::same(14),
            Stroke::new(
                1.0,
                if self.notice_modal_open {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 150)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                },
            ),
            egui::StrokeKind::Inside,
        );
        let notice_icon_center = if compact_notice {
            notice_rect.center()
        } else {
            Pos2::new(notice_rect.left() + 15.0, notice_rect.center().y)
        };
        ui_icons::draw_notice(
            &painter,
            notice_icon_center,
            13.5,
            Color32::from_rgba_unmultiplied(255, 255, 255, 225),
        );
        if !compact_notice {
            painter.text(
                Pos2::new(notice_rect.left() + 26.0, notice_rect.center().y),
                Align2::LEFT_CENTER,
                "公告",
                FontId::proportional(11.8),
                Color32::from_rgba_unmultiplied(255, 255, 255, 228),
            );
        }
        if notice_resp.clicked() {
            self.notice_modal_open = !self.notice_modal_open;
            if self.notice_modal_open {
                self.account_menu_open = false;
                self.jump_modal.open = false;
                self.close_control_popovers();
            }
        }
    }

    /// Floating vertical navigation capsule on the left (matching MyDouyin's dock).
    fn draw_dock(&mut self, ui: &mut egui::Ui, area: Rect) -> bool {
        let item_count = 7;
        let btn_size = 36.0;
        let gap = 5.0;
        let pad_y = 8.0;
        let dock_h = pad_y * 2.0 + (item_count as f32) * btn_size + ((item_count - 1) as f32) * gap;
        let dock_rect = Rect::from_center_size(
            Pos2::new(area.center().x, area.center().y),
            Vec2::new(DOCK_W, dock_h.min((area.height() - 16.0).max(1.0))),
        );

        let painter = ui.painter().clone();
        let immersive = !self.mode.is_grid();
        painter.rect_filled(dock_rect, CornerRadius::same(16), if immersive {
            Color32::from_black_alpha(70)
        } else { ui_icons::DOCK_BG });
        painter.rect_stroke(
            dock_rect,
            CornerRadius::same(16),
            Stroke::new(1.0, if immersive { Color32::from_white_alpha(18) } else { ui_icons::DOCK_BORDER }),
            egui::StrokeKind::Inside,
        );

        // Consume the entire floating capsule, including gaps between buttons,
        // so clicks here never also toggle the underlying video.
        let dock_response = ui.interact(
            dock_rect, ui.make_persistent_id("dock_surface"), Sense::click(),
        );
        let pointer_in_dock = ui.ctx().input(|i| i.pointer.interact_pos()
            .is_some_and(|pos| dock_rect.contains(pos)));
        let mut y = dock_rect.top() + pad_y;
        let cx = dock_rect.center().x;

        let dock_btn = |ui: &mut egui::Ui,
                        id_str: &str,
                        y: f32,
                        active: bool,
                        accent: bool,
                        tip: &str|
         -> (Rect, egui::Response) {
            let r = Rect::from_center_size(Pos2::new(cx, y + btn_size * 0.5), Vec2::splat(btn_size));
            let resp = ui
                .interact(r, ui.make_persistent_id(id_str), Sense::click())
                .on_hover_text(tip);
            let hovered = resp.hovered();
            if hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let bg = if active {
                if accent {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 42)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 32)
                }
            } else if hovered {
                Color32::from_rgba_unmultiplied(255, 255, 255, 18)
            } else {
                Color32::TRANSPARENT
            };
            if bg != Color32::TRANSPARENT {
                ui.painter().rect_filled(r, CornerRadius::same(11), bg);
            }
            (r, resp)
        };

        // 1. Recommend feed
        let in_feed = self.mode == ViewMode::Feed;
        let (r, resp) = dock_btn(ui, "dock_feed", y, in_feed, false, "推荐流");
        ui_icons::draw_starburst(
            ui.painter(),
            r.center(),
            18.0,
            if in_feed {
                Color32::WHITE
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 185)
            },
        );
        if resp.clicked() {
            if !in_feed {
                self.return_to_feed();
            } else if !self.items.is_empty() && self.index > 0 {
                self.play_feed_index(0, -1.0);
                self.show_toast("回到第一条推荐");
            }
        }
        y += btn_size + gap;

        // 2. Following feed (关注)
        let in_following = self.mode == ViewMode::Following;
        let (r, resp) = dock_btn(ui, "dock_following", y, in_following, true, "关注页信息流");
        ui_icons::draw_following(
            ui.painter(),
            r.center(),
            19.0,
            if in_following {
                ui_icons::ACCENT
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 195)
            },
        );
        if resp.clicked() {
            if !in_following {
                self.open_following();
            } else if !self.following_list.items.is_empty() && self.following_list.index > 0 {
                self.play_following_index(0, -1.0);
                self.show_toast("回到最新一条关注动态");
            } else if !self.following_list.loading {
                self.request_more_following(true);
                self.show_toast("正在刷新关注动态…");
            }
        }
        y += btn_size + gap;

        // 3. My Likes (我的喜欢)
        let in_liked = matches!(
            self.mode,
            ViewMode::CollectionGrid(CollectionKind::Liked)
                | ViewMode::CollectionPlayer(CollectionKind::Liked)
        );
        let (r, resp) = dock_btn(ui, "dock_liked", y, in_liked, true, "我的喜欢");
        ui_icons::paint_icon(
            ui.painter(),
            &self.icons.heart,
            r.center(),
            19.0,
            if in_liked {
                ui_icons::ACCENT
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 195)
            },
            false,
        );
        if resp.clicked() {
            self.open_collection(CollectionKind::Liked);
        }
        y += btn_size + gap;

        // 4. My Collects (我的收藏)
        let in_collected = matches!(
            self.mode,
            ViewMode::CollectionGrid(CollectionKind::Collected)
                | ViewMode::CollectionPlayer(CollectionKind::Collected)
        );
        let (r, resp) = dock_btn(ui, "dock_collected", y, in_collected, true, "我的收藏");
        ui_icons::paint_icon(
            ui.painter(),
            &self.icons.star,
            r.center(),
            20.0,
            if in_collected {
                Color32::from_rgb(0xff, 0xc8, 0x3d)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 195)
            },
            false,
        );
        if resp.clicked() {
            self.open_collection(CollectionKind::Collected);
        }
        y += btn_size + gap;

        // 5. Watch History (观看历史: 本地 + 云端双 Tab)
        let in_history = matches!(self.mode, ViewMode::HistoryGrid | ViewMode::HistoryPlayer);
        let (r, resp) = dock_btn(ui, "dock_history", y, in_history, true, "观看历史");
        ui_icons::draw_history(
            ui.painter(),
            r.center(),
            18.5,
            if in_history {
                ui_icons::ACCENT
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 195)
            },
        );
        if resp.clicked() {
            self.open_history(None);
        }
        y += btn_size + gap;

        // 6. Local video player (本地视频)
        let in_local = self.mode == ViewMode::LocalPlayer;
        let (r, resp) = dock_btn(
            ui,
            "dock_local",
            y,
            in_local,
            true,
            "本地视频（支持拖拽文件/文件夹或 Ctrl+O）",
        );
        ui_icons::draw_local_folder(
            ui.painter(),
            r.center(),
            19.0,
            if in_local {
                ui_icons::ACCENT
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 195)
            },
        );
        if resp.clicked() {
            if !in_local {
                self.open_local_mode();
            } else if self.local_player.items.is_empty() {
                self.spawn_pick_local_files();
            } else {
                self.comments.open = !self.comments.open;
                if self.comments.open {
                    self.local_player.scroll_to_current = true;
                }
            }
        }
        y += btn_size + gap;

        // 7. Listen mode (听抖音)
        let (r, resp) = dock_btn(ui, "dock_listen", y, self.listen_mode, true, "听抖音（仅音频）");
        ui_icons::paint_icon(
            ui.painter(),
            &self.icons.headphones,
            r.center(),
            19.0,
            if self.listen_mode {
                ui_icons::ACCENT
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 195)
            },
            false,
        );
        if resp.clicked() {
            self.listen_mode = !self.listen_mode;
            self.show_toast(if self.listen_mode {
                "听抖音模式：后台继续播放音频"
            } else {
                "已恢复视频画面"
            });
        }
        pointer_in_dock || dock_response.clicked()
    }

    /// Guest-mode UP 主主页 (profile header + responsive works grid).
    fn draw_author_grid(&mut self, ui: &mut egui::Ui, area: Rect) {
        let radius = if self.fullscreen {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(12)
        };
        let bg_painter = ui.painter().clone();
        bg_painter.rect_filled(area, radius, Color32::from_rgb(0x0b, 0x0c, 0x10));
        if !self.fullscreen {
            bg_painter.rect_stroke(
                area,
                radius,
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                egui::StrokeKind::Inside,
            );
        }

        let inner_rect = area.shrink2(Vec2::new(8.0, 6.0));
        let mut clicked_post: Option<usize> = None;
        let mut clicked_tab: Option<AuthorTab> = None;
        let mut want_more = false;
        let mut want_retry_profile = false;
        let mut want_login = false;
        let logged_in = self.me.is_some();
        let is_self = self.is_viewing_own_author_page();
        let likes_public = self.author_likes_public();
        let profile_loaded = self.author_page.profile.is_some();
        let active_tab = self.author_page.active_tab;

        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner_rect));
        egui::ScrollArea::vertical()
            .id_salt("author_page_scroll")
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                ui.add_space(16.0);

                // --- Profile Header (modeled on MyDouyin's profileHeader) ---
                ui.horizontal_top(|ui| {
                    ui.add_space(20.0);
                    let (av_rect, _) = ui.allocate_exact_size(Vec2::splat(72.0), Sense::hover());
                    let av_c = av_rect.center();
                    let name = self.author_page.display_name().to_owned();
                    let avatar_url = self.author_page.display_avatar().to_owned();
                    if let Some(tex) = self.images.get(&avatar_url, 128) {
                        image_cache::paint_cover_image(
                            ui.painter(),
                            av_rect,
                            CornerRadius::same(36),
                            tex,
                            Color32::WHITE,
                        );
                    } else {
                        ui.painter().circle_filled(av_c, 36.0, author_color(&name));
                        let ch = name
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_else(|| "抖".into());
                        ui.painter().text(
                            av_c,
                            Align2::CENTER_CENTER,
                            ch,
                            FontId::proportional(30.0),
                            Color32::WHITE,
                        );
                    }
                    ui.painter().circle_stroke(
                        av_c,
                        36.0,
                        Stroke::new(2.0, Color32::from_rgba_unmultiplied(255, 255, 255, 180)),
                    );

                    ui.add_space(16.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 7.0;
                        ui.label(
                            egui::RichText::new(&name)
                                .font(FontId::proportional(21.0))
                                .strong()
                                .color(Color32::WHITE),
                        );

                        if let Some(p) = &self.author_page.profile {
                            // Counts row: 关注 / 粉丝 / 获赞 / 作品
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 18.0;
                                for (label, num) in [
                                    ("关注", p.following),
                                    ("粉丝", p.followers),
                                    ("获赞", p.liked),
                                    ("作品", p.works),
                                ] {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 5.0;
                                        ui.label(
                                            egui::RichText::new(label)
                                                .font(FontId::proportional(13.0))
                                                .color(Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 140,
                                                )),
                                        );
                                        ui.label(
                                            egui::RichText::new(short_count(num))
                                                .font(FontId::proportional(15.0))
                                                .strong()
                                                .color(Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 240,
                                                )),
                                        );
                                    });
                                }
                            });

                            // Handle + IP location
                            let mut meta_parts = Vec::new();
                            if !p.handle.is_empty() {
                                meta_parts.push(format!("抖音号：{}", p.handle));
                            }
                            if !p.place.is_empty() {
                                if p.place.starts_with("IP") {
                                    meta_parts.push(p.place.clone());
                                } else {
                                    meta_parts.push(format!("IP属地：{}", p.place));
                                }
                            }
                            if !meta_parts.is_empty() {
                                ui.label(
                                    egui::RichText::new(meta_parts.join("    "))
                                        .font(FontId::proportional(12.0))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 110)),
                                );
                            }

                            // Signature
                            if !p.signature.trim().is_empty() {
                                let clean_sig = p
                                    .signature
                                    .split_whitespace()
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                ui.set_max_width((ui.available_width() - 28.0).max(200.0));
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(clean_sig)
                                            .font(FontId::proportional(12.5))
                                            .color(Color32::from_rgba_unmultiplied(
                                                255, 255, 255, 165,
                                            )),
                                    )
                                    .wrap(),
                                );
                            }
                        } else if self.author_page.profile_loading {
                            ui.label(
                                egui::RichText::new("正在加载 UP 主资料…")
                                    .font(FontId::proportional(12.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                            );
                        } else if let Some(err) = &self.author_page.profile_error {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(err)
                                        .font(FontId::proportional(12.0))
                                        .color(Color32::from_rgba_unmultiplied(255, 150, 155, 220)),
                                );
                                if pill_button(ui, "重试资料") {
                                    want_retry_profile = true;
                                }
                            });
                        }
                    });
                });

                ui.add_space(16.0);

                // --- Author Tab Bar: 作品 / 喜欢 (公开或本人) / 收藏 (本人) ---
                let works_total = self
                    .author_page
                    .profile
                    .as_ref()
                    .map(|p| p.works)
                    .unwrap_or(self.author_page.posts.len() as u64);
                let likes_total = self
                    .author_page
                    .profile
                    .as_ref()
                    .map(|p| p.favoriting_count)
                    .unwrap_or(0);
                let public_collects_count = self
                    .author_page
                    .profile
                    .as_ref()
                    .map(|p| p.public_collects_count)
                    .unwrap_or(0);

                let works_label = if works_total > 0 {
                    format!("作品 {}", short_count(works_total))
                } else {
                    "作品".to_owned()
                };
                let likes_label = if !is_self && profile_loaded && !likes_public {
                    if likes_total > 0 {
                        format!("喜欢 {} · 私密", short_count(likes_total))
                    } else {
                        "喜欢 · 私密".to_owned()
                    }
                } else if likes_total > 0 {
                    format!("喜欢 {}", short_count(likes_total))
                } else {
                    "喜欢".to_owned()
                };

                let mut tabs: Vec<(AuthorTab, String, bool)> = vec![
                    (AuthorTab::Posts, works_label, false),
                    (
                        AuthorTab::Likes,
                        likes_label,
                        !is_self && profile_loaded && !likes_public,
                    ),
                ];
                if is_self {
                    tabs.push((AuthorTab::Collects, "收藏".to_owned(), false));
                }

                let (tab_bar_rect, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 34.0),
                    Sense::hover(),
                );
                let mut tx = tab_bar_rect.left() + 22.0;
                for (tab_kind, label, locked) in &tabs {
                    let is_active = active_tab == *tab_kind;
                    let text_color = if is_active {
                        Color32::WHITE
                    } else if *locked {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 115)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 175)
                    };
                    let tg = ui.painter().layout_no_wrap(
                        label.clone(),
                        FontId::proportional(14.5),
                        text_color,
                    );
                    let tw = tg.size().x;
                    let hit = Rect::from_min_size(
                        Pos2::new(tx - 6.0, tab_bar_rect.top()),
                        Vec2::new(tw + 12.0, tab_bar_rect.height()),
                    );
                    let id_str = match tab_kind {
                        AuthorTab::Posts => "author_tab_posts",
                        AuthorTab::Likes => "author_tab_likes",
                        AuthorTab::Collects => "author_tab_collects",
                    };
                    let resp = ui.interact(hit, ui.make_persistent_id(id_str), Sense::click());
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let final_color = if is_active || resp.hovered() {
                        Color32::WHITE
                    } else {
                        text_color
                    };
                    let tg = ui.painter().layout_no_wrap(
                        label.clone(),
                        FontId::proportional(14.5),
                        final_color,
                    );
                    ui.painter()
                        .galley(Pos2::new(tx, tab_bar_rect.top() + 4.0), tg, Color32::WHITE);
                    if is_active {
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                Pos2::new(tx + (tw - 20.0).max(0.0) * 0.5, tab_bar_rect.bottom() - 4.0),
                                Vec2::new(20.0, 2.5),
                            ),
                            CornerRadius::same(2),
                            ui_icons::ACCENT,
                        );
                    }
                    if resp.clicked() {
                        clicked_tab = Some(*tab_kind);
                    }
                    tx += tw + 26.0;
                }

                if !is_self && public_collects_count > 0 && tab_bar_rect.right() - tx > 210.0 {
                    ui.painter().text(
                        Pos2::new(tab_bar_rect.right() - 22.0, tab_bar_rect.center().y - 1.0),
                        Align2::RIGHT_CENTER,
                        format!("TA 有 {public_collects_count} 个公开收藏夹（抖音网页端暂不支持查看他人收藏）"),
                        FontId::proportional(11.2),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 105),
                    );
                }

                ui.painter().line_segment(
                    [
                        Pos2::new(tab_bar_rect.left() + 18.0, tab_bar_rect.bottom()),
                        Pos2::new(tab_bar_rect.right() - 18.0, tab_bar_rect.bottom()),
                    ],
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                );

                ui.add_space(14.0);

                // --- Handle private Likes tab ---
                if active_tab == AuthorTab::Likes && !is_self && profile_loaded && !likes_public {
                    ui.add_space(54.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            egui::RichText::new("该用户已将「喜欢」设为私密")
                                .font(FontId::proportional(15.0))
                                .strong()
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new("仅作者本人可见其喜欢列表，其他用户无法查看")
                                .font(FontId::proportional(12.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 115)),
                        );
                    });
                    return;
                }

                let (tab_loading, tab_has_more, tab_err, tab_items_len) = match active_tab {
                    AuthorTab::Posts => (
                        self.author_page.posts_loading,
                        self.author_page.has_more,
                        self.author_page.posts_error.clone(),
                        self.author_page.posts.len(),
                    ),
                    AuthorTab::Likes => (
                        self.author_page.likes.loading
                            || (!profile_loaded && self.author_page.profile_loading),
                        self.author_page.likes.has_more,
                        self.author_page.likes.error.clone(),
                        self.author_page.likes.items.len(),
                    ),
                    AuthorTab::Collects => (
                        self.author_page.collects.loading,
                        self.author_page.collects.has_more,
                        self.author_page.collects.error.clone(),
                        self.author_page.collects.items.len(),
                    ),
                };
                let tab_lbl = active_tab.label();

                // --- Responsive Grid for Active Tab ---
                if tab_items_len == 0 {
                    ui.add_space(48.0);
                    ui.vertical_centered(|ui| {
                        if tab_loading {
                            ui.label(
                                egui::RichText::new(format!("正在加载{tab_lbl}列表…"))
                                    .font(FontId::proportional(13.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                            );
                        } else if let Some(err) = &tab_err {
                            ui.label(
                                egui::RichText::new(err)
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 150, 155, 220)),
                            );
                            ui.add_space(10.0);
                            if pill_button(ui, &format!("重试加载{tab_lbl}")) {
                                want_more = true;
                            }
                        } else {
                            let empty_msg = match active_tab {
                                AuthorTab::Posts => "暂无可播放的公开视频作品",
                                AuthorTab::Likes => "TA 的喜欢列表暂无可播放视频",
                                AuthorTab::Collects => "暂无收藏视频",
                            };
                            ui.label(
                                egui::RichText::new(empty_msg)
                                    .font(FontId::proportional(13.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                            );
                        }
                    });
                    return;
                }

                let avail_w = (ui.available_width() - 40.0).max(240.0);
                let gap = 14.0;
                let cols = ((avail_w + gap) / 230.0).floor().clamp(2.0, 5.0) as usize;
                let card_w = (avail_w - gap * (cols as f32 - 1.0)) / cols as f32;
                let thumb_h = (card_w * 0.72).clamp(130.0, 190.0);
                let card_h = thumb_h + 62.0;
                let total_posts = tab_items_len;
                let prefetch_clip = ui.clip_rect().expand(card_h + 80.0);

                for row_start in (0..total_posts).step_by(cols) {
                    let row_top = ui.cursor().top();
                    if row_top + card_h < prefetch_clip.top() || row_top > prefetch_clip.bottom() {
                        ui.allocate_space(Vec2::new(avail_w + 20.0, card_h));
                        ui.add_space(gap);
                        continue;
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(20.0);
                        ui.spacing_mut().item_spacing.x = gap;
                        for col in 0..cols {
                            let idx = row_start + col;
                            if idx >= total_posts {
                                break;
                            }
                            let post = match active_tab {
                                AuthorTab::Posts => &self.author_page.posts[idx],
                                AuthorTab::Likes => &self.author_page.likes.items[idx],
                                AuthorTab::Collects => &self.author_page.collects.items[idx],
                            };
                            let (card_rect, resp) = ui.allocate_exact_size(
                                Vec2::new(card_w, card_h),
                                Sense::click(),
                            );
                            let hovered = resp.hovered();
                            if hovered {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }

                            let p = ui.painter();
                            p.rect_filled(
                                card_rect,
                                CornerRadius::same(10),
                                Color32::from_rgb(0x15, 0x16, 0x1c),
                            );

                            let thumb_rect = Rect::from_min_max(
                                card_rect.min,
                                Pos2::new(card_rect.right(), card_rect.top() + thumb_h),
                            );
                            let thumb_rad = CornerRadius {
                                nw: 10,
                                ne: 10,
                                sw: 0,
                                se: 0,
                            };
                            let has_cover = if let Some(tex) = self.images.get(&post.cover, 360) {
                                image_cache::paint_cover_image(
                                    p,
                                    thumb_rect,
                                    thumb_rad,
                                    tex,
                                    Color32::WHITE,
                                );
                                true
                            } else {
                                let accent_tint = author_color(&post.id).linear_multiply(0.28);
                                ui_icons::vertical_gradient(
                                    p,
                                    thumb_rect,
                                    accent_tint,
                                    Color32::from_rgb(0x12, 0x13, 0x19),
                                );
                                false
                            };

                            // Subtle top & bottom dark scrims so badges stay crisp over real covers
                            ui_icons::vertical_gradient(
                                p,
                                Rect::from_min_max(
                                    thumb_rect.min,
                                    Pos2::new(thumb_rect.right(), thumb_rect.top() + 36.0),
                                ),
                                Color32::from_black_alpha(120),
                                Color32::TRANSPARENT,
                            );
                            ui_icons::vertical_gradient(
                                p,
                                Rect::from_min_max(
                                    Pos2::new(thumb_rect.left(), thumb_rect.bottom() - 42.0),
                                    thumb_rect.max,
                                ),
                                Color32::TRANSPARENT,
                                Color32::from_black_alpha(165),
                            );

                            // Play circle: subtle when loading, vivid on hover over real cover
                            if hovered || !has_cover {
                                let play_c = thumb_rect.center();
                                p.circle_filled(
                                    play_c,
                                    if hovered { 21.0 } else { 17.0 },
                                    Color32::from_black_alpha(if hovered { 155 } else { 95 }),
                                );
                                p.circle_stroke(
                                    play_c,
                                    if hovered { 21.0 } else { 17.0 },
                                    Stroke::new(
                                        1.2,
                                        Color32::from_rgba_unmultiplied(
                                            255,
                                            255,
                                            255,
                                            if hovered { 175 } else { 55 },
                                        ),
                                    ),
                                );
                                ui_icons::draw_play(
                                    p,
                                    play_c + Vec2::new(1.5, 0.0),
                                    if hovered { 16.0 } else { 13.0 },
                                    Color32::WHITE,
                                );
                            }

                            // Index badge top-left + date top-right
                            shadow_text(
                                p,
                                Pos2::new(thumb_rect.left() + 9.0, thumb_rect.top() + 8.0),
                                &format!("#{}", idx + 1),
                                FontId::proportional(11.0),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                            );
                            if let Some(alb) = &post.album {
                                let badge_r = Rect::from_min_size(
                                    Pos2::new(thumb_rect.left() + 8.0, thumb_rect.bottom() - 24.0),
                                    Vec2::new(46.0, 17.0),
                                );
                                p.rect_filled(
                                    badge_r,
                                    CornerRadius::same(5),
                                    Color32::from_black_alpha(165),
                                );
                                p.text(
                                    badge_r.center(),
                                    Align2::CENTER_CENTER,
                                    format!(
                                        "{} {}",
                                        if alb.has_live_photo() { "实况" } else { "图集" },
                                        alb.photos.len()
                                    ),
                                    FontId::proportional(10.0),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                                );
                            }
                            if let Some(d) = format_date(post.created) {
                                p.text(
                                    Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 9.0),
                                    Align2::RIGHT_TOP,
                                    &d,
                                    FontId::proportional(11.0),
                                    Color32::from_black_alpha(150),
                                );
                                p.text(
                                    Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 8.0),
                                    Align2::RIGHT_TOP,
                                    d,
                                    FontId::proportional(11.0),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 225),
                                );
                            }

                            // Likes & comments pill at bottom-left of cover
                            let stats_txt = format!(
                                "赞 {}  ·  评 {}",
                                short_count(post.likes),
                                short_count(post.comments)
                            );
                            p.text(
                                Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 7.0),
                                Align2::LEFT_BOTTOM,
                                &stats_txt,
                                FontId::proportional(11.5),
                                Color32::from_black_alpha(160),
                            );
                            p.text(
                                Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 8.0),
                                Align2::LEFT_BOTTOM,
                                stats_txt,
                                FontId::proportional(11.5),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                            );

                            // 2-line video title below cover (prefix @author for Likes/Collects)
                            let raw_desc = if post.desc.trim().is_empty() {
                                "（无标题视频）".to_owned()
                            } else {
                                post.desc.replace(['\r', '\n'], " ")
                            };
                            let title_text = if active_tab != AuthorTab::Posts
                                && !post.author.is_empty()
                            {
                                format!("@{} · {raw_desc}", post.author)
                            } else {
                                raw_desc
                            };
                            let mut job = egui::text::LayoutJob::single_section(
                                title_text,
                                egui::TextFormat::simple(
                                    FontId::proportional(12.5),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 232),
                                ),
                            );
                            job.wrap = egui::text::TextWrapping {
                                max_width: (card_w - 20.0).max(60.0),
                                max_rows: 2,
                                break_anywhere: true,
                                overflow_character: Some('…'),
                            };
                            let galley = p.layout_job(job);
                            p.galley(
                                Pos2::new(card_rect.left() + 10.0, thumb_rect.bottom() + 9.0),
                                galley,
                                Color32::WHITE,
                            );

                            p.rect_stroke(
                                card_rect,
                                CornerRadius::same(10),
                                Stroke::new(
                                    1.0,
                                    if hovered {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 110)
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                                    },
                                ),
                                egui::StrokeKind::Inside,
                            );

                            if resp.clicked() {
                                clicked_post = Some(idx);
                            }
                        }
                    });
                    ui.add_space(gap);
                }

                // Footer: load more / loading / end
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    if tab_loading {
                        ui.label(
                            egui::RichText::new(format!("正在加载更多{tab_lbl}…"))
                                .font(FontId::proportional(12.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                        );
                    } else if let Some(err) = &tab_err {
                        ui.label(
                            egui::RichText::new(err)
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 150, 155, 210)),
                        );
                        ui.add_space(6.0);
                        if pill_button(ui, "重试") {
                            want_more = true;
                        }
                    } else if tab_has_more {
                        if pill_button(ui, &format!("加载更多{tab_lbl}")) {
                            want_more = true;
                        }
                    } else {
                        if active_tab == AuthorTab::Posts
                            && !logged_in
                            && works_total > self.author_page.posts.len() as u64
                        {
                            ui.label(
                                egui::RichText::new(format!(
                                    "— 游客模式仅展示近期 {} 个作品（共 {} 个，继续翻页需登录） —",
                                    self.author_page.posts.len(),
                                    short_count(works_total)
                                ))
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 115)),
                            );
                            ui.add_space(8.0);
                            if pill_button(ui, "登录后看全部") {
                                want_login = true;
                            }
                        } else {
                            let expected_total = match active_tab {
                                AuthorTab::Posts => works_total,
                                AuthorTab::Likes => likes_total,
                                AuthorTab::Collects => 0,
                            };
                            let msg = if expected_total > tab_items_len as u64 {
                                format!(
                                    "— 已加载全部可展示{tab_lbl}（{} / {}） —",
                                    tab_items_len,
                                    short_count(expected_total)
                                )
                            } else {
                                format!("— 已显示全部{tab_lbl} —")
                            };
                            ui.label(
                                egui::RichText::new(msg)
                                    .font(FontId::proportional(12.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 100)),
                            );
                        }
                    }
                });
                ui.add_space(24.0);
            });

        if let Some(tab) = clicked_tab {
            self.switch_author_tab(tab);
        } else if let Some(idx) = clicked_post {
            self.play_author_index(idx, 0.0);
        } else if want_more {
            self.request_more_author_active_tab();
        } else if want_login {
            self.login_modal.pending_after_login = None;
            self.open_login_modal();
        } else if want_retry_profile && !self.author_page.sec_uid.is_empty() {
            self.author_page.profile_loading = true;
            self.author_page.profile_error = None;
            let _ = self.fetcher.send(FetchReq::AuthorProfile {
                sec_uid: self.author_page.sec_uid.clone(),
            });
        }
    }

    /// Logged-in user's Likes ("我的喜欢") & Collects ("我的收藏") cover-card grid.
    fn draw_collection_grid(&mut self, ui: &mut egui::Ui, area: Rect, kind: CollectionKind) {
        let radius = if self.fullscreen {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(12)
        };
        let bg_painter = ui.painter().clone();
        bg_painter.rect_filled(area, radius, Color32::from_rgb(0x0b, 0x0c, 0x10));
        if !self.fullscreen {
            bg_painter.rect_stroke(
                area,
                radius,
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                egui::StrokeKind::Inside,
            );
        }

        let inner_rect = area.shrink2(Vec2::new(8.0, 6.0));
        let mut clicked_item: Option<usize> = None;
        let mut switch_kind: Option<CollectionKind> = None;
        let mut want_more = false;
        let mut want_refresh = false;
        let mut want_relogin = false;

        let me_name = self
            .me
            .as_ref()
            .map(|m| m.nickname.clone())
            .unwrap_or_default();
        let me_avatar = self
            .me
            .as_ref()
            .map(|m| m.avatar.clone())
            .unwrap_or_default();
        let me_favoriting = self.me.as_ref().map(|m| m.favoriting_count).unwrap_or(0);

        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner_rect));
        egui::ScrollArea::vertical()
            .id_salt(match kind {
                CollectionKind::Liked => "collection_liked_scroll",
                CollectionKind::Collected => "collection_collected_scroll",
            })
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                ui.add_space(16.0);

                // --- Compact Account + Tab Header ---
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    let (av_rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                    if let Some(tex) = self.images.get(&me_avatar, 128) {
                        image_cache::paint_cover_image(
                            ui.painter(),
                            av_rect,
                            CornerRadius::same(22),
                            tex,
                            Color32::WHITE,
                        );
                    } else {
                        ui.painter().circle_filled(av_rect.center(), 22.0, author_color(&me_name));
                        let ch = me_name
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().to_string())
                            .unwrap_or_else(|| "我".into());
                        ui.painter().text(
                            av_rect.center(),
                            Align2::CENTER_CENTER,
                            ch,
                            FontId::proportional(18.0),
                            Color32::WHITE,
                        );
                    }
                    ui.add_space(10.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            egui::RichText::new(&me_name)
                                .font(FontId::proportional(17.0))
                                .strong()
                                .color(Color32::WHITE),
                        );
                        let sub = match kind {
                            CollectionKind::Liked => {
                                if me_favoriting > 0 {
                                    format!("共喜欢 {} 个作品", short_count(me_favoriting))
                                } else {
                                    format!("已加载 {} 个喜欢", self.liked_list.items.len())
                                }
                            }
                            CollectionKind::Collected => {
                                format!("已加载 {} 个收藏", self.collected_list.items.len())
                            }
                        };
                        ui.label(
                            egui::RichText::new(sub)
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(20.0);
                        if pill_button(ui, "刷新") {
                            want_refresh = true;
                        }
                    });
                });

                ui.add_space(14.0);

                // --- Tab Bar: 我的喜欢 | 我的收藏 ---
                let (tab_bar_rect, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 36.0),
                    Sense::hover(),
                );
                let mut tx = tab_bar_rect.left() + 22.0;
                for (tab_kind, label) in [
                    (
                        CollectionKind::Liked,
                        if me_favoriting > 0 {
                            format!("我的喜欢 {}", short_count(me_favoriting))
                        } else {
                            "我的喜欢".to_owned()
                        },
                    ),
                    (CollectionKind::Collected, "我的收藏".to_owned()),
                ] {
                    let active = tab_kind == kind;
                    let col = if active {
                        Color32::WHITE
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 135)
                    };
                    let g = ui
                        .painter()
                        .layout_no_wrap(label, FontId::proportional(14.5), col);
                    let tab_rect = Rect::from_min_size(
                        Pos2::new(tx - 6.0, tab_bar_rect.top()),
                        Vec2::new(g.size().x + 12.0, 32.0),
                    );
                    let resp = ui.interact(
                        tab_rect,
                        ui.make_persistent_id(match tab_kind {
                            CollectionKind::Liked => "col_tab_liked",
                            CollectionKind::Collected => "col_tab_collected",
                        }),
                        Sense::click(),
                    );
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    ui.painter()
                        .galley(Pos2::new(tx, tab_bar_rect.top() + 5.0), g, col);
                    if active {
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                Pos2::new(
                                    tab_rect.center().x - 12.0,
                                    tab_bar_rect.bottom() - 4.0,
                                ),
                                Vec2::new(24.0, 2.5),
                            ),
                            CornerRadius::same(2),
                            ui_icons::ACCENT,
                        );
                    }
                    if resp.clicked() && !active {
                        switch_kind = Some(tab_kind);
                    }
                    tx = tab_rect.right() + 18.0;
                }
                ui.painter().line_segment(
                    [
                        Pos2::new(tab_bar_rect.left() + 18.0, tab_bar_rect.bottom()),
                        Pos2::new(tab_bar_rect.right() - 18.0, tab_bar_rect.bottom()),
                    ],
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                );

                ui.add_space(14.0);

                // --- Grid Body ---
                let (is_empty, loading, err_opt, total_items, has_more) = {
                    let list = self.collection(kind);
                    (
                        list.items.is_empty(),
                        list.loading,
                        list.error.clone(),
                        list.items.len(),
                        list.has_more,
                    )
                };

                if is_empty {
                    ui.add_space(56.0);
                    ui.vertical_centered(|ui| {
                        if loading {
                            ui.label(
                                egui::RichText::new(format!("正在加载{}…", kind.title()))
                                    .font(FontId::proportional(13.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 135)),
                            );
                        } else if let Some(err) = err_opt {
                            ui.label(
                                egui::RichText::new(err)
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 150, 155, 225)),
                            );
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                ui.add_space((ui.available_width() - 220.0).max(0.0) * 0.5);
                                if pill_button(ui, "重试") {
                                    want_refresh = true;
                                }
                                ui.add_space(8.0);
                                if pill_button(ui, "更新 Cookie") {
                                    want_relogin = true;
                                }
                            });
                        } else {
                            ui.label(
                                egui::RichText::new(format!("{}列表为空", kind.title()))
                                    .font(FontId::proportional(13.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                            );
                        }
                    });
                    return;
                }

                let avail_w = (ui.available_width() - 40.0).max(240.0);
                let gap = 14.0;
                let cols = ((avail_w + gap) / 230.0).floor().clamp(2.0, 5.0) as usize;
                let card_w = (avail_w - gap * (cols as f32 - 1.0)) / cols as f32;
                let thumb_h = (card_w * 0.72).clamp(130.0, 190.0);
                let card_h = thumb_h + 76.0;
                let prefetch_clip = ui.clip_rect().expand(card_h + 80.0);

                for row_start in (0..total_items).step_by(cols) {
                    let row_top = ui.cursor().top();
                    if row_top + card_h < prefetch_clip.top() || row_top > prefetch_clip.bottom() {
                        ui.allocate_space(Vec2::new(avail_w + 20.0, card_h));
                        ui.add_space(gap);
                        continue;
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(20.0);
                        ui.spacing_mut().item_spacing.x = gap;
                        for col in 0..cols {
                            let idx = row_start + col;
                            if idx >= total_items {
                                break;
                            }
                            let post = &self.collection(kind).items[idx];
                            let cover_url = post.cover.clone();
                            let post_id = post.id.clone();
                            let post_desc = post.desc.clone();
                            let post_author = post.author.clone();
                            let post_created = post.created;
                            let post_likes = post.likes;
                            let post_comments = post.comments;
                            let post_album_len = post.album.as_ref().map(|a| a.photos.len()).unwrap_or(0);
                            let post_album_live = post
                                .album
                                .as_ref()
                                .is_some_and(douyin::PhotoAlbum::has_live_photo);

                            let (card_rect, resp) = ui.allocate_exact_size(
                                Vec2::new(card_w, card_h),
                                Sense::click(),
                            );
                            let hovered = resp.hovered();
                            if hovered {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }

                            let p = ui.painter();
                            p.rect_filled(
                                card_rect,
                                CornerRadius::same(10),
                                Color32::from_rgb(0x15, 0x16, 0x1c),
                            );

                            let thumb_rect = Rect::from_min_max(
                                card_rect.min,
                                Pos2::new(card_rect.right(), card_rect.top() + thumb_h),
                            );
                            let thumb_rad = CornerRadius {
                                nw: 10,
                                ne: 10,
                                sw: 0,
                                se: 0,
                            };
                            let has_cover = if let Some(tex) = self.images.get(&cover_url, 360) {
                                image_cache::paint_cover_image(
                                    p,
                                    thumb_rect,
                                    thumb_rad,
                                    tex,
                                    Color32::WHITE,
                                );
                                true
                            } else {
                                let accent_tint = author_color(&post_id).linear_multiply(0.28);
                                ui_icons::vertical_gradient(
                                    p,
                                    thumb_rect,
                                    accent_tint,
                                    Color32::from_rgb(0x12, 0x13, 0x19),
                                );
                                false
                            };

                            ui_icons::vertical_gradient(
                                p,
                                Rect::from_min_max(
                                    thumb_rect.min,
                                    Pos2::new(thumb_rect.right(), thumb_rect.top() + 36.0),
                                ),
                                Color32::from_black_alpha(120),
                                Color32::TRANSPARENT,
                            );
                            ui_icons::vertical_gradient(
                                p,
                                Rect::from_min_max(
                                    Pos2::new(thumb_rect.left(), thumb_rect.bottom() - 42.0),
                                    thumb_rect.max,
                                ),
                                Color32::TRANSPARENT,
                                Color32::from_black_alpha(165),
                            );

                            if hovered || !has_cover {
                                let play_c = thumb_rect.center();
                                p.circle_filled(
                                    play_c,
                                    if hovered { 21.0 } else { 17.0 },
                                    Color32::from_black_alpha(if hovered { 155 } else { 95 }),
                                );
                                p.circle_stroke(
                                    play_c,
                                    if hovered { 21.0 } else { 17.0 },
                                    Stroke::new(
                                        1.2,
                                        Color32::from_rgba_unmultiplied(
                                            255,
                                            255,
                                            255,
                                            if hovered { 175 } else { 55 },
                                        ),
                                    ),
                                );
                                ui_icons::draw_play(
                                    p,
                                    play_c + Vec2::new(1.5, 0.0),
                                    if hovered { 16.0 } else { 13.0 },
                                    Color32::WHITE,
                                );
                            }

                            shadow_text(
                                p,
                                Pos2::new(thumb_rect.left() + 9.0, thumb_rect.top() + 8.0),
                                &format!("#{}", idx + 1),
                                FontId::proportional(11.0),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                            );
                            if post_album_len > 0 {
                                let badge_r = Rect::from_min_size(
                                    Pos2::new(thumb_rect.left() + 8.0, thumb_rect.bottom() - 24.0),
                                    Vec2::new(46.0, 17.0),
                                );
                                p.rect_filled(
                                    badge_r,
                                    CornerRadius::same(5),
                                    Color32::from_black_alpha(165),
                                );
                                p.text(
                                    badge_r.center(),
                                    Align2::CENTER_CENTER,
                                    format!(
                                        "{} {post_album_len}",
                                        if post_album_live { "实况" } else { "图集" }
                                    ),
                                    FontId::proportional(10.0),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                                );
                            }
                            if let Some(d) = format_date(post_created) {
                                p.text(
                                    Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 9.0),
                                    Align2::RIGHT_TOP,
                                    &d,
                                    FontId::proportional(11.0),
                                    Color32::from_black_alpha(150),
                                );
                                p.text(
                                    Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 8.0),
                                    Align2::RIGHT_TOP,
                                    d,
                                    FontId::proportional(11.0),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 225),
                                );
                            }

                            let stats_txt = format!(
                                "赞 {}  ·  评 {}",
                                short_count(post_likes),
                                short_count(post_comments)
                            );
                            p.text(
                                Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 7.0),
                                Align2::LEFT_BOTTOM,
                                &stats_txt,
                                FontId::proportional(11.5),
                                Color32::from_black_alpha(160),
                            );
                            p.text(
                                Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 8.0),
                                Align2::LEFT_BOTTOM,
                                stats_txt,
                                FontId::proportional(11.5),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                            );

                            // 2-line video title
                            let title_text = if post_desc.trim().is_empty() {
                                "（无标题视频）".to_owned()
                            } else {
                                post_desc.replace(['\r', '\n'], " ")
                            };
                            let mut job = egui::text::LayoutJob::single_section(
                                title_text,
                                egui::TextFormat::simple(
                                    FontId::proportional(12.5),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 232),
                                ),
                            );
                            job.wrap = egui::text::TextWrapping {
                                max_width: (card_w - 20.0).max(60.0),
                                max_rows: 2,
                                break_anywhere: true,
                                overflow_character: Some('…'),
                            };
                            let galley = p.layout_job(job);
                            p.galley(
                                Pos2::new(card_rect.left() + 10.0, thumb_rect.bottom() + 8.0),
                                galley,
                                Color32::WHITE,
                            );

                            // Author line at card bottom
                            let author_label = if post_author.is_empty() {
                                "@抖音作者".to_owned()
                            } else {
                                format!("@{post_author}")
                            };
                            let mut ajob = egui::text::LayoutJob::single_section(
                                author_label,
                                egui::TextFormat::simple(
                                    FontId::proportional(11.0),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 125),
                                ),
                            );
                            ajob.wrap = egui::text::TextWrapping {
                                max_width: (card_w - 20.0).max(60.0),
                                max_rows: 1,
                                break_anywhere: true,
                                overflow_character: Some('…'),
                            };
                            let ag = p.layout_job(ajob);
                            p.galley(
                                Pos2::new(card_rect.left() + 10.0, card_rect.bottom() - 20.0),
                                ag,
                                Color32::WHITE,
                            );

                            p.rect_stroke(
                                card_rect,
                                CornerRadius::same(10),
                                Stroke::new(
                                    1.0,
                                    if hovered {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 110)
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                                    },
                                ),
                                egui::StrokeKind::Inside,
                            );

                            if resp.clicked() {
                                clicked_item = Some(idx);
                            }
                        }
                    });
                    ui.add_space(gap);
                }

                // Footer
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    if loading {
                        ui.label(
                            egui::RichText::new("正在加载更多…")
                                .font(FontId::proportional(12.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                        );
                    } else if let Some(err) = err_opt {
                        ui.label(
                            egui::RichText::new(err)
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 150, 155, 210)),
                        );
                        ui.add_space(6.0);
                        if pill_button(ui, "重试") {
                            want_more = true;
                        }
                    } else if has_more {
                        if pill_button(ui, "加载更多") {
                            want_more = true;
                        }
                    } else {
                        ui.label(
                            egui::RichText::new(format!("— 已显示全部{} —", kind.title()))
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 100)),
                        );
                    }
                });
                ui.add_space(24.0);
            });

        if let Some(idx) = clicked_item {
            self.play_collection_index(kind, idx, 0.0);
        } else if let Some(next_kind) = switch_kind {
            self.open_collection(next_kind);
        } else if want_refresh {
            self.request_more_collection(kind, true);
        } else if want_more {
            self.request_more_collection(kind, false);
        } else if want_relogin {
            self.login_modal.pending_after_login = Some(PendingLoginAction::Collection(kind));
            self.open_login_modal();
        }
    }

    /// Dual-tab Watch History grid: Local (persisted in APPDATA) & Cloud (read-only Douyin history).
    fn draw_history_grid(&mut self, ui: &mut egui::Ui, area: Rect) {
        let radius = if self.fullscreen {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(12)
        };
        let bg_painter = ui.painter().clone();
        bg_painter.rect_filled(area, radius, Color32::from_rgb(0x0b, 0x0c, 0x10));
        if !self.fullscreen {
            bg_painter.rect_stroke(
                area,
                radius,
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                egui::StrokeKind::Inside,
            );
        }

        let inner_rect = area.shrink2(Vec2::new(8.0, 6.0));
        let active_tab = self.history_tab;
        let logged_in = self.me.is_some();
        let local_count = self.watch_history.entries.len();
        let cloud_count = self.cloud_history_list.items.len();

        let mut switch_tab: Option<HistoryTab> = None;
        let mut clicked_local_id: Option<String> = None;
        let mut remove_local_id: Option<String> = None;
        let mut clicked_cloud_idx: Option<usize> = None;
        let mut want_clear_local = false;
        let mut toggle_confirm_clear = false;
        let mut want_cloud_refresh = false;
        let mut want_cloud_more = false;
        let mut want_login = false;

        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner_rect));
        egui::ScrollArea::vertical()
            .id_salt(match active_tab {
                HistoryTab::Local => "history_local_scroll",
                HistoryTab::Cloud => "history_cloud_scroll",
            })
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                ui.add_space(16.0);

                // --- Compact Header ---
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    let (ic_rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                    ui.painter().circle_filled(
                        ic_rect.center(),
                        22.0,
                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 36),
                    );
                    ui.painter().circle_stroke(
                        ic_rect.center(),
                        22.0,
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 90)),
                    );
                    ui_icons::draw_history(ui.painter(), ic_rect.center(), 22.0, ui_icons::ACCENT);

                    ui.add_space(10.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.label(
                            egui::RichText::new("观看历史")
                                .font(FontId::proportional(17.0))
                                .strong()
                                .color(Color32::WHITE),
                        );
                        let sub = match active_tab {
                            HistoryTab::Local => format!(
                                "本地已记录 {local_count} 条 · 播放满 2 秒自动记入（上限 {} 条）",
                                watch_history::MAX_WATCH_HISTORY
                            ),
                            HistoryTab::Cloud => {
                                if logged_in {
                                    format!(
                                        "已加载 {cloud_count} 条 · 抖音云端只读同步（手机 / 网页端观看记录）"
                                    )
                                } else {
                                    "登录账号后可只读查看抖音云端观看历史".to_owned()
                                }
                            }
                        };
                        ui.label(
                            egui::RichText::new(sub)
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(20.0);
                        match active_tab {
                            HistoryTab::Local => {
                                if local_count > 0 {
                                    if self.history_confirm_clear {
                                        if pill_button(ui, "取消") {
                                            toggle_confirm_clear = true;
                                        }
                                        ui.add_space(6.0);
                                        if pill_button(ui, "确认清空") {
                                            want_clear_local = true;
                                        }
                                    } else if pill_button(ui, "清空记录") {
                                        toggle_confirm_clear = true;
                                    }
                                }
                            }
                            HistoryTab::Cloud => {
                                if logged_in && pill_button(ui, "刷新") {
                                    want_cloud_refresh = true;
                                }
                            }
                        }
                    });
                });

                ui.add_space(14.0);

                // --- Tab Bar: 本地记录 | 抖音云端 ---
                let (tab_bar_rect, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 36.0),
                    Sense::hover(),
                );
                let mut tx = tab_bar_rect.left() + 22.0;
                for (tab, label) in [
                    (
                        HistoryTab::Local,
                        if local_count > 0 {
                            format!("本地记录 {local_count}")
                        } else {
                            "本地记录".to_owned()
                        },
                    ),
                    (
                        HistoryTab::Cloud,
                        if logged_in && cloud_count > 0 {
                            format!("抖音云端 {cloud_count}")
                        } else {
                            "抖音云端".to_owned()
                        },
                    ),
                ] {
                    let active = tab == active_tab;
                    let col = if active {
                        Color32::WHITE
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 135)
                    };
                    let g = ui
                        .painter()
                        .layout_no_wrap(label, FontId::proportional(14.5), col);
                    let tab_rect = Rect::from_min_size(
                        Pos2::new(tx - 6.0, tab_bar_rect.top()),
                        Vec2::new(g.size().x + 12.0, 32.0),
                    );
                    let resp = ui.interact(
                        tab_rect,
                        ui.make_persistent_id(match tab {
                            HistoryTab::Local => "history_tab_local",
                            HistoryTab::Cloud => "history_tab_cloud",
                        }),
                        Sense::click(),
                    );
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    ui.painter()
                        .galley(Pos2::new(tx, tab_bar_rect.top() + 5.0), g, col);
                    if active {
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                Pos2::new(
                                    tab_rect.center().x - 12.0,
                                    tab_bar_rect.bottom() - 4.0,
                                ),
                                Vec2::new(24.0, 2.5),
                            ),
                            CornerRadius::same(2),
                            ui_icons::ACCENT,
                        );
                    }
                    if resp.clicked() && !active {
                        switch_tab = Some(tab);
                    }
                    tx = tab_rect.right() + 18.0;
                }
                ui.painter().line_segment(
                    [
                        Pos2::new(tab_bar_rect.left() + 18.0, tab_bar_rect.bottom()),
                        Pos2::new(tab_bar_rect.right() - 18.0, tab_bar_rect.bottom()),
                    ],
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
                );

                ui.add_space(14.0);

                match active_tab {
                    HistoryTab::Local => {
                        if local_count == 0 {
                            ui.add_space(56.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new("暂无本地观看记录")
                                        .font(FontId::proportional(14.5))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 165)),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new("播放视频或图集满 2 秒后会自动保存在本地")
                                        .font(FontId::proportional(12.5))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 110)),
                                );
                            });
                            return;
                        }

                        let avail_w = (ui.available_width() - 40.0).max(240.0);
                        let gap = 14.0;
                        let cols = ((avail_w + gap) / 230.0).floor().clamp(2.0, 5.0) as usize;
                        let card_w = (avail_w - gap * (cols as f32 - 1.0)) / cols as f32;
                        let thumb_h = (card_w * 0.72).clamp(130.0, 190.0);
                        let card_h = thumb_h + 76.0;
                        let prefetch_clip = ui.clip_rect().expand(card_h + 80.0);
                        let opening_id = self.history_opening_id.clone();

                        for row_start in (0..local_count).step_by(cols) {
                            let row_top = ui.cursor().top();
                            if row_top + card_h < prefetch_clip.top()
                                || row_top > prefetch_clip.bottom()
                            {
                                ui.allocate_space(Vec2::new(avail_w + 20.0, card_h));
                                ui.add_space(gap);
                                continue;
                            }
                            ui.horizontal(|ui| {
                                ui.add_space(20.0);
                                ui.spacing_mut().item_spacing.x = gap;
                                for col in 0..cols {
                                    let idx = row_start + col;
                                    if idx >= local_count {
                                        break;
                                    }
                                    let entry = &self.watch_history.entries[idx];
                                    let entry_id = entry.aweme_id.clone();
                                    let cover_url = entry.cover.clone();
                                    let desc = entry.desc.clone();
                                    let author = entry.author.clone();
                                    let watched_at = entry.watched_at;
                                    let duration_ms = entry.duration_ms;
                                    let likes = entry.likes;
                                    let comments = entry.comments;
                                    let album_count = entry.album_count;
                                    let album_live = entry.album_live;
                                    let is_opening = opening_id.as_deref() == Some(entry_id.as_str());

                                    let (card_rect, resp) = ui.allocate_exact_size(
                                        Vec2::new(card_w, card_h),
                                        Sense::click(),
                                    );
                                    let del_rect = Rect::from_min_size(
                                        Pos2::new(card_rect.left() + 7.0, card_rect.top() + 7.0),
                                        Vec2::splat(22.0),
                                    );
                                    let del_resp = ui
                                        .interact(
                                            del_rect,
                                            ui.make_persistent_id(("hist_del", &entry_id)),
                                            Sense::click(),
                                        )
                                        .on_hover_text("删除此条记录");
                                    let hovered = resp.hovered() || del_resp.hovered();
                                    if hovered {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }

                                    let p = ui.painter();
                                    p.rect_filled(
                                        card_rect,
                                        CornerRadius::same(10),
                                        Color32::from_rgb(0x15, 0x16, 0x1c),
                                    );

                                    let thumb_rect = Rect::from_min_max(
                                        card_rect.min,
                                        Pos2::new(card_rect.right(), card_rect.top() + thumb_h),
                                    );
                                    let thumb_rad = CornerRadius {
                                        nw: 10,
                                        ne: 10,
                                        sw: 0,
                                        se: 0,
                                    };
                                    let has_cover = if let Some(tex) = self.images.get(&cover_url, 360)
                                    {
                                        image_cache::paint_cover_image(
                                            p,
                                            thumb_rect,
                                            thumb_rad,
                                            tex,
                                            Color32::WHITE,
                                        );
                                        true
                                    } else {
                                        let accent_tint =
                                            author_color(&entry_id).linear_multiply(0.28);
                                        ui_icons::vertical_gradient(
                                            p,
                                            thumb_rect,
                                            accent_tint,
                                            Color32::from_rgb(0x12, 0x13, 0x19),
                                        );
                                        false
                                    };

                                    ui_icons::vertical_gradient(
                                        p,
                                        Rect::from_min_max(
                                            thumb_rect.min,
                                            Pos2::new(thumb_rect.right(), thumb_rect.top() + 36.0),
                                        ),
                                        Color32::from_black_alpha(120),
                                        Color32::TRANSPARENT,
                                    );
                                    ui_icons::vertical_gradient(
                                        p,
                                        Rect::from_min_max(
                                            Pos2::new(thumb_rect.left(), thumb_rect.bottom() - 42.0),
                                            thumb_rect.max,
                                        ),
                                        Color32::TRANSPARENT,
                                        Color32::from_black_alpha(165),
                                    );

                                    if is_opening {
                                        p.rect_filled(
                                            thumb_rect,
                                            thumb_rad,
                                            Color32::from_black_alpha(135),
                                        );
                                        p.text(
                                            thumb_rect.center(),
                                            Align2::CENTER_CENTER,
                                            "载入中…",
                                            FontId::proportional(13.0),
                                            Color32::WHITE,
                                        );
                                    } else if hovered || !has_cover {
                                        let play_c = thumb_rect.center();
                                        p.circle_filled(
                                            play_c,
                                            if hovered { 21.0 } else { 17.0 },
                                            Color32::from_black_alpha(if hovered { 155 } else { 95 }),
                                        );
                                        p.circle_stroke(
                                            play_c,
                                            if hovered { 21.0 } else { 17.0 },
                                            Stroke::new(
                                                1.2,
                                                Color32::from_rgba_unmultiplied(
                                                    255,
                                                    255,
                                                    255,
                                                    if hovered { 175 } else { 55 },
                                                ),
                                            ),
                                        );
                                        ui_icons::draw_play(
                                            p,
                                            play_c + Vec2::new(1.5, 0.0),
                                            if hovered { 16.0 } else { 13.0 },
                                            Color32::WHITE,
                                        );
                                    }

                                    if hovered {
                                        p.circle_filled(
                                            del_rect.center(),
                                            11.0,
                                            if del_resp.hovered() {
                                                ui_icons::ACCENT
                                            } else {
                                                Color32::from_black_alpha(165)
                                            },
                                        );
                                        ui_icons::draw_close(
                                            p,
                                            del_rect.center(),
                                            10.0,
                                            Color32::WHITE,
                                        );
                                    } else {
                                        shadow_text(
                                            p,
                                            Pos2::new(thumb_rect.left() + 9.0, thumb_rect.top() + 8.0),
                                            &format!("#{}", idx + 1),
                                            FontId::proportional(11.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                                        );
                                    }

                                    if let Some(d) = format_date(watched_at) {
                                        p.text(
                                            Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 9.0),
                                            Align2::RIGHT_TOP,
                                            &d,
                                            FontId::proportional(11.0),
                                            Color32::from_black_alpha(150),
                                        );
                                        p.text(
                                            Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 8.0),
                                            Align2::RIGHT_TOP,
                                            d,
                                            FontId::proportional(11.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 225),
                                        );
                                    }

                                    if album_count > 0 {
                                        let badge_r = Rect::from_min_size(
                                            Pos2::new(thumb_rect.right() - 54.0, thumb_rect.bottom() - 24.0),
                                            Vec2::new(46.0, 17.0),
                                        );
                                        p.rect_filled(
                                            badge_r,
                                            CornerRadius::same(5),
                                            Color32::from_black_alpha(165),
                                        );
                                        p.text(
                                            badge_r.center(),
                                            Align2::CENTER_CENTER,
                                            format!(
                                                "{} {album_count}",
                                                if album_live { "实况" } else { "图集" }
                                            ),
                                            FontId::proportional(10.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                                        );
                                    } else if duration_ms > 0 {
                                        let dur_txt = format_clock(duration_ms as f64 / 1000.0);
                                        p.text(
                                            Pos2::new(thumb_rect.right() - 9.0, thumb_rect.bottom() - 7.0),
                                            Align2::RIGHT_BOTTOM,
                                            &dur_txt,
                                            FontId::proportional(11.0),
                                            Color32::from_black_alpha(160),
                                        );
                                        p.text(
                                            Pos2::new(thumb_rect.right() - 9.0, thumb_rect.bottom() - 8.0),
                                            Align2::RIGHT_BOTTOM,
                                            dur_txt,
                                            FontId::proportional(11.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 230),
                                        );
                                    }

                                    let stats_txt = format!(
                                        "赞 {}  ·  评 {}",
                                        short_count(likes),
                                        short_count(comments)
                                    );
                                    p.text(
                                        Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 7.0),
                                        Align2::LEFT_BOTTOM,
                                        &stats_txt,
                                        FontId::proportional(11.5),
                                        Color32::from_black_alpha(160),
                                    );
                                    p.text(
                                        Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 8.0),
                                        Align2::LEFT_BOTTOM,
                                        stats_txt,
                                        FontId::proportional(11.5),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                                    );

                                    let title_text = if desc.trim().is_empty() {
                                        "（无标题视频）".to_owned()
                                    } else {
                                        desc.replace(['\r', '\n'], " ")
                                    };
                                    let mut job = egui::text::LayoutJob::single_section(
                                        title_text,
                                        egui::TextFormat::simple(
                                            FontId::proportional(12.5),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 232),
                                        ),
                                    );
                                    job.wrap = egui::text::TextWrapping {
                                        max_width: (card_w - 20.0).max(60.0),
                                        max_rows: 2,
                                        break_anywhere: true,
                                        overflow_character: Some('…'),
                                    };
                                    let galley = p.layout_job(job);
                                    p.galley(
                                        Pos2::new(card_rect.left() + 10.0, thumb_rect.bottom() + 8.0),
                                        galley,
                                        Color32::WHITE,
                                    );

                                    let author_label = if author.is_empty() {
                                        "@抖音作者".to_owned()
                                    } else {
                                        format!("@{author}")
                                    };
                                    let mut ajob = egui::text::LayoutJob::single_section(
                                        author_label,
                                        egui::TextFormat::simple(
                                            FontId::proportional(11.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 125),
                                        ),
                                    );
                                    ajob.wrap = egui::text::TextWrapping {
                                        max_width: (card_w - 20.0).max(60.0),
                                        max_rows: 1,
                                        break_anywhere: true,
                                        overflow_character: Some('…'),
                                    };
                                    let ag = p.layout_job(ajob);
                                    p.galley(
                                        Pos2::new(card_rect.left() + 10.0, card_rect.bottom() - 20.0),
                                        ag,
                                        Color32::WHITE,
                                    );

                                    p.rect_stroke(
                                        card_rect,
                                        CornerRadius::same(10),
                                        Stroke::new(
                                            1.0,
                                            if hovered {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 110)
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                                            },
                                        ),
                                        egui::StrokeKind::Inside,
                                    );

                                    if del_resp.clicked() {
                                        remove_local_id = Some(entry_id);
                                    } else if resp.clicked() {
                                        clicked_local_id = Some(entry_id);
                                    }
                                }
                            });
                            ui.add_space(gap);
                        }

                        ui.add_space(6.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new(format!("— 共 {local_count} 条本地观看记录 —"))
                                    .font(FontId::proportional(12.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 100)),
                            );
                        });
                        ui.add_space(24.0);
                    }
                    HistoryTab::Cloud => {
                        if !logged_in {
                            ui.add_space(56.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    egui::RichText::new("登录后可只读查看抖音云端观看历史")
                                        .font(FontId::proportional(14.5))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 175)),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(
                                        "仅读取手机 / 网页端已同步的观看历史，不会发送任何写请求",
                                    )
                                    .font(FontId::proportional(12.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 110)),
                                );
                                ui.add_space(14.0);
                                if pill_button(ui, "登录账号") {
                                    want_login = true;
                                }
                            });
                            return;
                        }

                        let loading = self.cloud_history_list.loading;
                        let err_opt = self.cloud_history_list.error.clone();
                        let has_more = self.cloud_history_list.has_more;

                        if cloud_count == 0 {
                            ui.add_space(56.0);
                            ui.vertical_centered(|ui| {
                                if loading {
                                    ui.label(
                                        egui::RichText::new("正在加载抖音云端观看历史…")
                                            .font(FontId::proportional(13.5))
                                            .color(Color32::from_rgba_unmultiplied(
                                                255, 255, 255, 135,
                                            )),
                                    );
                                } else if let Some(err) = err_opt {
                                    ui.label(
                                        egui::RichText::new(err)
                                            .font(FontId::proportional(13.0))
                                            .color(Color32::from_rgba_unmultiplied(
                                                255, 150, 155, 225,
                                            )),
                                    );
                                    ui.add_space(10.0);
                                    ui.horizontal(|ui| {
                                        ui.add_space((ui.available_width() - 220.0).max(0.0) * 0.5);
                                        if pill_button(ui, "重试") {
                                            want_cloud_refresh = true;
                                        }
                                        ui.add_space(8.0);
                                        if pill_button(ui, "更新 Cookie") {
                                            want_login = true;
                                        }
                                    });
                                } else {
                                    ui.label(
                                        egui::RichText::new("抖音云端观看历史为空")
                                            .font(FontId::proportional(13.5))
                                            .color(Color32::from_rgba_unmultiplied(
                                                255, 255, 255, 120,
                                            )),
                                    );
                                }
                            });
                            return;
                        }

                        let avail_w = (ui.available_width() - 40.0).max(240.0);
                        let gap = 14.0;
                        let cols = ((avail_w + gap) / 230.0).floor().clamp(2.0, 5.0) as usize;
                        let card_w = (avail_w - gap * (cols as f32 - 1.0)) / cols as f32;
                        let thumb_h = (card_w * 0.72).clamp(130.0, 190.0);
                        let card_h = thumb_h + 76.0;
                        let prefetch_clip = ui.clip_rect().expand(card_h + 80.0);

                        for row_start in (0..cloud_count).step_by(cols) {
                            let row_top = ui.cursor().top();
                            if row_top + card_h < prefetch_clip.top()
                                || row_top > prefetch_clip.bottom()
                            {
                                ui.allocate_space(Vec2::new(avail_w + 20.0, card_h));
                                ui.add_space(gap);
                                continue;
                            }
                            ui.horizontal(|ui| {
                                ui.add_space(20.0);
                                ui.spacing_mut().item_spacing.x = gap;
                                for col in 0..cols {
                                    let idx = row_start + col;
                                    if idx >= cloud_count {
                                        break;
                                    }
                                    let post = &self.cloud_history_list.items[idx];
                                    let cover_url = post.cover.clone();
                                    let post_id = post.id.clone();
                                    let post_desc = post.desc.clone();
                                    let post_author = post.author.clone();
                                    let post_created = post.created;
                                    let post_likes = post.likes;
                                    let post_comments = post.comments;
                                    let post_album_len =
                                        post.album.as_ref().map(|a| a.photos.len()).unwrap_or(0);
                                    let post_album_live = post
                                        .album
                                        .as_ref()
                                        .is_some_and(douyin::PhotoAlbum::has_live_photo);

                                    let (card_rect, resp) = ui.allocate_exact_size(
                                        Vec2::new(card_w, card_h),
                                        Sense::click(),
                                    );
                                    let hovered = resp.hovered();
                                    if hovered {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }

                                    let p = ui.painter();
                                    p.rect_filled(
                                        card_rect,
                                        CornerRadius::same(10),
                                        Color32::from_rgb(0x15, 0x16, 0x1c),
                                    );

                                    let thumb_rect = Rect::from_min_max(
                                        card_rect.min,
                                        Pos2::new(card_rect.right(), card_rect.top() + thumb_h),
                                    );
                                    let thumb_rad = CornerRadius {
                                        nw: 10,
                                        ne: 10,
                                        sw: 0,
                                        se: 0,
                                    };
                                    let has_cover = if let Some(tex) = self.images.get(&cover_url, 360)
                                    {
                                        image_cache::paint_cover_image(
                                            p,
                                            thumb_rect,
                                            thumb_rad,
                                            tex,
                                            Color32::WHITE,
                                        );
                                        true
                                    } else {
                                        let accent_tint =
                                            author_color(&post_id).linear_multiply(0.28);
                                        ui_icons::vertical_gradient(
                                            p,
                                            thumb_rect,
                                            accent_tint,
                                            Color32::from_rgb(0x12, 0x13, 0x19),
                                        );
                                        false
                                    };

                                    ui_icons::vertical_gradient(
                                        p,
                                        Rect::from_min_max(
                                            thumb_rect.min,
                                            Pos2::new(thumb_rect.right(), thumb_rect.top() + 36.0),
                                        ),
                                        Color32::from_black_alpha(120),
                                        Color32::TRANSPARENT,
                                    );
                                    ui_icons::vertical_gradient(
                                        p,
                                        Rect::from_min_max(
                                            Pos2::new(thumb_rect.left(), thumb_rect.bottom() - 42.0),
                                            thumb_rect.max,
                                        ),
                                        Color32::TRANSPARENT,
                                        Color32::from_black_alpha(165),
                                    );

                                    if hovered || !has_cover {
                                        let play_c = thumb_rect.center();
                                        p.circle_filled(
                                            play_c,
                                            if hovered { 21.0 } else { 17.0 },
                                            Color32::from_black_alpha(if hovered { 155 } else { 95 }),
                                        );
                                        p.circle_stroke(
                                            play_c,
                                            if hovered { 21.0 } else { 17.0 },
                                            Stroke::new(
                                                1.2,
                                                Color32::from_rgba_unmultiplied(
                                                    255,
                                                    255,
                                                    255,
                                                    if hovered { 175 } else { 55 },
                                                ),
                                            ),
                                        );
                                        ui_icons::draw_play(
                                            p,
                                            play_c + Vec2::new(1.5, 0.0),
                                            if hovered { 16.0 } else { 13.0 },
                                            Color32::WHITE,
                                        );
                                    }

                                    shadow_text(
                                        p,
                                        Pos2::new(thumb_rect.left() + 9.0, thumb_rect.top() + 8.0),
                                        &format!("#{}", idx + 1),
                                        FontId::proportional(11.0),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                                    );
                                    if post_album_len > 0 {
                                        let badge_r = Rect::from_min_size(
                                            Pos2::new(thumb_rect.right() - 54.0, thumb_rect.bottom() - 24.0),
                                            Vec2::new(46.0, 17.0),
                                        );
                                        p.rect_filled(
                                            badge_r,
                                            CornerRadius::same(5),
                                            Color32::from_black_alpha(165),
                                        );
                                        p.text(
                                            badge_r.center(),
                                            Align2::CENTER_CENTER,
                                            format!(
                                                "{} {post_album_len}",
                                                if post_album_live { "实况" } else { "图集" }
                                            ),
                                            FontId::proportional(10.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                                        );
                                    }
                                    if let Some(d) = format_date(post_created) {
                                        p.text(
                                            Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 9.0),
                                            Align2::RIGHT_TOP,
                                            &d,
                                            FontId::proportional(11.0),
                                            Color32::from_black_alpha(150),
                                        );
                                        p.text(
                                            Pos2::new(thumb_rect.right() - 9.0, thumb_rect.top() + 8.0),
                                            Align2::RIGHT_TOP,
                                            d,
                                            FontId::proportional(11.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 225),
                                        );
                                    }

                                    let stats_txt = format!(
                                        "赞 {}  ·  评 {}",
                                        short_count(post_likes),
                                        short_count(post_comments)
                                    );
                                    p.text(
                                        Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 7.0),
                                        Align2::LEFT_BOTTOM,
                                        &stats_txt,
                                        FontId::proportional(11.5),
                                        Color32::from_black_alpha(160),
                                    );
                                    p.text(
                                        Pos2::new(thumb_rect.left() + 9.0, thumb_rect.bottom() - 8.0),
                                        Align2::LEFT_BOTTOM,
                                        stats_txt,
                                        FontId::proportional(11.5),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                                    );

                                    let title_text = if post_desc.trim().is_empty() {
                                        "（无标题视频）".to_owned()
                                    } else {
                                        post_desc.replace(['\r', '\n'], " ")
                                    };
                                    let mut job = egui::text::LayoutJob::single_section(
                                        title_text,
                                        egui::TextFormat::simple(
                                            FontId::proportional(12.5),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 232),
                                        ),
                                    );
                                    job.wrap = egui::text::TextWrapping {
                                        max_width: (card_w - 20.0).max(60.0),
                                        max_rows: 2,
                                        break_anywhere: true,
                                        overflow_character: Some('…'),
                                    };
                                    let galley = p.layout_job(job);
                                    p.galley(
                                        Pos2::new(card_rect.left() + 10.0, thumb_rect.bottom() + 8.0),
                                        galley,
                                        Color32::WHITE,
                                    );

                                    let author_label = if post_author.is_empty() {
                                        "@抖音作者".to_owned()
                                    } else {
                                        format!("@{post_author}")
                                    };
                                    let mut ajob = egui::text::LayoutJob::single_section(
                                        author_label,
                                        egui::TextFormat::simple(
                                            FontId::proportional(11.0),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 125),
                                        ),
                                    );
                                    ajob.wrap = egui::text::TextWrapping {
                                        max_width: (card_w - 20.0).max(60.0),
                                        max_rows: 1,
                                        break_anywhere: true,
                                        overflow_character: Some('…'),
                                    };
                                    let ag = p.layout_job(ajob);
                                    p.galley(
                                        Pos2::new(card_rect.left() + 10.0, card_rect.bottom() - 20.0),
                                        ag,
                                        Color32::WHITE,
                                    );

                                    p.rect_stroke(
                                        card_rect,
                                        CornerRadius::same(10),
                                        Stroke::new(
                                            1.0,
                                            if hovered {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 110)
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                                            },
                                        ),
                                        egui::StrokeKind::Inside,
                                    );

                                    if resp.clicked() {
                                        clicked_cloud_idx = Some(idx);
                                    }
                                }
                            });
                            ui.add_space(gap);
                        }

                        ui.add_space(6.0);
                        ui.vertical_centered(|ui| {
                            if loading {
                                ui.label(
                                    egui::RichText::new("正在加载更多…")
                                        .font(FontId::proportional(12.5))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                                );
                            } else if let Some(err) = err_opt {
                                ui.label(
                                    egui::RichText::new(err)
                                        .font(FontId::proportional(12.0))
                                        .color(Color32::from_rgba_unmultiplied(255, 150, 155, 210)),
                                );
                                ui.add_space(6.0);
                                if pill_button(ui, "重试") {
                                    want_cloud_more = true;
                                }
                            } else if has_more {
                                if pill_button(ui, "加载更多") {
                                    want_cloud_more = true;
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new("— 已显示全部云端观看历史 —")
                                        .font(FontId::proportional(12.0))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 100)),
                                );
                            }
                        });
                        ui.add_space(24.0);
                    }
                }
            });

        if let Some(tab) = switch_tab {
            self.history_confirm_clear = false;
            self.history_tab = tab;
            if tab == HistoryTab::Cloud
                && self.me.is_some()
                && !self.cloud_history_list.loaded_once
                && !self.cloud_history_list.loading
            {
                self.request_more_cloud_history(true);
            }
        } else if let Some(id) = remove_local_id {
            self.history_confirm_clear = false;
            if self.watch_history.remove(&id) {
                self.watch_history_writer.schedule(&self.watch_history);
                self.show_toast("已删除该条观看记录");
            }
        } else if let Some(id) = clicked_local_id {
            self.history_confirm_clear = false;
            self.open_local_history_entry(id);
        } else if let Some(idx) = clicked_cloud_idx {
            self.play_cloud_history_index(idx, 0.0);
        } else if want_clear_local {
            self.history_confirm_clear = false;
            if self.watch_history.clear() {
                self.watch_history_writer.schedule(&self.watch_history);
                self.show_toast("已清空本地观看记录");
            }
        } else if toggle_confirm_clear {
            self.history_confirm_clear = !self.history_confirm_clear;
        } else if want_cloud_refresh {
            self.request_more_cloud_history(true);
        } else if want_cloud_more {
            self.request_more_cloud_history(false);
        } else if want_login {
            self.login_modal.pending_after_login = Some(PendingLoginAction::CloudHistory);
            self.open_login_modal();
        }
    }

    fn draw_account_popover(
        &mut self,
        ctx: &egui::Context,
        id: egui::Id,
        right_x: f32,
        top_y: f32,
    ) {
        if !self.account_menu_open {
            return;
        }
        let me = self.me.clone();
        let saved_accounts = self.saved_accounts.clone();
        if me.is_none() && saved_accounts.is_empty() {
            self.account_menu_open = false;
            return;
        }
        let switching_uid = self.switching_account.clone();

        let mut close_menu = false;
        let mut go_collection: Option<CollectionKind> = None;
        let mut go_self_works = false;
        let mut open_cookie_modal = false;
        let mut do_logout = false;
        let mut switch_to: Option<(String, String)> = None;
        let mut refresh_remote: Option<(String, String)> = None;
        let mut remove_uid: Option<String> = None;

        let panel_w = 272.0;
        let area_resp = egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new((right_x - panel_w).max(12.0), top_y))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(ui_icons::POPOVER_BG)
                    .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 26)))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 24.0);

                        let menu_item = |ui: &mut egui::Ui, label: &str, danger: bool| -> bool {
                            let (r, resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 32.0),
                                Sense::click(),
                            );
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                ui.painter().rect_filled(
                                    r,
                                    CornerRadius::same(8),
                                    if danger {
                                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 36)
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 20)
                                    },
                                );
                            }
                            ui.painter().text(
                                Pos2::new(r.left() + 10.0, r.center().y),
                                Align2::LEFT_CENTER,
                                label,
                                FontId::proportional(13.0),
                                if danger {
                                    Color32::from_rgb(0xff, 0x6b, 0x81)
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 232)
                                },
                            );
                            resp.clicked()
                        };

                        if let Some(ref me) = me {
                            // Logged-in user summary header
                            ui.horizontal(|ui| {
                                let (av_rect, _) =
                                    ui.allocate_exact_size(Vec2::splat(38.0), Sense::hover());
                                if let Some(tex) = self.images.get(&me.avatar, 128) {
                                    image_cache::paint_cover_image(
                                        ui.painter(),
                                        av_rect,
                                        CornerRadius::same(19),
                                        tex,
                                        Color32::WHITE,
                                    );
                                } else {
                                    ui.painter().circle_filled(
                                        av_rect.center(),
                                        19.0,
                                        author_color(&me.nickname),
                                    );
                                }
                                ui.add_space(6.0);
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.label(
                                        egui::RichText::new(&me.nickname)
                                            .font(FontId::proportional(14.0))
                                            .strong()
                                            .color(Color32::WHITE),
                                    );
                                    let sub = if !me.handle.is_empty() {
                                        format!("抖音号：{}", me.handle)
                                    } else {
                                        format!(
                                            "粉丝 {} · 喜欢 {}",
                                            short_count(me.followers),
                                            short_count(me.favoriting_count)
                                        )
                                    };
                                    ui.label(
                                        egui::RichText::new(sub)
                                            .font(FontId::proportional(11.0))
                                            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                                    );
                                });
                            });

                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(6.0);

                            if menu_item(ui, "我的喜欢", false) {
                                go_collection = Some(CollectionKind::Liked);
                                close_menu = true;
                            }
                            if menu_item(ui, "我的收藏", false) {
                                go_collection = Some(CollectionKind::Collected);
                                close_menu = true;
                            }
                            if menu_item(ui, "我的作品主页", false) {
                                go_self_works = true;
                                close_menu = true;
                            }
                        } else {
                            ui.label(
                                egui::RichText::new("游客模式")
                                    .font(FontId::proportional(14.0))
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "已保存 {} 个账号，点击一键切换",
                                    saved_accounts.len()
                                ))
                                .font(FontId::proportional(11.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 135)),
                            );
                        }

                        if !saved_accounts.is_empty() {
                            ui.add_space(6.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "已保存账号（{}）",
                                    saved_accounts.len()
                                ))
                                .font(FontId::proportional(11.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                            );
                            ui.add_space(4.0);

                            let row_w = ui.available_width();
                            egui::ScrollArea::vertical()
                                .id_salt("saved_accounts_scroll")
                                .max_height(196.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 3.0;
                                    for acc in &saved_accounts {
                                        let is_active = me
                                            .as_ref()
                                            .is_some_and(|m| m.sec_uid == acc.sec_uid);
                                        let is_switching =
                                            switching_uid.as_deref() == Some(acc.sec_uid.as_str());
                                        let (row_rect, row_resp) = ui.allocate_exact_size(
                                            Vec2::new(row_w, 36.0),
                                            Sense::click(),
                                        );
                                        let del_rect = Rect::from_center_size(
                                            Pos2::new(row_rect.right() - 15.0, row_rect.center().y),
                                            Vec2::splat(22.0),
                                        );
                                        let del_resp = ui
                                            .interact(
                                                del_rect,
                                                ui.make_persistent_id(("rm_acc", &acc.sec_uid)),
                                                Sense::click(),
                                            )
                                            .on_hover_text("移除此已保存账号");

                                        let row_hover = row_resp.hovered() && !del_resp.hovered();
                                        if row_hover || del_resp.hovered() {
                                            ui.ctx()
                                                .set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }

                                        let bg = if is_active {
                                            Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 28)
                                        } else if row_hover {
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 18)
                                        } else {
                                            Color32::TRANSPARENT
                                        };
                                        if bg != Color32::TRANSPARENT {
                                            ui.painter().rect_filled(
                                                row_rect,
                                                CornerRadius::same(8),
                                                bg,
                                            );
                                        }
                                        if is_active {
                                            ui.painter().rect_stroke(
                                                row_rect,
                                                CornerRadius::same(8),
                                                Stroke::new(
                                                    1.0,
                                                    Color32::from_rgba_unmultiplied(
                                                        0xfe, 0x2c, 0x55, 95,
                                                    ),
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                        }

                                        let av_rect = Rect::from_center_size(
                                            Pos2::new(row_rect.left() + 18.0, row_rect.center().y),
                                            Vec2::splat(24.0),
                                        );
                                        let display_name = if acc.nickname.trim().is_empty() {
                                            if acc.handle.trim().is_empty() {
                                                "抖音账号"
                                            } else {
                                                acc.handle.as_str()
                                            }
                                        } else {
                                            acc.nickname.as_str()
                                        };
                                        if let Some(tex) = self.images.get(&acc.avatar, 96) {
                                            image_cache::paint_cover_image(
                                                ui.painter(),
                                                av_rect,
                                                CornerRadius::same(12),
                                                tex,
                                                Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().circle_filled(
                                                av_rect.center(),
                                                12.0,
                                                author_color(display_name),
                                            );
                                            let initial = display_name
                                                .chars()
                                                .next()
                                                .map(|c| c.to_uppercase().to_string())
                                                .unwrap_or_else(|| "抖".into());
                                            ui.painter().text(
                                                av_rect.center(),
                                                Align2::CENTER_CENTER,
                                                initial,
                                                FontId::proportional(11.0),
                                                Color32::WHITE,
                                            );
                                        }

                                        let badge_text = if is_switching {
                                            Some(("切换中…", Color32::from_rgba_unmultiplied(255, 255, 255, 165)))
                                        } else if is_active {
                                            Some(("当前", ui_icons::ACCENT))
                                        } else {
                                            None
                                        };
                                        let badge_w = if badge_text.is_some() { 38.0 } else { 0.0 };
                                        let name_left = av_rect.right() + 8.0;
                                        let name_max_w =
                                            (del_rect.left() - name_left - badge_w - 6.0).max(40.0);

                                        let mut name_job = egui::text::LayoutJob::single_section(
                                            display_name.to_owned(),
                                            egui::TextFormat::simple(
                                                FontId::proportional(12.5),
                                                if is_active {
                                                    Color32::WHITE
                                                } else {
                                                    Color32::from_rgba_unmultiplied(
                                                        255, 255, 255, 224,
                                                    )
                                                },
                                            ),
                                        );
                                        name_job.wrap = egui::text::TextWrapping {
                                            max_width: name_max_w,
                                            max_rows: 1,
                                            break_anywhere: true,
                                            overflow_character: Some('…'),
                                        };
                                        let name_g = ui.painter().layout_job(name_job);
                                        ui.painter().galley(
                                            Pos2::new(
                                                name_left,
                                                row_rect.center().y - name_g.size().y * 0.5,
                                            ),
                                            name_g,
                                            Color32::WHITE,
                                        );

                                        if let Some((tag, col)) = badge_text {
                                            ui.painter().text(
                                                Pos2::new(
                                                    del_rect.left() - 6.0,
                                                    row_rect.center().y,
                                                ),
                                                Align2::RIGHT_CENTER,
                                                tag,
                                                FontId::proportional(10.5),
                                                col,
                                            );
                                        }

                                        if del_resp.hovered() {
                                            ui.painter().rect_filled(
                                                del_rect,
                                                CornerRadius::same(6),
                                                Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 42),
                                            );
                                        }
                                        ui_icons::draw_close(
                                            ui.painter(),
                                            del_rect.center(),
                                            9.5,
                                            if del_resp.hovered() {
                                                Color32::from_rgb(0xff, 0x80, 0x93)
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 110)
                                            },
                                        );

                                        if del_resp.clicked() {
                                            remove_uid = Some(acc.sec_uid.clone());
                                        } else if row_resp.clicked()
                                            && !del_resp.hovered()
                                            && !is_active
                                            && switching_uid.is_none()
                                        {
                                            switch_to = Some((
                                                acc.sec_uid.clone(),
                                                display_name.to_owned(),
                                            ));
                                        }
                                    }
                                });
                        }

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);
                        if let Some(ref me) = me {
                            let has_remote_url = saved_accounts
                                .iter()
                                .any(|a| a.sec_uid == me.sec_uid && a.token_url.is_some());
                            if has_remote_url
                                && switching_uid.is_none()
                                && menu_item(ui, "刷新网络 Token", false)
                            {
                                refresh_remote =
                                    Some((me.sec_uid.clone(), me.nickname.clone()));
                                close_menu = true;
                            }
                        }
                        if menu_item(ui, "+ 添加 / 更新账号", false) {
                            open_cookie_modal = true;
                            close_menu = true;
                        }
                        if me.is_some() && menu_item(ui, "切回游客模式", true) {
                            do_logout = true;
                            close_menu = true;
                        }
                    });
            });

        // Close if clicked outside the popover
        if ctx.input(|i| i.pointer.any_pressed()) {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !area_resp.response.rect.contains(pos) && pos.y > TOP_BAR_H {
                    close_menu = true;
                }
            }
        }

        if close_menu {
            self.account_menu_open = false;
        }
        if let Some(uid) = remove_uid {
            self.remove_saved_account(uid);
        } else if let Some((uid, name)) = refresh_remote {
            self.refresh_remote_account(uid, &name);
        } else if let Some((uid, name)) = switch_to {
            self.switch_account(uid, &name);
        } else if let Some(kind) = go_collection {
            self.open_collection(kind);
        } else if go_self_works {
            if let Some(me) = me {
                self.open_author_page(me.sec_uid, me.nickname, me.avatar);
            }
        } else if open_cookie_modal {
            self.login_modal.pending_after_login = None;
            self.open_login_modal();
        } else if do_logout {
            self.logout();
        }
    }

    fn draw_login_modal(
        &mut self,
        ctx: &egui::Context,
        backdrop_id: egui::Id,
        card_id: egui::Id,
    ) {
        if !self.login_modal.open {
            return;
        }

        let screen = ctx.content_rect();
        // Dark backdrop catching clicks outside the modal
        let mut want_close = false;
        egui::Area::new(backdrop_id)
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(175));
                if resp.clicked() && !self.login_modal.submitting {
                    want_close = true;
                }
            });

        let mut want_submit = false;
        let mut want_clear = false;
        let mut want_paste_btn = false;
        let mut want_remote_submit = false;
        let mut want_remote_clear = false;
        let mut want_remote_paste = false;
        let mut want_start_browser = false;
        let mut want_cancel_browser = false;
        let mut switch_tab: Option<LoginTab> = None;

        let browser_active = self.login_modal.browser_session.is_some();
        let modal_w = (screen.width() - 48.0).clamp(340.0, 560.0);
        egui::Area::new(card_id)
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x18, 0x19, 0x20))
                    .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 32)))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_width(modal_w - 40.0);

                        // Header row
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(if self.me.is_some() || !self.saved_accounts.is_empty() {
                                    "添加 / 更新抖音账号"
                                } else {
                                    "登录抖音账号（只读模式）"
                                })
                                .font(bold_font(17.0))
                                .color(Color32::WHITE),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let (r, resp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(
                                        r,
                                        CornerRadius::same(8),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                                    );
                                }
                                ui_icons::draw_close(
                                    ui.painter(),
                                    r.center(),
                                    13.0,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 200),
                                );
                                if resp.clicked() && !self.login_modal.submitting {
                                    want_close = true;
                                }
                            });
                        });

                        ui.add_space(10.0);

                        // Mode tabs: Browser QR Login vs Manual Cookie Import vs Remote Token URL
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                            for (tab, label) in [
                                (LoginTab::BrowserQr, "扫码登录（推荐）"),
                                (LoginTab::PasteCookie, "手动导入 Cookie"),
                                (LoginTab::RemoteToken, "网络拉取 Token"),
                            ] {
                                let active = self.login_modal.tab == tab;
                                let g = ui.painter().layout_no_wrap(
                                    label.to_owned(),
                                    FontId::proportional(13.0),
                                    if active {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 160)
                                    },
                                );
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(g.size().x + 24.0, 30.0),
                                    Sense::click(),
                                );
                                if resp.hovered() && !self.login_modal.submitting {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let bg = if active {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                                } else if resp.hovered() {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 16)
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 8)
                                };
                                ui.painter().rect_filled(r, CornerRadius::same(15), bg);
                                if active {
                                    ui.painter().rect_stroke(
                                        r,
                                        CornerRadius::same(15),
                                        Stroke::new(
                                            1.0,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 55),
                                        ),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                                ui.painter().galley(
                                    Pos2::new(
                                        r.center().x - g.size().x * 0.5,
                                        r.center().y - g.size().y * 0.5,
                                    ),
                                    g,
                                    Color32::WHITE,
                                );
                                if resp.clicked() && !active && !self.login_modal.submitting {
                                    switch_tab = Some(tab);
                                }
                            }
                        });

                        ui.add_space(12.0);

                        match self.login_modal.tab {
                            LoginTab::BrowserQr => {
                                egui::Frame::NONE
                                    .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 10))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(egui::Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        for line in [
                                            "1. 点击下方按钮，将使用系统自带 Edge / Chrome 打开独立临时抖音官网窗口",
                                            "2. 在官网页面用手机抖音扫码确认（支持原版安全验证，不碰你日常浏览器数据）",
                                            "3. 检测到登录成功后自动保存 Cookie、关闭登录窗口并清理临时目录（纯只读不发写请求）",
                                        ] {
                                            ui.label(
                                                egui::RichText::new(line)
                                                    .font(FontId::proportional(12.5))
                                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 195)),
                                            );
                                        }
                                    });

                                if let Some(status) = &self.login_modal.browser_status {
                                    ui.add_space(10.0);
                                    egui::Frame::NONE
                                        .fill(Color32::from_rgba_unmultiplied(69, 217, 232, 22))
                                        .stroke(Stroke::new(
                                            1.0,
                                            Color32::from_rgba_unmultiplied(69, 217, 232, 80),
                                        ))
                                        .corner_radius(CornerRadius::same(8))
                                        .inner_margin(egui::Margin::symmetric(12, 8))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new(status)
                                                    .font(FontId::proportional(12.5))
                                                    .color(Color32::from_rgb(0x88, 0xe8, 0xf2)),
                                            );
                                        });
                                }

                                if let Some(err) = &self.login_modal.error {
                                    ui.add_space(8.0);
                                    ui.label(
                                        egui::RichText::new(err)
                                            .font(FontId::proportional(12.0))
                                            .color(Color32::from_rgb(0xff, 0x7b, 0x89)),
                                    );
                                }

                                ui.add_space(14.0);

                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("仅保存在本机，不上传第三方")
                                            .font(FontId::proportional(11.0))
                                            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 105)),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let primary_label = if self.login_modal.submitting {
                                                "验证中…"
                                            } else if browser_active {
                                                "取消扫码"
                                            } else {
                                                "打开抖音官网扫码登录"
                                            };
                                            let g = ui.painter().layout_no_wrap(
                                                primary_label.to_owned(),
                                                FontId::proportional(12.5),
                                                Color32::WHITE,
                                            );
                                            let (r, resp) = ui.allocate_exact_size(
                                                Vec2::new(g.size().x + 28.0, 32.0),
                                                Sense::click(),
                                            );
                                            if resp.hovered() && !self.login_modal.submitting {
                                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                            }
                                            let bg = if self.login_modal.submitting {
                                                ui_icons::ACCENT.linear_multiply(0.55)
                                            } else if browser_active {
                                                if resp.hovered() {
                                                    Color32::from_rgba_unmultiplied(255, 255, 255, 42)
                                                } else {
                                                    Color32::from_rgba_unmultiplied(255, 255, 255, 26)
                                                }
                                            } else if resp.hovered() {
                                                Color32::from_rgb(0xff, 0x42, 0x67)
                                            } else {
                                                ui_icons::ACCENT
                                            };
                                            ui.painter().rect_filled(r, CornerRadius::same(16), bg);
                                            ui.painter().galley(
                                                Pos2::new(
                                                    r.center().x - g.size().x * 0.5,
                                                    r.center().y - g.size().y * 0.5,
                                                ),
                                                g,
                                                Color32::WHITE,
                                            );
                                            if resp.clicked() && !self.login_modal.submitting {
                                                if browser_active {
                                                    want_cancel_browser = true;
                                                } else {
                                                    want_start_browser = true;
                                                }
                                            }

                                            ui.add_space(8.0);
                                            if pill_button(ui, "关闭") && !self.login_modal.submitting {
                                                want_close = true;
                                            }
                                        },
                                    );
                                });
                            }
                            LoginTab::PasteCookie => {
                                // Concise 3-step guide
                                egui::Frame::NONE
                                    .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 10))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(egui::Margin::symmetric(12, 10))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 4.0;
                                        for line in [
                                            "1. 在 Chrome / Edge 打开 www.douyin.com 并登录账号",
                                            "2. 按 F12 → 网络 (Network) → 刷新页面 → 点开任意 www.douyin.com 请求",
                                            "3. 复制请求标头里整段 cookie 值粘贴到下方（也支持 Cookie-Editor JSON）",
                                        ] {
                                            ui.label(
                                                egui::RichText::new(line)
                                                    .font(FontId::proportional(12.0))
                                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
                                            );
                                        }
                                    });

                                ui.add_space(12.0);

                                // Multiline scrollable Cookie box
                                egui::Frame::NONE
                                    .fill(Color32::from_rgb(0x0d, 0x0e, 0x13))
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                                    ))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        egui::ScrollArea::vertical()
                                            .id_salt("cookie_input_scroll")
                                            .max_height(130.0)
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::TextEdit::multiline(
                                                        &mut self.login_modal.cookie_input,
                                                    )
                                                    .id(ui.make_persistent_id("cookie_text_edit"))
                                                    .frame(egui::Frame::NONE)
                                                    .desired_rows(5)
                                                    .desired_width(f32::INFINITY)
                                                    .font(FontId::monospace(11.5))
                                                    .hint_text(
                                                        "在此粘贴 Cookie（如：ttwid=...; sessionid=...; UIFID=...）",
                                                    )
                                                    .text_color(Color32::from_rgba_unmultiplied(
                                                        255, 255, 255, 230,
                                                    )),
                                                );
                                            });
                                    });

                                if let Some(err) = &self.login_modal.error {
                                    ui.add_space(8.0);
                                    ui.label(
                                        egui::RichText::new(err)
                                            .font(FontId::proportional(12.0))
                                            .color(Color32::from_rgb(0xff, 0x7b, 0x89)),
                                    );
                                }

                                ui.add_space(12.0);

                                // Action buttons
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("仅保存在本机，不上传第三方")
                                            .font(FontId::proportional(11.0))
                                            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 105)),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            // Primary submit button
                                            let submit_label = if self.login_modal.submitting {
                                                "验证中…"
                                            } else {
                                                "验证并登录"
                                            };
                                            let g = ui.painter().layout_no_wrap(
                                                submit_label.to_owned(),
                                                FontId::proportional(12.5),
                                                Color32::WHITE,
                                            );
                                            let (r, resp) = ui.allocate_exact_size(
                                                Vec2::new(g.size().x + 26.0, 30.0),
                                                Sense::click(),
                                            );
                                            if resp.hovered() && !self.login_modal.submitting {
                                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                            }
                                            let bg = if self.login_modal.submitting {
                                                ui_icons::ACCENT.linear_multiply(0.55)
                                            } else if resp.hovered() {
                                                Color32::from_rgb(0xff, 0x42, 0x67)
                                            } else {
                                                ui_icons::ACCENT
                                            };
                                            ui.painter().rect_filled(r, CornerRadius::same(15), bg);
                                            ui.painter().galley(
                                                Pos2::new(
                                                    r.center().x - g.size().x * 0.5,
                                                    r.center().y - g.size().y * 0.5,
                                                ),
                                                g,
                                                Color32::WHITE,
                                            );
                                            if resp.clicked() && !self.login_modal.submitting {
                                                want_submit = true;
                                            }

                                            ui.add_space(8.0);
                                            if pill_button(ui, "从剪贴板粘贴") {
                                                want_paste_btn = true;
                                            }
                                            ui.add_space(4.0);
                                            if !self.login_modal.cookie_input.is_empty()
                                                && pill_button(ui, "清空")
                                            {
                                                want_clear = true;
                                            }
                                            ui.add_space(4.0);
                                             if pill_button(ui, "取消") && !self.login_modal.submitting {
                                                 want_close = true;
                                             }
                                         },
                                     );
                                 });
                             }
                             LoginTab::RemoteToken => {
                                 egui::Frame::NONE
                                     .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 10))
                                     .corner_radius(CornerRadius::same(10))
                                     .inner_margin(egui::Margin::symmetric(12, 10))
                                     .show(ui, |ui| {
                                         ui.spacing_mut().item_spacing.y = 4.0;
                                         for line in [
                                             "1. 输入返回抖音 Cookie / Token 的 HTTP(S) 接口地址（如自建同步服务）",
                                             "2. 支持纯文本 Cookie、Cookie-Editor JSON 数组，或包含 cookie / token 字段的 JSON",
                                             "3. 仅向你填写的地址发 GET 请求拉取，凭证仅存本机，过期后支持自动重新拉取",
                                         ] {
                                             ui.label(
                                                 egui::RichText::new(line)
                                                     .font(FontId::proportional(12.0))
                                                     .color(Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
                                             );
                                         }
                                     });

                                 ui.add_space(12.0);

                                 // Single-line URL input box
                                 egui::Frame::NONE
                                     .fill(Color32::from_rgb(0x0d, 0x0e, 0x13))
                                     .stroke(Stroke::new(
                                         1.0,
                                         Color32::from_rgba_unmultiplied(255, 255, 255, 36),
                                     ))
                                     .corner_radius(CornerRadius::same(10))
                                     .inner_margin(egui::Margin::symmetric(10, 9))
                                     .show(ui, |ui| {
                                         let resp = ui.add(
                                             egui::TextEdit::singleline(
                                                 &mut self.login_modal.remote_url,
                                             )
                                             .id(ui.make_persistent_id("remote_token_url_edit"))
                                             .frame(egui::Frame::NONE)
                                             .desired_width(f32::INFINITY)
                                             .font(FontId::monospace(12.0))
                                             .hint_text(
                                                 "例如：http://127.0.0.1:8080/cookies/1",
                                             )
                                             .text_color(Color32::from_rgba_unmultiplied(
                                                 255, 255, 255, 235,
                                             )),
                                         );
                                         if self.login_modal.remote_url_focus_next {
                                             resp.request_focus();
                                             self.login_modal.remote_url_focus_next = false;
                                         }
                                         if resp.lost_focus()
                                             && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                             && !self.login_modal.submitting
                                         {
                                             want_remote_submit = true;
                                         }
                                     });

                                 if let Some(err) = &self.login_modal.error {
                                     ui.add_space(8.0);
                                     ui.label(
                                         egui::RichText::new(err)
                                             .font(FontId::proportional(12.0))
                                             .color(Color32::from_rgb(0xff, 0x7b, 0x89)),
                                     );
                                 }

                                 ui.add_space(14.0);

                                 ui.horizontal(|ui| {
                                     ui.label(
                                         egui::RichText::new("登录态仍为纯只读，不发写请求")
                                             .font(FontId::proportional(11.0))
                                             .color(Color32::from_rgba_unmultiplied(255, 255, 255, 105)),
                                     );
                                     ui.with_layout(
                                         egui::Layout::right_to_left(egui::Align::Center),
                                         |ui| {
                                             let submit_label = if self.login_modal.submitting {
                                                 "拉取验证中…"
                                             } else {
                                                 "拉取并登录"
                                             };
                                             let g = ui.painter().layout_no_wrap(
                                                 submit_label.to_owned(),
                                                 FontId::proportional(12.5),
                                                 Color32::WHITE,
                                             );
                                             let (r, resp) = ui.allocate_exact_size(
                                                 Vec2::new(g.size().x + 26.0, 30.0),
                                                 Sense::click(),
                                             );
                                             if resp.hovered() && !self.login_modal.submitting {
                                                 ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                             }
                                             let bg = if self.login_modal.submitting {
                                                 ui_icons::ACCENT.linear_multiply(0.55)
                                             } else if resp.hovered() {
                                                 Color32::from_rgb(0xff, 0x42, 0x67)
                                             } else {
                                                 ui_icons::ACCENT
                                             };
                                             ui.painter().rect_filled(r, CornerRadius::same(15), bg);
                                             ui.painter().galley(
                                                 Pos2::new(
                                                     r.center().x - g.size().x * 0.5,
                                                     r.center().y - g.size().y * 0.5,
                                                 ),
                                                 g,
                                                 Color32::WHITE,
                                             );
                                             if resp.clicked() && !self.login_modal.submitting {
                                                 want_remote_submit = true;
                                             }

                                             ui.add_space(8.0);
                                             if pill_button(ui, "粘贴地址") && !self.login_modal.submitting {
                                                 want_remote_paste = true;
                                             }
                                             ui.add_space(4.0);
                                             if !self.login_modal.remote_url.is_empty()
                                                 && !self.login_modal.submitting
                                                 && pill_button(ui, "清空")
                                             {
                                                 want_remote_clear = true;
                                             }
                                             ui.add_space(4.0);
                                             if pill_button(ui, "取消") && !self.login_modal.submitting {
                                                 want_close = true;
                                             }
                                         },
                                     );
                                 });
                             }
                         }
                     });
             });

         if want_close {
             self.close_login_modal();
         } else if let Some(tab) = switch_tab {
             if tab != LoginTab::BrowserQr {
                 self.cancel_browser_login(true);
             }
             self.login_modal.tab = tab;
             self.login_modal.error = None;
             self.login_modal.remote_url_focus_next = tab == LoginTab::RemoteToken;
         } else if want_start_browser {
             self.start_browser_login(ctx.clone());
         } else if want_cancel_browser {
             self.cancel_browser_login(true);
         } else if want_paste_btn {
             match read_windows_clipboard() {
                 Some(text) if !text.trim().is_empty() => {
                     self.login_modal.cookie_input = text;
                     self.login_modal.error = None;
                 }
                 _ => {
                     self.login_modal.error = Some("剪贴板为空或不包含文本".into());
                 }
             }
         } else if want_clear {
             self.login_modal.cookie_input.clear();
             self.login_modal.error = None;
         } else if want_submit {
             self.submit_login_cookie();
         } else if want_remote_paste {
             match read_windows_clipboard() {
                 Some(text) if !text.trim().is_empty() => {
                     self.login_modal.remote_url = text.trim().to_owned();
                     self.login_modal.error = None;
                 }
                 _ => {
                     self.login_modal.error = Some("剪贴板为空或不包含文本".into());
                 }
             }
         } else if want_remote_clear {
             self.login_modal.remote_url.clear();
             self.login_modal.error = None;
         } else if want_remote_submit {
             self.submit_login_remote_token();
         }
    }

    fn draw_notice_modal(
        &mut self,
        ctx: &egui::Context,
        backdrop_id: egui::Id,
        card_id: egui::Id,
    ) {
        if !self.notice_modal_open {
            return;
        }

        let screen = ctx.content_rect();
        egui::Area::new(backdrop_id)
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(175));
                if resp.clicked() {
                    self.notice_modal_open = false;
                }
            });

        let mut want_close = false;
        let modal_w = (screen.width() - 48.0).clamp(380.0, 580.0);
        let max_body_h = (screen.height() - 180.0).max(220.0);

        egui::Area::new(card_id)
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x18, 0x19, 0x20))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 32),
                    ))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        let inner_w = modal_w - 40.0;
                        ui.set_width(inner_w);

                        // Header row
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("公告与使用说明")
                                    .font(bold_font(17.0))
                                    .color(Color32::WHITE),
                            );
                            ui.add_space(4.0);
                            egui::Frame::NONE
                                .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 16))
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                            .font(FontId::proportional(11.0))
                                            .color(Color32::from_rgba_unmultiplied(
                                                255, 255, 255, 175,
                                            )),
                                    );
                                });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let (r, resp) =
                                    ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(
                                        r,
                                        CornerRadius::same(8),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                                    );
                                }
                                ui_icons::draw_close(
                                    ui.painter(),
                                    r.center(),
                                    13.0,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 200),
                                );
                                if resp.clicked() {
                                    want_close = true;
                                }
                            });
                        });

                        ui.add_space(12.0);

                        egui::ScrollArea::vertical()
                            .max_height(max_body_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.set_width(inner_w);

                                // Highlighted core statement: read-only viewer
                                let card_resp = egui::Frame::NONE
                                    .fill(Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 24))
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 95),
                                    ))
                                    .corner_radius(CornerRadius::same(10))
                                    .inner_margin(egui::Margin {
                                        left: 14,
                                        right: 12,
                                        top: 10,
                                        bottom: 10,
                                    })
                                    .show(ui, |ui| {
                                        ui.set_width(inner_w - 28.0);
                                        ui.label(
                                            egui::RichText::new("核心声明 · 本应用仅提供只读观看")
                                                .font(bold_font(14.0))
                                                .color(Color32::from_rgb(0xff, 0x75, 0x8f)),
                                        );
                                        ui.add_space(4.0);
                                        ui.label(
                                            egui::RichText::new(
                                                "• 本应用定位为轻量级纯观看桌面播放器，不提供、不发送点赞、收藏、关注、发评论、发弹幕等任何写操作请求，从根源保护你的账号安全。\n• 登录态（Cookie）与设置仅保存在本机，所有数据仅在本地运行，不上传任何第三方服务器、不收集遥测信息。\n• 个人开源项目，与抖音（Douyin）及字节跳动无任何官方关联，请使用个人账号合理浏览并遵守平台服务条款。",
                                            )
                                            .font(FontId::proportional(12.5))
                                            .color(Color32::from_rgba_unmultiplied(
                                                255, 255, 255, 225,
                                            )),
                                        );
                                    });
                                // Accent left bar inside the notice highlight card
                                let bar_r = Rect::from_min_max(
                                    Pos2::new(
                                        card_resp.response.rect.left() + 1.0,
                                        card_resp.response.rect.top() + 8.0,
                                    ),
                                    Pos2::new(
                                        card_resp.response.rect.left() + 4.0,
                                        card_resp.response.rect.bottom() - 8.0,
                                    ),
                                );
                                ui.painter().rect_filled(
                                    bar_r,
                                    CornerRadius::same(2),
                                    ui_icons::ACCENT,
                                );

                                ui.add_space(12.0);

                                // App overview
                                ui.label(
                                    egui::RichText::new("应用说明")
                                        .font(bold_font(13.5))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 238)),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(
                                        "simpleDouyin 基于 egui + libmpv 原生硬件加速直出，支持精选推荐、关注页信息流、我的喜欢 / 我的收藏、作者主页与合集、抖音图集（含配乐与存图）、分享链接 / 抖音号直达、多档画质（最高 4K/2K）、实时弹幕、评论区（含动态表情包）、听抖音与无水印下载，并内置本地视频刷片模式（支持拖拽文件/文件夹或命令行打开）。",
                                    )
                                    .font(FontId::proportional(12.2))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
                                );

                                ui.add_space(14.0);

                                // Keyboard shortcuts
                                ui.label(
                                    egui::RichText::new("快捷键一览")
                                        .font(bold_font(13.5))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 238)),
                                );
                                ui.add_space(6.0);

                                let shortcuts: [(&str, &str); 14] = [
                                    ("↓ / J / 滚轮下", "下一个视频"),
                                    ("↑ / K / 滚轮上", "上一个视频"),
                                    ("Space", "播放 / 暂停"),
                                    ("← / →", "快退/快进 5 秒 · 图集切图"),
                                    ("M", "静音 / 取消静音"),
                                    ("Y", "网页全屏"),
                                    ("F / F11", "系统全屏"),
                                    ("C", "清屏模式"),
                                    ("D", "开启 / 关闭弹幕"),
                                    ("Ctrl + K", "链接直达 / 找人"),
                                    ("Ctrl + O", "打开本地视频"),
                                    ("拖入文件/文件夹", "本地刷片播放"),
                                    ("F8", "性能诊断面板"),
                                    ("Esc", "返回 / 关闭弹窗"),
                                ];

                                let col_w = ((inner_w - 14.0) * 0.5).max(150.0);
                                for pair in shortcuts.chunks(2) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 14.0;
                                        for &(key, desc) in pair {
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(col_w, 26.0),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    egui::Frame::NONE
                                                        .fill(Color32::from_rgba_unmultiplied(
                                                            255, 255, 255, 16,
                                                        ))
                                                        .stroke(Stroke::new(
                                                            1.0,
                                                            Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 34,
                                                            ),
                                                        ))
                                                        .corner_radius(CornerRadius::same(5))
                                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                                        .show(ui, |ui| {
                                                            ui.label(
                                                                egui::RichText::new(key)
                                                                    .font(FontId::proportional(
                                                                        11.2,
                                                                    ))
                                                                    .color(Color32::from_rgba_unmultiplied(
                                                                        255, 255, 255, 235,
                                                                    )),
                                                            );
                                                        });
                                                    ui.add_space(4.0);
                                                    ui.label(
                                                        egui::RichText::new(desc)
                                                            .font(FontId::proportional(12.0))
                                                            .color(Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, 190,
                                                            )),
                                                    );
                                                },
                                            );
                                        }
                                    });
                                    ui.add_space(2.0);
                                }
                            });

                        ui.add_space(12.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if pill_button(ui, "我知道了") {
                                want_close = true;
                            }
                        });
                    });
            });

        if want_close {
            self.notice_modal_open = false;
        }
    }

    fn draw_jump_modal(
        &mut self,
        ctx: &egui::Context,
        backdrop_id: egui::Id,
        card_id: egui::Id,
    ) {
        if !self.jump_modal.open {
            return;
        }

        let screen = ctx.content_rect();
        egui::Area::new(backdrop_id)
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(175));
                if resp.clicked() {
                    self.jump_modal.open = false;
                }
            });

        let mut want_close = false;
        let mut want_submit = false;
        let mut want_paste_go = false;
        let mut want_clear = false;
        let mut picked_user: Option<douyin::AuthorProfile> = None;
        let mut picked_history: Option<danmaku::JumpHistoryEntry> = None;
        let mut delete_history: Option<(danmaku::JumpHistoryKind, String)> = None;
        let mut want_clear_history = false;

        let modal_w = (screen.width() - 48.0).clamp(360.0, 560.0);
        egui::Area::new(card_id)
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(Color32::from_rgb(0x18, 0x19, 0x20))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 32),
                    ))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_width(modal_w - 40.0);

                        // Header row
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("链接直达 / 查找用户")
                                    .font(FontId::proportional(17.0))
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let (r, resp) =
                                    ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(
                                        r,
                                        CornerRadius::same(8),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                                    );
                                }
                                ui_icons::draw_close(
                                    ui.painter(),
                                    r.center(),
                                    13.0,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 200),
                                );
                                if resp.clicked() {
                                    want_close = true;
                                }
                            });
                        });

                        ui.add_space(10.0);

                        // Input box
                        let mut enter_pressed = false;
                        egui::Frame::NONE
                            .fill(Color32::from_rgb(0x0d, 0x0e, 0x13))
                            .stroke(Stroke::new(
                                1.0,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 38),
                            ))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                let edit_id = ui.make_persistent_id("jump_text_edit");
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut self.jump_modal.input)
                                        .id(edit_id)
                                        .frame(egui::Frame::NONE)
                                        .desired_width(f32::INFINITY)
                                        .font(FontId::proportional(13.0))
                                        .hint_text(
                                            "粘贴抖音分享口令 / v.douyin.com 短链 / 视频或用户链接 / sec_uid / 抖音号",
                                        )
                                        .text_color(Color32::from_rgba_unmultiplied(
                                            255, 255, 255, 238,
                                        )),
                                );
                                if self.jump_modal.focus_next {
                                    resp.request_focus();
                                    self.jump_modal.focus_next = false;
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    enter_pressed = true;
                                }
                            });
                        if enter_pressed && !self.jump_modal.submitting {
                            want_submit = true;
                        }

                        ui.add_space(7.0);
                        ui.label(
                            egui::RichText::new(
                                "支持：v.douyin.com 分享口令 · douyin.com/video/… · douyin.com/user/… · sec_uid · 抖音号/昵称",
                            )
                            .font(FontId::proportional(11.2))
                            .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                        );

                        if let Some(err) = &self.jump_modal.error {
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new(err)
                                    .font(FontId::proportional(12.0))
                                    .color(Color32::from_rgb(0xff, 0x7b, 0x89)),
                            );
                        }

                        ui.add_space(12.0);

                        // Action buttons
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("快捷键 Ctrl+K")
                                    .font(FontId::proportional(11.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 95)),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let submit_label = if self.jump_modal.submitting {
                                    "解析中…"
                                } else {
                                    "直达"
                                };
                                let g = ui.painter().layout_no_wrap(
                                    submit_label.to_owned(),
                                    FontId::proportional(12.5),
                                    Color32::WHITE,
                                );
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(g.size().x + 28.0, 30.0),
                                    Sense::click(),
                                );
                                if resp.hovered() && !self.jump_modal.submitting {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                let bg = if self.jump_modal.submitting {
                                    ui_icons::ACCENT.linear_multiply(0.55)
                                } else if resp.hovered() {
                                    Color32::from_rgb(0xff, 0x42, 0x67)
                                } else {
                                    ui_icons::ACCENT
                                };
                                ui.painter().rect_filled(r, CornerRadius::same(15), bg);
                                ui.painter().galley(
                                    Pos2::new(
                                        r.center().x - g.size().x * 0.5,
                                        r.center().y - g.size().y * 0.5,
                                    ),
                                    g,
                                    Color32::WHITE,
                                );
                                if resp.clicked() && !self.jump_modal.submitting {
                                    want_submit = true;
                                }

                                ui.add_space(8.0);
                                if pill_button(ui, "粘贴并直达") && !self.jump_modal.submitting {
                                    want_paste_go = true;
                                }
                                ui.add_space(4.0);
                                if !self.jump_modal.input.is_empty() && pill_button(ui, "清空") {
                                    want_clear = true;
                                }
                                ui.add_space(4.0);
                                if pill_button(ui, "取消") {
                                    want_close = true;
                                }
                            });
                        });

                        // Candidate users list (when searching by 抖音号 / nickname with multiple hits)
                        if !self.jump_modal.candidates.is_empty() {
                            ui.add_space(12.0);
                            ui.painter().line_segment(
                                [
                                    Pos2::new(ui.min_rect().left(), ui.cursor().top()),
                                    Pos2::new(ui.min_rect().right(), ui.cursor().top()),
                                ],
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new(format!(
                                    "「{}」找到 {} 位用户（点击进入主页）",
                                    self.jump_modal.candidates_query,
                                    self.jump_modal.candidates.len()
                                ))
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 175)),
                            );
                            ui.add_space(6.0);

                            let candidates = self.jump_modal.candidates.clone();
                            let max_list_h = (screen.height() * 0.48).clamp(240.0, 380.0);
                            let cand_h = (candidates.len() as f32 * 60.0).clamp(54.0, max_list_h);
                            egui::ScrollArea::vertical()
                                .id_salt("jump_candidates_scroll")
                                .min_scrolled_height(cand_h)
                                .max_height(max_list_h)
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    for (idx, u) in candidates.iter().enumerate() {
                                        let row_w = ui.available_width().max(260.0);
                                        let (row_rect, row_resp) = ui.allocate_exact_size(
                                            Vec2::new(row_w, 54.0),
                                            Sense::click(),
                                        );
                                        if row_resp.hovered() {
                                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        ui.painter().rect_filled(
                                            row_rect,
                                            CornerRadius::same(10),
                                            if row_resp.hovered() {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 22)
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 10)
                                            },
                                        );

                                        let av_rect = Rect::from_center_size(
                                            Pos2::new(row_rect.left() + 28.0, row_rect.center().y),
                                            Vec2::splat(38.0),
                                        );
                                        let av_near = ui.clip_rect().expand(160.0).intersects(av_rect);
                                        if let Some(tex) = av_near.then(|| self.images.get(&u.avatar, 128)).flatten() {
                                            image_cache::paint_cover_image(
                                                ui.painter(),
                                                av_rect,
                                                CornerRadius::same(19),
                                                tex,
                                                Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().circle_filled(
                                                av_rect.center(),
                                                19.0,
                                                author_color(&u.nickname),
                                            );
                                            let ch = u
                                                .nickname
                                                .chars()
                                                .next()
                                                .map(|c| c.to_uppercase().to_string())
                                                .unwrap_or_else(|| "抖".into());
                                            ui.painter().text(
                                                av_rect.center(),
                                                Align2::CENTER_CENTER,
                                                ch,
                                                FontId::proportional(14.0),
                                                Color32::WHITE,
                                            );
                                        }

                                        let text_left = av_rect.right() + 12.0;
                                        let text_right = row_rect.right() - 62.0;
                                        let name = if u.nickname.is_empty() {
                                            "抖音用户"
                                        } else {
                                            u.nickname.as_str()
                                        };
                                        let name_line = if !u.handle.is_empty() {
                                            format!("{name}  ·  抖音号 {}", u.handle)
                                        } else {
                                            name.to_owned()
                                        };
                                        let clip_painter = ui.painter().with_clip_rect(
                                            Rect::from_min_max(
                                                Pos2::new(text_left, row_rect.top()),
                                                Pos2::new(text_right.max(text_left + 40.0), row_rect.bottom()),
                                            ),
                                        );
                                        clip_painter.text(
                                            Pos2::new(text_left, row_rect.top() + 17.0),
                                            Align2::LEFT_CENTER,
                                            name_line,
                                            FontId::proportional(13.0),
                                            Color32::WHITE,
                                        );
                                        let sub = format!(
                                            "粉丝 {}  ·  作品 {}",
                                            short_count(u.followers),
                                            short_count(u.works)
                                        );
                                        clip_painter.text(
                                            Pos2::new(text_left, row_rect.top() + 37.0),
                                            Align2::LEFT_CENTER,
                                            sub,
                                            FontId::proportional(11.2),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 145),
                                        );

                                        ui.painter().text(
                                            Pos2::new(row_rect.right() - 14.0, row_rect.center().y),
                                            Align2::RIGHT_CENTER,
                                            "进主页 ›",
                                            FontId::proportional(11.5),
                                            if row_resp.hovered() {
                                                ui_icons::ACCENT
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 130)
                                            },
                                        );

                                        if row_resp.clicked() {
                                            picked_user = Some(u.clone());
                                        }
                                        let _ = idx;
                                    }
                                });
                        } else if !self.settings.jump_history.is_empty() {
                            // Recent successful jump history
                            ui.add_space(12.0);
                            ui.painter().line_segment(
                                [
                                    Pos2::new(ui.min_rect().left(), ui.cursor().top()),
                                    Pos2::new(ui.min_rect().right(), ui.cursor().top()),
                                ],
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "最近跳转（{}）",
                                        self.settings.jump_history.len()
                                    ))
                                    .font(FontId::proportional(12.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 175)),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    let clear_resp = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new("清空记录")
                                                .font(FontId::proportional(11.5))
                                                .color(Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 140,
                                                )),
                                        )
                                        .sense(Sense::click()),
                                    );
                                    if clear_resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    if clear_resp.clicked() {
                                        want_clear_history = true;
                                    }
                                });
                            });
                            ui.add_space(6.0);

                            let history = self.settings.jump_history.clone();
                            let max_list_h = (screen.height() * 0.48).clamp(240.0, 380.0);
                            let hist_h = (history.len() as f32 * 58.0).clamp(52.0, max_list_h);
                            egui::ScrollArea::vertical()
                                .id_salt("jump_history_scroll")
                                .min_scrolled_height(hist_h)
                                .max_height(max_list_h)
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    for (idx, h) in history.iter().enumerate() {
                                        let row_w = ui.available_width().max(260.0);
                                        let (row_rect, _) = ui.allocate_exact_size(
                                            Vec2::new(row_w, 52.0),
                                            Sense::hover(),
                                        );
                                        let del_rect = Rect::from_center_size(
                                            Pos2::new(row_rect.right() - 18.0, row_rect.center().y),
                                            Vec2::splat(22.0),
                                        );
                                        let hit_rect = Rect::from_min_max(
                                            row_rect.min,
                                            Pos2::new(del_rect.left() - 4.0, row_rect.bottom()),
                                        );
                                        let row_resp = ui.interact(
                                            hit_rect,
                                            ui.make_persistent_id(("jump_hist_row", idx, &h.target_id)),
                                            Sense::click(),
                                        );
                                        let del_resp = ui
                                            .interact(
                                                del_rect,
                                                ui.make_persistent_id(("jump_hist_del", idx, &h.target_id)),
                                                Sense::click(),
                                            )
                                            .on_hover_text("删除此条记录");

                                        let hovered = row_resp.hovered() || del_resp.hovered();
                                        if hovered {
                                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        ui.painter().rect_filled(
                                            row_rect,
                                            CornerRadius::same(10),
                                            if row_resp.hovered() {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 22)
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 10)
                                            },
                                        );

                                        let is_author = matches!(h.kind, danmaku::JumpHistoryKind::Author);
                                        let thumb_rect = Rect::from_center_size(
                                            Pos2::new(row_rect.left() + 26.0, row_rect.center().y),
                                            Vec2::splat(36.0),
                                        );
                                        let thumb_rad = if is_author {
                                            CornerRadius::same(18)
                                        } else {
                                            CornerRadius::same(7)
                                        };
                                        let thumb_near = ui.clip_rect().expand(160.0).intersects(thumb_rect);
                                        if let Some(tex) = thumb_near.then(|| self.images.get(&h.image_url, 128)).flatten() {
                                            image_cache::paint_cover_image(
                                                ui.painter(),
                                                thumb_rect,
                                                thumb_rad,
                                                tex,
                                                Color32::WHITE,
                                            );
                                        } else if is_author {
                                            ui.painter().circle_filled(
                                                thumb_rect.center(),
                                                18.0,
                                                author_color(&h.title),
                                            );
                                            let ch = h
                                                .title
                                                .chars()
                                                .next()
                                                .map(|c| c.to_uppercase().to_string())
                                                .unwrap_or_else(|| "抖".into());
                                            ui.painter().text(
                                                thumb_rect.center(),
                                                Align2::CENTER_CENTER,
                                                ch,
                                                FontId::proportional(13.5),
                                                Color32::WHITE,
                                            );
                                        } else {
                                            ui.painter().rect_filled(
                                                thumb_rect,
                                                thumb_rad,
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                                            );
                                            ui_icons::draw_play(
                                                ui.painter(),
                                                thumb_rect.center() + Vec2::new(1.0, 0.0),
                                                13.0,
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 190),
                                            );
                                        }

                                        let text_left = thumb_rect.right() + 10.0;
                                        let text_right = (del_rect.left() - 52.0).max(text_left + 40.0);

                                        // Kind badge ("作者" / "视频")
                                        let (badge_text, badge_bg, badge_fg) = if is_author {
                                            (
                                                "作者",
                                                Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 42),
                                                Color32::from_rgb(0xff, 0x7c, 0x95),
                                            )
                                        } else {
                                            (
                                                "视频",
                                                Color32::from_rgba_unmultiplied(0x25, 0xf4, 0xee, 34),
                                                Color32::from_rgb(0x6c, 0xf5, 0xf0),
                                            )
                                        };
                                        let badge_rect = Rect::from_min_size(
                                            Pos2::new(text_left, row_rect.top() + 9.0),
                                            Vec2::new(30.0, 16.0),
                                        );
                                        ui.painter().rect_filled(
                                            badge_rect,
                                            CornerRadius::same(4),
                                            badge_bg,
                                        );
                                        ui.painter().text(
                                            badge_rect.center(),
                                            Align2::CENTER_CENTER,
                                            badge_text,
                                            FontId::proportional(10.0),
                                            badge_fg,
                                        );

                                        let title_left = badge_rect.right() + 6.0;
                                        let clip_painter = ui.painter().with_clip_rect(
                                            Rect::from_min_max(
                                                Pos2::new(text_left, row_rect.top()),
                                                Pos2::new(text_right, row_rect.bottom()),
                                            ),
                                        );
                                        clip_painter.text(
                                            Pos2::new(title_left, row_rect.top() + 17.0),
                                            Align2::LEFT_CENTER,
                                            &h.title,
                                            FontId::proportional(12.8),
                                            Color32::WHITE,
                                        );
                                        if !h.subtitle.is_empty() {
                                            clip_painter.text(
                                                Pos2::new(text_left, row_rect.top() + 36.5),
                                                Align2::LEFT_CENTER,
                                                &h.subtitle,
                                                FontId::proportional(11.0),
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 140),
                                            );
                                        }

                                        ui.painter().text(
                                            Pos2::new(del_rect.left() - 8.0, row_rect.center().y),
                                            Align2::RIGHT_CENTER,
                                            if is_author { "主页 ›" } else { "播放 ›" },
                                            FontId::proportional(11.2),
                                            if row_resp.hovered() {
                                                ui_icons::ACCENT
                                            } else {
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 118)
                                            },
                                        );

                                        if del_resp.hovered() {
                                            ui.painter().rect_filled(
                                                del_rect,
                                                CornerRadius::same(6),
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                                            );
                                        }
                                        ui_icons::draw_close(
                                            ui.painter(),
                                            del_rect.center(),
                                            9.5,
                                            Color32::from_rgba_unmultiplied(
                                                255,
                                                255,
                                                255,
                                                if del_resp.hovered() { 235 } else { 115 },
                                            ),
                                        );

                                        if del_resp.clicked() {
                                            delete_history =
                                                Some((h.kind.clone(), h.target_id.clone()));
                                        } else if row_resp.clicked() && !self.jump_modal.submitting
                                        {
                                            picked_history = Some(h.clone());
                                        }
                                    }
                                });
                        }
                    });
            });

        if let Some(u) = picked_user {
            let name = if u.nickname.is_empty() {
                "抖音用户".to_owned()
            } else {
                u.nickname
            };
            self.record_author_jump(&u.sec_uid, &name, &u.handle, &u.avatar);
            self.jump_modal.open = false;
            self.jump_modal.candidates.clear();
            self.open_author_page(u.sec_uid, name.clone(), u.avatar);
            self.show_toast(format!("已进入 @{name} 的主页"));
        } else if let Some(h) = picked_history {
            match h.kind {
                danmaku::JumpHistoryKind::Author => {
                    let name = if h.title.is_empty() {
                        "抖音用户".to_owned()
                    } else {
                        h.title.clone()
                    };
                    if self.settings.record_jump_history(h.clone()) {
                        self.settings_writer.schedule(&self.settings);
                    }
                    self.jump_modal.open = false;
                    self.jump_modal.candidates.clear();
                    self.open_author_page(h.target_id, name.clone(), h.image_url);
                    self.show_toast(format!("已进入 @{name} 的主页"));
                }
                danmaku::JumpHistoryKind::Video => {
                    self.jump_modal.input = h.target_id;
                    self.jump_modal.error = None;
                    self.submit_jump();
                }
            }
        } else if let Some((kind, target_id)) = delete_history {
            if self.settings.remove_jump_history(&kind, &target_id) {
                self.settings_writer.schedule(&self.settings);
            }
        } else if want_clear_history {
            if self.settings.clear_jump_history() {
                self.settings_writer.schedule(&self.settings);
            }
        } else if want_close {
            self.jump_modal.open = false;
        } else if want_paste_go {
            match read_windows_clipboard() {
                Some(text) if !text.trim().is_empty() => {
                    self.jump_modal.input = text.trim().to_owned();
                    self.jump_modal.error = None;
                    self.submit_jump();
                }
                _ => {
                    self.jump_modal.error = Some("剪贴板为空或不包含文本".into());
                }
            }
        } else if want_clear {
            self.jump_modal.input.clear();
            self.jump_modal.error = None;
            self.jump_modal.candidates.clear();
        } else if want_submit {
            self.submit_jump();
        }
    }

    fn draw_stage(
        &mut self,
        ui: &mut egui::Ui,
        stage: Rect,
        status: mpv_player::Status,
        dock_already_drawn: bool,
    ) {
        let edge_to_edge = self.fullscreen || self.page_fullscreen;
        let radius = if edge_to_edge {
            CornerRadius::ZERO
        } else {
            CornerRadius::same(12)
        };

        let bg_painter = ui.painter().clone();
        bg_painter.rect_filled(stage, radius, Color32::BLACK);

        let painter = bg_painter.with_clip_rect(stage);

        let pointer_at_bottom = ui.ctx().input(|i| {
            i.pointer
                .hover_pos()
                .is_some_and(|p| stage.contains(p) && p.y >= stage.bottom() - 56.0)
        });
        let pointer_at_top = ui.ctx().input(|i| {
            i.pointer
                .hover_pos()
                .is_some_and(|p| stage.contains(p) && p.y <= stage.top() + 56.0)
        });
        let show_controls = !self.page_fullscreen
            || pointer_at_bottom
            || self.dragging_progress
            || self.any_control_popover_open();
        let show_overlays = !self.page_fullscreen && !self.clear_mode;

        let controls_h = if show_controls { 62.0 } else { 0.0 };
        let has_page_win_controls_zone =
            self.page_fullscreen && !self.fullscreen && stage.width() > 140.0 && stage.height() > 46.0;
        let show_page_win_controls = has_page_win_controls_zone && pointer_at_top;
        let page_drag = page_fullscreen_drag_rect(stage, self.page_fullscreen, self.fullscreen);
        let top_reserved = if has_page_win_controls_zone {
            stage.top() + 42.0
        } else {
            page_drag.map_or(stage.top(), |r| r.bottom())
        };
        let video_hit = Rect::from_min_max(
            Pos2::new(stage.left(), top_reserved),
            Pos2::new(stage.right(), (stage.bottom() - controls_h).max(stage.top())),
        );

        let slide_state = if let Some(anim) = &self.slide {
            let p = (anim.started.elapsed().as_secs_f32() / SLIDE_DURATION).clamp(0.0, 1.0);
            if p >= 1.0 {
                None
            } else {
                let eased = 1.0 - (1.0 - p).powi(3);
                Some((anim.dir, eased))
            }
        } else {
            None
        };
        if slide_state.is_none() && self.slide.is_some() {
            self.slide = None;
            self.player.release_snapshot();
            self.standby.release_snapshot();
        }

        let incoming_offset_y = slide_state
            .map(|(dir, eased)| dir * stage.height() * (1.0 - eased))
            .unwrap_or(0.0);

        // Execute mpv OpenGL FBO render callbacks strictly BEFORE painting the FBO textures.
        let current_album = self
            .current()
            .and_then(|it| it.album.as_ref().map(|a| (it.id.clone(), a.clone())));
        let is_album = current_album.is_some();

        // Advance album slideshow timer when playing
        let mut album_auto_next = false;
        let mut album_photo_changed = false;
        if let Some((ref alb_id, ref alb)) = current_album {
            if self.album_play.aweme_id != *alb_id {
                self.album_play = AlbumPlayState::for_album(alb_id.clone());
            }
            let total = alb.photos.len();
            if total > 0 && self.album_play.index >= total {
                self.album_play.index = 0;
                self.album_play.photo_shown_at = Instant::now();
                album_photo_changed = true;
            }
            let cur_photo = alb.photos.get(self.album_play.index);
            let dwell = cur_photo
                .map(album_photo_dwell)
                .unwrap_or(ALBUM_SLIDE_INTERVAL);
            // Hold the slide dwell timer until a static photo finishes loading
            // (bounded by ALBUM_PHOTO_LOAD_GRACE so a broken photo never stalls).
            let waiting_static_photo = cur_photo.is_some_and(|p| {
                if p.is_live() {
                    return false;
                }
                let url = self.album_photo_display_url(p);
                !self.images.has_texture(url, 1280) && !self.images.is_failed(url, 1280)
            });
            if !self.album_play.paused
                && waiting_static_photo
                && self.album_play.photo_shown_at.elapsed() < ALBUM_PHOTO_LOAD_GRACE
            {
                self.album_play.last_advance = Instant::now();
                ui.ctx().request_repaint_after(Duration::from_millis(80));
            } else if !self.album_play.paused && (total > 1 || self.auto_next) {
                let elapsed = self.album_play.last_advance.elapsed();
                if elapsed >= dwell {
                    let now = Instant::now();
                    if self.album_play.index + 1 < total {
                        self.album_play.index += 1;
                        self.album_play.last_advance = now;
                        self.album_play.photo_shown_at = now;
                        album_photo_changed = true;
                    } else if self.auto_next {
                        self.album_play.last_advance = now;
                        album_auto_next = true;
                    } else if total > 1 {
                        self.album_play.index = 0;
                        self.album_play.last_advance = now;
                        self.album_play.photo_shown_at = now;
                        album_photo_changed = true;
                    }
                    ui.ctx().request_repaint();
                } else {
                    ui.ctx().request_repaint_after(
                        dwell
                            .saturating_sub(elapsed)
                            .min(Duration::from_millis(80)),
                    );
                }
            }
        }
        self.sync_album_live_clip();
        if album_photo_changed {
            self.prewarm_next();
        }
        let live_clip_seq = if is_album && !self.listen_mode {
            self.album_play.live_seq
        } else {
            0
        };

        if !self.listen_mode && (!is_album || live_clip_seq != 0) {
            if let Some(cb) = self.player.paint_callback(stage) {
                painter.add(cb);
            }
        } else if self.player.needs_gl_maintenance() {
            if let Some(cb) = self.player.paint_callback(stage) {
                painter.add(cb);
            }
        }
        if self.slide.is_none()
            && (self.standby.needs_standby_pre_render() || self.standby.needs_gl_maintenance())
        {
            if let Some(cb) = self.standby.paint_callback(stage) {
                painter.add(cb);
            }
        }

        let live_ready_aspect = if live_clip_seq != 0 {
            self.player.ready_aspect(live_clip_seq)
        } else {
            None
        };
        if live_clip_seq != 0
            && live_ready_aspect.is_none()
            && !self.album_play.paused
            && !self.album_play.live_failed
            && !status.stream_error
            && self.album_play.live_loaded_at.elapsed() < ALBUM_LIVE_LOAD_GRACE
        {
            // Start the slide dwell timer once the Live Photo clip's first frame is ready,
            // bounded so a slow or failed clip never freezes the album slideshow forever.
            self.album_play.last_advance = Instant::now();
        }
        let ready_aspect = if is_album {
            None
        } else {
            self.player.ready_aspect(self.current_load_seq)
        };
        if let Some(a) = ready_aspect.or(live_ready_aspect) {
            self.aspect = a;
        }
        let active_album_photo = current_album.as_ref().and_then(|(_, alb)| {
            alb.photos
                .get(self.album_play.index.min(alb.photos.len().saturating_sub(1)))
                .cloned()
        });
        let backdrop_aspect = if let Some(a) = live_ready_aspect {
            a
        } else if let Some(ref p) = active_album_photo {
            if p.width > 0 && p.height > 0 {
                p.width as f32 / p.height as f32
            } else {
                self.images
                    .peek_resolution(&p.url, 1280)
                    .filter(|s| s.x > 0.0 && s.y > 0.0)
                    .map(|s| s.x / s.y)
                    .unwrap_or(0.75)
            }
        } else {
            ready_aspect
                .or_else(|| {
                    self.current().and_then(|it| {
                        (it.width > 0 && it.height > 0).then(|| it.width as f32 / it.height as f32)
                    })
                })
                .unwrap_or(self.aspect)
        };
        if !self.listen_mode && fit_contain(stage, backdrop_aspect).width() + 8.0 < stage.width() {
            let blur_src = active_album_photo
                .as_ref()
                .map(|p| self.album_photo_display_url(p).to_owned())
                .or_else(|| self.current().map(|it| it.cover.clone()));
            if let Some(cover_url) = blur_src {
                // Static album photos derive their blurred backdrop from the main
                // fetch below, so peek cache here instead of issuing a second HTTP GET.
                let blur_tex = if active_album_photo.is_some() && live_ready_aspect.is_none() {
                    self.images.peek_blurred(&cover_url)
                } else {
                    self.images.get_blurred(&cover_url)
                };
                if let Some(blur_tex) = blur_tex {
                    image_cache::paint_ambient_backdrop(
                        &painter,
                        stage,
                        radius,
                        blur_tex,
                        Color32::from_rgb(138, 138, 138),
                    );
                }
            }
        }

        // 1) Outgoing sliding frame
        if let (Some((dir, eased)), Some(anim)) = (slide_state, &self.slide) {
            let y_out = -dir * stage.height() * eased;
            let out_rect = stage.translate(Vec2::new(0.0, y_out));
            if let Some(tex_id) = anim.outgoing_tex_id {
                let placed = fit_contain(out_rect, anim.outgoing_aspect);
                let alpha = (255.0 * (1.0 - 0.45 * eased)).clamp(0.0, 255.0) as u8;
                painter.image(
                    tex_id,
                    placed,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::from_white_alpha(alpha),
                );
            }
        }

        // 2) Incoming / current video or photo album
        let in_rect = stage.translate(Vec2::new(0.0, incoming_offset_y));
        let video_tex_id = ready_aspect.and_then(|_| self.player.texture_id());
        let local_item = self.current_local().cloned();
        let is_local_empty = self.mode == ViewMode::LocalPlayer && self.local_player.items.is_empty();
        let is_local_audio = local_item.as_ref().is_some_and(|it| it.is_audio);
        if is_local_empty {
            // Empty-state interactive card is drawn below `stage_video_hit` so its buttons win hit-testing.
        } else if self.mode == ViewMode::LocalPlayer && self.local_player.load_error.is_some() {
            let err_text = self.local_player.load_error.clone().unwrap_or_default();
            let c = in_rect.center();
            painter.circle_filled(
                c - Vec2::new(0.0, 32.0),
                28.0,
                Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 28),
            );
            ui_icons::draw_close(
                &painter,
                c - Vec2::new(0.0, 32.0),
                20.0,
                ui_icons::ACCENT,
            );
            painter.text(
                c + Vec2::new(0.0, 14.0),
                Align2::CENTER_CENTER,
                err_text,
                bold_font(14.5),
                Color32::from_rgba_unmultiplied(255, 255, 255, 232),
            );
            painter.text(
                c + Vec2::new(0.0, 40.0),
                Align2::CENTER_CENTER,
                "按 ↓ / 滚轮切换下一条，或拖入新的视频文件",
                FontId::proportional(12.2),
                Color32::from_rgba_unmultiplied(255, 255, 255, 145),
            );
        } else if self.listen_mode || is_local_audio {
            ui_icons::vertical_gradient(
                &painter,
                in_rect,
                Color32::from_rgb(0x16, 0x18, 0x24),
                Color32::from_rgb(0x09, 0x0a, 0x0f),
            );
            if let Some(cover_url) = self.current().map(|it| it.cover.clone()) {
                if let Some(tex) = self.images.get(&cover_url, 640) {
                    let placed = fit_contain(in_rect, tex.aspect_ratio());
                    painter.image(
                        tex.id(),
                        placed,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::from_white_alpha(80),
                    );
                }
            }
            let c = in_rect.center() - Vec2::new(0.0, 24.0);
            painter.circle_filled(c, 48.0, Color32::from_rgba_unmultiplied(255, 255, 255, 14));
            painter.circle_stroke(
                c,
                48.0,
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 32)),
            );
            ui_icons::paint_icon(&painter, &self.icons.headphones, c, 44.0, Color32::WHITE, false);
            if let Some(ref local) = local_item {
                painter.text(
                    c + Vec2::new(0.0, 70.0),
                    Align2::CENTER_CENTER,
                    if local.is_audio { "本地音频" } else { "纯音频模式" },
                    FontId::proportional(15.5),
                    Color32::WHITE,
                );
                let short_name = if local.name.chars().count() > 36 {
                    format!("{}…", local.name.chars().take(36).collect::<String>())
                } else {
                    local.name.clone()
                };
                painter.text(
                    c + Vec2::new(0.0, 96.0),
                    Align2::CENTER_CENTER,
                    short_name,
                    FontId::proportional(13.0),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 175),
                );
            } else {
                painter.text(
                    c + Vec2::new(0.0, 70.0),
                    Align2::CENTER_CENTER,
                    "听抖音中",
                    FontId::proportional(16.0),
                    Color32::WHITE,
                );
                if let Some(item) = self.current() {
                    painter.text(
                        c + Vec2::new(0.0, 96.0),
                        Align2::CENTER_CENTER,
                        format!("@{}", item.author),
                        FontId::proportional(13.0),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 150),
                    );
                }
            }
        } else if let Some((_, ref alb)) = current_album {
            let total = alb.photos.len();
            let cur_idx = self.album_play.index.min(total.saturating_sub(1));
            if let Some(photo) = alb.photos.get(cur_idx) {
                let live_tex_id = live_ready_aspect.and_then(|_| self.player.texture_id());
                if let (Some(live_aspect), Some(tex_id)) = (live_ready_aspect, live_tex_id) {
                    let placed = fit_contain(in_rect, live_aspect);
                    painter.image(
                        tex_id,
                        placed,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    let show_url = self.album_photo_display_url(photo).to_owned();
                    if let Some(tex) = self.images.get_priority_with_blur(
                        &show_url,
                        1280,
                        image_cache::FetchPriority::Immediate,
                    ) {
                        image_cache::paint_contain_image(
                            &painter,
                            in_rect,
                            CornerRadius::ZERO,
                            tex,
                            Color32::WHITE,
                        );
                    } else {
                        let msg = if self.images.is_failed(&show_url, 1280) {
                            "图集图片加载失败".to_owned()
                        } else {
                            format!("正在载入图集第 {} / {} 张…", cur_idx + 1, total)
                        };
                        painter.text(
                            in_rect.center(),
                            Align2::CENTER_CENTER,
                            msg,
                            FontId::proportional(14.0),
                            Color32::from_rgba_unmultiplied(255, 255, 255, 170),
                        );
                    }
                }
                // Preload nearby photos (+1, +2, -1) with derived blurred backdrops in FIFO order.
                self.prefetch_album_window(alb, cur_idx, false);
            }
        } else if let Some(tex_id) = video_tex_id {
            let placed = fit_contain(in_rect, self.aspect);
            painter.image(
                tex_id,
                placed,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            let loading_msg = if let Some(ref local) = local_item {
                format!("正在载入 {} …", local.file_name)
            } else if self.mode == ViewMode::Following && self.following_list.items.is_empty() {
                if let Some(err) = &self.following_list.error {
                    format!("关注页加载失败：{err}")
                } else if self.following_list.loading {
                    "正在载入关注动态…".to_owned()
                } else {
                    "暂时没有新的关注动态（可点击左上角「刷新」重试）".to_owned()
                }
            } else if let Some(err) = &self.last_error {
                format!("加载失败：{err}")
            } else if let Some(item) = self.current() {
                format!("正在载入 @{} …", item.author)
            } else {
                "正在载入推荐视频…".to_owned()
            };
            painter.text(
                in_rect.center(),
                Align2::CENTER_CENTER,
                loading_msg,
                FontId::proportional(14.0),
                Color32::from_rgba_unmultiplied(255, 255, 255, 150),
            );
        }

        if show_overlays || show_controls {
            let scrim_h = if show_overlays { 195.0 } else { 84.0 };
            let scrim_rect = Rect::from_min_max(
                Pos2::new(stage.left(), (stage.bottom() - scrim_h).max(stage.top())),
                stage.max,
            );
            ui_icons::vertical_gradient(
                &painter,
                scrim_rect,
                Color32::TRANSPARENT,
                Color32::from_black_alpha(190),
            );
        }

        // 3) Scrolling danmaku overlay (rendered above video, below popovers/controls)
        if !self.listen_mode && !is_album && self.mode != ViewMode::LocalPlayer {
            self.sync_danmaku_fetches(status);
            if slide_state.is_none() {
                self.danmaku_overlay.paint(
                    ui.ctx(),
                    &painter,
                    stage,
                    status.pos,
                    status.paused,
                    self.speed,
                    &self.settings.danmaku,
                    &self.emojis,
                    Some(&mut self.images),
                );
            }
        }

        let video_resp =
            ui.interact(video_hit, ui.make_persistent_id("stage_video_hit"), Sense::click());
        if let Some(rect) = page_drag {
            let response = ui.interact(
                rect, ui.make_persistent_id("page_fullscreen_title_drag"), Sense::click_and_drag(),
            ).on_hover_text("拖动窗口 · 双击最大化 / 还原");
            if response.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if response.double_clicked_by(egui::PointerButton::Primary) {
                let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            }
        }
        if show_page_win_controls {
            let cy = stage.top() + 24.0;
            let (min_rect, max_rect, close_rect) = window_control_rects(stage.right(), cy);
            let pill_rect = Rect::from_min_max(
                Pos2::new(min_rect.left() - 3.0, min_rect.top() - 3.0),
                Pos2::new(close_rect.right() + 3.0, close_rect.bottom() + 3.0),
            );
            let pill_hovered = ui
                .ctx()
                .input(|i| i.pointer.hover_pos().is_some_and(|p| pill_rect.contains(p)));
            painter.rect_filled(
                pill_rect,
                CornerRadius::same(10),
                Color32::from_rgba_unmultiplied(12, 12, 16, if pill_hovered { 195 } else { 155 }),
            );
            painter.rect_stroke(
                pill_rect,
                CornerRadius::same(10),
                Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(255, 255, 255, if pill_hovered { 48 } else { 30 }),
                ),
                egui::StrokeKind::Inside,
            );
            draw_window_controls(
                ui,
                &painter,
                min_rect,
                max_rect,
                close_rect,
                "pf_win_btn",
                if pill_hovered { 235 } else { 210 },
            );
        }

        // Center pause indicator
        let is_paused = if is_album {
            self.album_play.paused
        } else {
            status.paused
        };
        if is_paused
            && self.has_active_media()
            && self.local_player.load_error.is_none()
            && slide_state.is_none()
        {
            let c = stage.center();
            painter.circle_filled(c, 34.0, Color32::from_black_alpha(120));
            painter.circle_stroke(
                c,
                34.0,
                Stroke::new(1.2, Color32::from_rgba_unmultiplied(255, 255, 255, 55)),
            );
            ui_icons::draw_play(
                &painter,
                c + Vec2::new(2.0, 0.0),
                28.0,
                Color32::from_white_alpha(235),
            );
        }

        // Caption & Right Rail (hidden in clean mode & page_fullscreen)
        let mut overlay_clicked = false;
        if is_local_empty && self.draw_local_empty_stage(ui, &painter, stage) {
            overlay_clicked = true;
        }
        let mut open_author_req: Option<(String, String, String)> = None;
        let mut open_author_drawer_req: Option<(String, String, String)> = None;
        let mut open_mix_req: Option<douyin::MixInfo> = None;

        // Album photo left/right navigation arrows & top-right counter pill
        if let Some((_, ref alb)) = current_album {
            let total = alb.photos.len();
            if total > 1 && !self.listen_mode {
                let left_pad = if !edge_to_edge && ui.max_rect().width() >= 580.0 {
                    DOCK_W + 26.0
                } else {
                    20.0
                };
                let right_pad = if show_overlays { 92.0 } else { 20.0 };
                let prev_rect = Rect::from_center_size(
                    Pos2::new(stage.left() + left_pad + 18.0, stage.center().y),
                    Vec2::splat(38.0),
                );
                let next_rect = Rect::from_center_size(
                    Pos2::new(stage.right() - right_pad - 18.0, stage.center().y),
                    Vec2::splat(38.0),
                );
                let prev_resp = ui
                    .interact(prev_rect, ui.make_persistent_id("album_prev_btn"), Sense::click())
                    .on_hover_text("上一张 (←)");
                let next_resp = ui
                    .interact(next_rect, ui.make_persistent_id("album_next_btn"), Sense::click())
                    .on_hover_text("下一张 (→)");
                for (btn_r, resp, is_left) in [
                    (prev_rect, &prev_resp, true),
                    (next_rect, &next_resp, false),
                ] {
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    painter.circle_filled(
                        btn_r.center(),
                        19.0,
                        Color32::from_black_alpha(if resp.hovered() { 155 } else { 88 }),
                    );
                    painter.circle_stroke(
                        btn_r.center(),
                        19.0,
                        Stroke::new(
                            1.0,
                            Color32::from_rgba_unmultiplied(
                                255,
                                255,
                                255,
                                if resp.hovered() { 90 } else { 32 },
                            ),
                        ),
                    );
                    ui_icons::draw_chevron_lr(
                        &painter,
                        btn_r.center(),
                        15.0,
                        is_left,
                        Color32::from_rgba_unmultiplied(
                            255,
                            255,
                            255,
                            if resp.hovered() { 255 } else { 215 },
                        ),
                    );
                }
                if prev_resp.clicked() {
                    overlay_clicked = true;
                    self.step_album_photo(-1);
                } else if next_resp.clicked() {
                    overlay_clicked = true;
                    self.step_album_photo(1);
                }
            }

            if !self.listen_mode && total > 0 {
                let cur_idx = self.album_play.index.min(total - 1);
                let cur_is_live = alb
                    .photos
                    .get(cur_idx)
                    .is_some_and(douyin::AlbumPhoto::is_live);
                if total > 1 || cur_is_live {
                    // Counter / 实况 badge top-right (avoiding page-fullscreen window controls)
                    let badge_y = if show_page_win_controls {
                        stage.top() + 50.0
                    } else {
                        stage.top() + 14.0
                    };
                    let badge_txt = if cur_is_live {
                        if total > 1 {
                            format!("实况  {} / {}", cur_idx + 1, total)
                        } else {
                            "实况".to_owned()
                        }
                    } else {
                        format!("图集 {} / {}", cur_idx + 1, total)
                    };
                    let g = painter.layout_no_wrap(
                        badge_txt,
                        FontId::proportional(11.5),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 238),
                    );
                    let icon_pad = if cur_is_live { 16.0 } else { 0.0 };
                    let bw = g.size().x + 18.0 + icon_pad;
                    let badge_rect = Rect::from_min_size(
                        Pos2::new(stage.right() - bw - 16.0, badge_y),
                        Vec2::new(bw, 24.0),
                    );
                    painter.rect_filled(
                        badge_rect,
                        CornerRadius::same(12),
                        Color32::from_black_alpha(125),
                    );
                    painter.rect_stroke(
                        badge_rect,
                        CornerRadius::same(12),
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 26)),
                        egui::StrokeKind::Inside,
                    );
                    if cur_is_live {
                        let ic = Pos2::new(badge_rect.left() + 14.0, badge_rect.center().y);
                        painter.circle_stroke(
                            ic,
                            5.2,
                            Stroke::new(1.1, Color32::from_rgba_unmultiplied(255, 255, 255, 215)),
                        );
                        painter.circle_stroke(
                            ic,
                            2.5,
                            Stroke::new(1.1, Color32::from_rgba_unmultiplied(255, 255, 255, 235)),
                        );
                        painter.circle_filled(ic, 1.0, Color32::WHITE);
                    }
                    painter.galley(
                        Pos2::new(
                            badge_rect.left() + 9.0 + icon_pad,
                            badge_rect.center().y - g.size().y * 0.5,
                        ),
                        g,
                        Color32::WHITE,
                    );
                }
            }
        }
        if show_overlays {
            let caption_shift = slide_state
                .map(|(dir, eased)| dir * 18.0 * (1.0 - eased))
                .unwrap_or(0.0);
            if let Some(ref local) = local_item {
                self.draw_local_caption(
                    &painter,
                    stage.translate(Vec2::new(0.0, caption_shift)),
                    local,
                );
                if self.draw_local_right_rail(ui, &painter, stage, local) {
                    overlay_clicked = true;
                }
            } else if let Some(item) = self.current().cloned() {
                let (cap_author, cap_mix) = self.draw_caption(
                    ui,
                    &painter,
                    stage.translate(Vec2::new(0.0, caption_shift)),
                    &item,
                );
                if cap_author {
                    overlay_clicked = true;
                    open_author_req = Some((
                        item.author_sec_uid.clone(),
                        item.author.clone(),
                        item.avatar.clone(),
                    ));
                }
                if let Some(m) = cap_mix {
                    overlay_clicked = true;
                    open_mix_req = Some(m);
                }
                let (rail_clicked, rail_author) =
                    self.draw_right_rail(ui, &painter, stage, &item);
                if rail_clicked {
                    overlay_clicked = true;
                }
                if rail_author {
                    open_author_drawer_req = Some((
                        item.author_sec_uid.clone(),
                        item.author.clone(),
                        item.avatar.clone(),
                    ));
                }
            }
        }

        // Bottom controls & draggable progress bar
        let (speed_anchor, quality_anchor, vol_anchor, danmaku_anchor) = if show_controls {
            self.draw_controls(ui, &painter, stage, status)
        } else {
            (None, None, None, None)
        };

        if !dock_already_drawn && !edge_to_edge && ui.max_rect().width() >= 580.0 {
            let dock_area = floating_dock_area(stage);
            if self.draw_dock(ui, dock_area) {
                overlay_clicked = true;
            }
        }

        if album_auto_next {
            self.next();
        } else if let Some((sec_uid, name, avatar)) = open_author_drawer_req {
            let allow_drawer = !self.page_fullscreen && ui.max_rect().width() >= 680.0;
            self.toggle_author_drawer(sec_uid, name, avatar, allow_drawer);
        } else if let Some((sec_uid, name, avatar)) = open_author_req {
            self.open_author_page(sec_uid, name, avatar);
        } else if let Some(mix) = open_mix_req {
            self.open_mix(mix);
        } else if video_resp.clicked() && !overlay_clicked {
            if self.any_control_popover_open() {
                self.close_control_popovers();
            } else if self.has_active_media() {
                self.toggle_playback();
            }
        }

        if self.speed_open {
            if let Some(anchor) = speed_anchor {
                let id = ui.make_persistent_id("speed_popover");
                self.draw_speed_popover(ui.ctx(), id, anchor);
            }
        }
        if self.quality_open {
            if let Some(anchor) = quality_anchor {
                let id = ui.make_persistent_id("quality_popover");
                self.draw_quality_popover(ui.ctx(), id, anchor);
            }
        }
        if self.volume_open {
            if let Some(anchor) = vol_anchor {
                let id = ui.make_persistent_id("volume_popover");
                self.draw_volume_popover(ui.ctx(), id, anchor);
            }
        }
        if self.danmaku_open {
            if let Some(anchor) = danmaku_anchor {
                let id = ui.make_persistent_id("danmaku_popover");
                self.draw_danmaku_popover(ui.ctx(), id, anchor);
            }
        }

        if self.mode != ViewMode::LocalPlayer {
            if let Some(err) = &self.last_error {
                let banner = Rect::from_min_size(
                    Pos2::new(stage.left() + 16.0, stage.top() + 14.0),
                    Vec2::new((stage.width() - 32.0).min(460.0), 28.0),
                );
                painter.rect_filled(
                    banner,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(180, 35, 55, 210),
                );
                painter.text(
                    Pos2::new(banner.left() + 10.0, banner.center().y),
                    Align2::LEFT_CENTER,
                    err,
                    FontId::proportional(12.0),
                    Color32::WHITE,
                );
            }
        }

        if let Some(toast) = &self.toast {
            if Instant::now() < toast.until {
                let g = painter.layout_no_wrap(
                    toast.text.clone(),
                    FontId::proportional(13.0),
                    Color32::WHITE,
                );
                let pill = Rect::from_center_size(
                    Pos2::new(stage.center().x, stage.top() + 34.0),
                    Vec2::new(g.size().x + 28.0, 32.0),
                );
                painter.rect_filled(pill, CornerRadius::same(16), Color32::from_black_alpha(190));
                painter.rect_stroke(
                    pill,
                    CornerRadius::same(16),
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 34)),
                    egui::StrokeKind::Inside,
                );
                painter.galley(
                    Pos2::new(
                        pill.center().x - g.size().x * 0.5,
                        pill.center().y - g.size().y * 0.5,
                    ),
                    g,
                    Color32::WHITE,
                );
            } else {
                self.toast = None;
            }
        }

        if !edge_to_edge {
            bg_painter.rect_stroke(
                stage,
                radius,
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
                egui::StrokeKind::Inside,
            );
        }
    }

    /// Interactive empty state shown in LocalPlayer before any local file/folder is loaded.
    fn draw_local_empty_stage(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        stage: Rect,
    ) -> bool {
        let card_w = (stage.width() - 96.0).clamp(280.0, 440.0);
        let card_h = 236.0;
        let card = Rect::from_center_size(stage.center() - Vec2::new(0.0, 18.0), Vec2::new(card_w, card_h));
        let card_resp = ui.interact(card, ui.make_persistent_id("local_empty_card_bg"), Sense::click());
        painter.rect_filled(card, CornerRadius::same(16), Color32::from_rgb(0x14, 0x15, 0x1b));
        painter.rect_stroke(
            card,
            CornerRadius::same(16),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
            egui::StrokeKind::Inside,
        );

        let icon_c = Pos2::new(card.center().x, card.top() + 46.0);
        painter.circle_filled(icon_c, 26.0, Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 24));
        ui_icons::draw_local_folder(painter, icon_c, 26.0, ui_icons::ACCENT);

        painter.text(
            Pos2::new(card.center().x, card.top() + 92.0),
            Align2::CENTER_CENTER,
            "本地视频刷片模式",
            bold_font(16.0),
            Color32::WHITE,
        );
        painter.text(
            Pos2::new(card.center().x, card.top() + 118.0),
            Align2::CENTER_CENTER,
            "拖入任意视频文件或文件夹到窗口即可播放",
            FontId::proportional(12.5),
            Color32::from_rgba_unmultiplied(255, 255, 255, 175),
        );
        painter.text(
            Pos2::new(card.center().x, card.top() + 138.0),
            Align2::CENTER_CENTER,
            "单文件自动扫描同目录 · 滚轮 / ↑↓ 秒切",
            FontId::proportional(11.5),
            Color32::from_rgba_unmultiplied(255, 255, 255, 120),
        );

        let btn_y = card.top() + 168.0;
        let btn_h = 34.0;
        let gap = 10.0;
        let total_w = (card_w - 40.0).max(220.0);
        let btn_w = ((total_w - gap * 2.0) / 3.0).max(68.0);
        let start_x = card.center().x - (btn_w * 3.0 + gap * 2.0) * 0.5;
        let mut clicked_any = false;

        let buttons = [
            ("local_empty_files", "选择文件", true, 0u8),
            ("local_empty_folder", "选择文件夹", false, 1u8),
            ("local_empty_downloads", "下载目录", false, 2u8),
        ];
        for (i, (id_s, label, primary, act)) in buttons.into_iter().enumerate() {
            let r = Rect::from_min_size(
                Pos2::new(start_x + (btn_w + gap) * i as f32, btn_y),
                Vec2::new(btn_w, btn_h),
            );
            let resp = ui.interact(r, ui.make_persistent_id(id_s), Sense::click());
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let fill = if primary {
                if resp.hovered() {
                    Color32::from_rgb(0xff, 0x45, 0x69)
                } else {
                    ui_icons::ACCENT
                }
            } else if resp.hovered() {
                Color32::from_rgba_unmultiplied(255, 255, 255, 32)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 16)
            };
            painter.rect_filled(r, CornerRadius::same(10), fill);
            painter.text(
                r.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(12.2),
                Color32::WHITE,
            );
            if resp.clicked() {
                clicked_any = true;
                match act {
                    0 => self.spawn_pick_local_files(),
                    1 => self.spawn_pick_local_folder(),
                    _ => self.open_downloads_folder(),
                }
            }
        }
        clicked_any || card_resp.clicked()
    }

    fn draw_local_caption(
        &self,
        painter: &egui::Painter,
        stage: Rect,
        item: &local_media::LocalMediaItem,
    ) {
        let left = stage.left() + 20.0;
        let max_w = (stage.width() - 120.0).max(160.0);
        let controls_top = stage.bottom() - 62.0;

        let mut meta_parts = vec![
            item.dir_name.clone(),
            format!("{} / {}", self.local_player.index + 1, self.local_player.items.len()),
        ];
        if !item.ext_upper.is_empty() {
            meta_parts.push(item.ext_upper.clone());
        }
        meta_parts.push(local_media::format_file_size(item.size_bytes));
        let diag = self.player.diagnostics();
        if let (Some(w), Some(h)) = (diag.sample.width, diag.sample.height) {
            if w > 0 && h > 0 {
                meta_parts.push(format!("{w}×{h}"));
            }
        }
        let meta_line = meta_parts.join("  ·  ");

        let mut name_job = egui::text::LayoutJob::single_section(
            item.name.clone(),
            egui::TextFormat::simple(bold_font(15.5), Color32::WHITE),
        );
        name_job.wrap = egui::text::TextWrapping {
            max_width: max_w,
            max_rows: 2,
            break_anywhere: true,
            overflow_character: Some('…'),
        };
        let name_galley = painter.layout_job(name_job);
        let meta_y = controls_top - 24.0;
        let name_top = meta_y - 6.0 - name_galley.size().y;

        painter.galley_with_override_text_color(
            Pos2::new(left, name_top + 1.2),
            Arc::clone(&name_galley),
            Color32::from_black_alpha(155),
        );
        painter.galley(Pos2::new(left, name_top), name_galley, Color32::WHITE);

        shadow_text(
            painter,
            Pos2::new(left, meta_y),
            &meta_line,
            FontId::proportional(12.2),
            Color32::from_rgba_unmultiplied(255, 255, 255, 185),
        );
    }

    fn draw_local_right_rail(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        stage: Rect,
        item: &local_media::LocalMediaItem,
    ) -> bool {
        let compact = stage.height() < 560.0;
        let icon_sz: f32 = if compact { 22.0 } else { 24.0 };
        let step_y: f32 = if compact { 52.0 } else { 60.0 };
        let cx = stage.right() - 42.0;
        let bottom_center_y = stage.bottom() - 92.0;
        let mut any_clicked = false;
        let default_txt_col = Color32::from_rgba_unmultiplied(255, 255, 255, 238);

        let mut rail_slot = |idx_from_bottom: usize,
                             id_str: &str,
                             label: &str,
                             label_col: Color32,
                             tip: &str,
                             draw_fn: &dyn Fn(&egui::Painter, Pos2)|
         -> bool {
            let cy = bottom_center_y - (idx_from_bottom as f32) * step_y;
            let hit = Rect::from_center_size(Pos2::new(cx, cy + 5.0), Vec2::new(56.0, step_y - 4.0));
            let resp = ui
                .interact(hit, ui.make_persistent_id(id_str), Sense::click())
                .on_hover_text(tip);
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                painter.circle_filled(
                    Pos2::new(cx, cy),
                    icon_sz * 0.72,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 34),
                );
            }
            draw_fn(painter, Pos2::new(cx, cy));
            if !label.is_empty() {
                shadow_text_centered(
                    painter,
                    Pos2::new(cx, cy + icon_sz * 0.54 + 4.0),
                    label,
                    FontId::proportional(if compact { 11.0 } else { 11.8 }),
                    label_col,
                );
            }
            if resp.clicked() {
                any_clicked = true;
                true
            } else {
                false
            }
        };

        // 0 (bottom): Audio-only / listen mode
        let ic_headphones = self.icons.headphones.clone();
        let listen_col = if self.listen_mode { ui_icons::ACCENT } else { Color32::WHITE };
        if rail_slot(
            0,
            "local_rail_listen",
            if self.listen_mode { "恢复画面" } else { "仅音频" },
            if self.listen_mode { ui_icons::ACCENT } else { default_txt_col },
            "切换纯音频模式",
            &|p, c| ui_icons::paint_icon(p, &ic_headphones, c, icon_sz, listen_col, true),
        ) {
            self.listen_mode = !self.listen_mode;
            self.show_toast(if self.listen_mode {
                "已切换为纯音频播放"
            } else {
                "已恢复视频画面"
            });
        }

        // 1: Reveal current file in Explorer
        if rail_slot(
            1,
            "local_rail_reveal",
            "定位",
            default_txt_col,
            "在资源管理器中定位当前文件",
            &|p, c| ui_icons::draw_locate(p, c, icon_sz * 0.92, Color32::WHITE),
        ) {
            download::open_in_explorer(Some(&item.path));
        }

        // 2: Open local files
        if rail_slot(
            2,
            "local_rail_open",
            "打开",
            default_txt_col,
            "选择新的本地视频文件 (Ctrl+O)",
            &|p, c| ui_icons::draw_folder_outline(p, c, icon_sz * 0.96, Color32::WHITE),
        ) {
            self.spawn_pick_local_files();
        }

        // 3: Cycle sort order
        let sort_label = self.local_player.sort_mode.label();
        if rail_slot(
            3,
            "local_rail_sort",
            sort_label,
            default_txt_col,
            "切换排序方式（名称 / 最新 / 大小）",
            &|p, c| ui_icons::draw_sort_arrows(p, c, icon_sz * 0.92, Color32::WHITE),
        ) {
            self.cycle_local_sort();
        }

        // 4 (top): Toggle playlist drawer
        let list_open = self.comments.open;
        let list_col = if list_open { ui_icons::ACCENT } else { Color32::WHITE };
        let count_label = format!("{}/{}", self.local_player.index + 1, self.local_player.items.len());
        if rail_slot(
            4,
            "local_rail_playlist",
            &count_label,
            if list_open { ui_icons::ACCENT } else { default_txt_col },
            "展开 / 收起本地播放列表",
            &|p, c| ui_icons::draw_playlist(p, c, icon_sz * 0.94, list_col),
        ) {
            self.comments.open = !self.comments.open;
            if self.comments.open {
                self.local_player.scroll_to_current = true;
            }
        }

        any_clicked
    }

    /// Returns `(author_clicked, clicked_mix)`.
    fn draw_caption(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        stage: Rect,
        item: &douyin::FeedItem,
    ) -> (bool, Option<douyin::MixInfo>) {
        let left = stage.left() + 20.0;
        let max_w = (stage.width() - 120.0).max(160.0);
        let controls_top = stage.bottom() - 62.0;

        let mix_bar_h = if item.mix.is_some() { 34.0 } else { 0.0 };

        let clean_desc = item.desc.replace(['\r', '\n'], " ");
        let mut desc_job = egui::text::LayoutJob::single_section(
            clean_desc,
            egui::TextFormat::simple(
                FontId::proportional(14.0),
                Color32::from_rgba_unmultiplied(255, 255, 255, 232),
            ),
        );
        desc_job.wrap = egui::text::TextWrapping {
            max_width: max_w,
            max_rows: 2,
            break_anywhere: true,
            overflow_character: Some('…'),
        };

        let desc_galley = painter.layout_job(desc_job);
        let desc_block_h = desc_galley.size().y;

        let desc_top = controls_top - 10.0 - mix_bar_h - desc_block_h;
        let author_y = desc_top - 26.0;

        let author_name = if item.author.trim().is_empty() {
            "抖音用户"
        } else {
            item.author.as_str()
        };
        let author_text = format!("@{author_name}");
        let author_font = FontId::proportional(16.5);
        let author_galley =
            painter.layout_no_wrap(author_text.clone(), author_font.clone(), Color32::WHITE);
        let author_size = author_galley.size();
        let author_rect = Rect::from_min_size(Pos2::new(left, author_y), author_size);
        let author_resp = ui
            .interact(author_rect, ui.make_persistent_id("caption_author"), Sense::click())
            .on_hover_text("进入 UP 主主页");
        if author_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        shadow_text(painter, Pos2::new(left, author_y), &author_text, author_font, Color32::WHITE);
        if author_resp.hovered() {
            painter.line_segment(
                [
                    Pos2::new(author_rect.left(), author_rect.bottom()),
                    Pos2::new(author_rect.right(), author_rect.bottom()),
                ],
                Stroke::new(1.2, Color32::from_rgba_unmultiplied(255, 255, 255, 220)),
            );
        }

        if let Some(date_str) = format_date(item.created) {
            shadow_text(
                painter,
                Pos2::new(left + author_size.x + 8.0, author_y + 3.0),
                &format!("· {date_str}"),
                FontId::proportional(12.5),
                Color32::from_rgba_unmultiplied(255, 255, 255, 165),
            );
        }

        painter.galley_with_override_text_color(
            Pos2::new(left, desc_top + 1.2),
            Arc::clone(&desc_galley),
            Color32::from_black_alpha(155),
        );
        painter.galley(
            Pos2::new(left, desc_top),
            desc_galley,
            Color32::from_rgba_unmultiplied(255, 255, 255, 232),
        );

        let mut clicked_mix = None;
        if let Some(mix) = &item.mix {
            let mut pill_txt = if mix.name.is_empty() {
                "合集".to_owned()
            } else {
                format!("合集 · {}", mix.name)
            };
            if mix.episode > 0 {
                pill_txt.push_str(&format!(" · 第{}集", mix.episode));
            }
            if mix.updated > 0 {
                pill_txt.push_str(&format!("（共{}集）", mix.updated));
            }
            pill_txt.push_str(" ›");

            let mut mjob = egui::text::LayoutJob::single_section(
                pill_txt,
                egui::TextFormat::simple(
                    FontId::proportional(12.0),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 238),
                ),
            );
            mjob.wrap = egui::text::TextWrapping {
                max_width: (max_w - 24.0).max(120.0),
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let mg = painter.layout_job(mjob);
            let pill_w = (mg.size().x + 22.0).min(max_w);
            let pill_rect = Rect::from_min_size(
                Pos2::new(left, controls_top - 36.0),
                Vec2::new(pill_w, 26.0),
            );
            let mix_resp = ui
                .interact(pill_rect, ui.make_persistent_id("caption_mix_pill"), Sense::click())
                .on_hover_text("打开合集选集列表");
            if mix_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            painter.rect_filled(
                pill_rect,
                CornerRadius::same(8),
                if mix_resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 52)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 32)
                },
            );
            painter.rect_stroke(
                pill_rect,
                CornerRadius::same(8),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 36)),
                egui::StrokeKind::Inside,
            );
            painter.galley(
                Pos2::new(
                    pill_rect.left() + 11.0,
                    pill_rect.center().y - mg.size().y * 0.5,
                ),
                mg,
                Color32::WHITE,
            );
            if mix_resp.clicked() {
                clicked_mix = Some(mix.clone());
            }
        }

        (author_resp.clicked(), clicked_mix)
    }

    /// Right rail: clickable author avatar, (read-only like & collect status when logged in),
    /// comments, share, 听抖音.
    /// Returns `(any_clicked, open_author_clicked)`.
    fn draw_right_rail(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        stage: Rect,
        item: &douyin::FeedItem,
    ) -> (bool, bool) {
        let logged_in = self.me.is_some();
        let compact = stage.height() < 560.0;
        let icon_sz: f32 = if compact {
            23.0
        } else if logged_in {
            26.0
        } else {
            28.0
        };
        let avatar_sz: f32 = if compact {
            36.0
        } else if logged_in {
            42.0
        } else {
            44.0
        };
        let step_y: f32 = if logged_in {
            if compact { 46.0 } else { 54.0 }
        } else if compact {
            52.0
        } else {
            62.0
        };
        let cx = stage.right() - 42.0;

        let bottom_center_y = stage.bottom() - 92.0;
        let mut any_clicked = false;

        let mut rail_slot_ex = |idx_from_bottom: usize,
                                id_str: &str,
                                count_text: &str,
                                count_color: Color32,
                                tip: &str,
                                draw_fn: &dyn Fn(&egui::Painter, Pos2)|
         -> (bool, bool) {
            let cy = bottom_center_y - (idx_from_bottom as f32) * step_y;
            let hit = Rect::from_center_size(Pos2::new(cx, cy + 5.0), Vec2::new(56.0, step_y - 4.0));
            let resp = ui
                .interact(hit, ui.make_persistent_id(id_str), Sense::click())
                .on_hover_text(tip);
            let hovered = resp.hovered();
            if hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                painter.circle_filled(
                    Pos2::new(cx, cy),
                    icon_sz * 0.72,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 34),
                );
            }
            draw_fn(painter, Pos2::new(cx, cy));
            if !count_text.is_empty() {
                shadow_text_centered(
                    painter,
                    Pos2::new(cx, cy + icon_sz * 0.54 + 4.0),
                    count_text,
                    FontId::proportional(if compact { 11.0 } else { 12.0 }),
                    count_color,
                );
            }
            let left = resp.clicked();
            let right = resp.secondary_clicked();
            if left || right {
                any_clicked = true;
            }
            (left, right)
        };

        let ic_download = self.icons.download.clone();
        let ic_headphones = self.icons.headphones.clone();
        let ic_share = self.icons.share.clone();
        let ic_comment = self.icons.comment.clone();
        let ic_star = self.icons.star.clone();
        let ic_heart = self.icons.heart.clone();
        let default_txt_col = Color32::from_rgba_unmultiplied(255, 255, 255, 238);

        // 0 (bottom): Download to local Downloads folder
        let album_photo_idx = if let Some(alb) = &item.album {
            Some(self.album_play.index.min(alb.photos.len().saturating_sub(1)))
        } else {
            None
        };
        let dl_key = if let Some(pidx) = album_photo_idx {
            format!("{}:p{}", item.id, pidx + 1)
        } else if !item.id.is_empty() {
            item.id.clone()
        } else {
            item.play_url.clone()
        };
        let dl_prog = self.downloads.active_progress(&dl_key);
        let dl_saved = self.downloads.is_saved(&dl_key);
        let dl_cyan = Color32::from_rgb(0x45, 0xd9, 0xe8);
        let (dl_label, dl_col, dl_txt_col, dl_tip) = if let Some(p) = dl_prog {
            let txt = if p.queued {
                "排队中".to_owned()
            } else if p.total > 0 {
                let pct = ((p.received.saturating_mul(100)) / p.total).min(99);
                format!("{pct}%")
            } else if p.received >= 1024 * 1024 {
                format!("{:.1}M", p.received as f64 / (1024.0 * 1024.0))
            } else {
                "下载中".to_owned()
            };
            (txt, dl_cyan, dl_cyan, "正在下载到本地「下载」文件夹（右键打开目录）")
        } else if dl_saved {
            (
                "已下载".to_owned(),
                dl_cyan,
                dl_cyan,
                "已保存到「下载」文件夹（左键重新下载，右键定位文件）",
            )
        } else if album_photo_idx.is_some() {
            (
                "存图".to_owned(),
                Color32::WHITE,
                default_txt_col,
                "保存当前图集高清原图到「下载」文件夹（右键打开目录）",
            )
        } else {
            (
                "下载".to_owned(),
                Color32::WHITE,
                default_txt_col,
                "下载无水印视频到「下载」文件夹（右键打开目录）",
            )
        };
        let (dl_left, dl_right) =
            rail_slot_ex(0, "rail_download", &dl_label, dl_txt_col, dl_tip, &|p, c| {
                ui_icons::paint_icon(p, &ic_download, c, icon_sz * 1.0, dl_col, true);
            });
        if dl_left {
            let ctx = ui.ctx().clone();
            let res = if let Some(pidx) = album_photo_idx {
                self.downloads.start_album_photo(item, pidx, ctx)
            } else {
                self.downloads.start(item, &self.quality_pref, ctx)
            };
            match res {
                Ok(q) => self.show_toast(format!("已加入下载队列（{q}），保存到「下载」文件夹…")),
                Err(msg) => self.show_toast(msg),
            }
        } else if dl_right {
            let saved = self.downloads.saved_path(&dl_key);
            download::open_in_explorer(saved);
        }

        // 1: 听抖音
        let listen_col = if self.listen_mode {
            ui_icons::ACCENT
        } else {
            Color32::WHITE
        };
        if rail_slot_ex(
            1,
            "rail_listen",
            "听抖音",
            default_txt_col,
            "切换听抖音（仅音频）",
            &|p, c| {
                ui_icons::paint_icon(p, &ic_headphones, c, icon_sz * 1.02, listen_col, true);
            },
        )
        .0
        {
            self.listen_mode = !self.listen_mode;
            self.show_toast(if self.listen_mode {
                "听抖音模式：仅播放音频"
            } else {
                "已恢复视频画面"
            });
        }

        // 2: Share
        let share_txt = short_count(item.shares);
        if rail_slot_ex(
            2,
            "rail_share",
            &share_txt,
            default_txt_col,
            "复制视频链接",
            &|p, c| {
                ui_icons::paint_icon(p, &ic_share, c, icon_sz * 1.04, Color32::WHITE, true);
            },
        )
        .0
        {
            let link = if !item.id.is_empty() {
                format!("https://www.douyin.com/video/{}", item.id)
            } else {
                item.play_url.clone()
            };
            ui.ctx().copy_text(link);
            self.show_toast("已复制视频链接");
        }

        // 3/4/5: Comments & (when logged in) read-only Collect / Like status indicators
        // Order from top to bottom when logged in: Avatar -> Like -> Comments -> Collect -> Share -> Listen -> Download
        let comment_slot = if logged_in { 4 } else { 3 };
        let comment_txt = short_count(item.comments);
        let comment_col = if self.comments.open && self.drawer_tab == DrawerTab::Comments {
            ui_icons::ACCENT
        } else {
            Color32::WHITE
        };
        if rail_slot_ex(
            comment_slot,
            "rail_comment",
            &comment_txt,
            default_txt_col,
            "打开/收起评论区",
            &|p, c| {
                ui_icons::paint_icon(p, &ic_comment, c, icon_sz * 1.06, comment_col, true);
            },
        )
        .0
        {
            self.toggle_comments();
        }

        let avatar_slot = if logged_in {
            let collect_txt = short_count(item.collects);
            let collect_col = if item.saved {
                Color32::from_rgb(0xff, 0xc8, 0x3d)
            } else {
                Color32::WHITE
            };
            let collect_tip = if item.saved {
                "已收藏（仅查看状态，不发写请求）"
            } else {
                "未收藏（仅查看状态，不发写请求）"
            };
            if rail_slot_ex(
                3,
                "rail_collect_ro",
                &collect_txt,
                default_txt_col,
                collect_tip,
                &|p, c| {
                    ui_icons::paint_icon(p, &ic_star, c, icon_sz * 1.08, collect_col, true);
                },
            )
            .0
            {
                self.show_toast(if item.saved {
                    "已收藏（Cookie 模式仅展示状态，不发写请求）"
                } else {
                    "未收藏（Cookie 模式仅展示状态，不发写请求）"
                });
            }

            let like_txt = short_count(item.likes);
            let like_col = if item.liked {
                ui_icons::ACCENT
            } else {
                Color32::WHITE
            };
            let like_tip = if item.liked {
                "已喜欢（仅查看状态，不发写请求）"
            } else {
                "未喜欢（仅查看状态，不发写请求）"
            };
            if rail_slot_ex(
                5,
                "rail_like_ro",
                &like_txt,
                default_txt_col,
                like_tip,
                &|p, c| {
                    ui_icons::paint_icon(p, &ic_heart, c, icon_sz * 1.06, like_col, true);
                },
            )
            .0
            {
                self.show_toast(if item.liked {
                    "已喜欢（Cookie 模式仅展示状态，不发写请求）"
                } else {
                    "未喜欢（Cookie 模式仅展示状态，不发写请求）"
                });
            }
            6.0
        } else {
            4.0
        };

        // Top: Clickable author circular avatar -> toggles TA的作品 side drawer
        let avatar_cy = bottom_center_y - avatar_slot * step_y - 4.0;
        let avatar_c = Pos2::new(cx, avatar_cy);
        let avatar_r = avatar_sz * 0.5;
        let avatar_hit = Rect::from_center_size(avatar_c, Vec2::splat(avatar_sz + 8.0));
        let author_drawer_active = self.comments.open
            && self.drawer_tab == DrawerTab::AuthorWorks
            && !item.author_sec_uid.is_empty()
            && self.author_drawer.sec_uid == item.author_sec_uid;
        let avatar_tip = if author_drawer_active {
            "收起 TA 的作品侧栏".to_owned()
        } else {
            format!("侧边查看 @{} 的作品", item.author)
        };
        let avatar_resp = ui
            .interact(avatar_hit, ui.make_persistent_id("rail_avatar"), Sense::click())
            .on_hover_text(avatar_tip);
        if avatar_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        let draw_r = if avatar_resp.hovered() {
            avatar_r + 1.5
        } else {
            avatar_r
        };
        painter.circle_filled(
            avatar_c + Vec2::new(0.0, 2.0),
            draw_r + 1.0,
            Color32::from_black_alpha(95),
        );
        let av_draw_rect = Rect::from_center_size(avatar_c, Vec2::splat(draw_r * 2.0));
        if let Some(tex) = self.images.get(&item.avatar, 128) {
            image_cache::paint_cover_image(
                painter,
                av_draw_rect,
                CornerRadius::same(draw_r.ceil() as u8),
                tex,
                Color32::WHITE,
            );
        } else {
            painter.circle_filled(avatar_c, draw_r, author_color(&item.author));
            let initial = item
                .author
                .chars()
                .next()
                .map(|ch| ch.to_uppercase().to_string())
                .unwrap_or_else(|| "抖".to_owned());
            painter.text(
                avatar_c,
                Align2::CENTER_CENTER,
                initial,
                FontId::proportional(avatar_sz * 0.44),
                Color32::WHITE,
            );
        }
        painter.circle_stroke(
            avatar_c,
            draw_r,
            Stroke::new(
                2.0,
                if avatar_resp.hovered() || author_drawer_active {
                    ui_icons::ACCENT
                } else {
                    Color32::WHITE
                },
            ),
        );

        let author_clicked = avatar_resp.clicked();
        if author_clicked {
            any_clicked = true;
        }
        (any_clicked, author_clicked)
    }

    fn draw_local_playlist_panel(&mut self, ui: &mut egui::Ui, panel_rect: Rect) {
        let radius = CornerRadius::same(12);
        let painter = ui.painter().clone();
        painter.rect_filled(panel_rect, radius, ui_icons::PANEL_BG);
        painter.rect_stroke(
            panel_rect,
            radius,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
            egui::StrokeKind::Inside,
        );

        let clipped = painter.with_clip_rect(panel_rect);
        let header_h = 46.0;
        let header_rect = Rect::from_min_max(
            panel_rect.min,
            Pos2::new(panel_rect.right(), panel_rect.top() + header_h),
        );

        // Title + count
        let title_g = clipped.layout_no_wrap(
            "本地列表".to_owned(),
            bold_font(15.0),
            Color32::from_rgba_unmultiplied(255, 255, 255, 242),
        );
        let tx = header_rect.left() + 16.0;
        let tw = title_g.size().x;
        clipped.galley(
            Pos2::new(tx, header_rect.center().y - title_g.size().y * 0.5),
            title_g,
            Color32::WHITE,
        );
        let count_txt = format!("{}", self.local_player.items.len());
        clipped.text(
            Pos2::new(tx + tw + 6.0, header_rect.center().y + 0.5),
            Align2::LEFT_CENTER,
            count_txt,
            FontId::proportional(12.5),
            Color32::from_rgba_unmultiplied(255, 255, 255, 130),
        );

        // Close button
        let close_r = Rect::from_center_size(
            Pos2::new(header_rect.right() - 22.0, header_rect.center().y),
            Vec2::splat(28.0),
        );
        let close_resp = ui
            .interact(close_r, ui.make_persistent_id("local_list_close"), Sense::click())
            .on_hover_text("关闭侧栏 (Esc)");
        if close_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            clipped.rect_filled(
                close_r,
                CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            );
        }
        ui_icons::draw_close(
            &clipped,
            close_r.center(),
            13.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, 185),
        );
        if close_resp.clicked() {
            self.comments.open = false;
        }

        // Sort cycle chip to the left of close button
        let sort_r = Rect::from_min_size(
            Pos2::new(close_r.left() - 68.0, header_rect.center().y - 12.0),
            Vec2::new(60.0, 24.0),
        );
        let sort_resp = ui
            .interact(sort_r, ui.make_persistent_id("local_list_sort_chip"), Sense::click())
            .on_hover_text("切换排序方式（名称 / 最新 / 大小）");
        if sort_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        clipped.rect_filled(
            sort_r,
            CornerRadius::same(12),
            if sort_resp.hovered() {
                Color32::from_rgba_unmultiplied(255, 255, 255, 28)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 14)
            },
        );
        clipped.text(
            sort_r.center(),
            Align2::CENTER_CENTER,
            self.local_player.sort_mode.chip_label(),
            FontId::proportional(11.2),
            Color32::from_rgba_unmultiplied(255, 255, 255, 225),
        );
        if sort_resp.clicked() {
            self.cycle_local_sort();
        }

        clipped.line_segment(
            [
                Pos2::new(panel_rect.left(), header_rect.bottom()),
                Pos2::new(panel_rect.right(), header_rect.bottom()),
            ],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 16)),
        );

        // Quick action bar (选文件 / 选文件夹 / 下载目录)
        let toolbar_h = 38.0;
        let toolbar_rect = Rect::from_min_max(
            Pos2::new(panel_rect.left() + 12.0, header_rect.bottom() + 4.0),
            Pos2::new(panel_rect.right() - 12.0, header_rect.bottom() + toolbar_h),
        );
        let mut bx = toolbar_rect.left();
        let quick_actions = [
            ("local_drawer_files", "选文件", 56.0_f32, 0u8),
            ("local_drawer_folder", "选文件夹", 66.0_f32, 1u8),
            ("local_drawer_dl", "下载目录", 66.0_f32, 2u8),
        ];
        for (id_s, lbl, bw, act) in quick_actions {
            if bx + bw > toolbar_rect.right() {
                break;
            }
            let r = Rect::from_min_size(
                Pos2::new(bx, toolbar_rect.center().y - 12.0),
                Vec2::new(bw, 24.0),
            );
            let resp = ui.interact(r, ui.make_persistent_id(id_s), Sense::click());
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            clipped.rect_filled(
                r,
                CornerRadius::same(12),
                if resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 14)
                },
            );
            clipped.text(
                r.center(),
                Align2::CENTER_CENTER,
                lbl,
                FontId::proportional(11.2),
                Color32::from_rgba_unmultiplied(255, 255, 255, 224),
            );
            if resp.clicked() {
                match act {
                    0 => self.spawn_pick_local_files(),
                    1 => self.spawn_pick_local_folder(),
                    _ => self.open_downloads_folder(),
                }
            }
            bx += bw + 6.0;
        }

        let body_rect = Rect::from_min_max(
            Pos2::new(panel_rect.left() + 6.0, toolbar_rect.bottom() + 4.0),
            Pos2::new(panel_rect.right() - 6.0, panel_rect.bottom() - 8.0),
        );
        if body_rect.width() < 120.0 || body_rect.height() < 40.0 {
            return;
        }

        let mut pick_idx: Option<usize> = None;
        let active_idx = self.local_player.index;
        let scroll_to_cur = std::mem::take(&mut self.local_player.scroll_to_current);
        let row_w = (body_rect.width() - 12.0).max(100.0);

        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body_rect));
        egui::ScrollArea::vertical()
            .id_salt("local_playlist_scroll")
            .auto_shrink([false, false])
            .show(&mut body_ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                if self.local_player.items.is_empty() {
                    ui.add_space(24.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            egui::RichText::new("暂无本地文件\n拖入视频或点击上方按钮打开")
                                .font(FontId::proportional(12.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                        );
                    });
                    return;
                }
                for (idx, item) in self.local_player.items.iter().enumerate() {
                    let is_active = idx == active_idx;
                    let (row_rect, resp) =
                        ui.allocate_exact_size(Vec2::new(row_w, 50.0), Sense::click());
                    if is_active && scroll_to_cur {
                        ui.scroll_to_rect(row_rect, Some(egui::Align::Center));
                    }
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let bg = if is_active {
                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 32)
                    } else if resp.hovered() {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 16)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 6)
                    };
                    let p = ui.painter();
                    p.rect_filled(row_rect, CornerRadius::same(9), bg);
                    if is_active {
                        p.rect_filled(
                            Rect::from_min_size(
                                Pos2::new(row_rect.left() + 3.0, row_rect.top() + 10.0),
                                Vec2::new(3.0, row_rect.height() - 20.0),
                            ),
                            CornerRadius::same(2),
                            ui_icons::ACCENT,
                        );
                    }

                    // Index number
                    p.text(
                        Pos2::new(row_rect.left() + 22.0, row_rect.center().y),
                        Align2::CENTER_CENTER,
                        format!("{}", idx + 1),
                        FontId::proportional(11.5),
                        if is_active {
                            ui_icons::ACCENT
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 115)
                        },
                    );

                    // Filename (1 line truncated)
                    let text_left = row_rect.left() + 38.0;
                    let text_max_w = (row_rect.right() - text_left - 10.0).max(40.0);
                    let mut name_job = egui::text::LayoutJob::single_section(
                        item.name.clone(),
                        egui::TextFormat::simple(
                            if is_active {
                                bold_font(12.8)
                            } else {
                                FontId::proportional(12.6)
                            },
                            if is_active {
                                Color32::WHITE
                            } else {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 224)
                            },
                        ),
                    );
                    name_job.wrap = egui::text::TextWrapping {
                        max_width: text_max_w,
                        max_rows: 1,
                        break_anywhere: true,
                        overflow_character: Some('…'),
                    };
                    let ng = p.layout_job(name_job);
                    p.galley(Pos2::new(text_left, row_rect.top() + 8.0), ng, Color32::WHITE);

                    // Sub-line: ext + size
                    let sub = format!(
                        "{}  ·  {}",
                        if item.ext_upper.is_empty() {
                            "MEDIA"
                        } else {
                            item.ext_upper.as_str()
                        },
                        local_media::format_file_size(item.size_bytes)
                    );
                    p.text(
                        Pos2::new(text_left, row_rect.bottom() - 12.0),
                        Align2::LEFT_CENTER,
                        sub,
                        FontId::proportional(10.8),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 128),
                    );

                    if resp.clicked() {
                        pick_idx = Some(idx);
                    }
                }
            });

        if let Some(idx) = pick_idx {
            let dir = if idx > active_idx {
                1.0
            } else if idx < active_idx {
                -1.0
            } else {
                0.0
            };
            self.play_local_index(idx, dir);
        }
    }

    fn draw_comments_panel(&mut self, ui: &mut egui::Ui, panel_rect: Rect) {
        if self.mode == ViewMode::LocalPlayer {
            self.draw_local_playlist_panel(ui, panel_rect);
            return;
        }
        let radius = CornerRadius::same(12);
        let painter = ui.painter().clone();
        painter.rect_filled(panel_rect, radius, ui_icons::PANEL_BG);
        painter.rect_stroke(
            panel_rect,
            radius,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
            egui::StrokeKind::Inside,
        );

        let clipped = painter.with_clip_rect(panel_rect);

        let header_h = 46.0;
        let header_rect = Rect::from_min_max(
            panel_rect.min,
            Pos2::new(panel_rect.right(), panel_rect.top() + header_h),
        );

        let cur_item = self.current().cloned();
        let cur_id = cur_item.as_ref().map(|it| it.id.clone()).unwrap_or_default();
        let cur_comments = cur_item.as_ref().map_or(0, |it| it.comments);
        let cur_author = cur_item
            .as_ref()
            .filter(|it| !it.author_sec_uid.is_empty())
            .map(|it| (it.author_sec_uid.clone(), it.author.clone(), it.avatar.clone()));
        let has_author_tab = cur_author.is_some()
            || (self.mode == ViewMode::AuthorDrawerPlayer && !self.author_drawer.sec_uid.is_empty());
        let cur_mix = cur_item.as_ref().and_then(|it| it.mix.clone());
        let has_mix_tab = cur_mix.is_some()
            || (self.mode == ViewMode::MixPlayer && !self.mix_state.mix_id.is_empty());
        let has_multi_tabs = has_author_tab || has_mix_tab;
        let effective_tab = match self.drawer_tab {
            DrawerTab::AuthorWorks if has_author_tab => DrawerTab::AuthorWorks,
            DrawerTab::Mix if has_mix_tab => DrawerTab::Mix,
            _ => DrawerTab::Comments,
        };

        let mut tx = header_rect.left() + 16.0;
        let mut switch_tab: Option<DrawerTab> = None;

        // Tab 0: TA的作品 (shown when current video has an author)
        if has_author_tab {
            let active = effective_tab == DrawerTab::AuthorWorks;
            let col = if active {
                Color32::from_rgba_unmultiplied(255, 255, 255, 242)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 130)
            };
            let font = if active {
                bold_font(15.0)
            } else {
                FontId::proportional(14.5)
            };
            let g = clipped.layout_no_wrap("TA的作品".to_owned(), font, col);
            let gw = g.size().x;
            let gh = g.size().y;
            let tab_rect = Rect::from_min_size(
                Pos2::new(tx - 4.0, header_rect.top() + 4.0),
                Vec2::new(gw + 8.0, header_h - 8.0),
            );
            let resp =
                ui.interact(tab_rect, ui.make_persistent_id("drawer_tab_author"), Sense::click());
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            clipped.galley(Pos2::new(tx, header_rect.center().y - gh * 0.5), g, col);
            if active {
                let bar_w = 24.0;
                clipped.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(tx + (gw - bar_w) * 0.5, header_rect.bottom() - 2.5),
                        Vec2::new(bar_w, 2.5),
                    ),
                    CornerRadius::same(2),
                    ui_icons::ACCENT,
                );
            }
            if resp.clicked() && !active {
                switch_tab = Some(DrawerTab::AuthorWorks);
            }
            tx += gw + 18.0;
        }

        // Tab 1: 评论
        {
            let active = effective_tab == DrawerTab::Comments;
            let title_col = if active {
                Color32::from_rgba_unmultiplied(255, 255, 255, 242)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 130)
            };
            let count_col = if active {
                Color32::from_rgba_unmultiplied(255, 255, 255, 128)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 92)
            };
            let title_font = if active {
                bold_font(15.0)
            } else {
                FontId::proportional(14.5)
            };
            let title_g = clipped.layout_no_wrap("评论".to_owned(), title_font, title_col);
            let title_w = title_g.size().x;
            let title_h = title_g.size().y;

            let display_comments = if !cur_id.is_empty() && self.comments.aweme_id == cur_id {
                self.comments.total.max(cur_comments)
            } else {
                cur_comments
            };
            let count_g = (display_comments > 0).then(|| {
                clipped.layout_no_wrap(
                    short_count(display_comments),
                    FontId::proportional(12.5),
                    count_col,
                )
            });
            let count_gap = if count_g.is_some() { 5.0 } else { 0.0 };
            let count_w = count_g.as_ref().map_or(0.0, |g| g.size().x);
            let total_w = title_w + count_gap + count_w;

            let tab_rect = Rect::from_min_size(
                Pos2::new(tx - 4.0, header_rect.top() + 4.0),
                Vec2::new(total_w + 8.0, header_h - 8.0),
            );
            let resp = ui.interact(
                tab_rect,
                ui.make_persistent_id("drawer_tab_comments"),
                if has_multi_tabs { Sense::click() } else { Sense::hover() },
            );
            if has_multi_tabs && resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            clipped.galley(
                Pos2::new(tx, header_rect.center().y - title_h * 0.5),
                title_g,
                title_col,
            );
            if let Some(cg) = count_g {
                let ch = cg.size().y;
                clipped.galley(
                    Pos2::new(tx + title_w + count_gap, header_rect.center().y - ch * 0.5 + 1.0),
                    cg,
                    count_col,
                );
            }
            if active && has_multi_tabs {
                let bar_w = 20.0;
                clipped.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(tx + (title_w - bar_w) * 0.5, header_rect.bottom() - 2.5),
                        Vec2::new(bar_w, 2.5),
                    ),
                    CornerRadius::same(2),
                    ui_icons::ACCENT,
                );
            }
            if resp.clicked() && !active {
                switch_tab = Some(DrawerTab::Comments);
            }
            tx += total_w + 18.0;
        }

        // Tab 2: 合集 (shown when the video belongs to a mix)
        if has_mix_tab {
            let active = effective_tab == DrawerTab::Mix;
            let col = if active {
                Color32::from_rgba_unmultiplied(255, 255, 255, 242)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 130)
            };
            let mix_font = if active {
                bold_font(15.0)
            } else {
                FontId::proportional(14.5)
            };
            let g = clipped.layout_no_wrap("合集".to_owned(), mix_font, col);
            let gw = g.size().x;
            let gh = g.size().y;
            let tab_rect = Rect::from_min_size(
                Pos2::new(tx - 4.0, header_rect.top() + 4.0),
                Vec2::new(gw + 8.0, header_h - 8.0),
            );
            let resp = ui.interact(tab_rect, ui.make_persistent_id("drawer_tab_mix"), Sense::click());
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            clipped.galley(Pos2::new(tx, header_rect.center().y - gh * 0.5), g, col);
            if active {
                let bar_w = 20.0;
                clipped.rect_filled(
                    Rect::from_min_size(
                        Pos2::new(tx + (gw - bar_w) * 0.5, header_rect.bottom() - 2.5),
                        Vec2::new(bar_w, 2.5),
                    ),
                    CornerRadius::same(2),
                    ui_icons::ACCENT,
                );
            }
            if resp.clicked() && !active {
                switch_tab = Some(DrawerTab::Mix);
            }
        }

        if let Some(tab) = switch_tab {
            self.drawer_tab = tab;
            match tab {
                DrawerTab::AuthorWorks => {
                    if let Some((sec_uid, name, avatar)) = cur_author.clone() {
                        self.load_author_drawer(sec_uid, name, avatar, true);
                    } else if self.mode == ViewMode::AuthorDrawerPlayer
                        && !self.author_drawer.posts.is_empty()
                    {
                        self.author_drawer.scroll_to_current = true;
                    }
                }
                DrawerTab::Comments => {
                    if let Some(item) = cur_item.as_ref() {
                        if self.comments.aweme_id != item.id {
                            self.load_comments_for(item, true);
                        }
                    }
                }
                DrawerTab::Mix => {
                    if let Some(m) = cur_mix.clone() {
                        self.ensure_mix_for_current(m);
                    } else if self.mode == ViewMode::MixPlayer && !self.mix_state.items.is_empty() {
                        self.mix_state.scroll_to_current = true;
                    }
                }
            }
        }

        clipped.line_segment(
            [
                Pos2::new(panel_rect.left(), header_rect.bottom()),
                Pos2::new(panel_rect.right(), header_rect.bottom()),
            ],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 16)),
        );

        let close_r = Rect::from_center_size(
            Pos2::new(header_rect.right() - 22.0, header_rect.center().y),
            Vec2::splat(28.0),
        );
        let close_resp = ui
            .interact(close_r, ui.make_persistent_id("comments_close"), Sense::click())
            .on_hover_text("关闭侧栏 (Esc)");
        if close_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            clipped.rect_filled(
                close_r,
                CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            );
        }
        ui_icons::draw_close(
            &clipped,
            close_r.center(),
            13.0,
            Color32::from_rgba_unmultiplied(255, 255, 255, 185),
        );
        if close_resp.clicked() {
            self.comments.open = false;
        }

        let body_rect = Rect::from_min_max(
            Pos2::new(panel_rect.left() + 4.0, header_rect.bottom() + 2.0),
            Pos2::new(panel_rect.right() - 4.0, panel_rect.bottom() - 6.0),
        );
        if body_rect.width() < 120.0 || body_rect.height() < 40.0 {
            return;
        }

        if self.drawer_tab == DrawerTab::AuthorWorks && has_author_tab {
            self.draw_author_drawer_body(ui, body_rect);
            return;
        }
        if self.drawer_tab == DrawerTab::Mix && has_mix_tab {
            self.draw_mix_drawer_body(ui, body_rect);
            return;
        }

        let mut want_load_more = false;
        let mut want_retry = false;
        let mut clicked_author: Option<(String, String, String)> = None;

        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(body_rect));
        egui::ScrollArea::vertical()
            .id_salt("guest_comments_scroll")
            .auto_shrink([false, false])
            .show(&mut body_ui, |ui| {
                ui.add_space(10.0);

                if self.comments.items.is_empty() {
                    ui.add_space(48.0);
                    ui.vertical_centered(|ui| {
                        if self.comments.loading {
                            ui.label(
                                egui::RichText::new("正在加载评论…")
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                            );
                        } else if let Some(err) = &self.comments.error {
                            ui.label(
                                egui::RichText::new(err)
                                    .font(FontId::proportional(12.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 150, 155, 220)),
                            );
                            ui.add_space(10.0);
                            if pill_button(ui, "重试") {
                                want_retry = true;
                            }
                        } else {
                            ui.label(
                                egui::RichText::new("还没有评论")
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                            );
                        }
                    });
                    return;
                }

                let mut clicked_pic: Option<String> = None;
                let avail_w = ui.available_width();
                let left_pad = 12.0;
                let av_size = 32.0;
                let av_rad = av_size * 0.5;
                let av_gap = 10.0;
                let right_pad = 16.0;
                let body_w = (avail_w - left_pad - av_size - av_gap - right_pad).max(80.0);
                let item_count = self.comments.items.len();
                let body_w_px = body_w.round() as i32;
                if self.comments.heights_width_px != body_w_px {
                    self.comments.item_heights.clear();
                    self.comments.heights_width_px = body_w_px;
                }
                if self.comments.item_heights.len() != item_count {
                    self.comments.item_heights.resize(item_count, 0.0);
                }
                let cull_clip = ui.clip_rect().expand(260.0);
                let CommentsState {
                    items: comment_items,
                    item_heights,
                    ..
                } = &mut self.comments;

                for (idx, cm) in comment_items.iter().enumerate() {
                    let item_top = ui.cursor().top();
                    let cached_h = item_heights[idx];
                    if cached_h > 0.0
                        && (item_top + cached_h < cull_clip.top()
                            || item_top > cull_clip.bottom())
                    {
                        ui.add_space(cached_h);
                        continue;
                    }
                    let has_profile = !cm.author_sec_uid.is_empty();
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(left_pad);

                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.add_space(2.0);
                            let (av_rect, av_resp) = ui.allocate_exact_size(
                                Vec2::splat(av_size),
                                if has_profile { Sense::click() } else { Sense::hover() },
                            );
                            let av_c = av_rect.center();
                            let av_near = ui.clip_rect().expand(220.0).intersects(av_rect);
                            if let Some(tex) =
                                av_near.then(|| self.images.get(&cm.avatar, 128)).flatten()
                            {
                                image_cache::paint_cover_image(
                                    ui.painter(),
                                    av_rect,
                                    CornerRadius::same(av_rad as u8),
                                    tex,
                                    Color32::WHITE,
                                );
                            } else {
                                ui.painter().circle_filled(av_c, av_rad, author_color(&cm.author));
                                let ch = cm
                                    .author
                                    .chars()
                                    .next()
                                    .map(|c| c.to_uppercase().to_string())
                                    .unwrap_or_else(|| "友".into());
                                ui.painter().text(
                                    av_c,
                                    Align2::CENTER_CENTER,
                                    ch,
                                    FontId::proportional(13.0),
                                    Color32::WHITE,
                                );
                            }
                            let av_ring = if has_profile && av_resp.hovered() {
                                Stroke::new(
                                    1.5,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 210),
                                )
                            } else {
                                Stroke::new(
                                    1.0,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                                )
                            };
                            ui.painter().circle_stroke(av_c, av_rad, av_ring);

                            if has_profile {
                                if av_resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if av_resp.on_hover_text("查看 TA 的主页").clicked() {
                                    clicked_author = Some((
                                        cm.author_sec_uid.clone(),
                                        cm.author.clone(),
                                        cm.avatar.clone(),
                                    ));
                                }
                            }
                        });

                        ui.add_space(av_gap);
                        ui.vertical(|ui| {
                            ui.set_width(body_w);
                            ui.set_max_width(body_w);
                            ui.spacing_mut().item_spacing.y = 0.0;

                            let name_font = FontId::proportional(12.5);
                            let name_normal = Color32::from_rgba_unmultiplied(255, 255, 255, 148);
                            let name_hover = Color32::from_rgba_unmultiplied(255, 255, 255, 224);
                            let mut name_job = egui::text::LayoutJob::single_section(
                                cm.author.clone(),
                                egui::TextFormat::simple(name_font.clone(), name_normal),
                            );
                            name_job.wrap = egui::text::TextWrapping {
                                max_width: body_w,
                                max_rows: 1,
                                break_anywhere: true,
                                overflow_character: Some('…'),
                            };
                            let name_galley = ui.painter().layout_job(name_job.clone());
                            let name_size = Vec2::new(
                                name_galley.size().x.min(body_w),
                                name_galley.size().y.max(16.0),
                            );
                            let (name_rect, name_resp) = ui.allocate_exact_size(
                                name_size,
                                if has_profile { Sense::click() } else { Sense::hover() },
                            );
                            let hovered_name = has_profile && name_resp.hovered();
                            if hovered_name {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                let mut hover_job = name_job;
                                if let Some(sec) = hover_job.sections.first_mut() {
                                    sec.format.color = name_hover;
                                }
                                let hover_galley = ui.painter().layout_job(hover_job);
                                ui.painter().galley(name_rect.min, hover_galley, name_hover);
                            } else {
                                ui.painter().galley(name_rect.min, name_galley, name_normal);
                            }
                            if has_profile && name_resp.on_hover_text("查看 TA 的主页").clicked() {
                                clicked_author = Some((
                                    cm.author_sec_uid.clone(),
                                    cm.author.clone(),
                                    cm.avatar.clone(),
                                ));
                            }

                            if !cm.text.trim().is_empty() {
                                ui.add_space(3.0);
                                draw_comment_rich_text(
                                    ui,
                                    &cm.text,
                                    body_w,
                                    &self.emojis,
                                    &mut self.images,
                                );
                            }

                            if !cm.pics.is_empty() {
                                ui.add_space(7.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::splat(6.0);
                                    let single_pic = cm.pics.len() == 1;
                                    for pic in &cm.pics {
                                        let max_dim = if pic.is_sticker { 240 } else { 320 };
                                        let primary_url = pic.list_url();
                                        let display_url =
                                            if self.images.is_failed(primary_url, max_dim) {
                                                pic.fallback_url().unwrap_or(primary_url)
                                            } else {
                                                primary_url
                                            };
                                        let peek_size = self
                                            .images
                                            .peek_resolution(display_url, max_dim)
                                            .or_else(|| {
                                                pic.fallback_url().and_then(|fb| {
                                                    self.images.peek_resolution(fb, max_dim)
                                                })
                                            });
                                        let box_size = if pic.is_sticker {
                                            if let Some(ts) = peek_size {
                                                let max_side = 104.0;
                                                let scale = (max_side / ts.x.max(1.0))
                                                    .min(max_side / ts.y.max(1.0))
                                                    .min(1.0);
                                                Vec2::new(
                                                    (ts.x * scale).clamp(48.0, max_side),
                                                    (ts.y * scale).clamp(48.0, max_side),
                                                )
                                            } else {
                                                Vec2::splat(88.0)
                                            }
                                        } else if single_pic {
                                            if let Some(ts) = peek_size {
                                                let max_w = (body_w * 0.72).clamp(64.0, 168.0);
                                                let max_h = 168.0;
                                                let scale = (max_w / ts.x.max(1.0))
                                                    .min(max_h / ts.y.max(1.0));
                                                Vec2::new(
                                                    (ts.x * scale).clamp(48.0, max_w),
                                                    (ts.y * scale).clamp(48.0, max_h),
                                                )
                                            } else {
                                                Vec2::new(112.0, 112.0)
                                            }
                                        } else {
                                            Vec2::splat(92.0)
                                        };

                                        let (pr, presp) =
                                            ui.allocate_exact_size(box_size, Sense::click());
                                        let is_visible = ui.is_rect_visible(pr);
                                        let near_visible =
                                            ui.clip_rect().expand(260.0).intersects(pr);
                                        if !is_visible {
                                            if near_visible {
                                                self.images.get_with_animate(
                                                    display_url,
                                                    max_dim,
                                                    false,
                                                );
                                            }
                                            continue;
                                        }

                                        // Visible comment images/GIFs use FIFO Prefetch priority so
                                        // off-screen LIFO thumbnails/avatars do not starve them.
                                        let fallback_placeholder = pic
                                            .fallback_url()
                                            .filter(|&fb| fb != display_url);
                                        let has_primary = self
                                            .images
                                            .get_with_priority(
                                                display_url,
                                                max_dim,
                                                true,
                                                image_cache::FetchPriority::Prefetch,
                                            )
                                            .is_some();
                                        let tex = if has_primary {
                                            self.images.get_with_priority(
                                                display_url,
                                                max_dim,
                                                true,
                                                image_cache::FetchPriority::Prefetch,
                                            )
                                        } else if let Some(fb) = fallback_placeholder {
                                            // While a large animated sticker/GIF is still downloading,
                                            // show its tiny static thumbnail at low Normal priority.
                                            self.images.get_with_priority(
                                                fb,
                                                max_dim,
                                                false,
                                                image_cache::FetchPriority::Normal,
                                            )
                                        } else {
                                            None
                                        };

                                        let rad = CornerRadius::same(8);
                                        if presp.hovered() {
                                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        if let Some(t) = tex {
                                            if pic.is_sticker {
                                                ui.painter().rect_filled(
                                                    pr,
                                                    rad,
                                                    Color32::from_rgba_unmultiplied(
                                                        255, 255, 255, 8,
                                                    ),
                                                );
                                                image_cache::paint_contain_image(
                                                    ui.painter(),
                                                    pr.shrink(2.0),
                                                    CornerRadius::same(6),
                                                    t,
                                                    Color32::WHITE,
                                                );
                                            } else {
                                                image_cache::paint_cover_image(
                                                    ui.painter(),
                                                    pr,
                                                    rad,
                                                    t,
                                                    Color32::WHITE,
                                                );
                                            }
                                        } else {
                                            ui.painter().rect_filled(
                                                pr,
                                                rad,
                                                Color32::from_rgba_unmultiplied(255, 255, 255, 16),
                                            );
                                            ui.painter().text(
                                                pr.center(),
                                                Align2::CENTER_CENTER,
                                                if pic.is_sticker { "表情包" } else { "图片" },
                                                FontId::proportional(11.0),
                                                Color32::from_rgba_unmultiplied(
                                                    255, 255, 255, 95,
                                                ),
                                            );
                                        }
                                        if presp.hovered() {
                                            ui.painter().rect_stroke(
                                                pr,
                                                rad,
                                                Stroke::new(
                                                    1.0,
                                                    Color32::from_rgba_unmultiplied(
                                                        255, 255, 255, 120,
                                                    ),
                                                ),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                        if presp.on_hover_text("点击查看大图").clicked() {
                                            clicked_pic = Some(pic.origin.clone());
                                        }
                                    }
                                });
                            }

                            ui.add_space(6.0);
                            let (meta_rect, _) =
                                ui.allocate_exact_size(Vec2::new(body_w, 16.0), Sense::hover());
                            let mp = ui.painter().with_clip_rect(meta_rect);
                            let meta_font = FontId::proportional(11.5);
                            let meta_col = Color32::from_rgba_unmultiplied(255, 255, 255, 108);
                            let reply_col = Color32::from_rgba_unmultiplied(255, 255, 255, 134);
                            let like_col = Color32::from_rgba_unmultiplied(255, 255, 255, 128);
                            let cy = meta_rect.center().y;

                            let like_galley = (cm.likes > 0).then(|| {
                                mp.layout_no_wrap(
                                    short_count(cm.likes),
                                    meta_font.clone(),
                                    like_col,
                                )
                            });
                            let heart_size = 11.5;
                            let heart_gap = 3.5;
                            let like_total_w = like_galley
                                .as_ref()
                                .map_or(0.0, |g| heart_size + heart_gap + g.size().x);
                            let left_limit = if like_galley.is_some() {
                                (meta_rect.right() - like_total_w - 8.0).max(meta_rect.left())
                            } else {
                                meta_rect.right()
                            };

                            let mut lx = meta_rect.left();
                            let mut meta = format_date(cm.created).unwrap_or_default();
                            if !cm.place.is_empty() {
                                if !meta.is_empty() {
                                    meta.push_str(" · ");
                                }
                                meta.push_str(&cm.place);
                            }
                            if !meta.is_empty() {
                                let g = mp.layout_no_wrap(meta, meta_font.clone(), meta_col);
                                let gw = g.size().x;
                                let gh = g.size().y;
                                mp.galley(Pos2::new(lx, cy - gh * 0.5), g, meta_col);
                                lx += gw + 10.0;
                            }

                            if cm.replies > 0 {
                                let rg = mp.layout_no_wrap(
                                    format!("{} 条回复", cm.replies),
                                    meta_font.clone(),
                                    reply_col,
                                );
                                let rw = rg.size().x;
                                let rh = rg.size().y;
                                if lx + rw <= left_limit + 2.0 {
                                    mp.galley(Pos2::new(lx, cy - rh * 0.5), rg, reply_col);
                                }
                            }

                            if let Some(lg) = like_galley {
                                let start_x = meta_rect.right() - like_total_w;
                                if start_x >= meta_rect.left() {
                                    ui_icons::paint_icon(
                                        &mp,
                                        &self.icons.heart,
                                        Pos2::new(start_x + heart_size * 0.5, cy),
                                        heart_size,
                                        like_col,
                                        false,
                                    );
                                    let lh = lg.size().y;
                                    mp.galley(
                                        Pos2::new(start_x + heart_size + heart_gap, cy - lh * 0.5),
                                        lg,
                                        like_col,
                                    );
                                }
                            }
                        });
                    });

                    ui.add_space(10.0);
                    if idx + 1 < item_count {
                        let (div_rect, _) =
                            ui.allocate_exact_size(Vec2::new(avail_w, 1.0), Sense::hover());
                        let div_y = div_rect.center().y;
                        let div_left = div_rect.left() + left_pad + av_size + av_gap;
                        let div_right = (div_rect.right() - right_pad).max(div_left);
                        ui.painter().line_segment(
                            [Pos2::new(div_left, div_y), Pos2::new(div_right, div_y)],
                            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 11)),
                        );
                        ui.add_space(10.0);
                    }
                    let measured_h = (ui.cursor().top() - item_top).max(1.0);
                    item_heights[idx] = measured_h;
                }

                ui.vertical_centered(|ui| {
                    ui.add_space(4.0);
                    if self.comments.loading {
                        ui.label(
                            egui::RichText::new("正在加载更多…")
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                        );
                    } else if let Some(err) = &self.comments.error {
                        ui.label(
                            egui::RichText::new(err)
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 150, 155, 210)),
                        );
                        ui.add_space(6.0);
                        if pill_button(ui, "重试") {
                            want_retry = true;
                        }
                    } else if self.comments.has_more {
                        if pill_button(ui, "加载更多评论") {
                            want_load_more = true;
                        }
                    } else {
                        let end_label = if self.me.is_some() {
                            "— 已经到底了 —"
                        } else {
                            "— 已经到底了（游客模式） —"
                        };
                        ui.label(
                            egui::RichText::new(end_label)
                                .font(FontId::proportional(11.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 85)),
                        );
                    }
                    ui.add_space(16.0);
                });
                if let Some(url) = clicked_pic {
                    self.lightbox_url = Some(url);
                }
            });

        if let Some((sec_uid, name, avatar)) = clicked_author {
            self.open_author_page(sec_uid, name, avatar);
        } else if want_load_more {
            if let Some(item) = self.current().cloned() {
                self.load_comments_for(&item, false);
            }
        } else if want_retry {
            if let Some(item) = self.current().cloned() {
                let reset = self.comments.items.is_empty();
                self.load_comments_for(&item, reset);
            }
        }
    }

    fn draw_author_drawer_body(&mut self, ui: &mut egui::Ui, body_rect: Rect) {
        let cur_item = self.current().cloned();
        let current_id = cur_item.as_ref().map(|it| it.id.clone()).unwrap_or_default();

        let sec_uid = self.author_drawer.sec_uid.clone();
        let name = self.author_drawer.display_name().to_owned();
        let avatar_url = self.author_drawer.display_avatar().to_owned();
        let profile = self.author_drawer.profile.clone();
        let profile_loading = self.author_drawer.profile_loading;
        let profile_error = self.author_drawer.profile_error.clone();
        let total = self.author_drawer.posts.len();
        let loading = self.author_drawer.posts_loading;
        let has_more = self.author_drawer.has_more;
        let err_opt = self.author_drawer.posts_error.clone();
        let logged_in = self.me.is_some();
        let ic_heart = self.icons.heart.clone();

        let current_in_list = self.author_drawer.position_of_id(&current_id).is_some();
        let current_belongs_to_author = !current_id.is_empty()
            && (current_in_list
                || cur_item
                    .as_ref()
                    .is_some_and(|it| !sec_uid.is_empty() && it.author_sec_uid == sec_uid));
        let locating = self.author_drawer.locate_target_id.is_some();

        let mut clicked_post: Option<usize> = None;
        let mut want_more = false;
        let mut want_retry_profile = false;
        let mut want_open_full_page = false;
        let mut want_locate_fetch = false;
        let mut want_login = false;
        let mut want_scroll_to_current = self.author_drawer.scroll_to_current;
        let mut scrolled_to_current = false;

        // Pinned author summary bar (avatar, @nickname, followers · likes, open full profile)
        let sub_header_h = 62.0;
        let sub_header_rect = Rect::from_min_max(
            body_rect.min,
            Pos2::new(
                body_rect.right(),
                (body_rect.top() + sub_header_h).min(body_rect.bottom()),
            ),
        );
        let scroll_rect = Rect::from_min_max(
            Pos2::new(body_rect.left(), sub_header_rect.bottom() + 1.0),
            body_rect.max,
        );

        {
            let clipped = ui.painter().with_clip_rect(sub_header_rect);
            let av_size = 40.0;
            let av_rad = av_size * 0.5;
            let av_rect = Rect::from_min_size(
                Pos2::new(
                    sub_header_rect.left() + 10.0,
                    sub_header_rect.center().y - av_rad,
                ),
                Vec2::splat(av_size),
            );
            let av_resp = ui
                .interact(
                    av_rect,
                    ui.make_persistent_id("author_drawer_avatar"),
                    Sense::click(),
                )
                .on_hover_text("打开 UP 主完整主页");
            if av_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if av_resp.clicked() {
                want_open_full_page = true;
            }
            if let Some(tex) = self.images.get(&avatar_url, 128) {
                image_cache::paint_cover_image(
                    &clipped,
                    av_rect,
                    CornerRadius::same(av_rad as u8),
                    tex,
                    Color32::WHITE,
                );
            } else {
                clipped.circle_filled(av_rect.center(), av_rad, author_color(&name));
                let ch = name
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_else(|| "抖".into());
                clipped.text(
                    av_rect.center(),
                    Align2::CENTER_CENTER,
                    ch,
                    FontId::proportional(16.0),
                    Color32::WHITE,
                );
            }
            clipped.circle_stroke(
                av_rect.center(),
                av_rad,
                Stroke::new(
                    1.5,
                    if av_resp.hovered() {
                        ui_icons::ACCENT
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 95)
                    },
                ),
            );

            let show_profile_btn = sub_header_rect.width() >= 210.0;
            let show_locate_btn = current_belongs_to_author && sub_header_rect.width() >= 230.0;
            let locate_wide = sub_header_rect.width() >= 324.0;
            let btn_h = 26.0;
            let profile_btn_w = 54.0;
            let locate_btn_w = if locate_wide { 58.0 } else { 28.0 };
            let btn_gap = 6.0;
            let mut right_reserve = 10.0;
            if show_profile_btn {
                right_reserve += profile_btn_w + 8.0;
            }
            if show_locate_btn {
                right_reserve += locate_btn_w + if show_profile_btn { btn_gap } else { 8.0 };
            }
            let text_left = av_rect.right() + 10.0;
            let text_w = (sub_header_rect.right() - right_reserve - text_left).max(40.0);

            let display_at = if name.trim().is_empty() {
                "@抖音用户".to_owned()
            } else {
                format!("@{name}")
            };
            let mut name_job = egui::text::LayoutJob::single_section(
                display_at.clone(),
                egui::TextFormat::simple(bold_font(13.5), Color32::WHITE),
            );
            name_job.wrap = egui::text::TextWrapping {
                max_width: text_w,
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let name_galley = clipped.layout_job(name_job);
            let name_pos = Pos2::new(text_left, sub_header_rect.top() + 12.0);
            let name_hit = Rect::from_min_size(
                name_pos,
                Vec2::new(name_galley.size().x.min(text_w), name_galley.size().y.max(18.0)),
            );
            let name_resp = ui
                .interact(
                    name_hit,
                    ui.make_persistent_id("author_drawer_name"),
                    Sense::click(),
                )
                .on_hover_text(format!("{display_at}（点击打开完整主页）"));
            if name_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if name_resp.clicked() {
                want_open_full_page = true;
            }
            clipped.galley(name_pos, name_galley, Color32::WHITE);
            if name_resp.hovered() {
                clipped.line_segment(
                    [
                        Pos2::new(name_hit.left(), name_hit.bottom() - 1.0),
                        Pos2::new(name_hit.right(), name_hit.bottom() - 1.0),
                    ],
                    Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 190)),
                );
            }

            let stats_pos = Pos2::new(text_left, sub_header_rect.top() + 33.0);
            let (stats_txt, stats_col, retryable) = if let Some(ref p) = profile {
                (
                    format!(
                        "{} 粉丝 · {} 获赞",
                        short_count(p.followers),
                        short_count(p.liked)
                    ),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 138),
                    false,
                )
            } else if profile_loading {
                (
                    "正在加载作者资料…".to_owned(),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 110),
                    false,
                )
            } else if profile_error.is_some() {
                (
                    "资料加载失败 · 点击重试".to_owned(),
                    Color32::from_rgba_unmultiplied(255, 155, 160, 215),
                    true,
                )
            } else if total > 0 {
                (
                    format!("已加载 {total} 个作品"),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 125),
                    false,
                )
            } else {
                (
                    "点击作品快速切换播放".to_owned(),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 115),
                    false,
                )
            };
            let mut s_job = egui::text::LayoutJob::single_section(
                stats_txt,
                egui::TextFormat::simple(FontId::proportional(11.5), stats_col),
            );
            s_job.wrap = egui::text::TextWrapping {
                max_width: text_w,
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let s_galley = clipped.layout_job(s_job);
            if retryable {
                let r_hit = Rect::from_min_size(
                    stats_pos,
                    Vec2::new(s_galley.size().x.min(text_w), s_galley.size().y.max(16.0)),
                );
                let r_resp = ui.interact(
                    r_hit,
                    ui.make_persistent_id("author_drawer_retry_profile"),
                    Sense::click(),
                );
                if r_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if r_resp.clicked() {
                    want_retry_profile = true;
                }
            }
            clipped.galley(stats_pos, s_galley, stats_col);

            let mut right_cursor = sub_header_rect.right() - 10.0;
            if show_profile_btn {
                let btn_rect = Rect::from_min_size(
                    Pos2::new(
                        right_cursor - profile_btn_w,
                        sub_header_rect.center().y - btn_h * 0.5,
                    ),
                    Vec2::new(profile_btn_w, btn_h),
                );
                let btn_resp = ui
                    .interact(
                        btn_rect,
                        ui.make_persistent_id("author_drawer_open_full"),
                        Sense::click(),
                    )
                    .on_hover_text("打开完整主页（含简介、喜欢列表与大图网格）");
                if btn_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let bg = if btn_resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 34)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 16)
                };
                let border = if btn_resp.hovered() {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 90)
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 36)
                };
                clipped.rect_filled(btn_rect, CornerRadius::same(13), bg);
                clipped.rect_stroke(
                    btn_rect,
                    CornerRadius::same(13),
                    Stroke::new(1.0, border),
                    egui::StrokeKind::Inside,
                );
                clipped.text(
                    btn_rect.center(),
                    Align2::CENTER_CENTER,
                    "主页 ›",
                    FontId::proportional(11.5),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 236),
                );
                if btn_resp.clicked() {
                    want_open_full_page = true;
                }
                right_cursor = btn_rect.left() - btn_gap;
            }

            if show_locate_btn {
                let locate_rect = Rect::from_min_size(
                    Pos2::new(
                        right_cursor - locate_btn_w,
                        sub_header_rect.center().y - btn_h * 0.5,
                    ),
                    Vec2::new(locate_btn_w, btn_h),
                );
                let tip = if locating {
                    "正在翻页查找当前视频（点击取消）"
                } else if current_in_list {
                    "定位到当前播放视频"
                } else {
                    "翻页定位当前播放视频"
                };
                let loc_resp = ui
                    .interact(
                        locate_rect,
                        ui.make_persistent_id("author_drawer_locate_current"),
                        Sense::click(),
                    )
                    .on_hover_text(tip);
                if loc_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let bg = if locating {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 76)
                } else if loc_resp.hovered() {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 56)
                } else {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 28)
                };
                let border = if locating || loc_resp.hovered() {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 195)
                } else {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 110)
                };
                clipped.rect_filled(locate_rect, CornerRadius::same(13), bg);
                clipped.rect_stroke(
                    locate_rect,
                    CornerRadius::same(13),
                    Stroke::new(1.0, border),
                    egui::StrokeKind::Inside,
                );
                if locate_wide {
                    let icon_center =
                        Pos2::new(locate_rect.left() + 14.0, locate_rect.center().y);
                    ui_icons::draw_locate(&clipped, icon_center, 11.5, ui_icons::ACCENT);
                    clipped.text(
                        Pos2::new(locate_rect.left() + 24.0, locate_rect.center().y),
                        Align2::LEFT_CENTER,
                        if locating { "查找" } else { "定位" },
                        FontId::proportional(11.5),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 238),
                    );
                } else {
                    ui_icons::draw_locate(&clipped, locate_rect.center(), 12.0, ui_icons::ACCENT);
                }
                if loc_resp.clicked() {
                    if !locating && current_in_list {
                        want_scroll_to_current = true;
                        self.author_drawer.scroll_to_current = true;
                    } else {
                        want_locate_fetch = true;
                    }
                }
            }

            clipped.line_segment(
                [
                    Pos2::new(sub_header_rect.left() + 8.0, sub_header_rect.bottom() - 0.5),
                    Pos2::new(sub_header_rect.right() - 8.0, sub_header_rect.bottom() - 0.5),
                ],
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 14)),
            );
        }

        if scroll_rect.height() < 24.0 {
            if want_open_full_page {
                self.open_author_page(sec_uid, name, avatar_url);
            } else if want_locate_fetch {
                self.locate_current_author_work();
            }
            return;
        }

        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(scroll_rect));
        egui::ScrollArea::vertical()
            .id_salt(("author_drawer_scroll", sec_uid.as_str()))
            .auto_shrink([false, false])
            .show(&mut body_ui, |ui| {
                ui.add_space(8.0);

                if total == 0 {
                    ui.add_space(42.0);
                    ui.vertical_centered(|ui| {
                        if loading {
                            ui.label(
                                egui::RichText::new("正在加载 TA 的作品…")
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                            );
                        } else if let Some(err) = err_opt {
                            ui.label(
                                egui::RichText::new(err)
                                    .font(FontId::proportional(12.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 150, 155, 220)),
                            );
                            ui.add_space(10.0);
                            if pill_button(ui, "重试") {
                                want_more = true;
                            }
                        } else {
                            ui.label(
                                egui::RichText::new("暂无可播放的公开作品")
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                            );
                        }
                    });
                    return;
                }

                const COLS: usize = 3;
                let left_pad = 8.0;
                let right_pad = 10.0;
                let gap = 6.0;
                let avail_w = (ui.available_width() - left_pad - right_pad).max(160.0);
                let card_w = ((avail_w - gap * (COLS as f32 - 1.0)) / COLS as f32)
                    .floor()
                    .max(48.0);
                let card_h = (card_w * 1.34).round();
                let cull_clip = ui.clip_rect().expand(card_h + 140.0);

                for row_start in (0..total).step_by(COLS) {
                    let row_end = (row_start + COLS).min(total);
                    let row_top = ui.cursor().top();
                    if row_top + card_h < cull_clip.top() || row_top > cull_clip.bottom() {
                        let (_, rect) = ui.allocate_space(Vec2::new(avail_w + left_pad, card_h));
                        if want_scroll_to_current
                            && !current_id.is_empty()
                            && self.author_drawer.posts[row_start..row_end]
                                .iter()
                                .any(|p| p.id == current_id)
                        {
                            ui.scroll_to_rect(rect, Some(egui::Align::Center));
                            scrolled_to_current = true;
                        }
                        ui.add_space(gap);
                        continue;
                    }

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(left_pad);

                        for col in 0..COLS {
                            let idx = row_start + col;
                            if idx >= total {
                                break;
                            }
                            if col > 0 {
                                ui.add_space(gap);
                            }

                            let post = &self.author_drawer.posts[idx];
                            let is_playing = !current_id.is_empty() && post.id == current_id;
                            let post_cover = post.cover.clone();
                            let post_id = post.id.clone();
                            let post_is_top = post.is_top;
                            let post_likes = post.likes;
                            let post_album_badge = post.album.as_ref().map(|alb| {
                                let count = alb.photos.len();
                                if alb.has_live_photo() {
                                    if count > 1 {
                                        format!("实况·{count}")
                                    } else {
                                        "实况".to_owned()
                                    }
                                } else if count > 1 {
                                    format!("图文·{count}")
                                } else {
                                    "图文".to_owned()
                                }
                            });
                            let post_title = post
                                .desc
                                .replace(['\r', '\n'], " ")
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ");
                            let post_tip = if post_title.is_empty() {
                                if is_playing {
                                    "正在播放".to_owned()
                                } else {
                                    "点击播放".to_owned()
                                }
                            } else {
                                let short: String = post_title.chars().take(72).collect();
                                if post_title.chars().count() > 72 {
                                    format!("{short}…")
                                } else {
                                    short
                                }
                            };

                            let (card_rect, resp) = ui.allocate_exact_size(
                                Vec2::new(card_w, card_h),
                                Sense::click(),
                            );
                            let hovered = resp.hovered();
                            if hovered {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if is_playing && want_scroll_to_current {
                                ui.scroll_to_rect(card_rect, Some(egui::Align::Center));
                                scrolled_to_current = true;
                            }

                            let card_rad = CornerRadius::same(7);
                            let p = ui.painter();
                            if let Some(tex) = self.images.get(&post_cover, 360) {
                                image_cache::paint_cover_image(
                                    p,
                                    card_rect,
                                    card_rad,
                                    tex,
                                    Color32::WHITE,
                                );
                            } else {
                                let accent_tint = author_color(&post_id).linear_multiply(0.32);
                                p.rect_filled(card_rect, card_rad, Color32::from_rgb(0x1c, 0x1d, 0x25));
                                ui_icons::vertical_gradient(
                                    p,
                                    card_rect,
                                    accent_tint,
                                    Color32::from_rgb(0x12, 0x13, 0x19),
                                );
                            }

                            // Layout compact 2-line title overlay above the heart/like row
                            let title_x = card_rect.left() + 5.0;
                            let title_max_w = (card_w - 10.0).max(20.0);
                            let title_bottom = card_rect.bottom() - 20.5;
                            let title_galley = if !post_title.is_empty() && card_w >= 56.0 {
                                let mut title_job = egui::text::LayoutJob::single_section(
                                    post_title,
                                    egui::TextFormat::simple(
                                        FontId::proportional(10.0),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 238),
                                    ),
                                );
                                title_job.wrap = egui::text::TextWrapping {
                                    max_width: title_max_w,
                                    max_rows: 2,
                                    break_anywhere: true,
                                    overflow_character: Some('…'),
                                };
                                Some(p.layout_job(title_job))
                            } else {
                                None
                            };
                            let title_top = title_galley
                                .as_ref()
                                .map(|g| (title_bottom - g.size().y).max(card_rect.top() + 24.0));

                            // Bottom dark scrim for title, like count, and album badge
                            if let Some(t_top) = title_top {
                                let scrim_mid =
                                    (t_top + 2.0).max(card_rect.top()).min(card_rect.bottom());
                                let scrim_top = (t_top - 18.0)
                                    .max(card_rect.top() + card_h * 0.28)
                                    .min(scrim_mid);
                                ui_icons::vertical_gradient(
                                    p,
                                    Rect::from_min_max(
                                        Pos2::new(card_rect.left(), scrim_top),
                                        Pos2::new(card_rect.right(), scrim_mid),
                                    ),
                                    Color32::TRANSPARENT,
                                    Color32::from_black_alpha(140),
                                );
                                ui_icons::vertical_gradient(
                                    p,
                                    Rect::from_min_max(
                                        Pos2::new(card_rect.left(), scrim_mid),
                                        card_rect.max,
                                    ),
                                    Color32::from_black_alpha(140),
                                    Color32::from_black_alpha(212),
                                );
                            } else {
                                ui_icons::vertical_gradient(
                                    p,
                                    Rect::from_min_max(
                                        Pos2::new(card_rect.left(), card_rect.bottom() - 36.0),
                                        card_rect.max,
                                    ),
                                    Color32::TRANSPARENT,
                                    Color32::from_black_alpha(185),
                                );
                            }

                            // Playing state scrim + centered "播放中" indicator
                            if is_playing {
                                p.rect_filled(card_rect, card_rad, Color32::from_black_alpha(128));
                                let center_y = if let Some(t_top) = title_top {
                                    card_rect.top() + ((t_top - card_rect.top()) * 0.52).max(24.0)
                                } else {
                                    card_rect.center().y
                                };
                                let center = Pos2::new(card_rect.center().x, center_y);
                                // Subtle 3-bar accent equalizer above text
                                let eq_base_y = center.y - 8.0;
                                for (dx, h) in [(-6.0, 6.0), (0.0, 11.0), (6.0, 8.0)] {
                                    p.rect_filled(
                                        Rect::from_min_max(
                                            Pos2::new(center.x + dx - 1.3, eq_base_y - h),
                                            Pos2::new(center.x + dx + 1.3, eq_base_y),
                                        ),
                                        CornerRadius::same(1),
                                        ui_icons::ACCENT,
                                    );
                                }
                                shadow_text_centered(
                                    p,
                                    Pos2::new(center.x, center.y + 4.0),
                                    "播放中",
                                    bold_font(12.0),
                                    Color32::WHITE,
                                );
                            } else if hovered {
                                p.rect_filled(
                                    card_rect,
                                    card_rad,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                                );
                            }

                            // Top-left "置顶" pill badge
                            if post_is_top {
                                let pin_rect = Rect::from_min_size(
                                    Pos2::new(card_rect.left() + 5.0, card_rect.top() + 5.0),
                                    Vec2::new(29.0, 16.0),
                                );
                                p.rect_filled(
                                    pin_rect,
                                    CornerRadius::same(4),
                                    Color32::from_rgb(0xfa, 0xce, 0x15),
                                );
                                p.text(
                                    pin_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "置顶",
                                    bold_font(10.0),
                                    Color32::from_rgb(0x16, 0x16, 0x16),
                                );
                            }

                            // Compact 2-line title overlay above the heart/like row
                            if let (Some(galley), Some(t_top)) = (title_galley, title_top) {
                                let text_clip = Rect::from_min_max(
                                    card_rect.min,
                                    Pos2::new(card_rect.right(), title_bottom + 1.0),
                                )
                                .intersect(p.clip_rect());
                                let tp = p.with_clip_rect(text_clip);
                                let title_pos = Pos2::new(title_x, t_top);
                                tp.galley_with_override_text_color(
                                    title_pos + Vec2::new(0.0, 1.0),
                                    Arc::clone(&galley),
                                    Color32::from_black_alpha(165),
                                );
                                tp.galley(
                                    title_pos,
                                    galley,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 238),
                                );
                            }

                            // Bottom-left heart + like count
                            let bottom_y = card_rect.bottom() - 10.5;
                            ui_icons::paint_icon(
                                p,
                                &ic_heart,
                                Pos2::new(card_rect.left() + 10.0, bottom_y),
                                10.5,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 232),
                                true,
                            );
                            let like_txt = short_count(post_likes);
                            p.text(
                                Pos2::new(card_rect.left() + 17.5, bottom_y + 1.0),
                                Align2::LEFT_CENTER,
                                &like_txt,
                                FontId::proportional(10.8),
                                Color32::from_black_alpha(150),
                            );
                            p.text(
                                Pos2::new(card_rect.left() + 17.5, bottom_y),
                                Align2::LEFT_CENTER,
                                like_txt,
                                FontId::proportional(10.8),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 240),
                            );

                            // Bottom-right "图文" / "实况" badge
                            if let Some(badge) = post_album_badge {
                                if card_w >= 76.0 {
                                    let bg_g = p.layout_no_wrap(
                                        badge,
                                        FontId::proportional(9.5),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                                    );
                                    let bw = bg_g.size().x + 8.0;
                                    let bh = 15.0;
                                    let badge_rect = Rect::from_min_size(
                                        Pos2::new(
                                            card_rect.right() - bw - 4.0,
                                            card_rect.bottom() - bh - 3.5,
                                        ),
                                        Vec2::new(bw, bh),
                                    );
                                    p.rect_filled(
                                        badge_rect,
                                        CornerRadius::same(4),
                                        Color32::from_black_alpha(155),
                                    );
                                    p.galley(
                                        Pos2::new(
                                            badge_rect.left() + 4.0,
                                            badge_rect.center().y - bg_g.size().y * 0.5,
                                        ),
                                        bg_g,
                                        Color32::WHITE,
                                    );
                                }
                            }

                            // Card outline
                            let border = if is_playing {
                                Stroke::new(1.8, ui_icons::ACCENT)
                            } else if hovered {
                                Stroke::new(1.2, Color32::from_rgba_unmultiplied(255, 255, 255, 130))
                            } else {
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 16))
                            };
                            p.rect_stroke(card_rect, card_rad, border, egui::StrokeKind::Inside);

                            if resp.on_hover_text(post_tip).clicked() {
                                clicked_post = Some(idx);
                            }
                        }
                    });
                    ui.add_space(gap);
                }

                // Auto-fetch next page smoothly when scrolled near the bottom
                if has_more
                    && !loading
                    && err_opt.is_none()
                    && ui.cursor().top() <= ui.clip_rect().bottom() + 260.0
                {
                    want_more = true;
                }

                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    if loading {
                        ui.label(
                            egui::RichText::new("正在加载更多作品…")
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                        );
                    } else if let Some(err) = err_opt {
                        ui.label(
                            egui::RichText::new(err)
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 150, 155, 215)),
                        );
                        ui.add_space(6.0);
                        if pill_button(ui, "重试") {
                            want_more = true;
                        }
                    } else if has_more {
                        if pill_button(ui, "加载更多作品") {
                            want_more = true;
                        }
                    } else {
                        let works_total = profile.as_ref().map(|p| p.works).unwrap_or(0);
                        if !logged_in && works_total > total as u64 {
                            ui.label(
                                egui::RichText::new(format!(
                                    "游客仅展示近期 {total} 个作品（共 {} 个）",
                                    short_count(works_total)
                                ))
                                .font(FontId::proportional(11.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 110)),
                            );
                            ui.add_space(6.0);
                            if pill_button(ui, "登录后看全部") {
                                want_login = true;
                            }
                        } else {
                            ui.label(
                                egui::RichText::new("— 已显示全部作品 —")
                                    .font(FontId::proportional(11.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 85)),
                            );
                        }
                    }
                    ui.add_space(14.0);
                });
            });

        if scrolled_to_current
            || (want_scroll_to_current
                && !loading
                && self.author_drawer.locate_target_id.is_none()
                && (current_id.is_empty()
                    || self.author_drawer.position_of_id(&current_id).is_none()))
        {
            self.author_drawer.scroll_to_current = false;
        }

        if let Some(idx) = clicked_post {
            self.play_author_drawer_index(idx, 0.0);
        } else if want_open_full_page {
            self.open_author_page(sec_uid, name, avatar_url);
        } else if want_locate_fetch {
            self.locate_current_author_work();
        } else if want_login {
            self.login_modal.pending_after_login = None;
            self.open_login_modal();
        } else if want_retry_profile && !sec_uid.is_empty() {
            self.author_drawer.profile_loading = true;
            self.author_drawer.profile_error = None;
            let _ = self.fetcher.send(FetchReq::AuthorProfile { sec_uid });
        } else if want_more {
            self.request_more_author_drawer_posts();
        }
    }

    fn draw_mix_drawer_body(&mut self, ui: &mut egui::Ui, body_rect: Rect) {
        let cur_item = self.current().cloned();
        let current_id = cur_item.as_ref().map(|it| it.id.clone()).unwrap_or_default();
        let current_ep = cur_item
            .as_ref()
            .and_then(|it| it.mix.as_ref())
            .map(|m| m.episode)
            .filter(|&e| e > 0);
        let current_in_list = self.mix_state.position_of_id(&current_id).is_some();
        let current_belongs_to_mix = !current_id.is_empty()
            && (current_in_list
                || cur_item
                    .as_ref()
                    .and_then(|it| it.mix.as_ref())
                    .is_some_and(|m| m.id == self.mix_state.mix_id));

        let mix_name = self.mix_state.name.clone();
        let mix_updated = self.mix_state.updated;
        let total = self.mix_state.items.len();
        let start_cursor = self.mix_state.start_cursor;
        let loading = self.mix_state.loading;
        let loading_earlier = self.mix_state.loading_earlier;
        let has_more = self.mix_state.has_more;
        let err_opt = self.mix_state.error.clone();

        let mut clicked_ep: Option<usize> = None;
        let mut want_more = false;
        let mut want_earlier = false;
        let mut want_from_start = false;
        let mut want_locate_fetch = false;
        let mut want_scroll_to_current = self.mix_state.scroll_to_current;
        let mut scrolled_to_current = false;

        // Pinned mix title bar + one-click locate button (always visible while scrolling)
        let sub_header_h = 52.0;
        let sub_header_rect = Rect::from_min_max(
            body_rect.min,
            Pos2::new(
                body_rect.right(),
                (body_rect.top() + sub_header_h).min(body_rect.bottom()),
            ),
        );
        let scroll_rect = Rect::from_min_max(
            Pos2::new(body_rect.left(), sub_header_rect.bottom() + 1.0),
            body_rect.max,
        );

        {
            let clipped = ui.painter().with_clip_rect(sub_header_rect);
            let show_locate = current_belongs_to_mix && sub_header_rect.width() >= 180.0;
            let locate_w = 64.0;
            let locate_h = 26.0;
            let right_reserve = if show_locate { locate_w + 18.0 } else { 12.0 };
            let text_left = sub_header_rect.left() + 12.0;
            let text_w = (sub_header_rect.width() - 12.0 - right_reserve).max(40.0);

            let heading = if mix_name.is_empty() {
                "合集选集".to_owned()
            } else {
                format!("合集 · {mix_name}")
            };
            let mut h_job = egui::text::LayoutJob::single_section(
                heading.clone(),
                egui::TextFormat::simple(bold_font(14.0), Color32::WHITE),
            );
            h_job.wrap = egui::text::TextWrapping {
                max_width: text_w,
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let h_galley = clipped.layout_job(h_job);
            clipped.galley(
                Pos2::new(text_left, sub_header_rect.top() + 8.0),
                h_galley,
                Color32::WHITE,
            );

            let sub = if total > 0 && start_cursor > 0 {
                let first_ep = self.mix_state.episode_number_at(0);
                let last_ep = self.mix_state.episode_number_at(total - 1);
                if mix_updated > 0 {
                    format!("更新至第 {mix_updated} 集 · 第 {first_ep}–{last_ep} 集")
                } else {
                    format!("第 {first_ep}–{last_ep} 集 · 已加载 {total} 集")
                }
            } else if mix_updated > 0 {
                format!("更新至第 {mix_updated} 集 · 已加载 {total} 集")
            } else if total > 0 {
                format!("已加载 {total} 集")
            } else {
                "点击任意分集连续播放".to_owned()
            };
            let mut s_job = egui::text::LayoutJob::single_section(
                sub,
                egui::TextFormat::simple(
                    FontId::proportional(11.5),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 125),
                ),
            );
            s_job.wrap = egui::text::TextWrapping {
                max_width: text_w,
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            };
            let s_galley = clipped.layout_job(s_job);
            clipped.galley(
                Pos2::new(text_left, sub_header_rect.top() + 29.0),
                s_galley,
                Color32::WHITE,
            );

            if !mix_name.is_empty() {
                let title_hit = Rect::from_min_size(
                    Pos2::new(text_left, sub_header_rect.top() + 4.0),
                    Vec2::new(text_w, sub_header_rect.height() - 8.0),
                );
                ui.interact(
                    title_hit,
                    ui.make_persistent_id("mix_header_title"),
                    Sense::hover(),
                )
                .on_hover_text(heading);
            }

            if show_locate {
                let locate_rect = Rect::from_min_size(
                    Pos2::new(
                        sub_header_rect.right() - locate_w - 10.0,
                        sub_header_rect.center().y - locate_h * 0.5,
                    ),
                    Vec2::new(locate_w, locate_h),
                );
                let tip = match current_ep {
                    Some(ep) => format!("定位到当前播放（第 {ep} 集）"),
                    None => "定位到当前播放分集".to_owned(),
                };
                let loc_resp = ui
                    .interact(
                        locate_rect,
                        ui.make_persistent_id("mix_locate_current"),
                        Sense::click(),
                    )
                    .on_hover_text(tip);
                if loc_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let bg = if loc_resp.hovered() {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 56)
                } else {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 28)
                };
                let border = if loc_resp.hovered() {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 185)
                } else {
                    Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 105)
                };
                clipped.rect_filled(locate_rect, CornerRadius::same(13), bg);
                clipped.rect_stroke(
                    locate_rect,
                    CornerRadius::same(13),
                    Stroke::new(1.0, border),
                    egui::StrokeKind::Inside,
                );
                let icon_center = Pos2::new(locate_rect.left() + 15.0, locate_rect.center().y);
                ui_icons::draw_locate(&clipped, icon_center, 12.0, ui_icons::ACCENT);
                clipped.text(
                    Pos2::new(locate_rect.left() + 26.0, locate_rect.center().y),
                    Align2::LEFT_CENTER,
                    "定位",
                    FontId::proportional(11.5),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 236),
                );
                if loc_resp.clicked() {
                    if current_in_list {
                        want_scroll_to_current = true;
                        self.mix_state.scroll_to_current = true;
                    } else {
                        want_locate_fetch = true;
                    }
                }
            }

            clipped.line_segment(
                [
                    Pos2::new(sub_header_rect.left() + 8.0, sub_header_rect.bottom() - 0.5),
                    Pos2::new(sub_header_rect.right() - 8.0, sub_header_rect.bottom() - 0.5),
                ],
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 14)),
            );
        }

        if scroll_rect.height() < 24.0 {
            if want_locate_fetch {
                self.locate_current_mix();
            }
            return;
        }

        let mut body_ui = ui.new_child(egui::UiBuilder::new().max_rect(scroll_rect));
        egui::ScrollArea::vertical()
            .id_salt("mix_episodes_scroll")
            .auto_shrink([false, false])
            .show(&mut body_ui, |ui| {
                ui.add_space(6.0);

                if total == 0 {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        if loading || loading_earlier {
                            ui.label(
                                egui::RichText::new("正在加载合集分集…")
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 130)),
                            );
                        } else if let Some(err) = err_opt {
                            ui.label(
                                egui::RichText::new(err)
                                    .font(FontId::proportional(12.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 150, 155, 220)),
                            );
                            ui.add_space(10.0);
                            if pill_button(ui, "重试") {
                                want_more = true;
                            }
                        } else {
                            ui.label(
                                egui::RichText::new("合集内暂无可播放视频")
                                    .font(FontId::proportional(13.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                            );
                        }
                    });
                    return;
                }

                // Earlier episodes bar when opened near a late episode (start_cursor > 0)
                if start_cursor > 0 {
                    ui.vertical_centered(|ui| {
                        if loading_earlier {
                            ui.label(
                                egui::RichText::new("正在加载更早分集…")
                                    .font(FontId::proportional(12.0))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 125)),
                            );
                        } else {
                            ui.horizontal(|ui| {
                                let show_from_start = start_cursor > MIX_PAGE_SIZE;
                                let est_w = if show_from_start { 196.0 } else { 112.0 };
                                let lead = ((ui.available_width() - est_w) * 0.5).max(8.0);
                                ui.add_space(lead);
                                if pill_button(ui, "加载更早分集") {
                                    want_earlier = true;
                                }
                                if show_from_start {
                                    ui.add_space(6.0);
                                    if pill_button(ui, "从第 1 集") {
                                        want_from_start = true;
                                    }
                                }
                            });
                        }
                    });
                    ui.add_space(6.0);
                }

                let row_w = (ui.available_width() - 16.0).max(160.0);
                let row_h = 66.0;
                let row_gap = 3.0;
                let cull_clip = ui.clip_rect().expand(220.0);
                for idx in 0..total {
                    let is_playing =
                        !current_id.is_empty() && self.mix_state.items[idx].id == current_id;
                    let row_top = ui.cursor().top();
                    if row_top + row_h < cull_clip.top() || row_top > cull_clip.bottom() {
                        let (_, rect) = ui.allocate_space(Vec2::new(row_w + 8.0, row_h));
                        if is_playing && want_scroll_to_current {
                            ui.scroll_to_rect(rect, Some(egui::Align::Center));
                            scrolled_to_current = true;
                        }
                        ui.add_space(row_gap);
                        continue;
                    }
                    let ep = &self.mix_state.items[idx];
                    let ep_id = ep.id.clone();
                    let ep_cover = ep.cover.clone();
                    let ep_desc = ep.desc.clone();
                    let ep_likes = ep.likes;
                    let ep_num = self.mix_state.episode_number_at(idx);

                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        let (row_rect, resp) =
                            ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::click());
                        let hovered = resp.hovered();
                        if hovered {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if is_playing && want_scroll_to_current {
                            ui.scroll_to_rect(row_rect, Some(egui::Align::Center));
                            scrolled_to_current = true;
                        }

                        let p = ui.painter();
                        let bg = if is_playing {
                            Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 34)
                        } else if hovered {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 18)
                        } else {
                            Color32::TRANSPARENT
                        };
                        if bg != Color32::TRANSPARENT {
                            p.rect_filled(row_rect, CornerRadius::same(9), bg);
                        }
                        if is_playing {
                            p.rect_stroke(
                                row_rect,
                                CornerRadius::same(9),
                                Stroke::new(1.0, Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 110)),
                                egui::StrokeKind::Inside,
                            );
                        }

                        let thumb_rect = Rect::from_min_size(
                            Pos2::new(row_rect.left() + 6.0, row_rect.top() + 7.0),
                            Vec2::new(78.0, 52.0),
                        );
                        let thumb_near = ui.clip_rect().expand(220.0).intersects(thumb_rect);
                        if let Some(tex) = thumb_near.then(|| self.images.get(&ep_cover, 240)).flatten() {
                            image_cache::paint_cover_image(
                                p,
                                thumb_rect,
                                CornerRadius::same(6),
                                tex,
                                Color32::WHITE,
                            );
                        } else {
                            p.rect_filled(
                                thumb_rect,
                                CornerRadius::same(6),
                                author_color(&ep_id).linear_multiply(0.32),
                            );
                        }

                        // Episode badge bottom-left of thumb
                        let badge_label = format!("第{ep_num}集");
                        let badge_g = p.layout_no_wrap(
                            badge_label,
                            FontId::proportional(9.5),
                            Color32::WHITE,
                        );
                        let badge_w = (badge_g.size().x + 8.0)
                            .min(thumb_rect.width() - 8.0)
                            .max(32.0);
                        let badge_rect = Rect::from_min_size(
                            Pos2::new(thumb_rect.left() + 4.0, thumb_rect.bottom() - 17.0),
                            Vec2::new(badge_w, 14.0),
                        );
                        p.rect_filled(badge_rect, CornerRadius::same(4), Color32::from_black_alpha(165));
                        p.galley(
                            Pos2::new(
                                badge_rect.center().x - badge_g.size().x * 0.5,
                                badge_rect.center().y - badge_g.size().y * 0.5,
                            ),
                            badge_g,
                            Color32::WHITE,
                        );

                        let text_left = thumb_rect.right() + 9.0;
                        let text_w = (row_rect.right() - text_left - 8.0).max(60.0);
                        let title_txt = if ep_desc.trim().is_empty() {
                            format!("第 {ep_num} 集")
                        } else {
                            ep_desc.replace(['\r', '\n'], " ")
                        };
                        let mut job = egui::text::LayoutJob::single_section(
                            title_txt,
                            egui::TextFormat::simple(
                                FontId::proportional(12.0),
                                if is_playing {
                                    Color32::WHITE
                                } else {
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 224)
                                },
                            ),
                        );
                        job.wrap = egui::text::TextWrapping {
                            max_width: text_w,
                            max_rows: 2,
                            break_anywhere: true,
                            overflow_character: Some('…'),
                        };
                        let g = p.layout_job(job);
                        p.galley(Pos2::new(text_left, row_rect.top() + 8.0), g, Color32::WHITE);

                        let meta = if is_playing {
                            format!("播放中  ·  赞 {}", short_count(ep_likes))
                        } else {
                            format!("第 {ep_num} 集  ·  赞 {}", short_count(ep_likes))
                        };
                        p.text(
                            Pos2::new(text_left, row_rect.bottom() - 10.0),
                            Align2::LEFT_BOTTOM,
                            meta,
                            FontId::proportional(10.5),
                            if is_playing {
                                ui_icons::ACCENT
                            } else {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 118)
                            },
                        );

                        if resp.clicked() {
                            clicked_ep = Some(idx);
                        }
                    });
                    ui.add_space(3.0);
                }

                // Footer
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    if loading {
                        ui.label(
                            egui::RichText::new("正在加载更多分集…")
                                .font(FontId::proportional(12.0))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 125)),
                        );
                    } else if let Some(err) = err_opt {
                        ui.label(
                            egui::RichText::new(err)
                                .font(FontId::proportional(11.5))
                                .color(Color32::from_rgba_unmultiplied(255, 150, 155, 210)),
                        );
                        ui.add_space(6.0);
                        if pill_button(ui, "重试") {
                            want_more = true;
                        }
                    } else if has_more {
                        if pill_button(ui, "加载更多分集") {
                            want_more = true;
                        }
                    } else {
                        ui.label(
                            egui::RichText::new("— 已显示全部分集 —")
                                .font(FontId::proportional(11.5))
                                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 95)),
                        );
                    }
                });
                ui.add_space(16.0);
            });

        if scrolled_to_current {
            self.mix_state.scroll_to_current = false;
            ui.ctx().request_repaint();
        }

        if let Some(idx) = clicked_ep {
            self.play_mix_index(idx, 0.0);
        } else if want_locate_fetch {
            self.locate_current_mix();
        } else if want_earlier {
            self.request_earlier_mix();
        } else if want_from_start {
            self.load_mix_from_beginning();
        } else if want_more {
            self.request_more_mix();
        }
    }

    fn draw_controls(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        stage: Rect,
        status: mpv_player::Status,
    ) -> (Option<Rect>, Option<Rect>, Option<Rect>, Option<Rect>) {
        let prog_rect = Rect::from_min_max(
            Pos2::new(stage.left() + 14.0, stage.bottom() - 62.0),
            Pos2::new(stage.right() - 14.0, stage.bottom() - 44.0),
        );
        let prog_resp = ui.interact(
            prog_rect,
            ui.make_persistent_id("progress_bar"),
            Sense::click_and_drag(),
        );
        let frac_from_x = |x: f32| -> f32 {
            if prog_rect.width() <= 0.0 {
                0.0
            } else {
                ((x - prog_rect.left()) / prog_rect.width()).clamp(0.0, 1.0)
            }
        };

        let album_meta = self.current().and_then(|it| {
            let a = it.album.as_ref()?;
            let cur_ph = a
                .photos
                .get(self.album_play.index.min(a.photos.len().saturating_sub(1)));
            let is_live = cur_ph.is_some_and(douyin::AlbumPhoto::is_live);
            let dwell = cur_ph.map(album_photo_dwell).unwrap_or(ALBUM_SLIDE_INTERVAL);
            Some((a.photos.len(), a.music_title.clone(), is_live, dwell))
        });

        if let Some((total_photos, _, _, cur_dwell)) = &album_meta {
            let total = (*total_photos).max(1);
            let cur = self.album_play.index.min(total - 1);
            let hovered = prog_resp.hovered();
            if hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if prog_resp.clicked() {
                if let Some(p) = prog_resp.interact_pointer_pos() {
                    let frac = frac_from_x(p.x);
                    let picked = ((frac * total as f32).floor() as usize).min(total - 1);
                    self.select_album_photo(picked);
                }
            }

            let seg_gap = if total > 12 { 3.0_f32 } else { 5.0_f32 };
            let seg_h: f32 = if hovered { 5.0 } else { 3.0 };
            let seg_rad = CornerRadius::same((seg_h * 0.5).ceil() as u8);
            let seg_w = ((prog_rect.width() - seg_gap * (total.saturating_sub(1) as f32))
                / total as f32)
                .max(4.0);
            let cur_frac = if self.album_play.paused || (total == 1 && !self.auto_next) {
                1.0
            } else {
                (self.album_play.last_advance.elapsed().as_secs_f32()
                    / cur_dwell.as_secs_f32().max(0.1))
                .clamp(0.0, 1.0)
            };

            for i in 0..total {
                let sx = prog_rect.left() + (seg_w + seg_gap) * i as f32;
                let sr = Rect::from_min_size(
                    Pos2::new(sx, prog_rect.center().y - seg_h * 0.5),
                    Vec2::new(seg_w, seg_h),
                );
                painter.rect_filled(
                    sr,
                    seg_rad,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 72),
                );
                if i < cur {
                    painter.rect_filled(sr, seg_rad, Color32::WHITE);
                } else if i == cur && cur_frac > 0.01 {
                    let fill = Rect::from_min_size(sr.min, Vec2::new(sr.width() * cur_frac, seg_h));
                    painter.rect_filled(fill, seg_rad, Color32::WHITE);
                }
            }
        } else {
            let hovered = prog_resp.hovered();
            if hovered || self.dragging_progress {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            if status.dur > 0.0 {
                if prog_resp.drag_started() {
                    self.dragging_progress = true;
                    if let Some(p) = prog_resp.interact_pointer_pos() {
                        self.drag_ratio = frac_from_x(p.x);
                    }
                } else if prog_resp.dragged() && self.dragging_progress {
                    if let Some(p) = prog_resp.interact_pointer_pos() {
                        self.drag_ratio = frac_from_x(p.x);
                    }
                } else if prog_resp.drag_stopped() && self.dragging_progress {
                    self.dragging_progress = false;
                    self.player.seek_absolute(status.dur * self.drag_ratio as f64);
                } else if prog_resp.clicked() {
                    if let Some(p) = prog_resp.interact_pointer_pos() {
                        let r = frac_from_x(p.x);
                        self.player.seek_absolute(status.dur * r as f64);
                    }
                }
            }

            let live_ratio = if status.dur > 0.0 {
                (status.pos / status.dur).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let shown_ratio = if self.dragging_progress {
                self.drag_ratio
            } else {
                live_ratio
            };

            let hot = hovered || self.dragging_progress;
            let track_h = if hot { 5.0 } else { 3.0 };
            let track_rect = Rect::from_min_max(
                Pos2::new(prog_rect.left(), prog_rect.center().y - track_h * 0.5),
                Pos2::new(prog_rect.right(), prog_rect.center().y + track_h * 0.5),
            );
            let track_rad = CornerRadius::same((track_h * 0.5).ceil() as u8);

            painter.rect_filled(
                track_rect.expand(1.0),
                CornerRadius::same(track_rad.nw + 1),
                Color32::from_black_alpha(70),
            );
            painter.rect_filled(
                track_rect,
                track_rad,
                Color32::from_rgba_unmultiplied(255, 255, 255, 76),
            );

            let hover_ratio = prog_resp.hover_pos().map(|p| frac_from_x(p.x));
            if let Some(hr) = hover_ratio {
                if !self.dragging_progress && hr > shown_ratio {
                    let pre = Rect::from_min_max(
                        track_rect.min,
                        Pos2::new(track_rect.left() + track_rect.width() * hr, track_rect.bottom()),
                    );
                    painter.rect_filled(
                        pre,
                        track_rad,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 128),
                    );
                }
            }

            let filled_w = track_rect.width() * shown_ratio;
            if filled_w > 0.5 {
                let filled = Rect::from_min_max(
                    track_rect.min,
                    Pos2::new(track_rect.left() + filled_w, track_rect.bottom()),
                );
                painter.rect_filled(filled, track_rad, Color32::WHITE);
            }

            if hot {
                let knob_x = track_rect.left() + filled_w;
                painter.circle_filled(Pos2::new(knob_x, track_rect.center().y), 6.5, Color32::WHITE);

                if status.dur > 0.0 {
                    let tip_r = if self.dragging_progress {
                        self.drag_ratio
                    } else {
                        hover_ratio.unwrap_or(shown_ratio)
                    };
                    let tip_secs = status.dur * tip_r as f64;
                    let min_tip_x = track_rect.left() + 28.0;
                    let max_tip_x = (track_rect.right() - 28.0).max(min_tip_x);
                    let tip_x = (track_rect.left() + track_rect.width() * tip_r)
                        .clamp(min_tip_x, max_tip_x);
                    let tip_rect = Rect::from_center_size(
                        Pos2::new(tip_x, prog_rect.top() - 12.0),
                        Vec2::new(54.0, 22.0),
                    );
                    painter.rect_filled(
                        tip_rect,
                        CornerRadius::same(6),
                        Color32::from_black_alpha(190),
                    );
                    painter.text(
                        tip_rect.center(),
                        Align2::CENTER_CENTER,
                        format_clock(tip_secs),
                        FontId::proportional(11.5),
                        Color32::WHITE,
                    );
                }
            }
        }

        let row_rect = Rect::from_min_max(
            Pos2::new(stage.left() + 10.0, stage.bottom() - 44.0),
            Pos2::new(stage.right() - 10.0, stage.bottom()),
        );

        let mut speed_anchor = None;
        let mut quality_anchor = None;
        let mut vol_anchor = None;
        let mut danmaku_anchor = None;

        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(row_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        row_ui.spacing_mut().item_spacing.x = 6.0;

        let (play_r, play_resp) = row_ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
        if play_resp.hovered() {
            row_ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            row_ui.painter().rect_filled(
                play_r,
                CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(255, 255, 255, 24),
            );
        }
        let ctrl_paused = if album_meta.is_some() {
            self.album_play.paused
        } else {
            status.paused
        };
        if ctrl_paused {
            ui_icons::draw_play(
                row_ui.painter(),
                play_r.center() + Vec2::new(1.0, 0.0),
                15.0,
                Color32::WHITE,
            );
        } else {
            ui_icons::draw_pause(row_ui.painter(), play_r.center(), 15.0, Color32::WHITE);
        }
        if play_resp.clicked() {
            self.toggle_playback();
        }

        let status_label = if let Some((total, ref music_title, is_live, _)) = album_meta {
            let cur = self.album_play.index.min(total.saturating_sub(1)) + 1;
            let tag = if is_live { "实况" } else { "图集" };
            if music_title.is_empty() {
                format!("{tag} {cur} / {total}")
            } else {
                let short_music: String = if music_title.chars().count() > 12 {
                    format!("{}…", music_title.chars().take(12).collect::<String>())
                } else {
                    music_title.clone()
                };
                format!("{tag} {cur} / {total}  ·  ♪ {short_music}")
            }
        } else {
            let shown_secs = if self.dragging_progress && status.dur > 0.0 {
                status.dur * self.drag_ratio as f64
            } else {
                status.pos
            };
            format!("{} / {}", format_clock(shown_secs), format_clock(status.dur))
        };
        row_ui.label(
            egui::RichText::new(status_label)
                .font(FontId::proportional(12.5))
                .color(Color32::from_rgba_unmultiplied(255, 255, 255, 224)),
        );

        row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;

            // OS Fullscreen
            let (full_r, full_resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
            if full_resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                ui.painter().rect_filled(
                    full_r,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                );
            }
            ui_icons::draw_fullscreen(
                ui.painter(),
                full_r.center(),
                16.0,
                self.fullscreen,
                Color32::WHITE,
            );
            if full_resp
                .on_hover_text(if self.fullscreen { "退出全屏 (F)" } else { "全屏 (F)" })
                .clicked()
            {
                let ctx = ui.ctx().clone();
                self.toggle_fullscreen(&ctx);
            }

            // Page Fullscreen
            let (pf_r, pf_resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
            if pf_resp.hovered() || self.page_fullscreen {
                if pf_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                ui.painter().rect_filled(
                    pf_r,
                    CornerRadius::same(8),
                    if self.page_fullscreen {
                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 42)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24)
                    },
                );
            }
            ui_icons::draw_page_fullscreen(
                ui.painter(),
                pf_r.center(),
                16.5,
                self.page_fullscreen,
                if self.page_fullscreen {
                    ui_icons::ACCENT
                } else {
                    Color32::WHITE
                },
            );
            if pf_resp
                .on_hover_text(if self.page_fullscreen {
                    "退出页面全屏 (Esc / Y)"
                } else {
                    "页面全屏（仅显示视频，Y）"
                })
                .clicked()
            {
                self.toggle_page_fullscreen();
            }

            // Volume
            let (vol_r, vol_resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
            vol_anchor = Some(vol_r);
            if vol_resp.hovered() || self.volume_open {
                if vol_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                ui.painter().rect_filled(
                    vol_r,
                    CornerRadius::same(8),
                    if self.volume_open {
                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 42)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24)
                    },
                );
            }
            ui_icons::draw_volume(
                ui.painter(),
                vol_r.center(),
                17.0,
                self.muted || self.volume <= 0.1,
                if self.volume_open {
                    ui_icons::ACCENT
                } else {
                    Color32::WHITE
                },
            );
            let vol_resp = vol_resp.on_hover_text("音量（右键静音）");
            if vol_resp.clicked() {
                let next = !self.volume_open;
                self.close_control_popovers();
                self.volume_open = next;
            }
            if vol_resp.secondary_clicked() {
                self.toggle_muted(false);
            }

            // Quality selector (Douyin) or local format/resolution pill (LocalPlayer)
            if self.mode == ViewMode::LocalPlayer {
                let diag = self.player.diagnostics();
                let res_label = match diag.sample.height {
                    Some(h) if h >= 2000 => "4K".to_owned(),
                    Some(h) if h >= 1300 => "2K".to_owned(),
                    Some(h) if h >= 1000 => "1080P".to_owned(),
                    Some(h) if h >= 680 => "720P".to_owned(),
                    Some(h) if h > 0 => format!("{h}P"),
                    _ => self
                        .current_local()
                        .map(|it| it.ext_upper.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "本地".to_owned()),
                };
                let q_w = if res_label.len() >= 5 { 56.0 } else { 46.0 };
                let (q_r, q_resp) = ui.allocate_exact_size(Vec2::new(q_w, 28.0), Sense::click());
                if q_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    ui.painter().rect_filled(
                        q_r,
                        CornerRadius::same(8),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                    );
                }
                ui.painter().text(
                    q_r.center(),
                    Align2::CENTER_CENTER,
                    &res_label,
                    FontId::proportional(12.5),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 215),
                );
                let q_resp = if q_resp.hovered() {
                    q_resp.on_hover_text(format!(
                        "本地播放 · {}\n点击或按 F8 打开播放诊断",
                        self.player.decode_label()
                    ))
                } else {
                    q_resp
                };
                if q_resp.clicked() || q_resp.secondary_clicked() {
                    self.close_control_popovers();
                    self.diagnostics_open = !self.diagnostics_open;
                }
            } else {
                let q_label = self
                    .current()
                    .map(|it| it.resolve_url(&self.quality_pref).1.to_owned())
                    .unwrap_or_else(|| self.quality_pref.clone());
                let q_active = self.quality_pref != "智能";
                let q_w = if q_label.len() >= 5 { 56.0 } else { 46.0 };
                let (q_r, q_resp) = ui.allocate_exact_size(Vec2::new(q_w, 28.0), Sense::click());
                quality_anchor = Some(q_r);
                if q_resp.hovered() || self.quality_open {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    ui.painter().rect_filled(
                        q_r,
                        CornerRadius::same(8),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                    );
                }
                ui.painter().text(
                    q_r.center(),
                    Align2::CENTER_CENTER,
                    &q_label,
                    FontId::proportional(12.5),
                    if q_active {
                        ui_icons::ACCENT
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 215)
                    },
                );
                let q_resp = if q_resp.hovered() {
                    q_resp.on_hover_text(format!(
                        "切换清晰度 · {}\n右键或 F8 打开播放诊断",
                        self.player.decode_label()
                    ))
                } else {
                    q_resp
                };
                if q_resp.secondary_clicked() {
                    self.close_control_popovers();
                    self.diagnostics_open = true;
                }
                if q_resp.clicked() {
                    let next = !self.quality_open;
                    self.close_control_popovers();
                    self.quality_open = next;
                }
            }

            // Speed
            let sp_label = if (self.speed - 1.0).abs() < 0.01 {
                "倍速".to_owned()
            } else {
                format!("{}x", format_speed(self.speed))
            };
            let sp_active = (self.speed - 1.0).abs() >= 0.01;
            let (sp_r, sp_resp) = ui.allocate_exact_size(Vec2::new(48.0, 28.0), Sense::click());
            speed_anchor = Some(sp_r);
            if sp_resp.hovered() || self.speed_open {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                ui.painter().rect_filled(
                    sp_r,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                );
            }
            ui.painter().text(
                sp_r.center(),
                Align2::CENTER_CENTER,
                sp_label,
                FontId::proportional(12.5),
                if sp_active {
                    ui_icons::ACCENT
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 215)
                },
            );
            if sp_resp.clicked() {
                let next = !self.speed_open;
                self.close_control_popovers();
                self.speed_open = next;
            }

            // Danmaku settings trigger (sliders icon) + toggle chip (Douyin modes only)
            if self.mode != ViewMode::LocalPlayer {
                let (dm_cfg_r, dm_cfg_resp) = ui.allocate_exact_size(Vec2::new(28.0, 28.0), Sense::click());
                danmaku_anchor = Some(dm_cfg_r);
                if dm_cfg_resp.hovered() || self.danmaku_open {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    ui.painter().rect_filled(
                        dm_cfg_r,
                        CornerRadius::same(8),
                        if self.danmaku_open {
                            Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 42)
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 24)
                        },
                    );
                }
                ui_icons::draw_sliders(
                    ui.painter(),
                    dm_cfg_r.center(),
                    15.0,
                    if self.danmaku_open {
                        ui_icons::ACCENT
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 215)
                    },
                );
                if dm_cfg_resp.on_hover_text("弹幕设置").clicked() {
                    let next = !self.danmaku_open;
                    self.close_control_popovers();
                    self.danmaku_open = next;
                }

                if stage.width() >= 520.0 {
                    let mut dm_on = self.settings.danmaku.enabled;
                    if ui_icons::toggle_chip(ui, "弹幕", &mut dm_on) {
                        self.toggle_danmaku();
                    }
                }
            }

            if stage.width() >= 640.0 {
                let mut clear = self.clear_mode;
                if ui_icons::toggle_chip(ui, "清屏", &mut clear) {
                    self.clear_mode = clear;
                }
                let mut auto = self.auto_next;
                if ui_icons::toggle_chip(ui, "连播", &mut auto) {
                    self.toggle_auto_next();
                }
            }
        });

        (speed_anchor, quality_anchor, vol_anchor, danmaku_anchor)
    }

    fn draw_quality_popover(&mut self, ctx: &egui::Context, id: egui::Id, anchor: Rect) {
        let mut options: Vec<(String, String)> = Vec::new();
        if let Some(item) = self.current() {
            for q in &item.qualities {
                let size_hint = if q.size >= 1024 * 1024 {
                    format!("{:.1}M", q.size as f64 / (1024.0 * 1024.0))
                } else if q.size >= 1024 {
                    format!("{}K", q.size / 1024)
                } else {
                    String::new()
                };
                options.push((q.name.clone(), size_hint));
            }
        }
        options.push(("智能".to_owned(), "默认".to_owned()));

        let menu_w = 116.0;
        let menu_h = (options.len() as f32) * 30.0 + 12.0;
        let pos = Pos2::new(
            (anchor.center().x - menu_w * 0.5).max(8.0),
            (anchor.top() - menu_h - 10.0).max(8.0),
        );
        let active_label = self
            .current()
            .map(|it| it.resolve_url(&self.quality_pref).1.to_owned())
            .unwrap_or_else(|| self.quality_pref.clone());

        let mut picked: Option<String> = None;
        egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(ui_icons::POPOVER_BG)
                    .stroke(Stroke::new(1.0, ui_icons::POPOVER_BORDER))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(5))
                    .show(ui, |ui| {
                        ui.set_min_width(menu_w - 10.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (name, hint) in &options {
                                let on = (name == "智能" && self.quality_pref == "智能")
                                    || (name != "智能" && active_label == *name && self.quality_pref != "智能");
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(menu_w - 10.0, 28.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(
                                        r,
                                        CornerRadius::same(7),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                                    );
                                }
                                ui.painter().text(
                                    Pos2::new(r.left() + 10.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    name,
                                    FontId::proportional(12.5),
                                    if on { ui_icons::ACCENT } else { Color32::WHITE },
                                );
                                if !hint.is_empty() {
                                    ui.painter().text(
                                        Pos2::new(r.right() - 8.0, r.center().y),
                                        Align2::RIGHT_CENTER,
                                        hint,
                                        FontId::proportional(10.5),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 110),
                                    );
                                }
                                if resp.clicked() {
                                    picked = Some(name.clone());
                                }
                            }
                        });
                    });
            });

        if let Some(pref) = picked {
            self.quality_open = false;
            self.set_quality(&pref);
        }
    }

    fn draw_speed_popover(&mut self, ctx: &egui::Context, id: egui::Id, anchor: Rect) {
        let menu_w = 84.0;
        let menu_h = (SPEEDS.len() as f32) * 30.0 + 12.0;
        let pos = Pos2::new(
            (anchor.center().x - menu_w * 0.5).max(8.0),
            (anchor.top() - menu_h - 10.0).max(8.0),
        );

        egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(ui_icons::POPOVER_BG)
                    .stroke(Stroke::new(1.0, ui_icons::POPOVER_BORDER))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::same(5))
                    .show(ui, |ui| {
                        ui.set_min_width(menu_w - 10.0);
                        ui.vertical_centered_justified(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for &sp in SPEEDS {
                                let on = (self.speed - sp).abs() < 0.01;
                                let label = format!("{}x", format_speed(sp));
                                let (r, resp) = ui.allocate_exact_size(
                                    Vec2::new(menu_w - 10.0, 28.0),
                                    Sense::click(),
                                );
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(
                                        r,
                                        CornerRadius::same(7),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                                    );
                                }
                                ui.painter().text(
                                    r.center(),
                                    Align2::CENTER_CENTER,
                                    label,
                                    FontId::proportional(13.0),
                                    if on { ui_icons::ACCENT } else { Color32::WHITE },
                                );
                                if resp.clicked() {
                                    self.set_speed(sp);
                                    self.speed_open = false;
                                }
                            }
                        });
                    });
            });
    }

    fn draw_volume_popover(&mut self, ctx: &egui::Context, id: egui::Id, anchor: Rect) {
        let menu_w = 232.0;
        let inner_w = menu_w - 24.0;
        // Exact total height: top/bottom margin (16) + volume row (28)
        let menu_h = 44.0;
        let max_x = (ctx.content_rect().right() - menu_w - 8.0).max(8.0);
        // Right-align slightly past the volume button so the card clears the right action rail,
        // and lift cleanly above the bottom progress bar.
        let pos = Pos2::new(
            (anchor.right() + 10.0 - menu_w).clamp(8.0, max_x),
            (anchor.top() - menu_h - 22.0).max(8.0),
        );

        egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                let frame_resp = egui::Frame::new()
                    .fill(ui_icons::POPOVER_BG)
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                    ))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 0.0;

                        // Compact horizontal volume control [mute] [===o---] [43%]
                        let (row1_rect, _) =
                            ui.allocate_exact_size(Vec2::new(inner_w, 28.0), Sense::hover());
                        let cy = row1_rect.center().y;

                        let m_rect = Rect::from_min_size(
                            Pos2::new(row1_rect.left(), cy - 13.0),
                            Vec2::splat(26.0),
                        );
                        let m_resp = ui.interact(
                            m_rect,
                            ui.make_persistent_id("vol_popover_mute"),
                            Sense::click(),
                        );
                        if m_resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            ui.painter().rect_filled(
                                m_rect,
                                CornerRadius::same(7),
                                Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                            );
                        }
                        let is_muted = self.muted || self.volume <= 0.1;
                        ui_icons::draw_volume(
                            ui.painter(),
                            m_rect.center(),
                            14.5,
                            is_muted,
                            if is_muted {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 130)
                            } else {
                                Color32::WHITE
                            },
                        );
                        if m_resp.on_hover_text("静音切换 (M)").clicked() {
                            self.toggle_muted(false);
                        }

                        let pct_w = 38.0;
                        let sl_rect = Rect::from_min_max(
                            Pos2::new(m_rect.right() + 6.0, cy - 12.0),
                            Pos2::new((row1_rect.right() - pct_w).max(m_rect.right() + 24.0), cy + 12.0),
                        );
                        let sl_resp = ui.interact(
                            sl_rect,
                            ui.make_persistent_id("vol_popover_slider"),
                            Sense::click_and_drag(),
                        );
                        if sl_resp.hovered() || sl_resp.dragged() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let left = sl_rect.left() + 6.0;
                        let right = (sl_rect.right() - 6.0).max(left + 1.0);
                        if sl_resp.clicked() || sl_resp.dragged() {
                            if let Some(p) = sl_resp.interact_pointer_pos() {
                                let frac = ((p.x - left) / (right - left)).clamp(0.0, 1.0);
                                self.set_volume((frac as f64) * 100.0);
                            }
                        }

                        let frac = if self.muted {
                            0.0
                        } else {
                            (self.volume / 100.0) as f32
                        };
                        let knob_x = left + (right - left) * frac;
                        ui.painter().rect_filled(
                            Rect::from_min_max(Pos2::new(left, cy - 2.0), Pos2::new(right, cy + 2.0)),
                            CornerRadius::same(2),
                            Color32::from_rgba_unmultiplied(255, 255, 255, 46),
                        );
                        if frac > 0.0 {
                            ui.painter().rect_filled(
                                Rect::from_min_max(
                                    Pos2::new(left, cy - 2.0),
                                    Pos2::new(knob_x, cy + 2.0),
                                ),
                                CornerRadius::same(2),
                                ui_icons::ACCENT,
                            );
                        }
                        let knob_r = if sl_resp.hovered() || sl_resp.dragged() {
                            6.5
                        } else {
                            5.5
                        };
                        ui.painter()
                            .circle_filled(Pos2::new(knob_x, cy), knob_r, Color32::WHITE);

                        let shown_vol = if self.muted {
                            0
                        } else {
                            self.volume.round() as i32
                        };
                        ui.painter().text(
                            Pos2::new(row1_rect.right() - 1.0, cy),
                            Align2::RIGHT_CENTER,
                            format!("{shown_vol}%"),
                            FontId::proportional(12.0),
                            if is_muted {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 130)
                            } else {
                                Color32::from_rgba_unmultiplied(255, 255, 255, 225)
                            },
                        );
                    });

                // Support mouse wheel volume adjustment while hovering the popover
                if ui.rect_contains_pointer(frame_resp.response.rect) {
                    let wheel_step = ui.input(|i| {
                        let mut line_y = 0.0f32;
                        let mut px_y = 0.0f32;
                        for ev in &i.events {
                            if let egui::Event::MouseWheel { unit, delta, .. } = ev {
                                match unit {
                                    egui::MouseWheelUnit::Line | egui::MouseWheelUnit::Page => {
                                        line_y += delta.y;
                                    }
                                    egui::MouseWheelUnit::Point => {
                                        px_y += delta.y;
                                    }
                                }
                            }
                        }
                        if line_y != 0.0 {
                            (line_y as f64) * 5.0
                        } else if px_y != 0.0 {
                            (px_y as f64) * 0.15
                        } else {
                            0.0
                        }
                    });
                    if wheel_step.abs() > 0.01 {
                        let base = if self.muted { 0.0 } else { self.volume };
                        self.set_volume((base + wheel_step).clamp(0.0, 100.0));
                    }
                }
            });
    }

    fn draw_danmaku_popover(&mut self, ctx: &egui::Context, id: egui::Id, anchor: Rect) {
        let menu_w = 258.0;
        let menu_h = 316.0;
        let max_x = (ctx.content_rect().right() - menu_w - 8.0).max(8.0);
        let pos = Pos2::new(
            (anchor.center().x - menu_w * 0.5).clamp(8.0, max_x),
            (anchor.top() - menu_h - 10.0).max(8.0),
        );
        let loaded_count = self.danmaku_overlay.loaded_count();
        let mut changed = false;

        egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(ui_icons::POPOVER_BG)
                    .stroke(Stroke::new(1.0, ui_icons::POPOVER_BORDER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_width(menu_w - 24.0);
                        ui.spacing_mut().item_spacing.y = 8.0;

                        // Header row: title + loaded count + reset button
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("弹幕设置")
                                    .font(FontId::proportional(13.5))
                                    .color(Color32::WHITE),
                            );
                            if loaded_count > 0 {
                                ui.label(
                                    egui::RichText::new(format!("· {loaded_count} 条"))
                                        .font(FontId::proportional(11.0))
                                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 120)),
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let (rr, rresp) =
                                    ui.allocate_exact_size(Vec2::new(38.0, 22.0), Sense::click());
                                if rresp.hovered() {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    ui.painter().rect_filled(
                                        rr,
                                        CornerRadius::same(6),
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 20),
                                    );
                                }
                                ui.painter().text(
                                    rr.center(),
                                    Align2::CENTER_CENTER,
                                    "重置",
                                    FontId::proportional(11.5),
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 175),
                                );
                                if rresp.clicked() {
                                    self.settings.danmaku = danmaku::DanmakuSettings::default();
                                    changed = true;
                                }
                            });
                        });

                        // Toggles row: 显示弹幕 & 合并刷屏
                        ui.horizontal(|ui| {
                            if ui_icons::toggle_chip(
                                ui,
                                "显示弹幕",
                                &mut self.settings.danmaku.enabled,
                            ) {
                                changed = true;
                            }
                            ui.add_space(6.0);
                            if ui_icons::toggle_chip(
                                ui,
                                "合并刷屏",
                                &mut self.settings.danmaku.dedup,
                            ) {
                                changed = true;
                            }
                        });

                        // Area selector: 1/4 / 半屏 / 3/4 / 全屏
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.label(
                                egui::RichText::new("显示区域")
                                    .font(FontId::proportional(11.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 165)),
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                const AREAS: [(&str, f32); 4] = [
                                    ("1/4屏", 0.25),
                                    ("半屏", 0.50),
                                    ("3/4屏", 0.75),
                                    ("全屏", 1.0),
                                ];
                                let chip_w = (menu_w - 24.0 - 15.0) / 4.0;
                                for (label, val) in AREAS {
                                    let active = (self.settings.danmaku.area_ratio - val).abs() < 0.05;
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(chip_w, 25.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let bg = if active {
                                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 58)
                                    } else if resp.hovered() {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 24)
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 12)
                                    };
                                    ui.painter().rect_filled(r, CornerRadius::same(7), bg);
                                    if active {
                                        ui.painter().rect_stroke(
                                            r,
                                            CornerRadius::same(7),
                                            Stroke::new(1.0, ui_icons::ACCENT),
                                            egui::StrokeKind::Inside,
                                        );
                                    }
                                    ui.painter().text(
                                        r.center(),
                                        Align2::CENTER_CENTER,
                                        label,
                                        FontId::proportional(11.5),
                                        if active {
                                            Color32::WHITE
                                        } else {
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 185)
                                        },
                                    );
                                    if resp.clicked() {
                                        self.settings.danmaku.area_ratio = val;
                                        changed = true;
                                    }
                                }
                            });
                        });

                        // FPS selector: 30 / 48 / 60 / 原生
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.label(
                                egui::RichText::new("弹幕帧率")
                                    .font(FontId::proportional(11.5))
                                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 165)),
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                const FPS_OPTIONS: [(&str, u32); 4] = [
                                    ("30fps", 30),
                                    ("48fps", 48),
                                    ("60fps", 60),
                                    ("原生", 0),
                                ];
                                let chip_w = (menu_w - 24.0 - 15.0) / 4.0;
                                for (label, val) in FPS_OPTIONS {
                                    let active = self.settings.danmaku.fps == val;
                                    let (r, resp) = ui.allocate_exact_size(
                                        Vec2::new(chip_w, 25.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    let bg = if active {
                                        Color32::from_rgba_unmultiplied(0xfe, 0x2c, 0x55, 58)
                                    } else if resp.hovered() {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 24)
                                    } else {
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 12)
                                    };
                                    ui.painter().rect_filled(r, CornerRadius::same(7), bg);
                                    if active {
                                        ui.painter().rect_stroke(
                                            r,
                                            CornerRadius::same(7),
                                            Stroke::new(1.0, ui_icons::ACCENT),
                                            egui::StrokeKind::Inside,
                                        );
                                    }
                                    ui.painter().text(
                                        r.center(),
                                        Align2::CENTER_CENTER,
                                        label,
                                        FontId::proportional(11.5),
                                        if active {
                                            Color32::WHITE
                                        } else {
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 185)
                                        },
                                    );
                                    if resp.clicked() {
                                        self.settings.danmaku.fps = val;
                                        changed = true;
                                    }
                                }
                            });
                        });

                        // Sliders: opacity, font_size, speed
                        let slider_w = menu_w - 24.0;
                        if draw_compact_slider(
                            ui,
                            "不透明度",
                            &format!("{}%", (self.settings.danmaku.opacity * 100.0).round() as i32),
                            &mut self.settings.danmaku.opacity,
                            0.25..=1.0,
                            slider_w,
                        ) {
                            changed = true;
                        }
                        if draw_compact_slider(
                            ui,
                            "字号大小",
                            &format!("{}px", self.settings.danmaku.font_size.round() as i32),
                            &mut self.settings.danmaku.font_size,
                            14.0..=28.0,
                            slider_w,
                        ) {
                            changed = true;
                        }
                        if draw_compact_slider(
                            ui,
                            "滚动速度",
                            &format!("{:.1}x", self.settings.danmaku.speed),
                            &mut self.settings.danmaku.speed,
                            0.6..=1.8,
                            slider_w,
                        ) {
                            changed = true;
                        }
                    });
            });

        if changed {
            self.settings.danmaku.clamp();
            self.settings_writer.schedule(&self.settings);
        }
    }

    fn draw_image_lightbox(&mut self, ctx: &egui::Context, id: egui::Id) {
        let Some(url) = self.lightbox_url.clone() else {
            return;
        };
        let screen = ctx.content_rect();
        let mut close = false;

        egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (bg_rect, bg_resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(bg_rect, CornerRadius::ZERO, Color32::from_black_alpha(215));

                let pad = 52.0;
                let max_box = Rect::from_min_max(
                    Pos2::new(bg_rect.left() + pad, bg_rect.top() + pad),
                    Pos2::new(bg_rect.right() - pad, bg_rect.bottom() - pad),
                );
                let lightbox_ready = self
                    .images
                    .get_with_priority(
                        &url,
                        1280,
                        true,
                        image_cache::FetchPriority::Immediate,
                    )
                    .is_some();
                let lightbox_tex = if lightbox_ready {
                    self.images.get_with_priority(
                        &url,
                        1280,
                        true,
                        image_cache::FetchPriority::Immediate,
                    )
                } else {
                    // Show any already-cached list resolution (including animations) immediately
                    // while the 1280px version loads in the background.
                    self.images.peek_any_cached(&url, true)
                };
                if let Some(tex) = lightbox_tex {
                    image_cache::paint_contain_image(
                        ui.painter(),
                        max_box,
                        CornerRadius::same(10),
                        tex,
                        Color32::WHITE,
                    );
                } else {
                    let msg = if self.images.is_failed(&url, 1280) {
                        "图片加载失败"
                    } else {
                        "正在加载原图…"
                    };
                    ui.painter().text(
                        bg_rect.center(),
                        Align2::CENTER_CENTER,
                        msg,
                        FontId::proportional(14.0),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 190),
                    );
                }

                // Close button (top-right)
                let close_rect = Rect::from_center_size(
                    Pos2::new(bg_rect.right() - 28.0, bg_rect.top() + 28.0),
                    Vec2::splat(34.0),
                );
                let close_resp = ui.interact(
                    close_rect,
                    ui.make_persistent_id("lightbox_close_btn"),
                    Sense::click(),
                );
                if close_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                ui.painter().circle_filled(
                    close_rect.center(),
                    17.0,
                    Color32::from_rgba_unmultiplied(
                        255,
                        255,
                        255,
                        if close_resp.hovered() { 48 } else { 26 },
                    ),
                );
                ui_icons::draw_close(ui.painter(), close_rect.center(), 13.0, Color32::WHITE);

                ui.painter().text(
                    Pos2::new(bg_rect.center().x, bg_rect.bottom() - 22.0),
                    Align2::CENTER_CENTER,
                    "点击任意处或按 Esc 关闭",
                    FontId::proportional(12.0),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 130),
                );

                if close_resp.clicked() || bg_resp.clicked() {
                    close = true;
                }
            });

        if close {
            self.lightbox_url = None;
        }
    }
}

fn draw_comment_rich_text(
    ui: &mut egui::Ui,
    text: &str,
    max_w: f32,
    emojis: &HashMap<String, String>,
    images: &mut image_cache::ImageCache,
) {
    let font = FontId::proportional(14.0);
    let fg = Color32::from_rgba_unmultiplied(255, 255, 255, 236);
    let line_h = 21.0f32;

    let tokens = split_emoji_tokens(text, emojis);
    let has_emoji = tokens
        .iter()
        .any(|t| matches!(t, RichToken::Emoji { .. }));
    if !has_emoji {
        let mut fmt = egui::TextFormat::simple(font, fg);
        fmt.line_height = Some(line_h);
        let mut job = egui::text::LayoutJob::single_section(text.to_owned(), fmt);
        job.wrap.max_width = max_w;
        ui.add(egui::Label::new(job));
        return;
    }

    enum PlacedRun<'a> {
        Text { line: usize, x: f32, s: &'a str },
        Emoji { line: usize, x: f32, name: &'a str, url: &'a str },
    }

    let emoji_size = 17.5f32;
    let emoji_advance = emoji_size + 2.0;

    let mut runs: Vec<PlacedRun<'_>> = Vec::new();
    let mut line = 0usize;
    let mut cur_x = 0.0f32;

    ui.ctx().fonts_mut(|fonts| {
        for tok in tokens {
            match tok {
                RichToken::Text(s) => {
                    let mut seg_start: Option<usize> = None;
                    let mut seg_x = cur_x;
                    for (byte_idx, ch) in s.char_indices() {
                        if ch == '\r' {
                            if let Some(start) = seg_start.take() {
                                runs.push(PlacedRun::Text {
                                    line,
                                    x: seg_x,
                                    s: &s[start..byte_idx],
                                });
                            }
                            continue;
                        }
                        if ch == '\n' {
                            if let Some(start) = seg_start.take() {
                                runs.push(PlacedRun::Text {
                                    line,
                                    x: seg_x,
                                    s: &s[start..byte_idx],
                                });
                            }
                            line += 1;
                            cur_x = 0.0;
                            seg_x = 0.0;
                            continue;
                        }
                        let cw = fonts.glyph_width(&font, ch);
                        if cur_x > 0.0 && cur_x + cw > max_w {
                            if let Some(start) = seg_start.take() {
                                runs.push(PlacedRun::Text {
                                    line,
                                    x: seg_x,
                                    s: &s[start..byte_idx],
                                });
                            }
                            line += 1;
                            cur_x = 0.0;
                            seg_x = 0.0;
                        }
                        if seg_start.is_none() {
                            seg_start = Some(byte_idx);
                            seg_x = cur_x;
                        }
                        cur_x += cw;
                    }
                    if let Some(start) = seg_start {
                        runs.push(PlacedRun::Text {
                            line,
                            x: seg_x,
                            s: &s[start..],
                        });
                    }
                }
                RichToken::Emoji { name, url } => {
                    if cur_x > 0.0 && cur_x + emoji_advance > max_w {
                        line += 1;
                        cur_x = 0.0;
                    }
                    runs.push(PlacedRun::Emoji {
                        line,
                        x: cur_x,
                        name,
                        url,
                    });
                    cur_x += emoji_advance;
                }
            }
        }
    });

    let total_h = ((line + 1) as f32) * line_h;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(max_w, total_h), Sense::hover());
    let is_visible = ui.is_rect_visible(rect);
    let near_visible = ui.clip_rect().expand(220.0).intersects(rect);
    if !is_visible && !near_visible {
        return;
    }
    let p = ui.painter();

    for run in runs {
        match run {
            PlacedRun::Text { line, x, s } => {
                if !is_visible {
                    continue;
                }
                let y = rect.top() + (line as f32) * line_h + line_h * 0.5;
                p.text(
                    Pos2::new(rect.left() + x, y),
                    Align2::LEFT_CENTER,
                    s,
                    font.clone(),
                    fg,
                );
            }
            PlacedRun::Emoji { line, x, name, url } => {
                if !is_visible {
                    images.get_with_animate(url, 96, false);
                    continue;
                }
                let cy = rect.top() + (line as f32) * line_h + line_h * 0.5;
                let er = Rect::from_center_size(
                    Pos2::new(rect.left() + x + emoji_size * 0.5 + 1.0, cy),
                    Vec2::splat(emoji_size),
                );
                if let Some(tex) = images.get(url, 96) {
                    image_cache::paint_contain_image(
                        p,
                        er,
                        CornerRadius::ZERO,
                        tex,
                        Color32::WHITE,
                    );
                } else {
                    p.circle_filled(
                        er.center(),
                        emoji_size * 0.34,
                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                    );
                    let _ = name;
                }
            }
        }
    }
}

#[cfg(test)]
mod emoji_tests {
    use super::*;

    #[test]
    fn superseded_requests_and_responses_are_rejected() {
        let mut versions = RequestVersions::default();
        let a = versions.register(&FetchReq::AuthorProfile { sec_uid: "a".into() });
        let b = versions.register(&FetchReq::AuthorProfile { sec_uid: "b".into() });
        let a_again = versions.register(&FetchReq::AuthorProfile { sec_uid: "a".into() });
        assert!(!versions.is_current(a));
        assert!(!versions.is_current(b));
        assert!(versions.is_current(a_again));
        // Other request types must not cancel each other.
        versions.register(&FetchReq::Feed);
        assert!(versions.is_current(a_again));
    }

    #[test]
    fn danmaku_windows_share_video_generation() {
        let mut versions = RequestVersions::default();
        let request = |id: &str, start_ms| FetchReq::Danmaku {
            aweme_id: id.into(), duration_ms: 100_000, start_ms, end_ms: start_ms + 32_000,
        };
        let first = versions.register(&request("a", 0));
        let second = versions.register(&request("a", 32_000));
        assert_eq!(first, second);
        versions.register(&request("b", 0));
        assert!(!versions.is_current(first));
        assert!(versions.register(&FetchReq::Logout).is_none());
        assert!(versions
            .register(&FetchReq::SwitchAccount {
                sec_uid: "u1".into()
            })
            .is_none());
        assert!(versions
            .register(&FetchReq::RemoveAccount {
                sec_uid: "u1".into()
            })
            .is_none());
    }

    #[test]
    fn floating_navigation_stays_at_window_left_for_any_video_aspect() {
        let stage = Rect::from_min_size(Pos2::new(12.0, 52.0), Vec2::new(1000.0, 650.0));
        let dock = floating_dock_area(stage);
        assert_eq!(dock.left(), stage.left() + 2.0);
        assert_eq!(dock.width(), DOCK_W);
        assert_eq!(dock.top(), stage.top());
        assert_eq!(dock.bottom(), stage.bottom());
        let portrait_video = fit_contain(stage, 9.0 / 16.0);
        assert!(dock.right() < portrait_video.left());
    }

    #[test]
    fn page_fullscreen_drag_strip_excludes_resize_edges_and_system_fullscreen() {
        let stage = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0));
        let drag = page_fullscreen_drag_rect(stage, true, false).unwrap();
        assert!(drag.contains(Pos2::new(500.0, 20.0)));
        assert!(!drag.contains(Pos2::new(500.0, 2.0)));
        assert!(!drag.contains(Pos2::new(500.0, 100.0)));
        // Leaves space on the top-right for the minimize / maximize / close controls.
        assert!(!drag.contains(Pos2::new(960.0, 20.0)));
        assert!(page_fullscreen_drag_rect(stage, false, false).is_none());
        assert!(page_fullscreen_drag_rect(stage, true, true).is_none());
        assert!(page_fullscreen_drag_rect(Rect::NOTHING, true, false).is_none());
    }

    #[test]
    fn split_inline_emojis() {
        let mut map = HashMap::new();
        map.insert("[微笑]".into(), "https://e/smile.png".into());
        map.insert("[赞]".into(), "https://e/like.png".into());

        let tokens = split_emoji_tokens("真不错[微笑][未知][赞]！", &map);
        assert_eq!(
            tokens,
            vec![
                RichToken::Text("真不错"),
                RichToken::Emoji {
                    name: "[微笑]",
                    url: "https://e/smile.png",
                },
                RichToken::Text("[未知]"),
                RichToken::Emoji {
                    name: "[赞]",
                    url: "https://e/like.png",
                },
                RichToken::Text("！"),
            ]
        );
    }
}

fn draw_compact_slider(
    ui: &mut egui::Ui,
    label: &str,
    value_text: &str,
    val: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    width: f32,
) -> bool {
    let mut changed = false;
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(label)
                    .font(FontId::proportional(11.5))
                    .color(Color32::from_rgba_unmultiplied(255, 255, 255, 165)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(value_text)
                        .font(FontId::proportional(11.5))
                        .color(Color32::from_rgba_unmultiplied(255, 255, 255, 225)),
                );
            });
        });

        let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 18.0), Sense::click_and_drag());
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let lo = *range.start();
        let hi = *range.end();
        let pad = 6.0;
        let left = rect.left() + pad;
        let right = (rect.right() - pad).max(left + 1.0);
        if resp.clicked() || resp.dragged() {
            if let Some(p) = resp.interact_pointer_pos() {
                let t = ((p.x - left) / (right - left)).clamp(0.0, 1.0);
                let next = lo + t * (hi - lo);
                if (next - *val).abs() > 1e-4 {
                    *val = next;
                    changed = true;
                }
            }
        }
        let t = ((*val - lo) / (hi - lo)).clamp(0.0, 1.0);
        let cy = rect.center().y;
        let knob_x = left + t * (right - left);

        ui.painter().rect_filled(
            Rect::from_min_max(Pos2::new(left, cy - 2.0), Pos2::new(right, cy + 2.0)),
            CornerRadius::same(2),
            Color32::from_rgba_unmultiplied(255, 255, 255, 46),
        );
        ui.painter().rect_filled(
            Rect::from_min_max(Pos2::new(left, cy - 2.0), Pos2::new(knob_x, cy + 2.0)),
            CornerRadius::same(2),
            ui_icons::ACCENT,
        );
        ui.painter()
            .circle_filled(Pos2::new(knob_x, cy), 5.5, Color32::WHITE);
    });
    changed
}

impl eframe::App for PlayerApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.player.ensure_gl_textures(frame);
        self.standby.ensure_gl_textures(frame);
        let ctx = ui.ctx().clone();
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().clamp(0.001, 0.05);
        self.last_frame = now;

        let want_drawer = self.comments.open && !self.mode.is_grid() && !self.page_fullscreen;
        let target_anim = if want_drawer { 1.0 } else { 0.0 };
        let step = dt / 0.18;
        if self.comments.open_anim < target_anim {
            self.comments.open_anim = (self.comments.open_anim + step).min(1.0);
        } else if self.comments.open_anim > target_anim {
            self.comments.open_anim = (self.comments.open_anim - step).max(0.0);
        }

        self.pump_network();
        self.poll_downloads();
        self.poll_local_dialog();
        self.images.pump(&ctx);
        self.maybe_fetch_more();
        self.sync_saved_tab_and_local_session();

        let (has_hovered_files, dropped_paths) = ctx.input(|i| {
            let hovered = !i.raw.hovered_files.is_empty();
            let dropped: Vec<std::path::PathBuf> = i
                .raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect();
            (hovered, dropped)
        });
        if !dropped_paths.is_empty() {
            self.open_local_paths(dropped_paths, local_media::LocalSortMode::NameAsc);
        }

        let status = self.player.status();
        self.sync_prewarm_policy(&ctx, status);
        self.maybe_record_watch_history(status);

        if !self.mode.is_grid() {
            let cur_is_album = self.current().is_some_and(douyin::FeedItem::is_album);
            if cur_is_album {
                if self.album_play.live_seq != 0 && status.load_seq == self.album_play.live_seq {
                    if status.stream_error
                        && self.stream_recovery.handled_seq != self.album_play.live_seq
                    {
                        self.handle_live_photo_stream_error();
                    } else if !status.stream_error
                        && status.eof_reached
                        && !self.album_play.paused
                    {
                        if self.album_play.live_eof_retries == 0 {
                            self.album_play.live_eof_retries = 1;
                            self.player.seek_absolute(0.0);
                            self.player.set_paused(false);
                        } else if self.stream_recovery.handled_seq != self.album_play.live_seq {
                            self.handle_live_photo_stream_error();
                        }
                    }
                }
                if !self.album_play.music_url.is_empty()
                    && self
                        .album_audio
                        .as_ref()
                        .is_some_and(mpv_player::Player::has_stream_error)
                {
                    self.handle_album_audio_stream_error();
                }
            } else if status.stream_error
                && status.load_seq == self.current_load_seq
                && self.stream_recovery.handled_seq != self.current_load_seq
            {
                self.handle_stream_error(status);
            }
        }

        if !self.mode.is_grid()
            && self.auto_next
            && !self.current().is_some_and(douyin::FeedItem::is_album)
            && !status.stream_error
            && status.eof_reached
            && status.load_seq == self.current_load_seq
            && self.eof_handled_seq != self.current_load_seq
        {
            self.eof_handled_seq = self.current_load_seq;
            self.next();
        }

        let full_rect = ui.max_rect();
        ui.painter().rect_filled(full_rect, 0.0, Color32::BLACK);

        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if !self.fullscreen && !is_maximized && !self.dragging_progress {
            handle_window_resize(&ctx, full_rect);
        }

        let edge_to_edge = self.fullscreen || self.page_fullscreen;

        let eased_drawer = 1.0 - (1.0 - self.comments.open_anim).powi(3);
        let full_panel_w = (full_rect.width() * 0.29).clamp(300.0, 384.0);
        let drawer_w = if !self.mode.is_grid()
            && !self.page_fullscreen
            && eased_drawer > 0.005
            && full_rect.width() >= 680.0
        {
            full_panel_w * eased_drawer
        } else {
            0.0
        };
        let drawer_gap = if drawer_w > 1.0 { 12.0 * eased_drawer } else { 0.0 };

        let content_top = if edge_to_edge {
            full_rect.top()
        } else {
            full_rect.top() + TOP_BAR_H
        };
        let right_margin = if edge_to_edge { 0.0 } else { 14.0 };
        let bottom_margin = if edge_to_edge { 0.0 } else { 14.0 };

        let comments_rect = if drawer_w > 1.0 {
            Some(Rect::from_min_max(
                Pos2::new(
                    full_rect.right() - right_margin - drawer_w,
                    content_top + if edge_to_edge { 8.0 } else { 2.0 },
                ),
                Pos2::new(
                    full_rect.right() - right_margin,
                    full_rect.bottom() - bottom_margin - if edge_to_edge { 8.0 } else { 0.0 },
                ),
            ))
        } else {
            None
        };

        let pointer_in_comments = comments_rect.is_some_and(|r| {
            ctx.input(|i| i.pointer.hover_pos().is_some_and(|p| r.contains(p)))
        });

        self.handle_input(&ctx, pointer_in_comments);

        let animating = self.slide.is_some()
            || (self.comments.open_anim - target_anim).abs() > 0.001
            || self.dragging_progress;
        if animating {
            ctx.request_repaint();
        } else {
            let live_playing = self.is_live_photo_active() && !self.album_play.paused;
            let idle = (status.paused && !live_playing) || self.mode.is_grid();
            ctx.request_repaint_after(Duration::from_millis(if idle { 500 } else { 100 }));
        }

        if !edge_to_edge {
            let top_rect = Rect::from_min_max(
                full_rect.min,
                Pos2::new(full_rect.right(), full_rect.top() + TOP_BAR_H),
            );
            self.draw_top_bar(ui, top_rect);
        }

        // Grid views keep their outside navigation. In playback the dock is
        // painted over the video, without reserving a separate black column.
        // Snapshot `frame_is_grid` before `draw_dock` runs: clicking 推荐流 / 关注
        // from a grid switches `self.mode` into playback, and without skipping the
        // stage dock for this frame `draw_dock` would run a second time on the same
        // click event and trigger the in-feed "back to #1" / refresh action!
        let frame_is_grid = self.mode.is_grid();
        let show_dock = !edge_to_edge && full_rect.width() >= 580.0 && frame_is_grid;
        let stage_left = if show_dock {
            let dock_area = Rect::from_min_max(
                Pos2::new(full_rect.left() + 14.0, content_top),
                Pos2::new(full_rect.left() + 14.0 + DOCK_W, full_rect.bottom() - 12.0),
            );
            self.draw_dock(ui, dock_area);
            dock_area.right() + 14.0
        } else if edge_to_edge {
            full_rect.left()
        } else {
            full_rect.left() + 12.0
        };
        if self.mode.is_grid() != frame_is_grid {
            ctx.request_repaint();
        }

        let stage_right = full_rect.right() - right_margin - drawer_w - drawer_gap;
        let stage_rect = Rect::from_min_max(
            Pos2::new(
                stage_left,
                content_top + if edge_to_edge { 0.0 } else { 2.0 },
            ),
            Pos2::new(stage_right.max(stage_left + 120.0), full_rect.bottom() - bottom_margin),
        );

        if self.mode.is_grid()
            && (!self.album_play.live_url.is_empty() || !self.album_play.live_source_url.is_empty())
        {
            self.sync_album_live_clip();
        }
        match self.mode {
            ViewMode::AuthorGrid => {
                if self.player.needs_gl_maintenance() {
                    if let Some(cb) = self.player.paint_callback(stage_rect) {
                        ui.painter().add(cb);
                    }
                }
                if self.slide.is_none() && self.standby.needs_gl_maintenance() {
                    if let Some(cb) = self.standby.paint_callback(stage_rect) {
                        ui.painter().add(cb);
                    }
                }
                self.draw_author_grid(ui, stage_rect);
            }
            ViewMode::CollectionGrid(kind) => {
                if self.player.needs_gl_maintenance() {
                    if let Some(cb) = self.player.paint_callback(stage_rect) {
                        ui.painter().add(cb);
                    }
                }
                if self.slide.is_none() && self.standby.needs_gl_maintenance() {
                    if let Some(cb) = self.standby.paint_callback(stage_rect) {
                        ui.painter().add(cb);
                    }
                }
                self.draw_collection_grid(ui, stage_rect, kind);
            }
            ViewMode::HistoryGrid => {
                if self.player.needs_gl_maintenance() {
                    if let Some(cb) = self.player.paint_callback(stage_rect) {
                        ui.painter().add(cb);
                    }
                }
                if self.slide.is_none() && self.standby.needs_gl_maintenance() {
                    if let Some(cb) = self.standby.paint_callback(stage_rect) {
                        ui.painter().add(cb);
                    }
                }
                self.draw_history_grid(ui, stage_rect);
            }
            ViewMode::Feed
            | ViewMode::Following
            | ViewMode::AuthorPlayer
            | ViewMode::AuthorDrawerPlayer
            | ViewMode::CollectionPlayer(_)
            | ViewMode::HistoryPlayer
            | ViewMode::MixPlayer
            | ViewMode::DirectPlayer
            | ViewMode::LocalPlayer => {
                let ppp = ctx.pixels_per_point();
                let vw = (stage_rect.width() * ppp).round().max(320.0) as u32;
                let vh = (stage_rect.height() * ppp).round().max(240.0) as u32;
                self.player.set_viewport_size(vw, vh);
                self.standby.set_viewport_size(vw, vh);
                self.draw_stage(ui, stage_rect, status, show_dock);

                if let Some(cr) = comments_rect {
                    self.draw_comments_panel(ui, cr);
                }
            }
        }

        if !edge_to_edge {
            self.draw_account_popover(
                &ctx,
                ui.make_persistent_id("account_menu_popover"),
                full_rect.right() - 134.0,
                full_rect.top() + TOP_BAR_H + 4.0,
            );
        }
        self.draw_login_modal(
            &ctx,
            ui.make_persistent_id("login_modal_backdrop"),
            ui.make_persistent_id("login_modal_card"),
        );
        self.draw_jump_modal(
            &ctx,
            ui.make_persistent_id("jump_modal_backdrop"),
            ui.make_persistent_id("jump_modal_card"),
        );
        self.draw_notice_modal(
            &ctx,
            ui.make_persistent_id("notice_modal_backdrop"),
            ui.make_persistent_id("notice_modal_card"),
        );
        self.draw_image_lightbox(&ctx, ui.make_persistent_id("comment_image_lightbox"));
        if self.diagnostics_open {
            playback_diagnostics::draw_window(
                &ctx,
                &mut self.diagnostics_open,
                &self.player.diagnostics(),
                &self.standby.diagnostics(),
            );
        }

        if has_hovered_files {
            egui::Area::new(ui.make_persistent_id("local_drop_overlay"))
                .order(egui::Order::Foreground)
                .fixed_pos(full_rect.min)
                .interactable(false)
                .show(&ctx, |ui| {
                    let p = ui.painter();
                    p.rect_filled(full_rect, CornerRadius::ZERO, Color32::from_black_alpha(170));
                    let card = Rect::from_center_size(
                        full_rect.center(),
                        Vec2::new((full_rect.width() - 64.0).clamp(240.0, 400.0), 148.0),
                    );
                    p.rect_filled(card, CornerRadius::same(16), Color32::from_rgb(0x18, 0x19, 0x20));
                    p.rect_stroke(
                        card,
                        CornerRadius::same(16),
                        Stroke::new(2.0, ui_icons::ACCENT),
                        egui::StrokeKind::Inside,
                    );
                    ui_icons::draw_local_folder(
                        p,
                        Pos2::new(card.center().x, card.top() + 48.0),
                        34.0,
                        ui_icons::ACCENT,
                    );
                    p.text(
                        Pos2::new(card.center().x, card.top() + 92.0),
                        Align2::CENTER_CENTER,
                        "松开鼠标即可播放本地视频 / 文件夹",
                        bold_font(15.0),
                        Color32::WHITE,
                    );
                    p.text(
                        Pos2::new(card.center().x, card.top() + 118.0),
                        Align2::CENTER_CENTER,
                        "支持单文件自动同目录连播 · 滚轮 / ↑↓ 秒切",
                        FontId::proportional(12.0),
                        Color32::from_rgba_unmultiplied(255, 255, 255, 165),
                    );
                });
        }

        // Subtle outer border for borderless window when unmaximized
        if !self.fullscreen && !is_maximized {
            ui.painter().rect_stroke(
                full_rect,
                CornerRadius::ZERO,
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 28)),
                egui::StrokeKind::Inside,
            );
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(session) = self.login_modal.browser_session.take() {
            session.cancel_and_join();
        }
        self.sync_saved_tab_and_local_session();
        self.settings_writer.flush();
        self.watch_history_writer.flush();
        self.player.destroy_gl(gl);
        self.standby.destroy_gl(gl);
        if let Some(audio) = &self.album_audio {
            audio.destroy_gl(None);
        }
    }
}

#[cfg(windows)]
fn read_windows_clipboard() -> Option<String> {
    use std::ffi::c_void;
    const CF_UNICODETEXT: u32 = 13;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(hmem: *mut c_void) -> *const u16;
        fn GlobalUnlock(hmem: *mut c_void) -> i32;
    }

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let result = if !handle.is_null() {
            let ptr = GlobalLock(handle);
            let s = if !ptr.is_null() {
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let out = String::from_utf16_lossy(slice);
                GlobalUnlock(handle);
                Some(out)
            } else {
                None
            };
            s
        } else {
            None
        };
        CloseClipboard();
        result
    }
}

#[cfg(not(windows))]
fn read_windows_clipboard() -> Option<String> {
    None
}

/// Anchor navigation to the stage/window edge, independent of video aspect.
/// The stage itself still spans the full width; this reserves no extra column.
fn floating_dock_area(stage: Rect) -> Rect {
    let left = stage.left() + 2.0;
    Rect::from_min_max(
        Pos2::new(left, stage.top()),
        Pos2::new(left + DOCK_W, stage.bottom()),
    )
}

const WIN_BTN_W: f32 = 32.0;
const WIN_BTN_H: f32 = 28.0;
const WIN_BTN_GAP: f32 = 4.0;
const WIN_BTN_RIGHT_PAD: f32 = 10.0;
const WIN_CONTROLS_RESERVED_W: f32 = WIN_BTN_RIGHT_PAD + WIN_BTN_W * 3.0 + WIN_BTN_GAP * 2.0 + 8.0;

fn window_control_rects(right: f32, cy: f32) -> (Rect, Rect, Rect) {
    let close_rect = Rect::from_min_size(
        Pos2::new(right - WIN_BTN_RIGHT_PAD - WIN_BTN_W, cy - WIN_BTN_H * 0.5),
        Vec2::new(WIN_BTN_W, WIN_BTN_H),
    );
    let max_rect = Rect::from_min_size(
        Pos2::new(close_rect.left() - WIN_BTN_GAP - WIN_BTN_W, cy - WIN_BTN_H * 0.5),
        Vec2::new(WIN_BTN_W, WIN_BTN_H),
    );
    let min_rect = Rect::from_min_size(
        Pos2::new(max_rect.left() - WIN_BTN_GAP - WIN_BTN_W, cy - WIN_BTN_H * 0.5),
        Vec2::new(WIN_BTN_W, WIN_BTN_H),
    );
    (min_rect, max_rect, close_rect)
}

fn draw_window_controls(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    min_rect: Rect,
    max_rect: Rect,
    close_rect: Rect,
    id_prefix: &str,
    idle_alpha: u8,
) {
    let is_maximized = ui
        .ctx()
        .input(|i| i.viewport().maximized.unwrap_or(false));

    // Minimize button
    let min_resp = ui
        .interact(
            min_rect,
            ui.make_persistent_id((id_prefix, "min")),
            Sense::click(),
        )
        .on_hover_text("最小化");
    if min_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        painter.rect_filled(
            min_rect,
            CornerRadius::same(7),
            Color32::from_rgba_unmultiplied(255, 255, 255, 28),
        );
    }
    ui_icons::draw_win_minimize(
        painter,
        min_rect.center(),
        12.0,
        Color32::from_rgba_unmultiplied(255, 255, 255, if min_resp.hovered() { 245 } else { idle_alpha }),
    );
    if min_resp.clicked() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }

    // Maximize / Restore button
    let max_resp = ui
        .interact(
            max_rect,
            ui.make_persistent_id((id_prefix, "max")),
            Sense::click(),
        )
        .on_hover_text(if is_maximized { "还原窗口" } else { "最大化" });
    if max_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        painter.rect_filled(
            max_rect,
            CornerRadius::same(7),
            Color32::from_rgba_unmultiplied(255, 255, 255, 28),
        );
    }
    ui_icons::draw_win_maximize(
        painter,
        max_rect.center(),
        12.0,
        is_maximized,
        Color32::from_rgba_unmultiplied(255, 255, 255, if max_resp.hovered() { 245 } else { idle_alpha }),
    );
    if max_resp.clicked() {
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
    }

    // Close button
    let close_resp = ui
        .interact(
            close_rect,
            ui.make_persistent_id((id_prefix, "close")),
            Sense::click(),
        )
        .on_hover_text("关闭");
    if close_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        painter.rect_filled(
            close_rect,
            CornerRadius::same(7),
            Color32::from_rgb(0xe8, 0x11, 0x23),
        );
    }
    ui_icons::draw_close(
        painter,
        close_rect.center(),
        11.5,
        Color32::from_rgba_unmultiplied(255, 255, 255, if close_resp.hovered() { 255 } else { idle_alpha }),
    );
    if close_resp.clicked() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

/// Reserve an invisible title strip only for page fullscreen. Leave the outer
/// six pixels to borderless resize hit-testing and the top-right corner to the
/// floating window controls; system fullscreen is immovable.
fn page_fullscreen_drag_rect(stage: Rect, page_fullscreen: bool, fullscreen: bool) -> Option<Rect> {
    let right = stage.right() - WIN_CONTROLS_RESERVED_W;
    if !page_fullscreen || fullscreen || right <= stage.left() + 6.0 || stage.height() <= 46.0 {
        return None;
    }
    Some(Rect::from_min_max(
        Pos2::new(stage.left() + 6.0, stage.top() + 6.0),
        Pos2::new(right, stage.top() + 40.0),
    ))
}

fn fit_contain(bounds: Rect, aspect: f32) -> Rect {
    let mut size = Vec2::new(bounds.height() * aspect, bounds.height());
    if size.x > bounds.width() {
        size = Vec2::new(bounds.width(), bounds.width() / aspect);
    }
    Rect::from_center_size(bounds.center(), size)
}

fn pill_button(ui: &mut egui::Ui, label: &str) -> bool {
    let font = FontId::proportional(12.5);
    let g = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::WHITE);
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(g.size().x + 24.0, 28.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui.painter().rect_filled(
        rect,
        CornerRadius::same(14),
        if resp.hovered() {
            Color32::from_rgba_unmultiplied(255, 255, 255, 34)
        } else {
            Color32::from_rgba_unmultiplied(255, 255, 255, 18)
        },
    );
    ui.painter().galley(
        Pos2::new(
            rect.center().x - g.size().x * 0.5,
            rect.center().y - g.size().y * 0.5,
        ),
        g,
        Color32::WHITE,
    );
    resp.clicked()
}

fn shadow_text(
    painter: &egui::Painter,
    pos: Pos2,
    text: &str,
    font: FontId,
    color: Color32,
) {
    painter.text(
        pos + Vec2::new(0.0, 1.2),
        Align2::LEFT_TOP,
        text,
        font.clone(),
        Color32::from_black_alpha(155),
    );
    painter.text(pos, Align2::LEFT_TOP, text, font, color);
}

fn shadow_text_centered(
    painter: &egui::Painter,
    pos: Pos2,
    text: &str,
    font: FontId,
    color: Color32,
) {
    painter.text(
        pos + Vec2::new(0.0, 1.2),
        Align2::CENTER_TOP,
        text,
        font.clone(),
        Color32::from_black_alpha(155),
    );
    painter.text(pos, Align2::CENTER_TOP, text, font, color);
}

fn short_count(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{:.1}亿", n as f64 / 100_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}万", n as f64 / 10_000.0)
    } else {
        n.to_string()
    }
}

fn format_clock(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn format_speed(sp: f64) -> String {
    if (sp - sp.round()).abs() < 0.001 {
        format!("{:.0}", sp)
    } else if ((sp * 10.0) - (sp * 10.0).round()).abs() < 0.001 {
        format!("{:.1}", sp)
    } else {
        format!("{:.2}", sp)
    }
}

fn format_date(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    let days = (ts + 8 * 3600).div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = (now_ts - ts).max(0);
    if diff < 3600 {
        Some(format!("{}分钟前", (diff / 60).max(1)))
    } else if diff < 86_400 {
        Some(format!("{}小时前", diff / 3600))
    } else if diff < 86_400 * 7 {
        Some(format!("{}天前", diff / 86_400))
    } else {
        let now_days = (now_ts + 8 * 3600).div_euclid(86_400);
        let now_y = 1970 + now_days / 365;
        if y == now_y {
            Some(format!("{m}月{d}日"))
        } else {
            Some(format!("{y}年{m}月{d}日"))
        }
    }
}

fn author_color(name: &str) -> Color32 {
    const PALETTE: &[Color32] = &[
        Color32::from_rgb(0xe8, 0x48, 0x6b),
        Color32::from_rgb(0x4a, 0x7c, 0xf6),
        Color32::from_rgb(0x2d, 0xa8, 0x82),
        Color32::from_rgb(0xe0, 0x82, 0x3d),
        Color32::from_rgb(0x8b, 0x5c, 0xf6),
        Color32::from_rgb(0x28, 0x9c, 0xc7),
    ];
    let hash = name
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
    PALETTE[hash % PALETTE.len()]
}

fn bold_font(size: f32) -> FontId {
    FontId::new(size, egui::FontFamily::Name("cjk_bold".into()))
}

fn install_chinese_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/msyhbd.ttc",
        "C:/Windows/Fonts/simhei.ttf",
    ];
    if let Some(bytes) = candidates.iter().find_map(|p| std::fs::read(p).ok()) {
        fonts.font_data.insert(
            "cjk".to_owned(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, "cjk".to_owned());
        }
    } else {
        eprintln!("no Chinese font found; captions will show as boxes");
    }

    let mut bold_chain = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if let Some(bold_bytes) = ["C:/Windows/Fonts/msyhbd.ttc", "C:/Windows/Fonts/simhei.ttf"]
        .iter()
        .find_map(|p| std::fs::read(p).ok())
    {
        fonts.font_data.insert(
            "cjk_bold".to_owned(),
            Arc::new(egui::FontData::from_owned(bold_bytes)),
        );
        bold_chain.insert(0, "cjk_bold".to_owned());
    }
    fonts
        .families
        .insert(egui::FontFamily::Name("cjk_bold".into()), bold_chain);

    ctx.set_fonts(fonts);
}

fn handle_window_resize(ctx: &egui::Context, rect: Rect) {
    let (pos, pressed) = ctx.input(|i| {
        (
            i.pointer.hover_pos(),
            i.pointer.button_pressed(egui::PointerButton::Primary),
        )
    });
    let Some(p) = pos else {
        return;
    };
    let edge = 5.0;
    let left = p.x <= rect.left() + edge;
    let right = p.x >= rect.right() - edge;
    let top = p.y <= rect.top() + edge;
    let bottom = p.y >= rect.bottom() - edge;

    let (dir, cursor) = match (left, right, top, bottom) {
        (true, _, true, _) => (
            egui::ResizeDirection::NorthWest,
            egui::CursorIcon::ResizeNwSe,
        ),
        (_, true, true, _) => (
            egui::ResizeDirection::NorthEast,
            egui::CursorIcon::ResizeNeSw,
        ),
        (true, _, _, true) => (
            egui::ResizeDirection::SouthWest,
            egui::CursorIcon::ResizeNeSw,
        ),
        (_, true, _, true) => (
            egui::ResizeDirection::SouthEast,
            egui::CursorIcon::ResizeNwSe,
        ),
        (true, _, _, _) => (
            egui::ResizeDirection::West,
            egui::CursorIcon::ResizeHorizontal,
        ),
        (_, true, _, _) => (
            egui::ResizeDirection::East,
            egui::CursorIcon::ResizeHorizontal,
        ),
        (_, _, true, _) => (
            egui::ResizeDirection::North,
            egui::CursorIcon::ResizeVertical,
        ),
        (_, _, _, true) => (
            egui::ResizeDirection::South,
            egui::CursorIcon::ResizeVertical,
        ),
        _ => return,
    };

    ctx.set_cursor_icon(cursor);
    if pressed {
        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
    }
}

fn load_app_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn load_brand_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    let color = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &img);
    Some(ctx.load_texture("simpledouyin_brand_icon", color, egui::TextureOptions::LINEAR))
}

fn install_crash_logger() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let log_path = std::env::var("APPDATA")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|a| std::path::PathBuf::from(a).join("simpleDouyin").join("crash.log"))
            .unwrap_or_else(|| std::path::PathBuf::from("simpleDouyin-crash.log"));
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let bt = std::backtrace::Backtrace::force_capture();
        let entry = format!(
            "=== simpleDouyin Panic ({:?}) ===\n{}\nBacktrace:\n{}\n\n",
            std::time::SystemTime::now(),
            info,
            bt
        );
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            use std::io::Write;
            let _ = f.write_all(entry.as_bytes());
            let _ = f.flush();
        }
        default_hook(info);
    }));
}

fn main() -> eframe::Result<()> {
    install_crash_logger();
    #[cfg(target_os = "windows")]
    angle_backend::prepare();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([520.0, 380.0])
        .with_decorations(false)
        .with_resizable(true)
        .with_title("simpleDouyin");
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "simpleDouyin",
        options,
        Box::new(|cc| Ok(Box::new(PlayerApp::new(cc)))),
    )
}

#[cfg(test)]
mod mix_tests {
    use super::*;

    fn fake_mix_item(id: &str, episode: u32, updated: u32) -> douyin::FeedItem {
        douyin::FeedItem {
            id: id.to_owned(),
            desc: format!("第 {episode} 集"),
            author: "author".to_owned(),
            author_sec_uid: String::new(),
            play_url: String::new(),
            backup_urls: Vec::new(),
            qualities: Vec::new(),
            cover: String::new(),
            avatar: String::new(),
            width: 0,
            height: 0,
            duration_ms: 0,
            loudness: None,
            created: 0,
            likes: 0,
            comments: 0,
            collects: 0,
            shares: 0,
            liked: false,
            saved: false,
            is_top: false,
            mix: Some(douyin::MixInfo {
                id: "m1".to_owned(),
                name: "活着".to_owned(),
                episode,
                updated,
            }),
            album: None,
        }
    }

    #[test]
    fn initial_cursor_starts_near_late_episode() {
        assert_eq!(mix_initial_cursor(0), 0);
        assert_eq!(mix_initial_cursor(1), 0);
        assert_eq!(mix_initial_cursor(4), 0);
        assert_eq!(mix_initial_cursor(5), 1);
        assert_eq!(mix_initial_cursor(52), 48);
    }

    #[test]
    fn prepend_dedups_overlap_and_preserves_mix_player_index() {
        let mut st = MixState {
            mix_id: "m1".to_owned(),
            start_cursor: 8,
            cursor: 8,
            ..Default::default()
        };
        let initial = douyin::AuthorPostsPage {
            items: (9..=12).map(|e| fake_mix_item(&format!("v{e}"), e, 60)).collect(),
            max_cursor: 12,
            has_more: true,
        };
        assert_eq!(st.apply_page(MixFetchMode::Append, initial, false), 4);
        st.index = 2; // v11
        st.playing_item = Some(st.items[2].clone());
        assert_eq!(st.updated, 60);

        // Prepending from cursor 0 returns overlapping episodes 1..=10; v9 & v10 must be deduped.
        let earlier = douyin::AuthorPostsPage {
            items: (1..=10).map(|e| fake_mix_item(&format!("v{e}"), e, 60)).collect(),
            max_cursor: 10,
            has_more: true,
        };
        let added = st.apply_page(MixFetchMode::Prepend { start_cursor: 0 }, earlier, true);
        assert_eq!(added, 8);
        assert_eq!(st.start_cursor, 0);
        assert_eq!(st.cursor, 12); // tail cursor untouched
        assert!(st.has_more);
        let ids: Vec<&str> = st.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["v1", "v2", "v3", "v4", "v5", "v6", "v7", "v8", "v9", "v10", "v11", "v12"]
        );
        // Active episode v11 shifted from index 2 to index 10.
        assert_eq!(st.index, 10);
        assert_eq!(st.items[st.index].id, "v11");
    }

    #[test]
    fn locate_fallback_steps_back_only_when_overshot() {
        let mut st = MixState {
            mix_id: "m1".to_owned(),
            start_cursor: 48,
            cursor: 48,
            locate_target_id: Some("v52".to_owned()),
            locate_target_ep: 52,
            locate_fallback_steps: 3,
            ..Default::default()
        };

        // Case 1: deleted episodes caused cursor 48 to return episodes 56..60 -> overshoot!
        st.apply_page(
            MixFetchMode::Append,
            douyin::AuthorPostsPage {
                items: (56..=60).map(|e| fake_mix_item(&format!("v{e}"), e, 60)).collect(),
                max_cursor: 60,
                has_more: false,
            },
            false,
        );
        assert!(st.should_step_back_for_locate());

        // Case 2: once v52 arrives via prepend, stepping back stops.
        st.apply_page(
            MixFetchMode::Prepend { start_cursor: 28 },
            douyin::AuthorPostsPage {
                items: (50..=55).map(|e| fake_mix_item(&format!("v{e}"), e, 60)).collect(),
                max_cursor: 55,
                has_more: true,
            },
            false,
        );
        assert!(!st.should_step_back_for_locate());
        assert_eq!(st.position_of_id("v52"), Some(2));
    }

    #[test]
    fn episode_number_fallback_accounts_for_start_cursor() {
        let mut item = fake_mix_item("v49", 0, 60);
        item.mix = None;
        let st = MixState {
            start_cursor: 48,
            items: vec![item],
            ..Default::default()
        };
        assert_eq!(st.episode_number_at(0), 49);
    }

    #[test]
    fn author_drawer_apply_page_deduplicates_and_tracks_cursor() {
        let mut st = AuthorDrawerState {
            sec_uid: "sec_1".to_owned(),
            fallback_name: "作者A".to_owned(),
            posts_loading: true,
            ..Default::default()
        };
        let added1 = st.apply_page(douyin::AuthorPostsPage {
            items: vec![
                fake_mix_item("v1", 1, 3),
                fake_mix_item("v2", 2, 3),
            ],
            max_cursor: 100,
            has_more: true,
        });
        assert_eq!(added1, 2);
        assert!(!st.posts_loading);
        assert_eq!(st.max_cursor, 100);
        assert!(st.has_more);
        assert_eq!(st.position_of_id("v2"), Some(1));
        assert_eq!(st.position_of_id("missing"), None);

        let added2 = st.apply_page(douyin::AuthorPostsPage {
            items: vec![
                fake_mix_item("v2", 2, 3),
                fake_mix_item("v3", 3, 3),
            ],
            max_cursor: 200,
            has_more: false,
        });
        assert_eq!(added2, 1);
        assert_eq!(st.posts.len(), 3);
        assert!(!st.has_more);
        assert_eq!(st.position_of_id("v3"), Some(2));
    }

    #[test]
    fn author_drawer_locate_pages_until_found_or_bounded() {
        let mut st = AuthorDrawerState {
            sec_uid: "sec_1".to_owned(),
            locate_target_id: Some("v5".to_owned()),
            locate_pages_left: 2,
            ..Default::default()
        };

        // Page 1 doesn't contain v5, has_more -> fetch next
        let added1 = st.apply_page(douyin::AuthorPostsPage {
            items: vec![fake_mix_item("v1", 1, 5), fake_mix_item("v2", 2, 5)],
            max_cursor: 10,
            has_more: true,
        });
        assert_eq!(st.advance_locate(added1, true), AuthorLocateStep::FetchNext);
        assert_eq!(st.locate_pages_left, 1);

        // Page 2 contains v5 -> found and requests scroll
        let added2 = st.apply_page(douyin::AuthorPostsPage {
            items: vec![fake_mix_item("v5", 5, 5)],
            max_cursor: 20,
            has_more: true,
        });
        assert_eq!(st.advance_locate(added2, true), AuthorLocateStep::Found);
        assert!(st.scroll_to_current);
        assert!(st.locate_target_id.is_none());

        // Guest reaching end without match reports NotFoundGuest
        st.locate_target_id = Some("old_video".to_owned());
        st.locate_pages_left = 3;
        let added3 = st.apply_page(douyin::AuthorPostsPage {
            items: vec![fake_mix_item("v6", 6, 6)],
            max_cursor: 30,
            has_more: false,
        });
        assert_eq!(
            st.advance_locate(added3, false),
            AuthorLocateStep::NotFoundGuest
        );
        assert!(st.locate_target_id.is_none());
    }

    #[test]
    fn album_prefetch_indices_orders_next_two_then_previous() {
        assert_eq!(album_prefetch_indices(0, 0), Vec::<usize>::new());
        assert_eq!(album_prefetch_indices(1, 0), Vec::<usize>::new());
        assert_eq!(album_prefetch_indices(2, 0), vec![1]);
        assert_eq!(album_prefetch_indices(2, 1), vec![0]);
        assert_eq!(album_prefetch_indices(3, 0), vec![1, 2]);
        assert_eq!(album_prefetch_indices(5, 0), vec![1, 2, 4]);
        assert_eq!(album_prefetch_indices(5, 2), vec![3, 4, 1]);
        assert_eq!(album_prefetch_indices(5, 4), vec![0, 1, 3]);
    }

    #[test]
    fn next_album_live_photo_index_picks_upcoming_live_and_yields_at_end() {
        let mk_photo = |live: &str| douyin::AlbumPhoto {
            url: "https://a/img.webp".into(),
            fallback_url: "https://a/img.jpg".into(),
            download_url: "https://a/img.jpg".into(),
            width: 1080,
            height: 1440,
            live_video_url: live.into(),
            live_backup_urls: Vec::new(),
            live_duration_ms: if live.is_empty() { 0 } else { 2500 },
        };
        let album = douyin::PhotoAlbum {
            photos: vec![
                mk_photo("https://a/l0.mp4"),
                mk_photo(""),
                mk_photo("https://a/l2.mp4"),
                mk_photo("https://a/l3.mp4"),
            ],
            music_url: String::new(),
            music_title: String::new(),
        };
        // Skips +1 static photo to pre-warm +2 live photo.
        assert_eq!(next_album_live_photo_index(&album, 0), Some(2));
        // On static slide 1, pre-warms immediate next live photo 2.
        assert_eq!(next_album_live_photo_index(&album, 1), Some(2));
        // On live photo 2, pre-warms live photo 3.
        assert_eq!(next_album_live_photo_index(&album, 2), Some(3));
        // At last slide, returns None so standby pre-warms the next feed item.
        assert_eq!(next_album_live_photo_index(&album, 3), None);
    }
}
