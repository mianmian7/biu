use crate::image_loader::{CoverKey, CoverStore, fetch_render_image};
use crate::theme::BiuPalette;
use biu_audio::{
    AudioEngine, AudioEvent, AudioSource, MediaControlAction, MediaControlsBridge,
    MediaControlsConfig, PlayQueue, PlaybackSnapshot, PlaybackState, SPECTRUM_BARS,
};
use biu_core::auto_lyrics::{AutoLyrics, format_lrc, run_auto_lyrics, should_auto_align};
use biu_core::bili::BiliClient;
use biu_core::download::{DownloadFormat, DownloadManager};
use biu_core::image_cache::{ImageCache, ThumbSize};
use biu_core::lyrics::matcher::{SMART_MATCHER_VERSION, auto_match_lyrics, effective_search_title};
use biu_core::lyrics::{
    CachedLyrics, LyricsClient, ensure_romaji_dict, load_cached_lyrics, lyrics_need_romaji_dict,
    populate_romaji, romaji_dict_path, save_cached_lyrics,
};
use biu_core::media_cache::{MediaCache, PreparedAudio, is_oversized_error};
use biu_core::range_stream::{RangeUrlRefresh, RemoteRangeSource};
use biu_core::store::Store;
use biu_core::store_writer::StoreWriter;
use biu_core::updater::{
    UpdateChannel, UpdateCheckResult, UpdateInfo, UpdaterClient, install_and_relaunch,
};
use biu_core::{
    AppSettings, FavFolder, LyricsCandidate, LyricsData, MediaPage, PlayMode, TrackItem,
    TrackSource, UserInfo, VideoInfo,
};
use gpui_kit::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionKind {
    FavFolder,
    Season,
    Series,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    MusicRecommend,
    Search {
        query: String,
    },
    Collection {
        kind: CollectionKind,
        id: u64,
        mid: u64,
        title: String,
    },
    Later,
    History,
    FollowList,
    DynamicFeed,
    UserProfile {
        mid: u64,
        name: String,
    },
    LocalMusic,
    DownloadList,
    Settings,
}

#[derive(Debug, Clone)]
pub enum ActiveModal {
    None,
    Login,
    LyricsSearch,
    FavSelect { track: TrackItem },
    FavFolderEdit { folder: Option<FavFolder> },
    PlaylistDrawer,
    PageList,
}

#[derive(Debug, Clone)]
pub struct ToastMessage {
    pub text: String,
    pub is_error: bool,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(Box<UpdateInfo>),
    Downloading {
        info: Box<UpdateInfo>,
        downloaded: u64,
        total: Option<u64>,
    },
    Installing(Box<UpdateInfo>),
    Error(String),
}

#[derive(Default)]
struct PlaybackRequest {
    id: u64,
    autoplay: Option<bool>,
}

impl PlaybackRequest {
    fn begin(&mut self) -> u64 {
        self.id = self.id.wrapping_add(1);
        self.autoplay = Some(true);
        self.id
    }

    fn invalidate(&mut self) {
        self.id = self.id.wrapping_add(1);
        self.autoplay = None;
    }

    fn finish(&mut self, id: u64) -> Option<bool> {
        if self.id == id {
            self.autoplay.take()
        } else {
            None
        }
    }

    fn set_playing(&mut self, playing: Option<bool>) -> bool {
        if let Some(autoplay) = self.autoplay.as_mut() {
            *autoplay = playing.unwrap_or(!*autoplay);
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LyricsRequestToken {
    playback_id: u64,
    lyrics_id: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoAlignMode {
    Manual,
    Background,
}

#[derive(Default)]
struct AutoAlignMatch {
    matched_duration: Option<f64>,
    match_score: Option<i32>,
}

#[derive(Default)]
struct LoadedLyrics {
    data: LyricsData,
    saved_offset: f64,
    fresh: bool,
    is_manual: bool,
    auto_align_match: Option<AutoAlignMatch>,
}

#[derive(Default)]
struct LyricsRequest {
    id: u64,
    active: Option<LyricsRequestToken>,
    abort: Option<tokio::task::AbortHandle>,
    auto_align: Option<AutoAlignMode>,
    pending_background: Option<AutoAlignMatch>,
}

impl LyricsRequest {
    fn begin(&mut self, playback_id: u64) -> LyricsRequestToken {
        self.cancel();
        let token = LyricsRequestToken {
            playback_id,
            lyrics_id: self.id,
        };
        self.active = Some(token);
        token
    }

    fn begin_auto_align(
        &mut self,
        playback_id: u64,
        mode: AutoAlignMode,
    ) -> Option<LyricsRequestToken> {
        match mode {
            AutoAlignMode::Background if self.active.is_some() => return None,
            AutoAlignMode::Manual if self.auto_align == Some(mode) => return None,
            _ => {}
        }
        let token = self.begin(playback_id);
        self.auto_align = Some(mode);
        Some(token)
    }

    fn set_abort(&mut self, token: LyricsRequestToken, handle: tokio::task::AbortHandle) {
        if self.active == Some(token) {
            self.abort = Some(handle);
        } else {
            handle.abort();
        }
    }

    fn cancel(&mut self) {
        if let Some(handle) = self.abort.take() {
            handle.abort();
        }
        self.active = None;
        self.auto_align = None;
        self.pending_background = None;
        self.id = self.id.wrapping_add(1);
    }

    fn finish(&mut self, token: LyricsRequestToken, current_playback_id: u64) -> bool {
        if current_playback_id == token.playback_id && self.active == Some(token) {
            self.active = None;
            self.abort = None;
            self.auto_align = None;
            true
        } else {
            false
        }
    }
}

fn commit_lyrics_if_active(
    lyrics_request: &mut LyricsRequest,
    token: LyricsRequestToken,
    current_playback_id: u64,
    matches_current_track: bool,
) -> bool {
    lyrics_request.finish(token, current_playback_id) && matches_current_track
}

/// Shared background services (pure Rust, zero UI coupling).
pub struct Services {
    pub rt: tokio::runtime::Runtime,
    pub store: Store,
    /// All store writes issued from the UI thread go through this background writer.
    pub store_writer: StoreWriter,
    pub bili: Arc<BiliClient>,
    pub media_cache: Arc<MediaCache>,
    pub image_cache: Arc<ImageCache>,
    pub lyrics: Arc<LyricsClient>,
    pub updater: Arc<UpdaterClient>,
    pub downloads: Arc<DownloadManager>,
    pub audio: AudioEngine,
    pub media_controls: MediaControlsBridge,
    pub media_control_rx: std::sync::Mutex<std::sync::mpsc::Receiver<MediaControlAction>>,
}

impl Services {
    pub fn new() -> anyhow::Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(16)
            .enable_all()
            .build()?;

        let store = Store::open()?;
        let data_dir = store.directory().to_path_buf();
        let store_writer = StoreWriter::spawn(store.clone());
        // One-time copy of the legacy monolithic lyrics-cache.json into per-key files, then
        // bound the cache. It can take seconds for thousands of entries (one fsync each), so
        // it runs on its own thread rather than holding up the store writer; lookups fall
        // back to the legacy file until it finishes, and an interrupted run resumes next
        // launch. It only creates keys that have no per-key file, under the cache lock.
        {
            let store = store.clone();
            let _ = std::thread::Builder::new()
                .name("biu-lyrics-migrate".into())
                .spawn(move || {
                    use biu_core::lyrics::cache;
                    match cache::migrate_legacy(&store) {
                        Ok(report) if !report.up_to_date => {
                            log::info!("lyrics cache migration: {report:?}")
                        }
                        Ok(_) => {}
                        Err(err) => log::warn!("lyrics cache migration failed: {err:#}"),
                    }
                    match cache::prune(&store, cache::DEFAULT_MAX_ENTRIES) {
                        Ok(0) => {}
                        Ok(n) => {
                            log::info!("lyrics cache: evicted {n} least-recently-used entries")
                        }
                        Err(err) => log::warn!("lyrics cache prune failed: {err:#}"),
                    }
                });
        }
        let cache_root = dirs::cache_dir()
            .unwrap_or_else(|| data_dir.clone())
            .join("com.biu.wood3n");
        let media_cache = Arc::new(MediaCache::new(cache_root.join("audio-cache"))?);
        let image_cache = Arc::new(ImageCache::new(cache_root.join("image-cache"))?);
        let bili = Arc::new(BiliClient::open(&store)?);
        let lyrics = Arc::new(LyricsClient::new()?);
        let updater = Arc::new(UpdaterClient::new()?);
        let downloads = DownloadManager::open(store.clone(), bili.clone())?;
        let audio = AudioEngine::new();

        if let Ok(settings) = store.app_settings()
            && !settings.ffmpeg_path.trim().is_empty()
        {
            audio.set_ffmpeg_path(Some(PathBuf::from(settings.ffmpeg_path.trim())));
        }

        if romaji_dict_path(&data_dir).is_file() {
            let dict_dir = data_dir.clone();
            rt.spawn(async move {
                if let Err(err) = ensure_romaji_dict(dict_dir, None).await {
                    log::warn!("Failed to preload cached romaji dictionary: {err}");
                }
            });
        }

        let (media_controls, media_control_rx) =
            MediaControlsBridge::new(MediaControlsConfig::default());

        Ok(Self {
            rt,
            store,
            store_writer,
            bili,
            media_cache,
            image_cache,
            lyrics,
            updater,
            downloads,
            audio,
            media_controls,
            media_control_rx: std::sync::Mutex::new(media_control_rx),
        })
    }
}

/// Window handles managed by the single-process GPUI app.
#[derive(Default)]
pub struct WindowRegistry {
    pub main: Option<AnyWindowHandle>,
    pub desktop_lyrics: Option<AnyWindowHandle>,
    pub mini_player: Option<AnyWindowHandle>,
}

/// Global reactive state owned by GPUI.
pub struct AppState {
    pub services: Arc<Services>,
    pub windows: WindowRegistry,

    // Navigation & overlays
    pub route: Route,
    pub nav_history: Vec<Route>,
    pub nav_index: usize,
    pub modal: ActiveModal,
    pub is_full_screen: bool,
    pub sidebar_collapsed: bool,

    // Coarse-grained dirty versions so 100ms playback ticks never rebuild page trees
    pub ui_version: u64,
    pub playback_version: u64,
    cover_notify_scheduled: bool,

    // Settings & user
    pub settings: AppSettings,
    pub user: Option<UserInfo>,
    pub created_folders: Vec<FavFolder>,
    pub collected_folders: Vec<FavFolder>,
    pub search_history: Vec<String>,
    pub toast: Option<ToastMessage>,
    pub update_state: UpdateState,
    pub update_banner_dismissed: bool,

    // Playback & queue
    pub queue: PlayQueue,
    pub snapshot: PlaybackSnapshot,
    pub spectrum: [f32; SPECTRUM_BARS],
    pub lyrics: LyricsData,
    pub lyrics_offset_secs: f64,
    pub lyrics_loading: bool,
    pub current_video_pages: Vec<MediaPage>,
    pub current_audio_badge: Option<String>,
    pub current_track_liked: bool,
    playback_request: PlaybackRequest,
    lyrics_request: LyricsRequest,
    pub audio_generation: u64,
    pub active_prepared: Option<PreparedAudio>,
    active_remote_range: Option<Arc<RemoteRangeSource>>,
    active_resolve_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    active_resolve_abort: Option<tokio::task::AbortHandle>,
    pub current_track_audio_path: Option<PathBuf>,
    last_reported_heartbeat_track: Option<String>,
    last_mc_state: Option<PlaybackState>,
    last_mc_track_id: Option<String>,

    // Bounded cover image cache
    pub covers: CoverStore,
}

impl AppState {
    pub fn new(services: Arc<Services>, cx: &mut Context<Self>) -> Self {
        let settings = services.store.app_settings().unwrap_or_default();
        let sidebar_collapsed = settings.side_menu_collapsed;
        let search_history = load_search_history(&services.store);
        let snapshot = services.audio.snapshot();

        let mut queue = PlayQueue::default();
        if let Ok(val) = services.store.read("play-queue") {
            if let Some(items_val) = val.get("items")
                && let Ok(items) = serde_json::from_value::<Vec<TrackItem>>(items_val.clone())
            {
                let start = val.get("currentIndex").and_then(|v| v.as_u64());
                queue.set_queue(items, start.unwrap_or(0) as usize);
            }
            if let Some(id) = val.get("nextId").and_then(|v| v.as_str()) {
                queue.set_next_id(id);
            }
            if let Some(mode_val) = val.get("mode")
                && let Ok(mode) = serde_json::from_value::<PlayMode>(mode_val.clone())
            {
                queue.set_mode(mode);
            }
        }

        let state = Self {
            services,
            windows: WindowRegistry::default(),
            route: Route::MusicRecommend,
            nav_history: vec![Route::MusicRecommend],
            nav_index: 0,
            modal: ActiveModal::None,
            is_full_screen: false,
            sidebar_collapsed,
            ui_version: 1,
            playback_version: 1,
            cover_notify_scheduled: false,
            settings,
            user: None,
            created_folders: Vec::new(),
            collected_folders: Vec::new(),
            search_history,
            toast: None,
            update_state: UpdateState::Idle,
            update_banner_dismissed: false,
            queue,
            snapshot,
            spectrum: [0.0; SPECTRUM_BARS],
            lyrics: LyricsData::default(),
            lyrics_offset_secs: 0.0,
            lyrics_loading: false,
            current_video_pages: Vec::new(),
            current_audio_badge: None,
            current_track_liked: false,
            playback_request: PlaybackRequest::default(),
            lyrics_request: LyricsRequest::default(),
            audio_generation: 0,
            active_prepared: None,
            active_remote_range: None,
            active_resolve_cancel: None,
            active_resolve_abort: None,
            current_track_audio_path: None,
            last_reported_heartbeat_track: None,
            last_mc_state: None,
            last_mc_track_id: None,
            covers: CoverStore::default(),
        };

        state.start_background_loops(cx);
        state
    }

    pub fn palette(&self, window: &Window) -> BiuPalette {
        let system_dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        BiuPalette::from_settings(
            &self.settings.theme_mode,
            &self.settings.primary_color,
            self.settings.border_radius,
            system_dark,
        )
    }

    pub fn current_track(&self) -> Option<&TrackItem> {
        self.queue.current()
    }

    pub fn notify_ui(&mut self, cx: &mut Context<Self>) {
        self.ui_version = self.ui_version.wrapping_add(1);
        self.playback_version = self.playback_version.wrapping_add(1);
        cx.notify();
    }

    pub fn notify_playback(&mut self, cx: &mut Context<Self>) {
        self.playback_version = self.playback_version.wrapping_add(1);
        cx.notify();
    }

    pub fn covers_version(&self) -> u64 {
        self.covers.version()
    }

    fn schedule_cover_notify(&mut self, cx: &mut Context<Self>) {
        if self.cover_notify_scheduled {
            return;
        }
        self.cover_notify_scheduled = true;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor()
                .timer(Duration::from_millis(45))
                .await;
            let _ = this.update(cx, |state, cx| {
                state.cover_notify_scheduled = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_pinned_covers(&mut self) {
        let mut keys = Vec::new();
        if let Some(track) = self.queue.current()
            && !track.cover.is_empty()
        {
            keys.push(CoverKey::thumb(track.cover.clone(), ThumbSize::Tiny));
            keys.push(CoverKey::thumb(track.cover.clone(), ThumbSize::Card));
            keys.push(CoverKey::thumb(track.cover.clone(), ThumbSize::Cover));
            keys.push(CoverKey::blurred(track.cover.clone()));
        }
        if let Some(ref u) = self.user
            && !u.face.is_empty()
        {
            keys.push(CoverKey::thumb(u.face.clone(), ThumbSize::Avatar));
        }
        self.covers.set_pinned(keys);
    }

    pub fn can_go_back(&self) -> bool {
        self.nav_index > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.nav_index + 1 < self.nav_history.len()
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if self.nav_index == 0 {
            return;
        }
        self.nav_index -= 1;
        self.route = self.nav_history[self.nav_index].clone();
        if self.is_full_screen {
            self.is_full_screen = false;
            self.services.audio.set_waveform_enabled(false);
        }
        self.notify_ui(cx);
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        if self.nav_index + 1 >= self.nav_history.len() {
            return;
        }
        self.nav_index += 1;
        self.route = self.nav_history[self.nav_index].clone();
        if self.is_full_screen {
            self.is_full_screen = false;
            self.services.audio.set_waveform_enabled(false);
        }
        self.notify_ui(cx);
    }

    pub fn navigate(&mut self, route: Route, cx: &mut Context<Self>) {
        if let Route::Search { ref query } = route {
            let trimmed = query.trim();
            if !trimmed.is_empty() {
                self.push_search_history(trimmed.to_string());
            }
        }
        if self.route != route {
            self.nav_history.truncate(self.nav_index + 1);
            self.nav_history.push(route.clone());
            if self.nav_history.len() > 50 {
                self.nav_history.remove(0);
            }
            self.nav_index = self.nav_history.len().saturating_sub(1);
        }
        self.route = route;
        if self.is_full_screen {
            self.is_full_screen = false;
            self.services.audio.set_waveform_enabled(false);
        }
        self.notify_ui(cx);
    }

    pub fn open_modal(&mut self, modal: ActiveModal, cx: &mut Context<Self>) {
        self.modal = modal;
        self.notify_ui(cx);
    }

    pub fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.modal = ActiveModal::None;
        self.notify_ui(cx);
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let collapsed = self.sidebar_collapsed;
        self.update_settings(move |s| s.side_menu_collapsed = collapsed, cx);
    }

    pub fn toggle_full_screen(&mut self, cx: &mut Context<Self>) {
        self.is_full_screen = !self.is_full_screen;
        self.services
            .audio
            .set_waveform_enabled(self.is_full_screen);
        if self.is_full_screen
            && let Some(track) = self.current_track().cloned()
            && !track.cover.is_empty()
        {
            self.ensure_cover(&track.cover, ThumbSize::Cover, false, cx);
            self.ensure_cover(&track.cover, ThumbSize::BlurBg, true, cx);
        }
        self.notify_ui(cx);
    }

    pub fn show_toast(&mut self, text: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.toast = Some(ToastMessage {
            text: text.into(),
            is_error,
            expires_at: Instant::now() + Duration::from_secs(3),
        });
        self.notify_ui(cx);
    }

    pub fn update_settings(&mut self, f: impl FnOnce(&mut AppSettings), cx: &mut Context<Self>) {
        let prev_proxy = self.settings.proxy_settings.clone();
        let prev_ffmpeg = self.settings.ffmpeg_path.clone();
        let prev_auto_align = self.settings.auto_voiceprint_align;
        f(&mut self.settings);
        let _ = self.services.store_writer.merge(
            "app-settings",
            serde_json::json!({ "appSettings": &self.settings }),
        );
        if self.settings.proxy_settings != prev_proxy {
            let _ = self
                .services
                .bili
                .update_proxy(Some(self.settings.proxy_settings.clone()));
        }
        if self.settings.ffmpeg_path != prev_ffmpeg {
            let p = self.settings.ffmpeg_path.trim();
            self.services
                .audio
                .set_ffmpeg_path((!p.is_empty()).then(|| PathBuf::from(p)));
        }
        if self.settings.auto_voiceprint_align != prev_auto_align {
            if self.settings.auto_voiceprint_align {
                self.maybe_trigger_auto_voiceprint_align(cx);
            } else if self.lyrics_request.auto_align == Some(AutoAlignMode::Background) {
                self.lyrics_request.cancel();
            }
        }
        self.notify_ui(cx);
    }

    pub fn push_search_history(&mut self, term: String) {
        self.search_history.retain(|s| s != &term);
        self.search_history.insert(0, term);
        self.search_history.truncate(20);
        let _ = self.services.store_writer.merge(
            "search-history",
            serde_json::json!({ "items": self.search_history }),
        );
    }

    pub fn remove_search_history(&mut self, term: &str, cx: &mut Context<Self>) {
        let before = self.search_history.len();
        self.search_history.retain(|s| s != term);
        if self.search_history.len() != before {
            let _ = self.services.store_writer.merge(
                "search-history",
                serde_json::json!({ "items": self.search_history }),
            );
            self.notify_ui(cx);
        }
    }

    pub fn clear_search_history(&mut self, cx: &mut Context<Self>) {
        self.search_history.clear();
        let _ = self
            .services
            .store_writer
            .merge("search-history", serde_json::json!({ "items": [] }));
        self.notify_ui(cx);
    }

    pub fn persist_queue(&self) {
        let val = serde_json::json!({
            "items": self.queue.items(),
            "currentIndex": self.queue.current_index(),
            "nextId": self.queue.next_id(),
            "mode": self.queue.mode(),
        });
        // Coalesced on the writer thread: rapid next/prev produce one write of the final
        // snapshot and never block a frame.
        let _ = self.services.store_writer.merge("play-queue", val);
    }

    /// Persist a lyrics cache entry off the UI thread (ordered per key).
    fn queue_lyrics_save(&self, key: &str, cached: CachedLyrics, manual: bool) {
        if key.is_empty() {
            return;
        }
        let key = key.to_owned();
        self.services
            .store_writer
            .submit(lyrics_write_target(&key), move |store| {
                save_cached_lyrics(store, &key, &cached, manual)
            });
    }

    pub fn refresh_user_and_folders(&mut self, cx: &mut Context<Self>) {
        let services = self.services.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let handle = services.rt.spawn({
                let services = services.clone();
                async move {
                    services.bili.inject_auth_cookies().await;
                    let nav = services.bili.get_nav().await.ok();
                    let (created, collected) = if let Some(ref u) = nav {
                        if u.is_login && u.mid > 0 {
                            let c1 = services
                                .bili
                                .get_created_fav_folders(u.mid)
                                .await
                                .unwrap_or_default();
                            let c2 = services
                                .bili
                                .get_collected_fav_folders(u.mid, 1)
                                .await
                                .map(|p| p.items)
                                .unwrap_or_default();
                            (c1, c2)
                        } else {
                            (Vec::new(), Vec::new())
                        }
                    } else {
                        (Vec::new(), Vec::new())
                    };
                    (nav, created, collected)
                }
            });

            if let Ok((nav, created, collected)) = handle.await {
                let _ = this.update(cx, |state, cx| {
                    state.user = nav.filter(|u| u.is_login);
                    state.created_folders = created;
                    state.collected_folders = collected;
                    state.sync_pinned_covers();
                    if let Some(face) = state.user.as_ref().map(|u| u.face.clone())
                        && !face.is_empty()
                    {
                        state.ensure_cover(&face, ThumbSize::Avatar, false, cx);
                    }
                    state.notify_ui(cx);
                });
            }
        })
        .detach();
    }

    /// Clear all cached cover textures and explicitly release them from GPUI's GPU sprite atlas.
    pub fn clear_covers(&mut self, cx: &mut Context<Self>) {
        let dropped = self.covers.clear();
        for img in dropped {
            cx.drop_image(img, None);
        }
    }

    /// Ensure a cover image is loaded into the bounded GPU `CoverStore`.
    pub fn ensure_cover(
        &mut self,
        url: &str,
        size: ThumbSize,
        blurred: bool,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        if url.trim().is_empty() {
            return None;
        }
        let key = if blurred {
            CoverKey::blurred(url)
        } else {
            CoverKey::thumb(url, size)
        };
        if let Some(img) = self.covers.get(&key) {
            self.covers.touch(&key);
            return Some(img);
        }
        if !self.covers.should_fetch(&key) {
            return None;
        }
        self.covers.mark_in_flight(key.clone());
        let epoch = self.covers.clear_epoch();
        let services = self.services.clone();
        let url_owned = url.to_string();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = services
                .rt
                .spawn({
                    let cache = services.image_cache.clone();
                    async move { fetch_render_image(&cache, &url_owned, size, blurred).await }
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                match res {
                    Ok(Ok(img)) => {
                        let evicted = state.covers.insert(epoch, key, img);
                        for old in evicted {
                            cx.drop_image(old, None);
                        }
                        // Coalesce burst cover arrivals into a single UI repaint (~22Hz max)
                        // instead of rebuilding the entire page tree per thumbnail.
                        state.schedule_cover_notify(cx);
                    }
                    _ => state.covers.mark_failed(epoch, &key),
                }
            });
        })
        .detach();
        None
    }

    /// Prefetch a batch of covers without blocking rendering.
    pub fn prefetch_covers(
        &mut self,
        items: impl IntoIterator<Item = (String, ThumbSize)>,
        cx: &mut Context<Self>,
    ) {
        for (url, size) in items {
            if !url.is_empty() {
                self.ensure_cover(&url, size, false, cx);
            }
        }
    }

    pub fn play_queue(
        &mut self,
        tracks: Vec<TrackItem>,
        start_index: usize,
        cx: &mut Context<Self>,
    ) {
        if tracks.is_empty() {
            return;
        }
        let idx = start_index.min(tracks.len().saturating_sub(1));
        self.queue.set_queue(tracks, idx);
        self.persist_queue();
        if let Some(track) = self.queue.current().cloned() {
            self.start_playback_for_track(track, cx);
        }
    }

    pub fn play_track(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        let track = self.queue.play_or_insert(track).clone();
        self.persist_queue();
        self.start_playback_for_track(track, cx);
    }

    pub fn play_next(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        if self.queue.is_empty() {
            self.play_track(track, cx);
            return;
        }
        self.queue.insert_next(track);
        self.persist_queue();
        self.show_toast("已添加到下一首播放", false, cx);
    }

    pub fn append_to_queue(&mut self, tracks: Vec<TrackItem>, cx: &mut Context<Self>) {
        let count = tracks.len();
        if count == 0 {
            return;
        }
        self.queue.append(tracks);
        self.persist_queue();
        self.show_toast(format!("已加入播放列表 ({count})"), false, cx);
    }

    pub fn jump_to_queue_index(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(track) = self.queue.jump_to(idx).cloned() {
            self.persist_queue();
            self.start_playback_for_track(track, cx);
        }
    }

    pub fn remove_from_queue(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(removed) = self.queue.remove(idx) else {
            return;
        };
        self.persist_queue();
        if removed.was_current {
            if let Some(next) = self.queue.current().cloned() {
                self.start_playback_for_track(next, cx);
            } else {
                self.invalidate_active_playback();
            }
        }
        self.notify_ui(cx);
    }

    pub fn clear_queue(&mut self, cx: &mut Context<Self>) {
        self.queue.clear();
        self.invalidate_active_playback();
        self.persist_queue();
        self.notify_ui(cx);
    }

    fn cancel_active_resolve(&mut self) {
        if let Some(cancel) = self.active_resolve_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        if let Some(handle) = self.active_resolve_abort.take() {
            handle.abort();
        }
    }

    fn invalidate_active_playback(&mut self) {
        self.stop_playback();
        self.lyrics = LyricsData::default();
        self.lyrics_offset_secs = 0.0;
        self.lyrics_loading = false;
        self.current_video_pages.clear();
        self.current_audio_badge = None;
        self.current_track_liked = false;
    }

    fn stop_playback(&mut self) {
        self.playback_request.invalidate();
        self.lyrics_request.cancel();
        self.stop_audio();
        self.refresh_playback_snapshot();
        self.lyrics_loading = false;
        self.services.media_controls.set_stopped();
        self.last_mc_state = Some(PlaybackState::Stopped);
    }

    fn stop_audio(&mut self) {
        // Stop the consumer before aborting its streaming cache fill.
        self.cancel_active_resolve();
        self.audio_generation = 0;
        self.services.audio.stop();
        if let Some(prev) = self.active_prepared.take() {
            prev.abort();
        }
        if let Some(remote) = self.active_remote_range.take() {
            remote.abort();
        }
        self.current_track_audio_path = None;
    }

    pub fn dismiss_update_banner(&mut self, cx: &mut Context<Self>) {
        self.update_banner_dismissed = true;
        self.notify_ui(cx);
    }

    pub fn schedule_startup_update_check(&mut self, cx: &mut Context<Self>) {
        if !self.settings.auto_check_update {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let _ = this.update(cx, |state, cx| {
                if state.settings.auto_check_update {
                    state.check_for_updates(true, cx);
                }
            });
        })
        .detach();
    }

    pub fn check_for_updates(&mut self, silent: bool, cx: &mut Context<Self>) {
        if matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading { .. } | UpdateState::Installing(_)
        ) {
            return;
        }
        let channel = UpdateChannel::from_str_lossy(&self.settings.update_channel);
        self.update_state = UpdateState::Checking;
        self.update_banner_dismissed = false;
        self.notify_ui(cx);

        let services = self.services.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = services
                .rt
                .spawn({
                    let updater = services.updater.clone();
                    async move {
                        updater
                            .check(crate::APP_VERSION, crate::BUILD_COMMIT, channel)
                            .await
                    }
                })
                .await;

            let _ = this.update(cx, |state, cx| match res {
                Ok(Ok(UpdateCheckResult::Available(info))) => {
                    let ver = info.version.clone();
                    let label = info.channel.label();
                    state.update_state = UpdateState::Available(info);
                    if !silent {
                        state.show_toast(format!("发现新版本 v{ver}（{label}）"), false, cx);
                    }
                    state.notify_ui(cx);
                }
                Ok(Ok(UpdateCheckResult::UpToDate)) => {
                    state.update_state = UpdateState::UpToDate;
                    if !silent {
                        state.show_toast("当前已是最新版本", false, cx);
                    }
                    state.notify_ui(cx);
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    state.update_state = if silent {
                        UpdateState::Idle
                    } else {
                        UpdateState::Error(msg.clone())
                    };
                    if !silent {
                        state.show_toast(format!("检查更新失败: {msg}"), true, cx);
                    }
                    state.notify_ui(cx);
                }
                Err(err) => {
                    state.update_state = if silent {
                        UpdateState::Idle
                    } else {
                        UpdateState::Error(err.to_string())
                    };
                    if !silent {
                        state.show_toast(format!("检查更新异常: {err}"), true, cx);
                    }
                    state.notify_ui(cx);
                }
            });
        })
        .detach();
    }

    pub fn download_and_install_update(&mut self, cx: &mut Context<Self>) {
        let info = match &self.update_state {
            UpdateState::Available(info) => info.clone(),
            _ => return,
        };
        self.update_banner_dismissed = false;
        self.update_state = UpdateState::Downloading {
            info: info.clone(),
            downloaded: 0,
            total: info.asset.size,
        };
        self.show_toast(format!("正在后台下载 Biu v{}…", info.version), false, cx);
        self.notify_ui(cx);

        let services = self.services.clone();
        let staging_dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("com.biu.wood3n")
            .join("updates");

        let progress_downloaded = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let progress_total = Arc::new(std::sync::atomic::AtomicU64::new(
            info.asset.size.unwrap_or(0),
        ));
        let progress_done = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let pd_poll = progress_downloaded.clone();
        let pt_poll = progress_total.clone();
        let done_poll = progress_done.clone();
        let info_poll = info.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            while !done_poll.load(std::sync::atomic::Ordering::Acquire) {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let dl = pd_poll.load(std::sync::atomic::Ordering::Acquire);
                let tot = pt_poll.load(std::sync::atomic::Ordering::Acquire);
                let ok = this.update(cx, |state, cx| {
                    if matches!(state.update_state, UpdateState::Downloading { .. }) {
                        state.update_state = UpdateState::Downloading {
                            info: info_poll.clone(),
                            downloaded: dl,
                            total: (tot > 0).then_some(tot),
                        };
                        state.notify_ui(cx);
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let pd = progress_downloaded.clone();
            let pt = progress_total.clone();
            let dl_res = services
                .rt
                .spawn({
                    let updater = services.updater.clone();
                    let info_dl = info.clone();
                    async move {
                        updater
                            .download_update(&info_dl, &staging_dir, move |downloaded, total| {
                                pd.store(downloaded, std::sync::atomic::Ordering::Release);
                                if let Some(t) = total {
                                    pt.store(t, std::sync::atomic::Ordering::Release);
                                }
                            })
                            .await
                    }
                })
                .await;
            progress_done.store(true, std::sync::atomic::Ordering::Release);

            match dl_res {
                Ok(Ok(archive_path)) => {
                    let _ = this.update(cx, |state, cx| {
                        state.update_state = UpdateState::Installing(info.clone());
                        state.show_toast("校验通过，正在自动替换并重启…", false, cx);
                        state.notify_ui(cx);
                    });
                    let install_res = services
                        .rt
                        .spawn_blocking(move || install_and_relaunch(&archive_path))
                        .await;
                    let _ = this.update(cx, |state, cx| match install_res {
                        Ok(Ok(())) => {
                            cx.quit();
                        }
                        Ok(Err(err)) => {
                            let msg = err.to_string();
                            state.update_state = UpdateState::Available(info);
                            state.show_toast(format!("安装更新失败: {msg}"), true, cx);
                            state.notify_ui(cx);
                        }
                        Err(err) => {
                            state.update_state = UpdateState::Available(info);
                            state.show_toast(format!("安装任务异常: {err}"), true, cx);
                            state.notify_ui(cx);
                        }
                    });
                }
                Ok(Err(err)) => {
                    let _ = this.update(cx, |state, cx| {
                        let msg = err.to_string();
                        state.update_state = UpdateState::Available(info);
                        state.show_toast(format!("下载更新失败: {msg}"), true, cx);
                        state.notify_ui(cx);
                    });
                }
                Err(err) => {
                    let _ = this.update(cx, |state, cx| {
                        state.update_state = UpdateState::Available(info);
                        state.show_toast(format!("下载任务异常: {err}"), true, cx);
                        state.notify_ui(cx);
                    });
                }
            }
        })
        .detach();
    }

    pub fn open_track_in_bilibili(&mut self, track: &TrackItem, cx: &mut Context<Self>) {
        let url = match &track.source {
            TrackSource::BiliVideo { bvid, .. } if !bvid.is_empty() => {
                format!("https://www.bilibili.com/video/{bvid}")
            }
            TrackSource::BiliAudio { sid } if *sid > 0 => {
                format!("https://www.bilibili.com/audio/au{sid}")
            }
            _ => {
                self.show_toast("本地文件没有 B 站链接", false, cx);
                return;
            }
        };
        if let Err(err) = open::that_detached(&url) {
            self.show_toast(format!("打开浏览器失败: {err}"), true, cx);
        }
    }

    pub fn adjust_lyrics_offset(&mut self, delta: f64, cx: &mut Context<Self>) {
        let next = if delta == 0.0 {
            0.0
        } else {
            ((self.lyrics_offset_secs + delta) * 10.0).round() / 10.0
        };
        self.lyrics_offset_secs = next.clamp(-30.0, 30.0);
        // Cancel any in-flight lyrics/alignment task so it cannot overwrite the manual offset
        // in UI state or on disk.
        self.lyrics_request.cancel();
        self.lyrics_loading = false;
        if let Some(track) = self.current_track()
            && !self.lyrics.lines.is_empty()
        {
            let (primary_key, _) = lyrics_cache_keys(track);
            let cached =
                lyrics_data_to_cached(&self.lyrics, self.lyrics_offset_secs * 1000.0, true);
            self.queue_lyrics_save(&primary_key, cached, true);
        }
        self.show_toast(
            format!("歌词偏移 {:+.1}s（已保存）", self.lyrics_offset_secs),
            false,
            cx,
        );
        self.notify_playback(cx);
    }

    pub fn switch_video_part(&mut self, page: &MediaPage, cx: &mut Context<Self>) {
        let Some(current) = self.current_track().cloned() else {
            return;
        };
        let TrackSource::BiliVideo { bvid, aid, .. } = &current.source else {
            return;
        };
        let part_track = TrackItem {
            id: format!("{bvid}:{}", page.cid),
            title: current.title.clone(),
            artist: current.artist.clone(),
            artist_mid: current.artist_mid,
            cover: current.cover.clone(),
            duration_secs: if page.duration > 0.0 {
                page.duration
            } else {
                current.duration_secs
            },
            source: TrackSource::BiliVideo {
                bvid: bvid.clone(),
                aid: *aid,
                cid: page.cid,
                part_title: (!page.part.is_empty()).then(|| page.part.clone()),
            },
        };
        self.play_track(part_track, cx);
    }

    pub fn queue_all_video_parts(&mut self, cx: &mut Context<Self>) {
        let Some(current) = self.current_track().cloned() else {
            return;
        };
        let TrackSource::BiliVideo { bvid, aid, .. } = &current.source else {
            return;
        };
        if self.current_video_pages.is_empty() {
            return;
        }
        let tracks: Vec<TrackItem> = self
            .current_video_pages
            .iter()
            .map(|page| TrackItem {
                id: format!("{bvid}:{}", page.cid),
                title: if page.part.is_empty() {
                    format!("{} · P{}", current.title, page.page)
                } else {
                    format!("{} · P{} {}", current.title, page.page, page.part)
                },
                artist: current.artist.clone(),
                artist_mid: current.artist_mid,
                cover: current.cover.clone(),
                duration_secs: page.duration,
                source: TrackSource::BiliVideo {
                    bvid: bvid.clone(),
                    aid: *aid,
                    cid: page.cid,
                    part_title: (!page.part.is_empty()).then(|| page.part.clone()),
                },
            })
            .collect();
        self.append_to_queue(tracks, cx);
    }

    pub fn toggle_like_current_track(&mut self, cx: &mut Context<Self>) {
        if self.user.is_none() {
            self.open_modal(ActiveModal::Login, cx);
            return;
        }
        let Some(TrackSource::BiliVideo { bvid, .. }) =
            self.current_track().map(|t| t.source.clone())
        else {
            return;
        };
        let target_like = !self.current_track_liked;
        self.current_track_liked = target_like;
        self.notify_ui(cx);

        let services = self.services.clone();
        let expected_bvid = bvid.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = services
                .rt
                .spawn({
                    let bili = services.bili.clone();
                    async move { bili.archive_like(&bvid, target_like).await }
                })
                .await;
            let _ = this.update(cx, |state, cx| {
                let same = matches!(
                    state.current_track().map(|t| &t.source),
                    Some(TrackSource::BiliVideo { bvid, .. }) if bvid == &expected_bvid
                );
                if !same {
                    return;
                }
                match res {
                    Ok(Ok(())) => {
                        state.show_toast(
                            if target_like {
                                "已点赞"
                            } else {
                                "已取消点赞"
                            },
                            false,
                            cx,
                        );
                    }
                    Ok(Err(e)) => {
                        state.current_track_liked = !target_like;
                        state.show_toast(format!("点赞失败: {e}"), true, cx);
                    }
                    Err(e) => {
                        state.current_track_liked = !target_like;
                        state.show_toast(format!("点赞任务异常: {e}"), true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        self.set_playing(None, cx);
    }

    fn set_playing(&mut self, playing: Option<bool>, cx: &mut Context<Self>) {
        if self.playback_request.set_playing(playing) {
            self.refresh_playback_snapshot();
            self.notify_ui(cx);
            return;
        }
        if playing != Some(false)
            && (self.audio_generation == 0
                || self.services.audio.snapshot().state == PlaybackState::Error)
        {
            if let Some(track) = self.queue.current().cloned() {
                self.start_playback_for_track(track, cx);
            }
            return;
        }
        match playing {
            Some(true) => self.services.audio.resume(),
            Some(false) => self.services.audio.pause(),
            None => self.services.audio.toggle_play(),
        }
        self.refresh_playback_snapshot();
        self.notify_ui(cx);
    }

    pub fn next_track(&mut self, auto_advance: bool, cx: &mut Context<Self>) {
        if let Some(track) = self.queue.next_track(auto_advance).cloned() {
            self.persist_queue();
            self.start_playback_for_track(track, cx);
        } else {
            self.stop_playback();
            self.notify_ui(cx);
        }
    }

    pub fn prev_track(&mut self, cx: &mut Context<Self>) {
        if let Some(track) = self.queue.prev_track().cloned() {
            self.persist_queue();
            self.start_playback_for_track(track, cx);
        }
    }

    pub fn seek(&mut self, secs: f64, cx: &mut Context<Self>) {
        let target = secs.max(0.0);
        self.services.audio.seek(target);
        self.refresh_playback_snapshot();
        let playing = self.snapshot.state == PlaybackState::Playing;
        self.services.media_controls.set_playback(playing, target);
        self.notify_playback(cx);
    }

    pub fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.services.audio.set_volume(volume.clamp(0.0, 1.0));
        self.refresh_playback_snapshot();
        self.notify_playback(cx);
    }

    pub fn adjust_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (self.snapshot.volume + delta).clamp(0.0, 1.0);
        self.set_volume(next, cx);
    }

    pub fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.services.audio.set_muted(!self.snapshot.muted);
        self.refresh_playback_snapshot();
        self.notify_playback(cx);
    }

    pub fn set_rate(&mut self, rate: f32, cx: &mut Context<Self>) {
        self.services.audio.set_rate(rate.clamp(0.5, 2.0));
        self.refresh_playback_snapshot();
        self.notify_playback(cx);
    }

    pub fn toggle_play_mode(&mut self, cx: &mut Context<Self>) {
        self.queue.toggle_mode();
        self.persist_queue();
        self.notify_ui(cx);
    }

    pub fn queue_download(
        &mut self,
        track: TrackItem,
        format: DownloadFormat,
        cx: &mut Context<Self>,
    ) {
        let title = track.title.clone();
        match self.services.downloads.queue(track, format) {
            Ok(_) => self.show_toast(format!("已加入下载队列: {title}"), false, cx),
            Err(err) => self.show_toast(format!("下载失败: {err}"), true, cx),
        }
    }

    pub fn start_playback_for_track(&mut self, track: TrackItem, cx: &mut Context<Self>) {
        self.stop_audio();
        self.lyrics_request.cancel();
        let req_id = self.playback_request.begin();
        self.refresh_playback_snapshot();
        self.last_reported_heartbeat_track = None;
        self.lyrics = LyricsData::default();
        self.lyrics_offset_secs = 0.0;
        self.lyrics_loading = true;
        self.current_audio_badge = None;
        self.current_track_liked = false;
        if !matches!(&track.source, TrackSource::BiliVideo { cid, .. }
            if *cid > 0 && self.current_video_pages.iter().any(|page| page.cid == *cid))
        {
            self.current_video_pages.clear();
        }

        self.sync_pinned_covers();
        if !track.cover.is_empty() {
            self.ensure_cover(&track.cover, ThumbSize::Tiny, false, cx);
            if self.is_full_screen {
                self.ensure_cover(&track.cover, ThumbSize::Cover, false, cx);
                self.ensure_cover(&track.cover, ThumbSize::BlurBg, true, cx);
            }
        }

        let needs_video = matches!(track.source, TrackSource::BiliVideo { cid: 0, .. });
        if !needs_video {
            self.load_lyrics_for_track(&track, req_id, false, cx);
        }

        if let TrackSource::BiliVideo { ref bvid, .. } = track.source
            && !bvid.is_empty()
            && (!needs_video || self.user.is_some())
        {
            let services_meta = self.services.clone();
            let bvid_owned = bvid.clone();
            let logged_in = self.user.is_some();
            cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                let res = services_meta
                    .rt
                    .spawn({
                        let bili = services_meta.bili.clone();
                        let bvid = bvid_owned.clone();
                        async move {
                            let pages = if needs_video {
                                None
                            } else {
                                bili.get_video_pagelist(&bvid).await.ok()
                            };
                            let liked = if logged_in {
                                bili.archive_has_like(&bvid).await.unwrap_or(false)
                            } else {
                                false
                            };
                            (pages, liked)
                        }
                    })
                    .await;
                if let Ok((pages, liked)) = res {
                    let _ = this.update(cx, |state, cx| {
                        if state.playback_request.id != req_id {
                            return;
                        }
                        if let Some(pages) = pages {
                            state.current_video_pages = pages;
                        }
                        state.current_track_liked = liked;
                        state.notify_ui(cx);
                    });
                }
            })
            .detach();
        }

        let services = self.services.clone();
        let quality = self.settings.audio_quality;
        let report_history = self.settings.report_play_history;
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (video_tx, video_rx) = tokio::sync::oneshot::channel();
        let resolve_handle = services.rt.spawn({
            let services = services.clone();
            let track = track.clone();
            let cancel = cancel.clone();
            async move {
                let track = if let TrackSource::BiliVideo { bvid, cid: 0, .. } = &track.source {
                    let video = services.bili.get_video_view(bvid).await?;
                    let tracks = resolved_video_tracks(&track, &video)?;
                    let mut first = tracks[0].clone();
                    first.id.clone_from(&track.id);
                    let _ = video_tx.send((video.pages, tracks));
                    first
                } else {
                    drop(video_tx);
                    track
                };
                resolve_audio_source(&services, &track, quality, report_history, cancel).await
            }
        });
        self.active_resolve_cancel = Some(cancel.clone());
        self.active_resolve_abort = Some(resolve_handle.abort_handle());

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            if let Ok((pages, tracks)) = video_rx.await {
                let _ = this.update(cx, |state, cx| {
                    if state.playback_request.id == req_id
                        && let Some(current) =
                            state.queue.expand_current_video(&track.id, tracks).cloned()
                    {
                        state.current_video_pages = pages;
                        state.persist_queue();
                        state.load_lyrics_for_track(&current, req_id, false, cx);
                        state.notify_ui(cx);
                    }
                });
            }
            let resolve_res = resolve_handle.await;

            let _ = this.update(cx, |state, cx| {
                let Some(autoplay) = state.playback_request.finish(req_id) else {
                    if let Ok(Ok(resolved)) = resolve_res {
                        resolved.abort();
                    }
                    return;
                };
                state.active_resolve_cancel = None;
                state.active_resolve_abort = None;
                match resolve_res {
                    Ok(Ok(resolved)) => {
                        if let AudioSource::RemoteRange(remote) = &resolved.source {
                            state.active_remote_range = Some(remote.clone());
                        }
                        state.active_prepared = resolved.prepared;
                        state.current_track_audio_path = resolved.file_path;
                        state.current_audio_badge = resolved.audio_badge;
                        let audio_gen = if autoplay {
                            state.services.audio.play(resolved.source, 0.0)
                        } else {
                            state.services.audio.play_paused(resolved.source, 0.0)
                        };
                        state.audio_generation = audio_gen;
                        if let Some(current) = state.current_track().cloned() {
                            state.update_os_media_metadata(&current);
                        }
                        state.maybe_trigger_auto_voiceprint_align(cx);
                    }
                    Ok(Err(err)) => {
                        if !cancel.load(std::sync::atomic::Ordering::Acquire) {
                            state.show_toast(
                                format!("无法播放《{}》: {err}", track.title),
                                true,
                                cx,
                            );
                        }
                    }
                    Err(err) if err.is_cancelled() => {}
                    Err(err) => {
                        state.show_toast(format!("播放任务异常: {err}"), true, cx);
                    }
                }
                if needs_video
                    && state
                        .current_track()
                        .is_some_and(|t| matches!(t.source, TrackSource::BiliVideo { cid: 0, .. }))
                {
                    state.lyrics_loading = false;
                }
                state.refresh_playback_snapshot();
                state.notify_ui(cx);
            });
        })
        .detach();
        self.notify_ui(cx);
    }

    fn load_lyrics_for_track(
        &mut self,
        track: &TrackItem,
        req_id: u64,
        force_rematch: bool,
        cx: &mut Context<Self>,
    ) {
        let services = self.services.clone();
        let track_owned = track.clone();
        let track_id = track.id.clone();
        let (primary_key, legacy_key) = lyrics_cache_keys(track);
        let duration_hint = (self.snapshot.duration_secs > 0.0)
            .then_some(self.snapshot.duration_secs)
            .or_else(|| (track.duration_secs > 0.0).then_some(track.duration_secs));
        let token = self.lyrics_request.begin(req_id);
        let handle = services.rt.spawn({
            let services = services.clone();
            let primary_key = primary_key.clone();
            async move {
                if !force_rematch {
                    for key in std::iter::once(primary_key.as_str()).chain(legacy_key.as_deref()) {
                        // Read-your-writes: wait only for a queued save of this key.
                        services
                            .store_writer
                            .flush_target(&lyrics_write_target(key));
                        if let Ok(Some(cached)) = load_cached_lyrics(&services.store, key)
                            && is_usable_cached_lyrics(&cached)
                        {
                            let is_manual = cached
                                .extra
                                .get("manual")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let protected = is_protected_cached_lyrics(&cached);
                            let saved_offset = (cached.offset / 1000.0).clamp(-30.0, 30.0);
                            let mut raw = cached;
                            raw.offset = 0.0;
                            let data = raw.data();
                            if !data.lines.is_empty() {
                                return LoadedLyrics {
                                    data,
                                    saved_offset,
                                    is_manual,
                                    auto_align_match: (!protected).then(AutoAlignMatch::default),
                                    ..LoadedLyrics::default()
                                };
                            }
                        }
                    }
                }

                if let Some(matched) = auto_match_lyrics(
                    &services.lyrics,
                    Some(&services.bili),
                    &track_owned,
                    duration_hint,
                )
                .await
                {
                    let allow_background = !force_rematch
                        && !is_protected_lyrics_source(matched.lyrics.source.as_deref());
                    return LoadedLyrics {
                        data: matched.lyrics,
                        fresh: true,
                        auto_align_match: allow_background.then(|| AutoAlignMatch {
                            matched_duration: matched
                                .matched_candidate
                                .and_then(|c| c.duration_secs),
                            match_score: Some(matched.score),
                        }),
                        ..LoadedLyrics::default()
                    };
                }
                LoadedLyrics {
                    fresh: true,
                    auto_align_match: (!force_rematch).then(AutoAlignMatch::default),
                    ..LoadedLyrics::default()
                }
            }
        });
        self.lyrics_request.set_abort(token, handle.abort_handle());

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = handle.await;

            let _ = this.update(cx, |state, cx| {
                let matches_current = state.current_track().is_some_and(|t| t.id == track_id);
                if commit_lyrics_if_active(
                    &mut state.lyrics_request,
                    token,
                    state.playback_request.id,
                    matches_current,
                ) {
                    state.lyrics_loading = false;
                    if let Ok(LoadedLyrics {
                        data,
                        saved_offset,
                        fresh,
                        is_manual,
                        auto_align_match,
                    }) = res
                    {
                        let found = !data.lines.is_empty();
                        if fresh && found {
                            let cached = lyrics_data_to_cached(&data, 0.0, false);
                            state.queue_lyrics_save(&primary_key, cached, force_rematch);
                        }
                        let source_label = lyrics_source_display(data.source.as_deref());
                        state.lyrics = data;
                        state.lyrics_offset_secs = saved_offset;
                        state.maybe_enrich_romaji_async(
                            track_id.clone(),
                            primary_key.clone(),
                            is_manual,
                            cx,
                        );
                        state.lyrics_request.pending_background = auto_align_match;
                        state.maybe_trigger_auto_voiceprint_align(cx);
                        if force_rematch && fresh {
                            if found {
                                state.show_toast(
                                    format!("智能匹配成功（来源：{source_label}）"),
                                    false,
                                    cx,
                                );
                            } else {
                                state.show_toast(
                                    "未找到匹配歌词，可尝试手动搜索或声纹对齐",
                                    true,
                                    cx,
                                );
                            }
                        }
                    }
                    state.notify_playback(cx);
                }
            });
        })
        .detach();
    }

    pub fn rematch_lyrics(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let req_id = self.playback_request.id;
        self.lyrics_loading = true;
        self.show_toast("正在多源智能匹配歌词…", false, cx);
        self.load_lyrics_for_track(&track, req_id, true, cx);
        self.notify_ui(cx);
    }

    pub fn apply_bilibili_cc_lyrics(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let TrackSource::BiliVideo { bvid, cid, .. } = track.source.clone() else {
            self.show_toast("仅 B 站视频支持读取 CC 字幕", false, cx);
            return;
        };
        if bvid.is_empty() {
            return;
        }
        let services = self.services.clone();
        let expected_track_id = track.id.clone();
        let (primary_key, _) = lyrics_cache_keys(&track);
        let token = self.lyrics_request.begin(self.playback_request.id);
        self.lyrics_loading = true;
        self.show_toast("正在获取 B 站 CC 字幕…", false, cx);
        cx.notify();

        let handle = services.rt.spawn({
            let services = services.clone();
            async move {
                let cc = services.bili.get_video_subtitles(&bvid, cid).await?;
                if let Some(data) = cc
                    && !data.lines.is_empty()
                {
                    return Ok::<Option<LyricsData>, anyhow::Error>(Some(data));
                }
                Ok(None)
            }
        });
        self.lyrics_request.set_abort(token, handle.abort_handle());

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = handle.await;
            let _ = this.update(cx, |state, cx| {
                let still_current = state
                    .current_track()
                    .is_some_and(|t| t.id == expected_track_id);
                if !commit_lyrics_if_active(
                    &mut state.lyrics_request,
                    token,
                    state.playback_request.id,
                    still_current,
                ) {
                    return;
                }
                state.lyrics_loading = false;
                match res {
                    Ok(Ok(Some(data))) => {
                        let cached = lyrics_data_to_cached(&data, 0.0, true);
                        state.queue_lyrics_save(&primary_key, cached, true);
                        state.lyrics = data;
                        state.lyrics_offset_secs = 0.0;
                        state.maybe_enrich_romaji_async(
                            expected_track_id.clone(),
                            primary_key.clone(),
                            true,
                            cx,
                        );
                        if matches!(state.modal, ActiveModal::LyricsSearch) {
                            state.close_modal(cx);
                        }
                        state.show_toast("已应用 B 站 CC 字幕", false, cx);
                    }
                    Ok(Ok(None)) => state.show_toast("该视频没有可用的 CC 字幕", false, cx),
                    Ok(Err(e)) => state.show_toast(format!("获取 CC 字幕失败: {e}"), true, cx),
                    Err(e) if e.is_cancelled() => {}
                    Err(e) => state.show_toast(format!("CC 字幕任务异常: {e}"), true, cx),
                }
                state.notify_playback(cx);
            });
        })
        .detach();
    }

    pub fn apply_manual_lyrics(&mut self, candidate: LyricsCandidate, cx: &mut Context<Self>) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let services = self.services.clone();
        let expected_track_id = track.id.clone();
        let (primary_key, _) = lyrics_cache_keys(&track);
        let token = self.lyrics_request.begin(self.playback_request.id);
        self.lyrics_loading = true;
        cx.notify();

        let handle = services.rt.spawn({
            let services = services.clone();
            async move {
                let data = services.lyrics.fetch(&candidate).await?;
                Ok::<LyricsData, anyhow::Error>(data)
            }
        });
        self.lyrics_request.set_abort(token, handle.abort_handle());

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = handle.await;
            let _ = this.update(cx, |state, cx| {
                let still_current = state
                    .current_track()
                    .is_some_and(|t| t.id == expected_track_id);
                if !commit_lyrics_if_active(
                    &mut state.lyrics_request,
                    token,
                    state.playback_request.id,
                    still_current,
                ) {
                    return;
                }
                state.lyrics_loading = false;
                match res {
                    Ok(Ok(data)) => {
                        let cached = lyrics_data_to_cached(&data, 0.0, true);
                        state.queue_lyrics_save(&primary_key, cached, true);
                        state.lyrics = data;
                        state.lyrics_offset_secs = 0.0;
                        state.maybe_enrich_romaji_async(
                            expected_track_id.clone(),
                            primary_key.clone(),
                            true,
                            cx,
                        );
                        if matches!(state.modal, ActiveModal::LyricsSearch) {
                            state.close_modal(cx);
                        }
                        state.show_toast("已应用新歌词", false, cx);
                    }
                    Ok(Err(e)) => state.show_toast(format!("歌词加载失败: {e}"), true, cx),
                    Err(e) if e.is_cancelled() => {}
                    Err(e) => state.show_toast(format!("歌词任务异常: {e}"), true, cx),
                }
                state.notify_playback(cx);
            });
        })
        .detach();
    }

    pub fn auto_lyrics_running(&self) -> bool {
        self.lyrics_request.auto_align == Some(AutoAlignMode::Manual)
    }

    pub fn trigger_auto_lyrics(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        if self.auto_lyrics_running() {
            return;
        }
        let wait_target = match self.audio_path_or_stream() {
            Ok(target) => target,
            Err(msg) => {
                self.show_toast(msg, true, cx);
                return;
            }
        };
        let effective_title = lyrics_alignment_title(&track);
        self.start_auto_lyrics(
            track,
            effective_title,
            wait_target,
            AutoAlignMode::Manual,
            cx,
        );
    }

    fn maybe_trigger_auto_voiceprint_align(&mut self, cx: &mut Context<Self>) {
        if !self.settings.auto_voiceprint_align || self.active_remote_range.is_some() {
            return;
        }
        let Some(match_info) = &self.lyrics_request.pending_background else {
            return;
        };
        let Some(track) = self.current_track().cloned() else {
            return;
        };
        let Ok(wait_target) = self.audio_path_or_stream() else {
            return;
        };
        let actual_duration = (self.snapshot.duration_secs > 0.0)
            .then_some(self.snapshot.duration_secs)
            .or_else(|| (track.duration_secs > 0.0).then_some(track.duration_secs));
        let effective_title = lyrics_alignment_title(&track);
        if actual_duration.is_some_and(|seconds| seconds > 15.0 * 60.0)
            || !should_auto_align(
                &effective_title,
                !self.lyrics.lines.is_empty(),
                match_info.matched_duration,
                actual_duration,
                match_info.match_score,
            )
        {
            return;
        }

        self.start_auto_lyrics(
            track,
            effective_title,
            wait_target,
            AutoAlignMode::Background,
            cx,
        );
    }

    fn start_auto_lyrics(
        &mut self,
        track: TrackItem,
        effective_title: String,
        wait_target: AudioPathTarget,
        mode: AutoAlignMode,
        cx: &mut Context<Self>,
    ) {
        let Some(token) = self
            .lyrics_request
            .begin_auto_align(self.playback_request.id, mode)
        else {
            return;
        };
        let manual = mode == AutoAlignMode::Manual;
        if manual {
            self.lyrics_loading = false;
            self.show_toast("正在执行声纹自动对齐歌词…", false, cx);
        }
        let services = self.services.clone();
        let expected_track_id = track.id.clone();
        let (primary_key, _) = lyrics_cache_keys(&track);
        let ffmpeg_path = (!self.settings.ffmpeg_path.trim().is_empty())
            .then(|| PathBuf::from(self.settings.ffmpeg_path.trim()));

        let svc = services.clone();
        let handle = services.rt.spawn(async move {
            let audio_path = wait_for_audio_target(wait_target).await?;
            run_auto_lyrics_task(
                svc,
                audio_path,
                effective_title,
                track.artist.clone(),
                ffmpeg_path,
            )
            .await
        });
        self.lyrics_request.set_abort(token, handle.abort_handle());

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let res = handle.await;

            let _ = this.update(cx, |state, cx| {
                let still_current = state
                    .current_track()
                    .is_some_and(|t| t.id == expected_track_id);
                if !commit_lyrics_if_active(
                    &mut state.lyrics_request,
                    token,
                    state.playback_request.id,
                    still_current,
                ) {
                    return;
                }
                match res {
                    Ok(Ok(aligned)) if manual || aligned.reference.is_some() => {
                        let cached = lyrics_data_to_cached(&aligned.lyrics, 0.0, false);
                        state.queue_lyrics_save(&primary_key, cached, false);
                        state.lyrics_loading = false;
                        state.lyrics = aligned.lyrics;
                        state.lyrics_offset_secs = 0.0;
                        state.maybe_enrich_romaji_async(
                            expected_track_id.clone(),
                            primary_key.clone(),
                            false,
                            cx,
                        );
                        if manual {
                            state.show_toast(
                                format!(
                                    "自动对齐成功（偏移 {:+.2}s · 置信度 {:.0}%）",
                                    aligned.offset_secs,
                                    aligned.confidence * 100.0
                                ),
                                false,
                                cx,
                            );
                        }
                    }
                    Ok(Err(e)) if manual => {
                        state.show_toast(format!("自动对齐失败: {e}"), true, cx)
                    }
                    Err(e) if manual && !e.is_cancelled() => {
                        state.show_toast(format!("自动对齐任务异常: {e}"), true, cx)
                    }
                    _ => {}
                }
                state.notify_playback(cx);
            });
        })
        .detach();
    }

    fn maybe_enrich_romaji_async(
        &mut self,
        track_id: String,
        cache_key: String,
        manual_cache: bool,
        cx: &mut Context<Self>,
    ) {
        if !lyrics_need_romaji_dict(&self.lyrics.lines) {
            return;
        }
        let services = self.services.clone();
        let data_dir = services.store.directory().to_path_buf();
        let proxy = Some(self.settings.proxy_settings.clone());
        let handle = services
            .rt
            .spawn(async move { ensure_romaji_dict(data_dir, proxy).await });

        cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| match handle.await {
                Ok(Ok(true)) => {
                    let _ = this.update(cx, |state, cx| {
                        if !state.current_track().is_some_and(|t| t.id == track_id) {
                            return;
                        }
                        if !lyrics_need_romaji_dict(&state.lyrics.lines) {
                            return;
                        }
                        populate_romaji(&mut state.lyrics.lines);
                        if !state.lyrics.lines.is_empty() && !cache_key.is_empty() {
                            let cached = lyrics_data_to_cached(
                                &state.lyrics,
                                state.lyrics_offset_secs * 1000.0,
                                manual_cache,
                            );
                            state.queue_lyrics_save(&cache_key, cached, manual_cache);
                        }
                        state.notify_playback(cx);
                    });
                }
                Ok(Ok(false)) => {}
                Ok(Err(err)) => {
                    log::warn!("Failed to prepare romaji dictionary: {err}");
                }
                Err(err) => {
                    log::warn!("Romaji dictionary task failed: {err}");
                }
            },
        )
        .detach();
    }

    fn audio_path_or_stream(&self) -> Result<AudioPathTarget, &'static str> {
        if let Some(ref prepared) = self.active_prepared {
            match prepared {
                PreparedAudio::Ready { path, .. } if path.exists() => {
                    return Ok(AudioPathTarget::Ready(path.clone()));
                }
                PreparedAudio::Streaming {
                    path,
                    done,
                    aborted,
                    ..
                } => {
                    if done.load(std::sync::atomic::Ordering::Acquire) {
                        let committed = path.with_extension("audio");
                        if committed.exists() {
                            return Ok(AudioPathTarget::Ready(committed));
                        }
                        if path.exists() {
                            return Ok(AudioPathTarget::Ready(path.clone()));
                        }
                    } else if !aborted.load(std::sync::atomic::Ordering::Acquire) {
                        return Ok(AudioPathTarget::Streaming {
                            path: path.clone(),
                            done: done.clone(),
                            aborted: aborted.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
        if let Some(ref p) = self.current_track_audio_path {
            if p.exists() {
                return Ok(AudioPathTarget::Ready(p.clone()));
            }
            let committed = p.with_extension("audio");
            if committed.exists() {
                return Ok(AudioPathTarget::Ready(committed));
            }
        }
        Err("当前歌曲尚未开始加载音频，请稍候再试")
    }

    fn update_os_media_metadata(&mut self, track: &TrackItem) {
        let dur = if track.duration_secs > 0.0 {
            Some(track.duration_secs)
        } else {
            None
        };
        self.services
            .media_controls
            .set_metadata(&track.title, &track.artist, None, dur);
        self.last_mc_track_id = Some(track.id.clone());
    }

    fn refresh_playback_snapshot(&mut self) {
        self.snapshot = self.services.audio.snapshot();
        if let Some(autoplay) = self.playback_request.autoplay {
            self.snapshot.state = if autoplay {
                PlaybackState::Loading
            } else {
                PlaybackState::Paused
            };
            self.snapshot.position_secs = 0.0;
            self.snapshot.duration_secs = 0.0;
            self.snapshot.error = None;
        }
    }

    fn start_background_loops(&self, cx: &mut Context<Self>) {
        // Adaptive ticker: 100ms while playing or visible; 500ms while paused & hidden in tray.
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut audio_events = this
                .read_with(cx, |s, _| s.services.audio.subscribe_events())
                .ok();
            loop {
                let tick_ms = this
                    .read_with(cx, |s, _| {
                        let any_window = s.windows.main.is_some()
                            || s.windows.mini_player.is_some()
                            || s.windows.desktop_lyrics.is_some();
                        let playing = s.snapshot.state == PlaybackState::Playing;
                        if playing || any_window || s.toast.is_some() {
                            100
                        } else {
                            500
                        }
                    })
                    .unwrap_or(500);
                cx.background_executor()
                    .timer(Duration::from_millis(tick_ms))
                    .await;

                // Drain audio events non-blockingly
                let mut ended_gen: Option<u64> = None;
                let mut err_msg: Option<(u64, String)> = None;
                if let Some(ref mut rx) = audio_events {
                    loop {
                        match rx.try_recv() {
                            Ok(AudioEvent::TrackEnded { generation }) => {
                                ended_gen = Some(generation)
                            }
                            Ok(AudioEvent::Error {
                                generation,
                                message,
                            }) => err_msg = Some((generation, message)),
                            Ok(AudioEvent::StateChanged(_)) => {}
                            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }

                let ok = this.update(cx, |state, cx| {
                    let prev_pos = state.snapshot.position_secs;
                    let prev_state = state.snapshot.state;
                    state.refresh_playback_snapshot();
                    let playing = state.snapshot.state == PlaybackState::Playing;

                    if state.is_full_screen && playing {
                        state.spectrum = state.services.audio.spectrum();
                    }

                    // Drain OS media key actions
                    let mut actions = Vec::new();
                    if let Ok(rx) = state.services.media_control_rx.lock() {
                        while let Ok(action) = rx.try_recv() {
                            actions.push(action);
                        }
                    }
                    for action in actions {
                        match action {
                            MediaControlAction::Play => state.set_playing(Some(true), cx),
                            MediaControlAction::Pause => state.set_playing(Some(false), cx),
                            MediaControlAction::Toggle => state.toggle_play(cx),
                            MediaControlAction::Next => state.next_track(false, cx),
                            MediaControlAction::Previous => state.prev_track(cx),
                            MediaControlAction::Stop => state.stop_playback(),
                            MediaControlAction::Seek(pos) => state.seek(pos, cx),
                            MediaControlAction::SeekBy(delta) => {
                                let p = (state.snapshot.position_secs + delta).max(0.0);
                                state.seek(p, cx);
                            }
                            MediaControlAction::SetVolume(v) => state.set_volume(v as f32, cx),
                            MediaControlAction::Raise | MediaControlAction::Quit => {}
                        }
                    }

                    if state.last_mc_state != Some(state.snapshot.state) {
                        match state.snapshot.state {
                            PlaybackState::Playing => state
                                .services
                                .media_controls
                                .set_playback(true, state.snapshot.position_secs),
                            PlaybackState::Paused => state
                                .services
                                .media_controls
                                .set_playback(false, state.snapshot.position_secs),
                            PlaybackState::Idle | PlaybackState::Stopped => {
                                state.services.media_controls.set_stopped()
                            }
                            PlaybackState::Loading
                            | PlaybackState::Ended
                            | PlaybackState::Error => {}
                        }
                        state.last_mc_state = Some(state.snapshot.state);
                    }

                    if let Some(ref toast) = state.toast
                        && Instant::now() >= toast.expires_at
                    {
                        state.toast = None;
                        state.notify_ui(cx);
                    }

                    if let Some(ended_generation) = ended_gen
                        && state.audio_generation > 0
                        && ended_generation == state.audio_generation
                    {
                        state.next_track(true, cx);
                    }
                    if let Some((err_gen, msg)) = err_msg
                        && state.audio_generation > 0
                        && err_gen == state.audio_generation
                    {
                        state.show_toast(format!("播放出错: {msg}"), true, cx);
                    }

                    if state.snapshot.state != prev_state {
                        state.notify_ui(cx);
                    } else if playing || (state.snapshot.position_secs - prev_pos).abs() > 0.05 {
                        state.notify_playback(cx);
                    }
                });

                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();
    }
}

fn lyrics_alignment_title(track: &TrackItem) -> String {
    let part_title = match &track.source {
        TrackSource::BiliVideo { part_title, .. } => part_title.as_deref(),
        _ => None,
    };
    effective_search_title(&track.title, part_title)
}

fn lyrics_write_target(key: &str) -> String {
    format!("lyrics:{key}")
}

fn lyrics_cache_keys(track: &TrackItem) -> (String, Option<String>) {
    match &track.source {
        TrackSource::BiliVideo { bvid, cid, .. } if *cid > 0 => {
            (format!("{bvid}-{cid}"), Some(track.id.clone()))
        }
        _ => (track.id.clone(), None),
    }
}

enum AudioPathTarget {
    Ready(PathBuf),
    Streaming {
        path: PathBuf,
        done: Arc<std::sync::atomic::AtomicBool>,
        aborted: Arc<std::sync::atomic::AtomicBool>,
    },
}

async fn wait_for_audio_target(target: AudioPathTarget) -> anyhow::Result<PathBuf> {
    match target {
        AudioPathTarget::Ready(path) => Ok(path),
        AudioPathTarget::Streaming {
            path,
            done,
            aborted,
        } => {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                if aborted.load(std::sync::atomic::Ordering::Acquire) {
                    anyhow::bail!("音频缓冲已取消");
                }
                if Instant::now() >= deadline {
                    anyhow::bail!("等待音频缓冲超时，请稍后重试");
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            let committed = path.with_extension("audio");
            if committed.exists() {
                Ok(committed)
            } else if path.exists() {
                Ok(path)
            } else {
                anyhow::bail!("缓冲音频文件不可用")
            }
        }
    }
}

pub fn lyrics_source_display(source: Option<&str>) -> &'static str {
    match source {
        Some("netease") => "网易云",
        Some("qq" | "qqmusic") => "QQ音乐",
        Some("lrclib") => "LRCLIB",
        Some("bilibili-cc") => "B站字幕",
        Some("auto") => "声纹对齐",
        _ => "歌词",
    }
}

fn is_protected_cached_lyrics(cached: &CachedLyrics) -> bool {
    cached
        .extra
        .get("manual")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || is_protected_lyrics_source(cached.source.as_deref())
}

fn is_protected_lyrics_source(source: Option<&str>) -> bool {
    matches!(source, Some("manual" | "auto" | "bilibili-cc"))
}

fn is_usable_cached_lyrics(cached: &CachedLyrics) -> bool {
    is_protected_cached_lyrics(cached)
        || cached
            .extra
            .get("matcherVersion")
            .and_then(|v| v.as_u64())
            .is_some_and(|v| v >= u64::from(SMART_MATCHER_VERSION))
}

async fn run_auto_lyrics_task(
    services: Arc<Services>,
    audio_path: PathBuf,
    title: String,
    artist: String,
    ffmpeg_path: Option<PathBuf>,
) -> anyhow::Result<biu_core::AutoLyricsResult> {
    let auto_client = AutoLyrics {
        bili: &services.bili,
        lyrics: &services.lyrics,
        media_cache: &services.media_cache,
        ffmpeg: ffmpeg_path.as_deref(),
    };
    run_auto_lyrics(&auto_client, &audio_path, &title, &artist).await
}

fn lyrics_data_to_cached(data: &LyricsData, offset_ms: f64, manual: bool) -> CachedLyrics {
    let main_lrc = format_lrc(&data.lines, |l| Some(l.text.as_str()));
    let t_lrc = format_lrc(&data.lines, |l| l.translation.as_deref());
    let r_lrc = format_lrc(&data.lines, |l| l.romaji.as_deref());
    let mut extra = serde_json::Map::new();
    extra.insert(
        "matcherVersion".into(),
        serde_json::Value::from(SMART_MATCHER_VERSION),
    );
    if manual {
        extra.insert("manual".into(), serde_json::Value::Bool(true));
    }
    CachedLyrics {
        lyrics: (!main_lrc.is_empty()).then_some(main_lrc),
        t_lyrics: (!t_lrc.is_empty()).then_some(t_lrc),
        r_lyrics: (!r_lrc.is_empty()).then_some(r_lrc),
        yrc: None,
        offset: offset_ms,
        source: data.source.clone(),
        extra,
    }
}

fn resolved_video_tracks(track: &TrackItem, video: &VideoInfo) -> anyhow::Result<Vec<TrackItem>> {
    let TrackSource::BiliVideo { bvid, aid, cid, .. } = &video.track.source else {
        anyhow::bail!("无法解析视频分 P cid");
    };
    let make_track = |cid, part_title, duration| TrackItem {
        id: format!("{bvid}:{cid}"),
        duration_secs: duration,
        source: TrackSource::BiliVideo {
            bvid: bvid.clone(),
            aid: *aid,
            cid,
            part_title,
        },
        ..track.clone()
    };
    let mut tracks: Vec<_> = video
        .pages
        .iter()
        .filter(|page| page.cid > 0)
        .map(|page| {
            make_track(
                page.cid,
                (!page.part.is_empty()).then(|| page.part.clone()),
                if page.duration > 0.0 {
                    page.duration
                } else {
                    track.duration_secs
                },
            )
        })
        .collect();
    if tracks.is_empty() {
        if *cid == 0 {
            anyhow::bail!("无法解析视频分 P cid");
        }
        tracks.push(make_track(*cid, None, video.track.duration_secs));
    }
    Ok(tracks)
}

struct ResolvedAudio {
    source: AudioSource,
    prepared: Option<PreparedAudio>,
    file_path: Option<PathBuf>,
    audio_badge: Option<String>,
}

impl ResolvedAudio {
    fn from_prepared(prepared: PreparedAudio) -> Self {
        let (source, path) = match &prepared {
            PreparedAudio::Ready { path, .. } => (AudioSource::File(path.clone()), path),
            PreparedAudio::Streaming {
                path,
                total_bytes,
                done,
                aborted,
                error,
            } => (
                AudioSource::StreamingFile {
                    path: path.clone(),
                    total_bytes: (*total_bytes > 0).then_some(*total_bytes),
                    done: done.clone(),
                    aborted: aborted.clone(),
                    error: error.clone(),
                },
                path,
            ),
        };
        Self {
            source,
            file_path: Some(path.clone()),
            prepared: Some(prepared),
            audio_badge: None,
        }
    }

    fn abort(self) {
        if let Some(prepared) = self.prepared {
            prepared.abort();
        }
        if let AudioSource::RemoteRange(remote) = self.source {
            remote.abort();
        }
    }
}

async fn resolve_audio_source(
    services: &Services,
    track: &TrackItem,
    quality: biu_core::AudioQuality,
    report_history: bool,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<ResolvedAudio> {
    use std::sync::atomic::Ordering;

    anyhow::ensure!(
        !cancel.load(Ordering::Acquire),
        "playback resolve cancelled"
    );
    match &track.source {
        TrackSource::LocalFile { path, .. } => {
            let p = PathBuf::from(path);
            anyhow::ensure!(p.exists(), "本地文件不存在: {path}");
            Ok(ResolvedAudio {
                source: AudioSource::File(p.clone()),
                file_path: Some(p),
                prepared: None,
                audio_badge: None,
            })
        }
        TrackSource::BiliAudio { sid } => {
            let sid = *sid;
            let info = services.bili.get_audio_playurl(sid).await?;
            let stream = info
                .streams
                .first()
                .ok_or_else(|| anyhow::anyhow!("未获取到音频直链"))?;
            let (id, codecs) = (stream.id, stream.codecs.clone());
            let bili = services.bili.clone();
            let refresh: RangeUrlRefresh = Box::new(move || {
                let (bili, codecs) = (bili.clone(), codecs.clone());
                Box::pin(async move {
                    let info = bili.get_audio_playurl(sid).await?;
                    anyhow::ensure!(
                        info.streams
                            .first()
                            .is_some_and(|s| s.id == id && s.codecs == codecs),
                        "refreshed audio playurl changed representation"
                    );
                    Ok((info.urls, bili.media_client()))
                })
            });
            let mut resolved = prepare_remote_audio(
                services,
                &info.urls,
                should_prefer_range_stream(track.duration_secs, stream.bandwidth),
                &cancel,
                refresh,
            )
            .await?;
            resolved.audio_badge =
                (stream.id == 3 || stream.codecs == "flac").then(|| "无损".into());
            Ok(resolved)
        }
        TrackSource::BiliVideo { bvid, aid, cid, .. } => {
            let (aid, cid) = (*aid, *cid);
            anyhow::ensure!(cid != 0, "无法解析视频分 P cid");
            if report_history && aid > 0 {
                let bili = services.bili.clone();
                tokio::spawn(async move {
                    let _ = bili.report_heartbeat(aid, cid, 0).await;
                });
            }
            let info = services.bili.get_playurl(bvid, cid, quality).await?;
            let duration = info
                .duration_secs
                .filter(|duration| duration.is_finite() && *duration > 0.0)
                .unwrap_or(track.duration_secs);
            let mut last_err = None;
            let mut tried = std::collections::HashSet::new();
            for stream in &info.streams {
                anyhow::ensure!(
                    !cancel.load(Ordering::Acquire),
                    "playback resolve cancelled"
                );
                let urls: Vec<_> = stream
                    .urls
                    .iter()
                    .filter(|url| tried.insert(*url))
                    .cloned()
                    .collect();
                if urls.is_empty() {
                    continue;
                }
                let (bili, bvid) = (services.bili.clone(), bvid.clone());
                let (id, bandwidth) = (stream.id, stream.bandwidth);
                let (codecs, mime_type) = (stream.codecs.clone(), stream.mime_type.clone());
                let refresh: RangeUrlRefresh = Box::new(move || {
                    let (bili, bvid) = (bili.clone(), bvid.clone());
                    let (codecs, mime_type) = (codecs.clone(), mime_type.clone());
                    Box::pin(async move {
                        let info = bili.get_playurl(&bvid, cid, quality).await?;
                        let stream = info
                            .streams
                            .into_iter()
                            .find(|s| {
                                s.id == id
                                    && s.bandwidth == bandwidth
                                    && s.codecs == codecs
                                    && s.mime_type == mime_type
                            })
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "refreshed playurl is missing the audio representation"
                                )
                            })?;
                        Ok((stream.urls, bili.media_client()))
                    })
                });
                match prepare_remote_audio(
                    services,
                    &urls,
                    should_prefer_range_stream(duration, bandwidth),
                    &cancel,
                    refresh,
                )
                .await
                {
                    Ok(mut resolved) => {
                        resolved.audio_badge = match id {
                            30251 => Some("无损".into()),
                            30250 => Some("杜比".into()),
                            _ => None,
                        };
                        return Ok(resolved);
                    }
                    Err(err) => last_err = Some(err),
                }
            }
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未获取到可用音频流")))
        }
    }
}

fn should_prefer_range_stream(duration_secs: f64, bandwidth_bps: u64) -> bool {
    const LONG_TRACK_SECS: f64 = 15.0 * 60.0;
    const LARGE_TRACK_BYTES: f64 = 128.0 * 1024.0 * 1024.0;
    duration_secs.is_finite()
        && (duration_secs >= LONG_TRACK_SECS
            || duration_secs * (bandwidth_bps as f64 / 8.0) > LARGE_TRACK_BYTES)
}

async fn lookup_cached_ready(services: &Services, urls: &[url::Url]) -> Option<ResolvedAudio> {
    for url in urls {
        if services.bili.is_media_url_allowed(url)
            && let Some(prepared) = services.media_cache.lookup_ready(url).await
        {
            return Some(ResolvedAudio::from_prepared(prepared));
        }
    }
    None
}

async fn prepare_remote_audio(
    services: &Services,
    urls: &[url::Url],
    prefer_range: bool,
    cancel: &Arc<std::sync::atomic::AtomicBool>,
    refresh: RangeUrlRefresh,
) -> anyhow::Result<ResolvedAudio> {
    use std::sync::atomic::Ordering;

    anyhow::ensure!(
        !cancel.load(Ordering::Acquire),
        "playback resolve cancelled"
    );
    if let Some(ready) = lookup_cached_ready(services, urls).await {
        return Ok(ready);
    }
    let probe = |refresh| {
        let bili = services.bili.clone();
        async move {
            let remote = RemoteRangeSource::probe(
                urls.to_vec(),
                services.bili.media_client(),
                services.rt.handle().clone(),
                move |url| bili.is_media_url_allowed(url),
                Some(cancel.clone()),
                Some(refresh),
            )
            .await?;
            Ok::<_, anyhow::Error>(ResolvedAudio {
                source: AudioSource::RemoteRange(remote),
                prepared: None,
                file_path: None,
                audio_badge: None,
            })
        }
    };
    let refresh = if prefer_range {
        match probe(refresh).await {
            Ok(resolved) => return Ok(resolved),
            Err(err) => log::debug!("HTTP Range probe failed: {err:#}"),
        }
        None
    } else {
        Some(refresh)
    };
    let mut last_err = None;
    for url in urls {
        anyhow::ensure!(
            !cancel.load(Ordering::Acquire),
            "playback resolve cancelled"
        );
        let bili = services.bili.clone();
        match services
            .media_cache
            .prepare_audio_file_cancellable(
                url.clone(),
                bili.media_client(),
                move |url| bili.is_media_url_allowed(url),
                Some(cancel.clone()),
            )
            .await
        {
            Ok(prepared) => return Ok(ResolvedAudio::from_prepared(prepared)),
            Err(err) if is_oversized_error(&err) => {
                if let Some(refresh) = refresh {
                    match probe(refresh).await {
                        Ok(resolved) => return Ok(resolved),
                        Err(err) => log::debug!("HTTP Range probe failed: {err:#}"),
                    }
                }
                return Err(err);
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("未获取到音频直链")))
}

fn load_search_history(store: &Store) -> Vec<String> {
    store
        .read("search-history")
        .ok()
        .and_then(|v| v.get("items").cloned())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        AutoAlignMode, CachedLyrics, LyricsData, LyricsRequest, MediaPage, PlayQueue,
        PlaybackRequest, SMART_MATCHER_VERSION, Store, TrackItem, TrackSource, VideoInfo,
        commit_lyrics_if_active, is_usable_cached_lyrics, load_cached_lyrics,
        lyrics_data_to_cached, resolved_video_tracks, save_cached_lyrics,
    };
    use biu_core::LyricLine;

    struct TempStoreDir(std::path::PathBuf);

    impl TempStoreDir {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("biu-gpui-test-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempStoreDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn video(cid: u64) -> TrackItem {
        TrackItem {
            id: format!("BV1:{cid}"),
            title: "Video".into(),
            artist: "Artist".into(),
            artist_mid: None,
            cover: String::new(),
            duration_secs: 0.0,
            source: TrackSource::BiliVideo {
                bvid: "BV1".into(),
                aid: 2,
                cid,
                part_title: None,
            },
        }
    }

    #[tokio::test]
    async fn resolve_completion_obeys_request_order_pause_and_clear() {
        let mut pending = PlaybackRequest::default();
        let old = pending.begin();
        let (fail, blocked) = tokio::sync::oneshot::channel();
        let lookup = tokio::spawn(async move {
            blocked.await.unwrap();
            Err::<(), _>("stale lookup failure")
        });
        let new = pending.begin();
        assert!(pending.set_playing(Some(false)));
        fail.send(()).unwrap();
        assert_eq!(lookup.await.unwrap(), Err("stale lookup failure"));
        assert_eq!(pending.finish(old), None);
        assert_eq!(pending.finish(new), Some(false));
        assert_eq!(pending.finish(new), None);
        assert!(!pending.set_playing(Some(false)));

        let cleared = pending.begin();
        pending.invalidate();
        assert_eq!(pending.finish(cleared), None);
        let retry = pending.begin();
        assert!(pending.set_playing(None));
        assert!(pending.set_playing(Some(true)));
        assert_eq!(pending.finish(retry), Some(true));
    }

    #[test]
    fn paused_restored_video_resolves_pages_and_retries_stream_with_same_id() {
        let placeholder = video(0);
        let mut queue = PlayQueue::with_seed(1);
        queue.set_queue(vec![placeholder.clone()], 0);
        let mut pending = PlaybackRequest::default();
        let first_request = pending.begin();
        assert!(pending.set_playing(Some(false)));
        let mut info = VideoInfo {
            track: video(11),
            pages: vec![
                MediaPage {
                    cid: 0,
                    ..MediaPage::default()
                },
                MediaPage {
                    cid: 11,
                    page: 1,
                    part: "First".into(),
                    duration: 60.0,
                    ..MediaPage::default()
                },
                MediaPage {
                    cid: 12,
                    page: 2,
                    part: "Second".into(),
                    duration: 120.0,
                    ..MediaPage::default()
                },
            ],
            description: String::new(),
            raw: serde_json::Value::Null,
        };
        let pages = resolved_video_tracks(&placeholder, &info).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].duration_secs, 60.0);
        assert!(matches!(&pages[0].source, TrackSource::BiliVideo {
            aid: 2, cid: 11, part_title: Some(title), ..
        } if title == "First"));
        queue.expand_current_video(&placeholder.id, pages).unwrap();
        // A stream failure after metadata resolution leaves the resolved queue available to retry.
        assert_eq!(pending.finish(first_request), Some(false));
        let retry = pending.begin();
        assert!(matches!(
            queue.current().unwrap().source,
            TrackSource::BiliVideo { cid: 11, .. }
        ));
        assert_eq!(queue.current().unwrap().id, placeholder.id);
        assert_eq!(pending.finish(retry), Some(true));
        assert_eq!(queue.next_track(false).unwrap().id, "BV1:12");

        info.pages.clear();
        assert_eq!(
            resolved_video_tracks(&placeholder, &info).unwrap()[0].id,
            "BV1:11"
        );
        info.track = video(0);
        assert_eq!(
            resolved_video_tracks(&placeholder, &info)
                .unwrap_err()
                .to_string(),
            "无法解析视频分 P cid"
        );
    }

    #[tokio::test]
    async fn lyrics_request_aborts_previous_task_and_rejects_stale_completion() {
        let mut req = LyricsRequest::default();
        let first = req.begin(1);
        let task1 = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        req.set_abort(first, task1.abort_handle());

        // Starting a second request (e.g. manual override or track switch) aborts task1.
        let second = req.begin(1);
        assert!(task1.await.unwrap_err().is_cancelled());
        assert!(!req.finish(first, 1));
        assert!(req.finish(second, 1));
        assert!(!req.finish(second, 1));

        // Cancelling invalidates an in-flight request.
        let third = req.begin(1);
        let task3 = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        req.set_abort(third, task3.abort_handle());
        req.cancel();
        assert!(task3.await.unwrap_err().is_cancelled());
        assert!(!req.finish(third, 1));
    }

    #[tokio::test]
    async fn stale_rematch_cannot_overwrite_manual_offset_in_state_or_cache() {
        let dir = TempStoreDir::new("rematch-offset");
        let store = Store::new(dir.path());
        let key = "BV1-11";
        let mut req = LyricsRequest::default();
        let playback_id = 7;

        let rematch_token = req.begin(playback_id);
        let rematch_task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        req.set_abort(rematch_token, rematch_task.abort_handle());

        // User adjusts manual offset (+1.5s): cancels in-flight rematch and saves manual offset.
        req.cancel();
        assert!(rematch_task.await.unwrap_err().is_cancelled());
        let manual_data = LyricsData {
            lines: vec![LyricLine {
                start_secs: 1.0,
                text: "manual line".into(),
                ..LyricLine::default()
            }],
            source: Some("netease".into()),
        };
        let manual_cached = lyrics_data_to_cached(&manual_data, 1500.0, true);
        save_cached_lyrics(&store, key, &manual_cached, true).unwrap();

        // Late rematch result tries to commit behind the gate: must be rejected before disk write.
        let stale_rematch = LyricsData {
            lines: vec![LyricLine {
                start_secs: 1.0,
                text: "stale rematch".into(),
                ..LyricLine::default()
            }],
            source: Some("qqmusic".into()),
        };
        if commit_lyrics_if_active(&mut req, rematch_token, playback_id, true) {
            let cached = lyrics_data_to_cached(&stale_rematch, 0.0, false);
            save_cached_lyrics(&store, key, &cached, true).unwrap();
        }

        let stored = load_cached_lyrics(&store, key).unwrap().unwrap();
        assert_eq!(stored.offset, 1500.0);
        assert_eq!(stored.source.as_deref(), Some("manual"));
        assert!(stored.lyrics.as_deref().unwrap().contains("manual line"));
    }

    #[tokio::test]
    async fn manual_alignment_owns_the_request_after_preempting_background() {
        let mut req = LyricsRequest::default();
        let background = req.begin_auto_align(7, AutoAlignMode::Background).unwrap();
        let pending = tokio::spawn(std::future::pending::<()>());
        req.set_abort(background, pending.abort_handle());

        let manual = req.begin_auto_align(7, AutoAlignMode::Manual).unwrap();
        assert!(pending.await.unwrap_err().is_cancelled());
        let manual_task = tokio::spawn(std::future::pending::<()>());
        req.set_abort(manual, manual_task.abort_handle());

        assert!(req.begin_auto_align(7, AutoAlignMode::Background).is_none());
        assert!(!commit_lyrics_if_active(&mut req, background, 7, true));
        let late_background = tokio::spawn(std::future::pending::<()>());
        req.set_abort(background, late_background.abort_handle());
        assert!(late_background.await.unwrap_err().is_cancelled());
        assert!(!manual_task.is_finished());

        req.cancel();
        assert!(manual_task.await.unwrap_err().is_cancelled());
        assert!(!commit_lyrics_if_active(&mut req, manual, 8, true));
    }

    #[tokio::test]
    async fn stale_auto_align_cannot_overwrite_manual_lyrics_or_new_playback() {
        let dir = TempStoreDir::new("auto-align");
        let store = Store::new(dir.path());
        let key = "BV1-22";
        let mut req = LyricsRequest::default();

        // Start auto-alignment on playback generation 1.
        let align_token = req.begin_auto_align(1, AutoAlignMode::Background).unwrap();
        assert!(req.auto_align == Some(AutoAlignMode::Background));
        let align_task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        });
        req.set_abort(align_token, align_task.abort_handle());

        // User manually picks lyrics before alignment finishes.
        let manual_token = req.begin(1);
        assert!(req.auto_align.is_none());
        assert!(align_task.await.unwrap_err().is_cancelled());

        let manual_data = LyricsData {
            lines: vec![LyricLine {
                start_secs: 2.0,
                text: "chosen manually".into(),
                ..LyricLine::default()
            }],
            source: Some("netease".into()),
        };
        assert!(commit_lyrics_if_active(&mut req, manual_token, 1, true));
        let manual_cached = lyrics_data_to_cached(&manual_data, 0.0, true);
        save_cached_lyrics(&store, key, &manual_cached, true).unwrap();

        // Stale alignment completion must be rejected and must NOT overwrite cache.
        assert!(!commit_lyrics_if_active(&mut req, align_token, 1, true));
        let stored = load_cached_lyrics(&store, key).unwrap().unwrap();
        assert!(
            stored
                .lyrics
                .as_deref()
                .unwrap()
                .contains("chosen manually")
        );

        // Playback generation mismatch alone also rejects auto-alignment even for the same track.
        let align_gen1 = req.begin_auto_align(1, AutoAlignMode::Background).unwrap();
        assert!(req.auto_align == Some(AutoAlignMode::Background));
        assert!(!commit_lyrics_if_active(&mut req, align_gen1, 2, true));
        // Cancelling on track switch clears auto-align running state cleanly.
        req.cancel();
        assert!(req.auto_align.is_none());
    }

    #[test]
    fn usable_cached_lyrics_preserves_legacy_manual_entries() {
        assert_eq!(SMART_MATCHER_VERSION, 3);

        let legacy_manual = CachedLyrics {
            lyrics: Some("[00:01.00]hello".into()),
            source: Some("manual".into()),
            ..CachedLyrics::default()
        };
        assert!(is_usable_cached_lyrics(&legacy_manual));

        let mut v2_manual_extra = serde_json::Map::new();
        v2_manual_extra.insert("matcherVersion".into(), serde_json::Value::from(2));
        v2_manual_extra.insert("manual".into(), serde_json::Value::Bool(true));
        let v2_manual = CachedLyrics {
            lyrics: Some("[00:01.00]manual".into()),
            source: Some("netease".into()),
            extra: v2_manual_extra,
            ..CachedLyrics::default()
        };
        assert!(is_usable_cached_lyrics(&v2_manual));

        let mut v2_auto_extra = serde_json::Map::new();
        v2_auto_extra.insert("matcherVersion".into(), serde_json::Value::from(2));
        let v2_auto = CachedLyrics {
            lyrics: Some("[00:01.00]old-v2".into()),
            source: Some("netease".into()),
            extra: v2_auto_extra,
            ..CachedLyrics::default()
        };
        assert!(!is_usable_cached_lyrics(&v2_auto));

        let mut v3_auto_extra = serde_json::Map::new();
        v3_auto_extra.insert("matcherVersion".into(), serde_json::Value::from(3));
        let v3_auto = CachedLyrics {
            lyrics: Some("[00:01.00]fresh-v3".into()),
            source: Some("netease".into()),
            extra: v3_auto_extra,
            ..CachedLyrics::default()
        };
        assert!(is_usable_cached_lyrics(&v3_auto));

        let stale_auto = CachedLyrics {
            lyrics: Some("[00:01.00]old".into()),
            source: Some("netease".into()),
            ..CachedLyrics::default()
        };
        assert!(!is_usable_cached_lyrics(&stale_auto));
    }
}
